# Local images and music

Ask Quip to draw a scene, review the result or compose a song. The optional
`quip mcp media` server uses local ComfyUI for images and
[ACE Music](https://acemusic.ai) v1 Flash for songs. It works with either
service alone. Quip ships the adapter. You install and start the services
and weights separately on the **daemon host**.

## Connect a chat

Use a dedicated, trusted service on each selected IPv4 loopback port. Other
local users must not be able to replace these processes. Port numbers and
backend responses alone cannot authenticate a local service. The adapter
disables proxies and redirects and never starts, stops or reconfigures a
model. Check memory headroom with the chat model loaded. These services do
their own scheduling and can compete with Quip for GPU memory.

Add this section to the daemon's settings file, normally
`~/.quip/settings.toml`. Replace the three example paths with absolute paths
on that host. Use a private working directory that already exists. The
adapter creates the final output directory if necessary. An existing output
directory must be owned by you and accessible only to you (mode 0700).

```toml
[mcp.servers.media]
transport = "stdio"
executable = "/home/sam/.cargo/bin/quip"
cwd = "/home/sam"
inherit_environment = []
args = ["mcp", "media", "--output-dir", "/home/sam/quip-media", "--comfy-port", "8188", "--ace-port", "23765"]
enabled = true
```

Omit either port and value to hide that generator. Run
`quip mcp status media` or open `/mcp` in a full-access chat. Discovery checks
the adapter. Each generator contacts its service only when called. The
[usual permissions and connection scope](development.md#configured-mcp-servers)
apply. To give full-access child agents their own media tools, add
`connection_scope = "chat"`. Disable the server with `quip mcp disable media`.

Try asking *Draw a watercolor of a mountain lake at dusk, then look at the
image and tell me where the light comes from.* For a song, try *Make a
30-second instrumental jazz loop with brushes and piano. Give me the FLAC.*

## Images

Use a current [ComfyUI](https://github.com/Comfy-Org/ComfyUI) that accepts
client-supplied prompt IDs. Start it on `127.0.0.1:8188`. Quip submits a
fixed [Z-Image-Turbo workflow](https://github.com/Comfy-Org/workflow_templates/blob/main/benchmarks/image_z_image_turbo.json)
with built-in nodes, one image and eight steps. Install these
[split weights](https://huggingface.co/Comfy-Org/z_image_turbo/tree/6fc90a3b1b653e935a0d175e260736de25b84df5/split_files)
under ComfyUI's `models` directory.

| Component | Relative path |
| --- | --- |
| Diffusion model | `diffusion_models/z_image_turbo_bf16.safetensors` |
| Text encoder | `text_encoders/qwen_3_4b.safetensors` |
| Decoder | `vae/ae.safetensors` |

The [regular 6B model](https://huggingface.co/Tongyi-MAI/Z-Image-Turbo)
and [community alternate encoder](https://huggingface.co/BennyDaBall/Qwen3-4b-Z-Image-Turbo-AbliteratedV1/tree/f3b6fc678771ca5a983c9dd4d5946f666c14c467)
are marked Apache 2.0. The alternate changes the Qwen3-4B **text encoder**
only. Both use the same diffusion weights. The model card's language tests
do not measure image quality. To offer this choice, install the alternate
`model.safetensors` under a distinct name in `text_encoders`, for example
`z_image_alternate.safetensors`, and append
`"--abliterated-encoder", "z_image_alternate.safetensors"` to `args`.
Regular stays the default.

`mcp__media__generate_image` takes `prompt` (1–1024 characters), optional
`width` and `height` (512–1536 in multiples of 16, default 1024), and optional
`seed` (0–4294967295). With the alternate enabled it also takes `variant`
(`regular` or `abliterated`).

## Music

Read the [ACE Music v1 Flash Community License and acceptable use policy](https://huggingface.co/ACE-Music/ACE-Music-V1-Flash/blob/24af681c6be59f85cca8213a898de2e0b854ea04/LICENSE)
before use. They cover the model weights and include conditions for offering
a service, redistribution, attribution and commercial use. Use only inputs
you have rights to use. The adapter includes no model weights.

Use [ACE Music 0.4.2](https://github.com/ACE-Music/ACE-Music-V1-Flash/releases/tag/v0.4.2)
with the [Flash weights](https://huggingface.co/ACE-Music/ACE-Music-V1-Flash).
Follow the [installation guide](https://github.com/ACE-Music/ACE-Music-V1-Flash/blob/v0.4.2/docs/INSTALL.md)
for your hardware. After provisioning the local backend and weights, run
a dedicated instance with a private library. Keep it on the Flash model
throughout use.

```sh
acemusic serve --model flash --port 23765
```

Quip checks the service version, launch model and ready local backends
before submitting. It rejects ACE-Step, online or billed modes and unknown
configurations. ACE has no per-request model lock. Keep the service isolated
from other controllers and leave online providers unconfigured.

`mcp__media__generate_music` takes `caption`, optional `lyrics` (omit for an
instrumental), `duration` (1–600 whole seconds, default 30) and an optional
`seed` (0–4294967295). Caption and lyrics together allow 4061 characters.
The requested duration is a ceiling. A song can end early.

## Results and privacy

Both generation calls return a `job_id`. Use
`mcp__media__media_result` with that ID in the same chat until the service
finishes. Each call waits about 20 seconds for pending work. Repeating the
lookup can recover after a reconnect and reopen the finished attachment.
Never resubmit just because a call timed out. Check the service first if
submission was interrupted. Closing a chat or disabling MCP does not cancel
work that a service already accepted. ComfyUI needs its history and output
until Quip has fetched the result.

- Quip saves the full PNG (up to 16 MiB) or FLAC (up to 192 MiB) and
  a small job receipt in a per-chat directory. The path in a remote
  session belongs to the daemon host. The service may keep its own library,
  prompts, lyrics and copies. ComfyUI can embed the prompt in PNG metadata.
  Remove unwanted files from each location separately.
- Quip stores a real image attachment in the chat. PNGs over 2 MiB get a
  JPEG preview up to 1024 pixels on the long side. In a compatible terminal
  with images enabled, click the image in fullscreen or use **Alt+I**.
  A vision model can inspect the attachment on its next request. Use the
  file reader on the original for more detail. Text-only models and chats
  with image reading blocked get no pixels. A terminal without graphics
  uses a text fallback.
- A FLAC up to 2 MiB is also attached as an audio resource. Larger songs
  have a file path only. Play the saved file in an audio player. The chat
  model does not hear the song.
- Local generation does not make a chat private. The configured chat
  provider can receive prompts, lyrics, results and eligible image bytes.
  Jobs and saved files survive closing the terminal. The chat ID separates
  tool lookups. Processes with the same OS account can still read files.
