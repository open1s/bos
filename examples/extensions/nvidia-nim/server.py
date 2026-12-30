"""NVIDIA NIM image and video capability provider for BSH.

The host starts this process with `entry = "python3"` and sends newline-delimited
JSON-RPC 2.0 over stdin/stdout. The extension exposes one capability provider
(`nvidia-nim`, handler `media`) with two capabilities:

- `ai.image.generate`: FLUX via `POST /v1/genai/<model>` or Cosmos3 text2image
- `ai.video.generate`: Cosmos3 Nano text2video / image2video

Large outputs are uploaded to the host Artifact Service through
`host/artifact_upload`, so they never travel through the capability event stream
as inline Base64. When a workspace is open and the config enables saving, the
same bytes are also written under the configured output directory.
"""

from __future__ import annotations

import base64
import json
import os
import threading
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path
from typing import Any, Optional

from ferris_capability import (
    CapabilityProvider,
    ProviderCancelled,
    run_process_provider,
)

ROOT = Path(__file__).resolve().parent
DESCRIPTOR_PATH = ROOT / "providers" / "media.json"

DEFAULTS: dict[str, Any] = {
    "api_key": "",
    "api_key_env": "NVIDIA_API_KEY",
    "api_key_file": "",
    "base_url": "https://ai.api.nvidia.com",
    "image_model": "black-forest-labs/flux.1-dev",
    "image_width": 1024,
    "image_height": 1024,
    "image_steps": 50,
    "image_cfg_scale": 3.5,
    "image_resolution": "720_1_1",
    "video_model": "nvidia/cosmos3-nano",
    "video_resolution": "480_16_9",
    "video_frames": 25,
    "video_fps": 24,
    "video_steps": 35,
    "video_guidance": 6.0,
    "image_timeout_seconds": 180,
    "video_timeout_seconds": 540,
    "save_outputs": True,
    "output_dir": "generated/nvidia-nim",
}

COSMOS3_ENDPOINT = "/v1/cosmos/nvidia/cosmos3-nano"
FLUX_SIZES = {768, 832, 896, 960, 1024, 1088, 1152, 1216, 1280, 1344}
VIDEO_RESOLUTIONS = {
    f"{tier}{suffix}"
    for tier in ("256", "480", "720")
    for suffix in ("", "_16_9", "_1_1", "_9_16", "_4_3", "_3_4")
}
MAX_RESPONSE_BYTES = 160 * 1024 * 1024
MAX_ERROR_BYTES = 64 * 1024


def detect_image_type(data: bytes) -> tuple[str, str]:
    """Return (media_type, file_extension) from image magic bytes."""
    if data.startswith(b"\x89PNG\r\n\x1a\n"):
        return "image/png", "png"
    if data.startswith(b"\xff\xd8\xff"):
        return "image/jpeg", "jpg"
    if data.startswith(b"RIFF") and data[8:12] == b"WEBP":
        return "image/webp", "webp"
    return "image/jpeg", "jpg"


def detect_video_type(data: bytes) -> tuple[str, str]:
    if len(data) >= 12 and data[4:8] == b"ftyp":
        return "video/mp4", "mp4"
    return "video/mp4", "mp4"


def validate_resolution(resolution: str) -> str:
    value = str(resolution or "").strip()
    if value not in VIDEO_RESOLUTIONS:
        raise ValueError(
            f"unsupported resolution {value!r}; use one of "
            + ", ".join(sorted(VIDEO_RESOLUTIONS))
        )
    return value


def video_frame_limit(resolution: str) -> int:
    tier = validate_resolution(resolution).split("_", 1)[0]
    if tier == "256":
        return 397
    if tier == "480":
        return 297
    return 197


def sanitize_api_message(body: str) -> str:
    """Keep provider errors short and never echo credentials."""
    text = " ".join(str(body).split())
    if len(text) > 2000:
        text = text[:2000] + "..."
    return text


