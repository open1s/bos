"""Ferris Process capability-provider SDK (vendored for the NVIDIA NIM package).

Implements protocol version 1.0 of the BSH Ferris capability provider contract
over newline-delimited JSON-RPC 2.0. The host remains authoritative for schema,
permission, quota and artifact checks; this SDK only carries the semantic
contract (describe, invoke, bounded events, cancellation and host artifacts).

Example::

    from ferris_capability import CapabilityProvider, run_process_provider

    class Images(CapabilityProvider):
        def descriptors(self, handler):
            return [{
                "id": {"provider": "image", "name": "ai.image.generate"},
                "version": "1.0.0",
                "version_source": "declared",
                "kind": "tool",
                "display_name": "Generate image",
                "description": "Generate an image artifact",
                "input_schema": {"type": "object", "properties": {}},
                "output": {"content_types": ["image/png"], "schema": None},
                "permissions": [],
                "side_effects": [],
                "risk": "medium",
                "limits": {},
                "supports": {"streaming": False, "cancellation": True,
                             "progress": True, "jobs": False},
                "surface": "generate_image",
                "visibility": "granted",
            }]

        def invoke(self, handler, capability, operation, input, context, events):
            events.started()
            artifact = events.artifact_upload("image/png", b"\\x89PNG\\r\\n\\x1a\\n")
            events.completed({"content": [{"type": "artifact", "artifact": artifact}],
                              "structured": None, "usage": None})
            return {"content": [{"type": "artifact", "artifact": artifact}],
                    "structured": None, "usage": None}

    if __name__ == "__main__":
        run_process_provider(Images())
"""

from __future__ import annotations

import base64
import json
import sys
import threading
from typing import Any, Callable, Optional

PROTOCOL_VERSION = "1"


class ProviderCancelled(RuntimeError):
    """Raised by a provider handler when its invocation was cancelled."""


class CapabilityEventSink:
    """Bounded event and host-artifact helper for one invocation."""

    def __init__(self, emit_jsonrpc: Callable[[dict], None], artifact_call: Callable[[str, dict], Any], invocation_id: str, context: dict):
        self._emit_jsonrpc = emit_jsonrpc
        self._artifact_call = artifact_call
        self.invocation_id = invocation_id
        self.context = context
        self._sequence = 0

    def _event(self, event: dict) -> None:
        self._sequence += 1
        self._emit_jsonrpc({
            "jsonrpc": "2.0",
            "method": "$/capability.event",
            "params": {
                "invocationId": self.invocation_id,
                "sequence": self._sequence,
                "event": event,
            },
        })

    def started(self) -> None:
        self._event({"type": "started"})

    def progress(self, fraction: Optional[float] = None, completed: Optional[int] = None,
                 total: Optional[int] = None, unit: Optional[str] = None,
                 message: Optional[str] = None) -> None:
        event: dict = {"type": "progress"}
        for key, value in (("fraction", fraction), ("completed", completed),
                           ("total", total), ("unit", unit), ("message", message)):
            if value is not None:
                event[key] = value
        self._event(event)

    def output_chunk(self, sequence: int, content_type: str, data: bytes) -> None:
        self._event({
            "type": "output_chunk",
            "sequence": sequence,
            "content_type": content_type,
            "data": list(data),
        })

    def artifact_available(self, artifact: dict) -> None:
        self._event({"type": "artifact_available", "artifact": artifact})

    def warning(self, code: str, message: str) -> None:
        self._event({"type": "warning", "code": code, "message": message})

    def completed(self, output: dict) -> None:
        self._event({"type": "completed", "output": output})

    def failed(self, code: str, message: str, retryable: bool = False) -> None:
        self._event({"type": "failed", "code": code, "message": message, "retryable": retryable})

    def cancelled(self) -> None:
        self._event({"type": "cancelled"})

    def timed_out(self) -> None:
        self._event({"type": "timed_out"})

    def artifact_upload(self, media_type: str, data: bytes, expires_at_ms: Optional[int] = None) -> dict:
        raw = self._artifact_call("artifact_upload", {
            "media_type": media_type,
            "data_base64": base64.b64encode(data).decode("ascii"),
            "expires_at_ms": expires_at_ms,
        })
        return json.loads(raw)

    def artifact_read(self, artifact_id: str, chunk_bytes: int = 65536) -> bytes:
        output = bytearray()
        offset = 0
        while True:
            result = self._artifact_call("host/artifact_read", {
                "artifact_id": artifact_id,
                "offset": offset,
                "max_bytes": chunk_bytes,
            })
            chunk = base64.b64decode(result["data_base64"])
            output.extend(chunk)
            if result.get("done"):
                return bytes(output)
            offset += len(chunk)
            if not chunk:
                raise RuntimeError("host returned an empty artifact chunk without done")


class CapabilityProvider:
    """Override these methods to expose one or more capability descriptors."""

    def configure(self, config: dict, workspace: Optional[str]) -> None:
        """Receive the effective extension configuration and workspace root."""
        del config, workspace

    def descriptors(self, handler: str) -> list[dict]:
        raise NotImplementedError

    def invoke(self, handler: str, capability: str, operation: Optional[str],
               input: dict, context: dict, events: CapabilityEventSink) -> dict:
        raise NotImplementedError

    def cancel(self, invocation_id: str) -> bool:
        return False


