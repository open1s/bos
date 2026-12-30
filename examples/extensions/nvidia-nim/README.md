# NVIDIA NIM Media

A Ferris capability-provider extension for BSH that exposes NVIDIA NIM hosted
image and video generation through the Capability System.

## Capabilities

One provider (`nvidia-nim`, handler `media`) contributes two model-callable
capabilities:

| Surface | Capability | What it does |
|---|---|---|
| `nvidia_image` | `ai.image.generate` | Text-to-image with NVIDIA FLUX (`black-forest-labs/flux.1-dev` by default) or Cosmos3 Nano text2image |
| `nvidia_video` | `ai.video.generate` | Text-to-video or image-to-video with NVIDIA Cosmos3 Nano (MP4) |

Image outputs are returned inline in the transcript when small enough and are
always attached to the host Artifact Service as `ArtifactRef`. Videos are
returned as host artifacts. When a workspace is open and `workspace.write` is
granted, outputs are also saved under `generated/nvidia-nim/` (configurable).

## Requirements

- A BSH host with Ferris capability-provider support (this branch of BOS).
- An NVIDIA API key from <https://build.nvidia.com>.
- Network access to `https://ai.api.nvidia.com`.

The first call starts `python3 server.py` on demand, performs the capability
handshake, and sends the request to NVIDIA. Stdout is reserved for JSON-RPC;
diagnostics go to stderr.

## Install and configure

The package id is `com.open1s.nvidia-nim`.

```bash
bsh ext market install com.open1s.nvidia-nim

# Grant the capabilities this package declares.
bsh ext grant com.open1s.nvidia-nim process.execute --scope program:python3
bsh ext grant com.open1s.nvidia-nim network.http
bsh ext grant com.open1s.nvidia-nim workspace.write

# Configure the API key (preferred: put it in a separate file).
printf '%s' 'nvapi-...' > ~/.config/nvidia_api_key
chmod 600 ~/.config/nvidia_api_key
bsh ext config com.open1s.nvidia-nim set '{
  "api_key_file": "~/.config/nvidia_api_key"
}'
```

`bsh ext config <id> set` accepts either a JSON string or a path to a JSON file.
The effective configuration is the merge of your document over the manifest
defaults, so a partial document such as the one above is valid.

You can also set `api_key` directly:

```bash
bsh ext config com.open1s.nvidia-nim set '{"api_key":"nvapi-..."}'
```

`api_key` lives in the extension's local data directory (`config.json`). Prefer
`api_key_file` when you do not want the key in that file. `api_key_env` defaults
to `NVIDIA_API_KEY` and falls back to `NGC_API_KEY`; it only works when the
host launches the extension process with that variable (the standard BSH
process runtime does not inherit arbitrary host environment variables, so use
`api_key` or `api_key_file` unless you control the launch environment).

Check the effective configuration and the schema:

```bash
bsh ext config com.open1s.nvidia-nim
bsh ext config com.open1s.nvidia-nim schema
bsh ext validate packages/com.open1s.nvidia-nim/1.0.0
```

## Configuration

| Key | Default | Meaning |
|---|---|---|
| `api_key` | `""` | NVIDIA API key. Empty means consult `api_key_file` then the environment. |
| `api_key_file` | `""` | File containing the key. Relative paths resolve against the workspace. |
| `api_key_env` | `NVIDIA_API_KEY` | Environment variable consulted when `api_key` and `api_key_file` are empty. |
| `base_url` | `https://ai.api.nvidia.com` | API gateway base URL. Point it at a compatible gateway/proxy if needed. |
| `image_model` | `black-forest-labs/flux.1-dev` | Hosted image model. Use `nvidia/cosmos3-nano` for Cosmos3 text2image. |
| `image_width` | `1024` | Default FLUX image width (768..1344 in 64px steps). |
| `image_height` | `1024` | Default FLUX image height. |
| `image_steps` | `50` | Default FLUX diffusion steps (5..100). |
| `image_cfg_scale` | `3.5` | Default FLUX guidance scale (>1 and <=9). |
| `image_resolution` | `720_1_1` | Default Cosmos3 text2image resolution token. |
| `video_model` | `nvidia/cosmos3-nano` | Hosted video model. |
| `video_resolution` | `480_16_9` | Default Cosmos3 resolution (`256/480/720` plus optional aspect). |
| `video_frames` | `25` | Default frame count (25..397/297/197 for 256/480/720). |
| `video_fps` | `24` | Default video FPS (1..60). |
| `video_steps` | `35` | Default Cosmos3 diffusion steps (1..100). |
| `video_guidance` | `6.0` | Default Cosmos3 guidance scale (1..7). |
| `image_timeout_seconds` | `180` | HTTP timeout for image requests. |
| `video_timeout_seconds` | `540` | HTTP timeout for video requests. |
| `save_outputs` | `true` | Also write generated files under `output_dir` when a workspace is open. |
| `output_dir` | `generated/nvidia-nim` | Workspace-relative directory for saved media. |