class NimProvider(CapabilityProvider):
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._cancels: dict[str, threading.Event] = {}
        self.config: dict[str, Any] = dict(DEFAULTS)
        self.workspace: Optional[Path] = None
        self.descriptor = json.loads(DESCRIPTOR_PATH.read_text(encoding="utf-8"))

    # ------------------------------------------------------------------
    # protocol hooks
    # ------------------------------------------------------------------
    def configure(self, config: dict, workspace: Optional[str]) -> None:
        merged = dict(DEFAULTS)
        for key, value in (config or {}).items():
            if key in DEFAULTS:
                merged[key] = value
        self.config = merged
        self.workspace = Path(workspace).resolve() if workspace else None
        output_dir = str(self.config.get("output_dir") or "").strip()
        if output_dir:
            candidate = Path(output_dir)
            if candidate.is_absolute() or ".." in candidate.parts:
                raise ValueError(
                    "configuration output_dir must be a workspace-relative path"
                )

    def descriptors(self, handler: str) -> list[dict]:
        if handler != "media":
            raise ValueError(f"unknown capability handler {handler!r}")
        return list(self.descriptor.get("capabilities", []))

    def cancel(self, invocation_id: str) -> bool:
        with self._lock:
            event = self._cancels.get(invocation_id)
            if event is None:
                return False
            event.set()
            return True

    # ------------------------------------------------------------------
    # credential and HTTP helpers
    # ------------------------------------------------------------------
    def _api_key(self) -> str:
        direct = str(self.config.get("api_key") or "").strip()
        if direct:
            return direct
        key_file = str(self.config.get("api_key_file") or "").strip()
        if key_file:
            path = Path(os.path.expanduser(key_file))
            if not path.is_absolute() and self.workspace is not None:
                path = self.workspace / path
            try:
                value = path.read_text(encoding="utf-8").strip()
            except OSError as error:
                raise RuntimeError(f"cannot read api_key_file: {error}") from error
            if value:
                return value
            raise RuntimeError("api_key_file is empty")
        names = []
        configured = str(self.config.get("api_key_env") or "").strip()
        if configured:
            names.append(configured)
        for fallback in ("NVIDIA_API_KEY", "NGC_API_KEY"):
            if fallback not in names:
                names.append(fallback)
        for name in names:
            value = os.environ.get(name, "").strip()
            if value:
                return value
        raise RuntimeError(
            "NVIDIA API key is not configured. Set it with "
            "`bsh ext config com.open1s.nvidia-nim set '{\"api_key\":\"nvapi-...\"}'` "
            "or configure api_key_file / api_key_env."
        )

    def _check_cancelled(self, event: threading.Event, invocation_id: str) -> None:
        if event.is_set():
            raise ProviderCancelled(f"invocation {invocation_id} cancelled")

    def _post_json(
        self,
        path: str,
        payload: dict[str, Any],
        timeout_seconds: int,
        cancel_event: threading.Event,
        invocation_id: str,
    ) -> dict[str, Any]:
        self._check_cancelled(cancel_event, invocation_id)
        key = self._api_key()
        base = str(self.config.get("base_url") or DEFAULTS["base_url"]).rstrip("/")
        url = f"{base}{path}"
        body = json.dumps(payload).encode("utf-8")
        request = urllib.request.Request(
            url,
            data=body,
            method="POST",
            headers={
                "Authorization": f"Bearer {key}",
                "Accept": "application/json",
                "Content-Type": "application/json",
                "User-Agent": "bsh-nvidia-nim/1.0.0",
            },
        )
        try:
            with urllib.request.urlopen(request, timeout=timeout_seconds) as response:
                raw = response.read(MAX_RESPONSE_BYTES + 1)
                self._check_cancelled(cancel_event, invocation_id)
                if len(raw) > MAX_RESPONSE_BYTES:
                    raise RuntimeError(
                        f"NVIDIA API response exceeded {MAX_RESPONSE_BYTES} bytes"
                    )
                text = raw.decode("utf-8", "replace")
        except urllib.error.HTTPError as error:
            try:
                detail = error.read(MAX_ERROR_BYTES).decode("utf-8", "replace")
            except Exception:  # noqa: BLE001 - error body is best effort
                detail = ""
            message = sanitize_api_message(detail)
            if error.code in (401, 403):
                raise RuntimeError(
                    f"NVIDIA API rejected the credential (HTTP {error.code}): {message}"
                ) from error
            if error.code == 429:
                raise RuntimeError(
                    f"NVIDIA API rate limit reached (HTTP 429): {message}"
                ) from error
            raise RuntimeError(
                f"NVIDIA API request failed (HTTP {error.code}): {message}"
            ) from error
        except urllib.error.URLError as error:
            raise RuntimeError(f"cannot reach NVIDIA API at {base}: {error.reason}") from error
        except TimeoutError as error:
            raise RuntimeError(
                f"NVIDIA API request timed out after {timeout_seconds}s"
            ) from error
        self._check_cancelled(cancel_event, invocation_id)
        try:
            value = json.loads(text)
        except json.JSONDecodeError as error:
            raise RuntimeError(
                f"NVIDIA API returned invalid JSON: {sanitize_api_message(text[:300])}"
            ) from error
        if not isinstance(value, dict):
            raise RuntimeError("NVIDIA API returned a non-object JSON response")
        return value

    # ------------------------------------------------------------------
    # workspace output
    # ------------------------------------------------------------------
    def _save_output(
        self,
        data: bytes,
        extension: str,
        requested_path: Optional[str],
    ) -> Optional[str]:
        if self.workspace is None:
            return None
        save_outputs = bool(self.config.get("save_outputs", True))
        if not save_outputs and not requested_path:
            return None
        if requested_path:
            candidate = Path(str(requested_path).strip())
            if not candidate.parts or candidate.is_absolute() or ".." in candidate.parts:
                raise ValueError("save_to must be a workspace-relative file path")
            relative = candidate
        else:
            output_dir = str(self.config.get("output_dir") or "generated/nvidia-nim")
            relative = Path(output_dir) / f"nim-{int(time.time())}-{uuid.uuid4().hex[:8]}.{extension}"
        target = (self.workspace / relative).resolve()
        try:
            target.relative_to(self.workspace)
        except ValueError as error:
            raise ValueError("saved output path escapes the workspace") from error
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(data)
        return str(target.relative_to(self.workspace))

    # ------------------------------------------------------------------
    # capability dispatch
    # ------------------------------------------------------------------
    def invoke(
        self,
        handler: str,
        capability: str,
        operation: Optional[str],
        input: dict,
        context: dict,
        events: Any,
    ) -> dict:
        del operation
        if handler != "media":
            raise ValueError(f"unknown capability handler {handler!r}")
        name = capability.rsplit("/", 1)[-1]
        invocation_id = str(context.get("invocation_id") or "")
        cancel_event = threading.Event()
        with self._lock:
            self._cancels[invocation_id] = cancel_event
        try:
            events.started()
            if name == "ai.image.generate":
                return self._invoke_image(invocation_id, input, cancel_event, events)
            if name == "ai.video.generate":
                return self._invoke_video(invocation_id, input, cancel_event, events)
            raise ValueError(f"unknown capability {capability!r}")
        finally:
            with self._lock:
                self._cancels.pop(invocation_id, None)

    def _finish(
        self,
        events: Any,
        artifact: dict,
        structured: dict[str, Any],
        text: str,
    ) -> dict:
        output = {
            "content": [
                {"type": "artifact", "artifact": artifact},
                {"type": "text", "text": text},
            ],
            "structured": structured,
            "usage": None,
        }
        events.artifact_available(artifact)
        events.completed(output)
        return output

    def _invoke_image(
        self,
        invocation_id: str,
        input: dict,
        cancel_event: threading.Event,
        events: Any,
    ) -> dict:
        prompt = str(input.get("prompt") or "").strip()
        if not prompt:
            raise ValueError("prompt is required")
        model = str(input.get("model") or self.config["image_model"]).strip()
        timeout_seconds = int(self.config["image_timeout_seconds"])
        events.progress(fraction=0.05, message=f"requesting image from {model}")
        started = time.time()
        if "cosmos3-nano" in model:
            resolution = str(input.get("resolution") or self.config["image_resolution"])
            if resolution not in VIDEO_RESOLUTIONS:
                raise ValueError(f"unsupported Cosmos3 resolution {resolution!r}")
            steps = int(input.get("steps") or self.config["image_steps"])
            guidance = float(input.get("cfg_scale") or self.config["image_cfg_scale"])
            if not 1 <= steps <= 100:
                raise ValueError("steps must be 1..100")
            if not 1 <= guidance <= 7:
                raise ValueError("Cosmos3 guidance_scale (cfg_scale) must be 1..7")
            payload: dict[str, Any] = {
                "model_mode": "text2image",
                "prompt": prompt,
                "resolution": resolution,
                "num_inference_steps": steps,
                "guidance_scale": guidance,
            }
            if input.get("negative_prompt"):
                payload["negative_prompt"] = str(input["negative_prompt"])
            response = self._post_json(
                COSMOS3_ENDPOINT,
                payload,
                timeout_seconds,
                cancel_event,
                invocation_id,
            )
            encoded = response.get("b64_image")
            if not isinstance(encoded, str) or not encoded:
                raise RuntimeError("Cosmos3 response had no b64_image")
            seed = None
        else:
            width = int(input.get("width") or self.config["image_width"])
            height = int(input.get("height") or self.config["image_height"])
            if model.startswith("black-forest-labs/flux"):
                if width not in FLUX_SIZES or height not in FLUX_SIZES:
                    raise ValueError(
                        "FLUX width/height must be one of "
                        + ", ".join(str(size) for size in sorted(FLUX_SIZES))
                    )
            steps = int(input.get("steps") or self.config["image_steps"])
            cfg_scale = float(input.get("cfg_scale") or self.config["image_cfg_scale"])
            seed = int(input.get("seed") or 0)
            if not 1 <= steps <= 100:
                raise ValueError("steps must be 1..100")
            if not 1 < cfg_scale <= 9:
                raise ValueError("FLUX cfg_scale must be greater than 1 and at most 9")
            payload = {
                "prompt": prompt,
                "mode": "base",
                "cfg_scale": cfg_scale,
                "width": width,
                "height": height,
                "seed": seed,
                "steps": steps,
            }
            if not model.startswith("black-forest-labs/flux") and input.get("negative_prompt"):
                payload["negative_prompt"] = str(input["negative_prompt"])
            response = self._post_json(
                f"/v1/genai/{model}",
                payload,
                timeout_seconds,
                cancel_event,
                invocation_id,
            )
            encoded = self._image_from_response(response)
        events.progress(fraction=0.9, message="decoding image")
        data = base64.b64decode(encoded, validate=True)
        media_type, extension = detect_image_type(data)
        saved = self._save_output(data, extension, input.get("save_to"))
        artifact = events.artifact_upload(media_type, data)
        structured: dict[str, Any] = {
            "provider": "nvidia-nim",
            "model": model,
            "capability": "ai.image.generate",
            "media_type": media_type,
            "width": int(input.get("width") or self.config["image_width"])
            if "cosmos3-nano" not in model
            else None,
            "height": int(input.get("height") or self.config["image_height"])
            if "cosmos3-nano" not in model
            else None,
            "elapsed_seconds": round(time.time() - started, 2),
        }
        if seed is not None:
            structured["seed"] = seed
        if structured["width"] is None:
            structured.pop("width")
            structured.pop("height")
        if response.get("seed") is not None:
            structured["seed"] = response["seed"]
        if saved:
            structured["saved_path"] = saved
        text = f"Generated image with {model}"
        if saved:
            text += f" and saved it to {saved}"
        return self._finish(events, artifact, structured, text)

    @staticmethod
    def _image_from_response(response: dict[str, Any]) -> str:
        artifacts = response.get("artifacts")
        if isinstance(artifacts, list) and artifacts:
            first = artifacts[0]
            if isinstance(first, dict):
                finish = first.get("finishReason")
                if finish and finish != "SUCCESS":
                    raise RuntimeError(f"image generation finished with {finish}")
                encoded = first.get("base64")
                if isinstance(encoded, str) and encoded:
                    return encoded
        encoded = response.get("b64_image")
        if isinstance(encoded, str) and encoded:
            return encoded
        raise RuntimeError("NVIDIA API response had no image bytes")

    def _invoke_video(
        self,
        invocation_id: str,
        input: dict,
        cancel_event: threading.Event,
        events: Any,
    ) -> dict:
        model = str(self.config.get("video_model") or "nvidia/cosmos3-nano").strip()
        if "cosmos3-nano" not in model:
            raise ValueError(
                f"unsupported video_model {model!r}; this package currently supports nvidia/cosmos3-nano"
            )
        reference = self._video_reference(input, events)
        mode = str(input.get("mode") or ("image2video" if reference else "text2video"))
        if mode not in ("text2video", "image2video"):
            raise ValueError("mode must be text2video or image2video")
        prompt = str(input.get("prompt") or "").strip()
        if mode == "text2video" and not prompt:
            raise ValueError("prompt is required for text2video")
        if mode == "image2video" and not reference:
            raise ValueError(
                "image2video requires input_reference, image_url, image_base64 or image_artifact_id"
            )
        resolution = validate_resolution(
            str(input.get("resolution") or self.config["video_resolution"])
        )
        limit = video_frame_limit(resolution)
        frames = int(input.get("num_frames") or self.config["video_frames"])
        if frames < 25 or frames > limit:
            raise ValueError(
                f"num_frames must be 25..{limit} for resolution {resolution}"
            )
        fps = float(input.get("fps") or self.config["video_fps"])
        if not 1 <= fps <= 60:
            raise ValueError("fps must be 1..60")
        steps = int(input.get("num_inference_steps") or self.config["video_steps"])
        if not 1 <= steps <= 100:
            raise ValueError("num_inference_steps must be 1..100")
        guidance = float(input.get("guidance_scale") or self.config["video_guidance"])
        if not 1 <= guidance <= 7:
            raise ValueError("guidance_scale must be 1..7")
        payload: dict[str, Any] = {
            "model_mode": mode,
            "resolution": resolution,
            "num_frames": frames,
            "fps": fps,
            "num_inference_steps": steps,
            "guidance_scale": guidance,
        }
        if prompt:
            payload["prompt"] = prompt
        if input.get("negative_prompt"):
            payload["negative_prompt"] = str(input["negative_prompt"])
        if input.get("flow_shift") is not None:
            payload["flow_shift"] = float(input["flow_shift"])
        if mode == "image2video":
            payload["input_reference"] = reference
        timeout_seconds = int(self.config["video_timeout_seconds"])
        events.progress(fraction=0.05, message=f"requesting {mode} from {model}")
        started = time.time()
        response = self._post_json(
            COSMOS3_ENDPOINT,
            payload,
            timeout_seconds,
            cancel_event,
            invocation_id,
        )
        encoded = response.get("b64_video")
        if not isinstance(encoded, str) or not encoded:
            raise RuntimeError("Cosmos3 response had no b64_video")
        events.progress(fraction=0.9, message="decoding video")
        data = base64.b64decode(encoded, validate=True)
        media_type, extension = detect_video_type(data)
        saved = self._save_output(data, extension, input.get("save_to"))
        artifact = events.artifact_upload(media_type, data)
        structured: dict[str, Any] = {
            "provider": "nvidia-nim",
            "model": model,
            "capability": "ai.video.generate",
            "model_mode": mode,
            "media_type": media_type,
            "resolution": resolution,
            "num_frames": frames,
            "fps": fps,
            "elapsed_seconds": round(time.time() - started, 2),
        }
        if saved:
            structured["saved_path"] = saved
        text = f"Generated {mode} video with {model}"
        if saved:
            text += f" and saved it to {saved}"
        return self._finish(events, artifact, structured, text)

    def _video_reference(self, input: dict, events: Any) -> Optional[str]:
        if input.get("input_reference"):
            return str(input["input_reference"])
        if input.get("image_url"):
            return str(input["image_url"])
        if input.get("image_artifact_id"):
            data = events.artifact_read(str(input["image_artifact_id"]))
            media_type, _ = detect_image_type(data)
            return f"data:{media_type};base64,{base64.b64encode(data).decode('ascii')}"
        if input.get("image_base64"):
            encoded = str(input["image_base64"])
            try:
                data = base64.b64decode(encoded, validate=True)
            except Exception as error:  # noqa: BLE001 - invalid input
                raise ValueError("image_base64 is not valid base64") from error
            media_type, _ = detect_image_type(data)
            return f"data:{media_type};base64,{encoded}"
        return None


def main() -> None:
    run_process_provider(NimProvider())


if __name__ == "__main__":
    main()