def run_process_provider(provider: CapabilityProvider) -> None:
    """Serve the capability provider protocol over stdin/stdout.

    The main loop reads stdin continuously so cancellation and host artifact
    responses are delivered while a provider invocation runs on a worker
    thread.
    """
    write_lock = threading.Lock()

    def emit(message: dict) -> None:
        line = json.dumps(message, separators=(",", ":"))
        with write_lock:
            sys.stdout.write(line + "\n")
            sys.stdout.flush()

    artifact_lock = threading.Lock()
    artifact_sequence = [0]
    pending: dict[str, tuple[threading.Event, dict]] = {}

    def artifact_call(operation: str, payload: dict) -> Any:
        method = "host/artifact_upload" if operation == "artifact_upload" else operation
        with artifact_lock:
            artifact_sequence[0] += 1
            request_id = f"sdk-artifact-{artifact_sequence[0]}"
            event = threading.Event()
            slot: dict = {}
            pending[request_id] = (event, slot)
        emit({"jsonrpc": "2.0", "id": request_id, "method": method, "params": payload})
        if not event.wait(30):
            with artifact_lock:
                pending.pop(request_id, None)
            raise TimeoutError(f"host artifact call {operation} timed out")
        if "error" in slot:
            raise RuntimeError(slot["error"].get("message", "host artifact error"))
        return slot.get("result")

    def handle_invoke(request_id: Any, params: dict) -> None:
        context = params.get("context") or {}
        invocation_id = context.get("invocation_id", "")
        sink = CapabilityEventSink(emit, artifact_call, invocation_id, context)
        try:
            output = provider.invoke(
                params.get("handler", ""),
                params.get("capability", ""),
                params.get("operation"),
                params.get("input") or {},
                context,
                sink,
            )
            emit({"jsonrpc": "2.0", "id": request_id, "result": output})
        except ProviderCancelled as error:
            sink.cancelled()
            emit({"jsonrpc": "2.0", "id": request_id,
                  "error": {"code": -32001, "message": str(error)}})
        except Exception as error:  # noqa: BLE001 - protocol boundary
            sink.failed("provider_failed", str(error))
            emit({"jsonrpc": "2.0", "id": request_id,
                  "error": {"code": -32000, "message": str(error)}})

    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except json.JSONDecodeError:
            emit({"jsonrpc": "2.0", "id": None,
                  "error": {"code": -32700, "message": "invalid JSON"}})
            continue
        request_id = request.get("id")
        if request_id is not None:
            with artifact_lock:
                waiter = pending.pop(request_id, None)
            if waiter is not None:
                event, slot = waiter
                slot.update(request)
                event.set()
                continue
        method = request.get("method")
        params = request.get("params") or {}
        if method is None:
            continue
        if method == "initialize":
            raw_config = params.get("config")
            if isinstance(raw_config, str):
                try:
                    config = json.loads(raw_config)
                except json.JSONDecodeError:
                    config = {}
            elif isinstance(raw_config, dict):
                config = raw_config
            else:
                config = {}
            try:
                provider.configure(config if isinstance(config, dict) else {}, params.get("workspace"))
            except Exception as error:  # noqa: BLE001 - protocol boundary
                provider_error = str(error)
                config = None
            else:
                provider_error = None
            result = {
                "protocolVersion": "1.0",
                "capabilityProtocol": PROTOCOL_VERSION,
                "token": params.get("token"),
            }
            if provider_error is not None:
                emit({"jsonrpc": "2.0", "id": request_id,
                      "error": {"code": -32000, "message": provider_error}})
                continue
            emit({"jsonrpc": "2.0", "id": request_id, "result": result})
        elif method == "capability/describe":
            try:
                descriptors = provider.descriptors(params.get("handler", ""))
                emit({"jsonrpc": "2.0", "id": request_id,
                      "result": {"descriptors": descriptors}})
            except Exception as error:  # noqa: BLE001 - protocol boundary
                emit({"jsonrpc": "2.0", "id": request_id,
                      "error": {"code": -32603, "message": str(error)}})
        elif method == "capability/invoke":
            threading.Thread(
                target=handle_invoke,
                args=(request_id, params),
                daemon=True,
            ).start()
        elif method == "$/capability.cancel":
            invocation_id = params.get("invocationId", "")
            def cancel_and_report(invocation: str) -> None:
                called = bool(provider.cancel(invocation))
                emit({"jsonrpc": "2.0", "method": "$/capability.cancelled",
                      "params": {"invocationId": invocation, "cancelled": called}})
            threading.Thread(
                target=cancel_and_report, args=(invocation_id,), daemon=True
            ).start()
        elif method == "shutdown":
            emit({"jsonrpc": "2.0", "id": request_id, "result": {}})
            return
        else:
            if request_id is not None:
                emit({"jsonrpc": "2.0", "id": request_id,
                      "error": {"code": -32601, "message": "method not found"}})
