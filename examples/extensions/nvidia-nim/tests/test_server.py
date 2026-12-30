import base64
import http.server
import json
import os
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

FAKE_JPEG = b"\xff\xd8\xff\xe0" + b"fake-jpeg-bytes"
FAKE_PNG = b"\x89PNG\r\n\x1a\n" + b"fake-png-bytes"
FAKE_MP4 = b"\x00\x00\x00\x18ftypmp42" + b"fake-mp4-bytes"


class FakeNimHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format, *args):  # noqa: A002 - stdlib signature
        del format, args

    def do_POST(self):  # noqa: N802 - stdlib signature
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length) or b"{}")
        self.server.requests.append(
            {
                "path": self.path,
                "authorization": self.headers.get("Authorization"),
                "body": body,
            }
        )
        result = self.server.responses[self.path]
        payload = json.dumps(result).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


class FakeNim:
    def __init__(self):
        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), FakeNimHandler)
        self.httpd.requests = []
        self.httpd.responses = {}
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    @property
    def base_url(self):
        host, port = self.httpd.server_address
        return f"http://{host}:{port}"

    def respond(self, path, data):
        self.httpd.responses[path] = data

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()


class Server:
    def __init__(self, config, workspace):
        env = dict(os.environ)
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        self.process = subprocess.Popen(
            [sys.executable, "-B", "server.py"],
            cwd=ROOT,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        )
        self.config = config
        self.workspace = workspace
        self.artifacts = {}
        self.artifact_counter = 0
        self.initialize()

    def send(self, message):
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()

    def read(self):
        line = self.process.stdout.readline()
        if not line:
            stderr = self.process.stderr.read()
            raise AssertionError(f"server closed stdout; stderr: {stderr}")
        return json.loads(line)

    def initialize(self):
        self.send(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "1.0",
                    "token": "tok-1",
                    "config": json.dumps(self.config),
                    "workspace": str(self.workspace),
                },
            }
        )
        response = self.read()
        if "error" in response:
            raise AssertionError(f"initialize failed: {response}")
        return response

    def invoke(self, capability, arguments, invocation="inv-1"):
        self.send(
            {
                "jsonrpc": "2.0",
                "id": 2,
                "method": "capability/invoke",
                "params": {
                    "handler": "media",
                    "provider": "nvidia-nim",
                    "capability": capability,
                    "operation": None,
                    "input": arguments,
                    "context": {
                        "invocation_id": invocation,
                        "workspace": "ws:test",
                        "principal": "local:test:test",
                        "trace_id": "trace",
                        "span_id": "span",
                    },
                },
            }
        )
        events = []
        artifacts = self.artifacts
        while True:
            message = self.read()
            method = message.get("method")
            if method == "$/capability.event":
                events.append(message["params"]["event"])
                continue
            if method == "host/artifact_upload":
                self.artifact_counter += 1
                params = message["params"]
                data = base64.b64decode(params["data_base64"])
                artifact_id = f"artifact-{self.artifact_counter}"
                reference = {
                    "id": artifact_id,
                    "media_type": params["media_type"],
                    "format": None,
                    "size_bytes": len(data),
                    "digest": None,
                    "display_name": None,
                    "created_at_ms": None,
                    "expires_at_ms": None,
                    "custody": {"node": None, "opaque": f"local:{artifact_id}"},
                    "provenance": None,
                }
                artifacts[artifact_id] = data
                self.send(
                    {
                        "jsonrpc": "2.0",
                        "id": message["id"],
                        "result": json.dumps(reference),
                    }
                )
                continue
            if method == "host/artifact_read":
                params = message["params"]
                artifact_id = params["artifact_id"]
                data = artifacts[artifact_id]
                offset = int(params.get("offset", 0))
                limit = int(params.get("max_bytes", 65536))
                chunk = data[offset : offset + limit]
                self.send(
                    {
                        "jsonrpc": "2.0",
                        "id": message["id"],
                        "result": {
                            "data_base64": base64.b64encode(chunk).decode("ascii"),
                            "done": offset + len(chunk) >= len(data),
                        },
                    }
                )
                continue
            if message.get("id") == 2:
                return message, events, artifacts

    def seed_artifact(self, artifact_id, data):
        self.artifacts[artifact_id] = data

    def close(self):
        try:
            self.send({"jsonrpc": "2.0", "id": 99, "method": "shutdown", "params": {}})
            self.process.stdin.close()
            self.process.wait(timeout=10)
        finally:
            if self.process.poll() is None:
                self.process.kill()
            self.process.stdout.close()
            self.process.stderr.close()