An example full configuration file:

```json
{
  "api_key_file": "~/.config/nvidia_api_key",
  "base_url": "https://ai.api.nvidia.com",
  "image_model": "black-forest-labs/flux.1-dev",
  "image_width": 1024,
  "image_height": 1024,
  "image_steps": 50,
  "image_cfg_scale": 3.5,
  "video_model": "nvidia/cosmos3-nano",
  "video_resolution": "480_16_9",
  "video_frames": 25,
  "video_fps": 24,
  "video_steps": 35,
  "video_guidance": 6.0,
  "save_outputs": true,
  "output_dir": "generated/nvidia-nim"
}
```

## Usage

Ask the agent to generate media, or call the tools directly from an agent
turn. The model sees the capability surfaces `nvidia_image` and `nvidia_video`.

Image generation:

```json
{
  "prompt": "A red panda sleeping on a mossy branch, soft morning light, 85mm photo",
  "width": 1024,
  "height": 1024,
  "steps": 50,
  "cfg_scale": 3.5,
  "seed": 42
}
```

Result: an inline image in the transcript, an `ArtifactRef` in the structured
result, and (when saving is enabled) a file such as
`generated/nvidia-nim/nim-1760000000-ab12cd34.jpg`.

Video generation (text-to-video):

```json
{
  "prompt": "A robotic arm picks up a component on a workbench, cinematic lighting",
  "resolution": "480_16_9",
  "num_frames": 25,
  "fps": 24,
  "num_inference_steps": 35
}
```

Video generation from an image:

```json
{
  "prompt": "The camera slowly orbits the object",
  "mode": "image2video",
  "image_base64": "<base64 image bytes>",
  "resolution": "480_16_9",
  "num_frames": 25
}
```

You can also pass `image_url` (public HTTP(S)), `input_reference` (data URI or
URL), or `image_artifact_id` (an existing host artifact) as the first frame.
For a custom output path pass `save_to` as a workspace-relative path, for
example `"save_to": "generated/my-clip.mp4"`.

## Behavior and limits

- **Provider protocol**: `capability/describe`, `capability/invoke`,
  `$/capability.event`, `$/capability.cancel`; artifacts go through
  `host/artifact_upload` / `host/artifact_read`. The provider speaks capability
  protocol version `1`.
- **Timeouts**: image requests default to 180 s, video to 540 s; the manifest
  ceiling is 600 s. A timed-out HTTP request may still finish upstream; NVIDIA
  applies its own request timeout and trial rules.
- **Cancellation**: host cancellation marks the invocation and stops emitting
  events; the in-flight HTTP request is not forcibly interrupted, so a remote
  NVIDIA generation may continue server-side. Treat a cancelled long video as
  unknown-outcome rather than confirmed stopped compute.
- **Limits**: Cosmos3 rejects `seed`; video frames are capped by resolution
  tier (397/297/197 at 256/480/720); FLUX accepts 768..1344 in 64-pixel steps.
  Invalid values fail before the HTTP request with a clear local error.
- **Privacy**: prompts and reference images are sent to NVIDIA's hosted API;
  see NVIDIA's API Trial Terms of Service and privacy policy. Do not send
  confidential or personal data unless permitted. Saved files stay in your
  workspace; artifacts are held by the host Artifact Service.
- **Permissions**: requests require the granted `network.http` and
  `workspace.write` capabilities; the runtime process requires `process.execute`
  with `program:python3`. The provider checks the declared permissions on each
  invocation through the BSH policy engine.

## Models

Tested request formats in this package:

- `black-forest-labs/flux.1-dev` at `POST /v1/genai/<model>` (also works with
  other FLUX endpoints that accept the same request shape, such as
  `black-forest-labs/flux.1-schnell`).
- `nvidia/cosmos3-nano` at `POST /v1/cosmos/nvidia/cosmos3-nano` for
  `text2image`, `text2video` and `image2video` (select it via `image_model` or
  `video_model`).

## Market packaging

This directory is a complete Manifest 2.0 package root. To publish it through
the `bsh_extensions` market, place it at:

~~~text
packages/com.open1s.nvidia-nim/1.0.0/
~~~

and add this entry to `index.json` (sorted by id):

```json
{
  "id": "com.open1s.nvidia-nim",
  "name": "NVIDIA NIM Media",
  "version": "1.0.0",
  "description": "Image and video generation through NVIDIA NIM hosted endpoints",
  "path": "packages/com.open1s.nvidia-nim/1.0.0"
}
```

The index hash is filled in by the market publish flow after committing the
package, as described in the `bsh_extensions` README. Add a row to the market
table in the top-level README as well.

## Development

```bash
cd examples/extensions/nvidia-nim
python3 -B -m unittest discover -s tests -v
bsh ext validate .
```

The tests use a local fake NVIDIA HTTP server and a host artifact responder, so
they do not require network access or a real API key.