class NimProviderTests(unittest.TestCase):
    def setUp(self):
        self.nim = FakeNim()
        self.temp = tempfile.TemporaryDirectory()
        self.workspace = Path(self.temp.name)
        self.workspace.mkdir(exist_ok=True)
        self.base_config = {
            "api_key": "nvapi-test-key",
            "base_url": self.nim.base_url,
            "output_dir": "generated/test",
            "image_model": "black-forest-labs/flux.1-dev",
            "video_model": "nvidia/cosmos3-nano",
        }

    def tearDown(self):
        self.nim.close()
        self.temp.cleanup()

    def test_describe_returns_the_declared_capabilities(self):
        server = Server(self.base_config, self.workspace)
        try:
            server.send(
                {
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "capability/describe",
                    "params": {"handler": "media"},
                }
            )
            response = server.read()
            ids = [item["id"]["name"] for item in response["result"]["descriptors"]]
            self.assertEqual(ids, ["ai.image.generate", "ai.video.generate"])
        finally:
            server.close()

    def test_image_generation_uploads_an_artifact_and_saves_to_workspace(self):
        self.nim.respond(
            "/v1/genai/black-forest-labs/flux.1-dev",
            {"artifacts": [{"base64": base64.b64encode(FAKE_JPEG).decode(), "finishReason": "SUCCESS", "seed": 7}]},
        )
        server = Server(self.base_config, self.workspace)
        try:
            response, events, artifacts = server.invoke(
                "nvidia-nim/ai.image.generate",
                {"prompt": "a cat on a windowsill", "width": 1024, "height": 1024, "seed": 7},
            )
            self.assertNotIn("error", response, response)
            output = response["result"]
            self.assertEqual(output["structured"]["capability"], "ai.image.generate")
            self.assertEqual(output["structured"]["seed"], 7)
            saved = output["structured"]["saved_path"]
            self.assertTrue(saved.startswith("generated/test/"), saved)
            self.assertEqual((self.workspace / saved).read_bytes(), FAKE_JPEG)
            artifact_id = output["content"][0]["artifact"]["id"]
            self.assertEqual(artifacts[artifact_id], FAKE_JPEG)
            kinds = [event["type"] for event in events]
            self.assertEqual(kinds[0], "started")
            self.assertIn("progress", kinds)
            self.assertIn("artifact_available", kinds)
            self.assertEqual(kinds[-1], "completed")
            request = self.nim.httpd.requests[0]
            self.assertEqual(request["authorization"], "Bearer nvapi-test-key")
            self.assertEqual(request["body"]["prompt"], "a cat on a windowsill")
            self.assertEqual(request["body"]["mode"], "base")
        finally:
            server.close()

    def test_video_generation_text_and_image_conditioned_requests(self):
        self.nim.respond(
            "/v1/cosmos/nvidia/cosmos3-nano",
            {"b64_video": base64.b64encode(FAKE_MP4).decode()},
        )
        server = Server(self.base_config, self.workspace)
        try:
            response, events, artifacts = server.invoke(
                "nvidia-nim/ai.video.generate",
                {
                    "prompt": "a robot arm on a workbench",
                    "resolution": "480_16_9",
                    "num_frames": 25,
                    "fps": 24,
                    "num_inference_steps": 35,
                },
                invocation="inv-video",
            )
            self.assertNotIn("error", response, response)
            output = response["result"]
            saved = output["structured"]["saved_path"]
            self.assertTrue(saved.endswith(".mp4"))
            self.assertEqual((self.workspace / saved).read_bytes(), FAKE_MP4)
            artifact_id = output["content"][0]["artifact"]["id"]
            self.assertEqual(output["content"][0]["artifact"]["media_type"], "video/mp4")
            self.assertEqual(artifacts[artifact_id], FAKE_MP4)
            self.assertEqual(events[-1]["type"], "completed")
            request = self.nim.httpd.requests[-1]
            self.assertEqual(request["body"]["model_mode"], "text2video")
            self.assertEqual(request["body"]["resolution"], "480_16_9")
            self.assertEqual(request["body"]["num_frames"], 25)
            self.assertNotIn("seed", request["body"])

            # image2video with an inline base64 image becomes a data URI.
            encoded_image = base64.b64encode(FAKE_PNG).decode()
            response, _, _ = server.invoke(
                "nvidia-nim/ai.video.generate",
                {
                    "prompt": "the camera pans right",
                    "mode": "image2video",
                    "image_base64": encoded_image,
                    "resolution": "256_1_1",
                    "num_frames": 25,
                    "save_to": "custom/result.mp4",
                },
                invocation="inv-i2v",
            )
            self.assertNotIn("error", response, response)
            self.assertEqual(
                response["result"]["structured"]["saved_path"], "custom/result.mp4"
            )
            request = self.nim.httpd.requests[-1]
            self.assertEqual(request["body"]["model_mode"], "image2video")
            self.assertTrue(
                request["body"]["input_reference"].startswith("data:image/png;base64,")
            )

            # image2video can also read an image from the host Artifact Service.
            server.seed_artifact("seed-image", FAKE_PNG)
            response, _, _ = server.invoke(
                "nvidia-nim/ai.video.generate",
                {
                    "prompt": "the camera orbits",
                    "mode": "image2video",
                    "image_artifact_id": "seed-image",
                    "resolution": "256_1_1",
                    "num_frames": 25,
                },
                invocation="inv-i2v-artifact",
            )
            self.assertNotIn("error", response, response)
            request = self.nim.httpd.requests[-1]
            self.assertTrue(
                request["body"]["input_reference"].startswith("data:image/png;base64,")
            )
        finally:
            server.close()

    def test_bad_requests_and_missing_key_fail_cleanly(self):
        response = None
        config = dict(self.base_config)
        config["api_key"] = ""
        config["api_key_env"] = "BSH_TEST_MISSING_NVIDIA_API_KEY"
        old = os.environ.pop("NVIDIA_API_KEY", None)
        old_ngc = os.environ.pop("NGC_API_KEY", None)
        server = Server(config, self.workspace)
        try:
            response, events, _ = server.invoke(
                "nvidia-nim/ai.image.generate", {"prompt": "x"}
            )
            self.assertIn("error", response)
            self.assertIn("API key is not configured", response["error"]["message"])
            self.assertEqual(events[-1]["type"], "failed")
        finally:
            server.close()
            if old is not None:
                os.environ["NVIDIA_API_KEY"] = old
            if old_ngc is not None:
                os.environ["NGC_API_KEY"] = old_ngc

        server = Server(self.base_config, self.workspace)
        try:
            response, _, _ = server.invoke(
                "nvidia-nim/ai.video.generate",
                {"mode": "text2video", "prompt": "x", "resolution": "720_16_9", "num_frames": 250},
            )
            self.assertIn("error", response)
            self.assertIn("num_frames must be 25..197", response["error"]["message"])
            response, _, _ = server.invoke(
                "nvidia-nim/ai.image.generate",
                {"prompt": "x", "width": 777},
            )
            self.assertIn("error", response)
            self.assertIn("FLUX width/height", response["error"]["message"])
            self.nim.respond(
                "/v1/genai/black-forest-labs/flux.1-dev",
                {"artifacts": [{"base64": base64.b64encode(FAKE_JPEG).decode(), "finishReason": "SUCCESS"}]},
            )
            response, _, _ = server.invoke(
                "nvidia-nim/ai.image.generate",
                {"prompt": "x", "save_to": "../escape.jpg"},
            )
            self.assertIn("error", response)
            self.assertIn("workspace-relative", response["error"]["message"])
        finally:
            server.close()


if __name__ == "__main__":
    unittest.main()
