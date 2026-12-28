# Local images and music

Try asking *Draw a watercolor of a mountain lake at dusk, then look at the
image and tell me where the light comes from.* For a song, try *Make a
30-second instrumental jazz loop with brushes and piano. Give me the FLAC.*

Quip can install each generator separately on the **daemon host** and
start it on demand. Over SSH, the remote machine downloads the models,
runs the services and saves the files. You can also
[connect services you already run](#connect-services-you-already-run).

## Show an image or chart

Ask *Show me chart.png in this terminal.* Quip can display PNG, JPEG,
GIF and WebP files without installing a generator. The assistant calls
`read` with just the file path. For charts, export directly to PNG when
the plotting library supports it. SVG files open as text.

Ghostty, kitty and iTerm2 can show the preview inline. With `quip connect`,
the file lives on the daemon host and the local terminal displays it.
Press **Alt-I** to enlarge the latest visible image, use the arrow keys
to browse and press **Esc** to return. A text-only model can show you
the image. Quip keeps the preview in the chat and sends the model a text
placeholder. Inspecting the pixels requires a vision model with image input
enabled.

## Install from a chat

Open a saved, top-level chat in the terminal with full permissions, MCP
enabled and the default tool selection. If the requested generator is
missing, the assistant can call `media_setup` to open **Local media setup**.
Private chats, child agents and chats with restricted tools cannot request
an installation.

| Request | What Quip installs | Weight download | MCP server |
| --- | --- | ---: | --- |
| Image | Regular Z-Image-Turbo with [ComfyUI 0.50.0](https://github.com/Comfy-Org/ComfyUI/releases/tag/v0.50.0) | 20.7 GB | `quip_image` |
| Music | [ACE Music](https://acemusic.ai) v1 Flash with the 0.4.2 CLI | About 13 GB, depending on hardware | `quip_music` |

Setup targets Apple Silicon Macs and x86-64 Linux. On Linux the image
installer selects PyTorch for CUDA 13.0, which needs a compatible NVIDIA
driver. ACE Music selects weights for the host. Allow extra disk space for
each generator's Python environment, packages, caches and outputs. The
generator and your chat model share GPU or unified memory. Check that
both can fit before starting a job.

**Approving music setup means you accept the
[ACE Music v1 Flash Community License and acceptable use policy](https://huggingface.co/ACE-Music/ACE-Music-V1-Flash/blob/24af681c6be59f85cca8213a898de2e0b854ea04/LICENSE).**
The [regular image model](https://huggingface.co/Tongyi-MAI/Z-Image-Turbo)
uses Apache 2.0 and [ComfyUI](https://github.com/Comfy-Org/ComfyUI/blob/v0.50.0/LICENSE)
uses GPLv3.

1. **No** is selected by default. Use **↑** or **↓**, or click a choice
   in fullscreen. Press **Enter** with **Yes, install** selected to
   approve this one installation. Typing or pasting “yes” cannot approve
   it. Declining or leaving the offer unanswered for two minutes skips
   installation.
2. Quip downloads software from GitHub, installs Python and its packages,
   and fetches model weights from Hugging Face. Each installation gets a
   private directory under the daemon's state directory, normally
   `~/.local/share/quip`. The terminal shows the current step and a progress
   bar when the byte total is known. Each bar covers one step. Setup can
   continue after a download reaches 100%.
3. After setup succeeds, Quip saves and enables the server for **all
   full-access top-level chats** that allow its MCP tools. Later requests
   can use it without another installation prompt.

Only one installation can run at a time. If setup fails, check the reported
step, available space and network access before asking again. A new
installation starts in a fresh directory and can download the files again.

## Use an installed generator

Check the connection in `/mcp`. From a shell, use `quip mcp status quip_image`
or `quip mcp status quip_music`. Discovery lists the tools without loading
the generator. The first generation request starts the service on a fresh
IPv4 loopback port. Use a trusted host because other local processes can
reach loopback services.

Each installed generator serves **one chat at a time**. If it is busy,
wait for the other chat's MCP connection to close. The service exits with
that connection. Quip keeps it open while the chat is open or a turn is
active, then closes it after 60 idle seconds. Keep the chat open until you
have the saved file. A lost connection or a daemon restart can interrupt
unfinished work.

Use `quip mcp disable quip_image` or `quip mcp disable quip_music` to turn
off a generator. Its files and settings remain on disk. Use `quip mcp enable`
with the same name to turn it back on. Setup preserves an existing server
with that name, even when disabled.

## Connect services you already run

For manual setup, install and start either or both services on the daemon
host. Use a dedicated service on each selected IPv4 loopback port. Other
local users must not be able to replace these processes. Port numbers and
backend responses alone cannot authenticate a local service. The
`quip mcp media` adapter disables proxies and redirects. You control the
lifetime of these services.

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

## Images

Quip submits a fixed
[Z-Image-Turbo workflow](https://github.com/Comfy-Org/workflow_templates/blob/main/benchmarks/image_z_image_turbo.json)
with built-in nodes, one image and eight steps. For manual setup, use a
current [ComfyUI](https://github.com/Comfy-Org/ComfyUI) that accepts
client-supplied prompt IDs. Start it on `127.0.0.1:8188`. Install these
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
do not measure image quality. Only manual setup offers this choice.
Install the alternate `model.safetensors` under a distinct name in
`text_encoders`, for example
`z_image_alternate.safetensors`, and append
`"--abliterated-encoder", "z_image_alternate.safetensors"` to `args`.
Regular stays the default.

The `generate_image` tool takes `prompt` (1–1024 characters), optional
`width` and `height` (512–1536 in multiples of 16, default 1024), and optional
`seed` (0–4294967295). With the alternate enabled it also takes `variant`
(`regular` or `abliterated`).

## Music

Read the [ACE Music v1 Flash Community License and acceptable use policy](https://huggingface.co/ACE-Music/ACE-Music-V1-Flash/blob/24af681c6be59f85cca8213a898de2e0b854ea04/LICENSE)
before use. They cover the model weights and include conditions for offering
a service, redistribution, attribution and commercial use. Use only inputs
you have rights to use. The adapter includes no model weights.

For manual setup, use [ACE Music 0.4.2](https://github.com/ACE-Music/ACE-Music-V1-Flash/releases/tag/v0.4.2)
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

The `generate_music` tool takes `caption`, optional `lyrics` (omit for an
instrumental), `duration` (1–600 whole seconds, default 30) and an optional
`seed` (0–4294967295). Caption and lyrics together allow 4061 characters.
The requested duration is a ceiling. A song can end early.

## Results and privacy

Both generation calls return a `job_id`. Use the same server's
`media_result` with that ID in the same chat until the file is saved.

| Setup | Generate | Check or reopen |
| --- | --- | --- |
| Installed images | `mcp__quip_image__generate_image` | `mcp__quip_image__media_result` |
| Installed music | `mcp__quip_music__generate_music` | `mcp__quip_music__media_result` |
| Manual example | `mcp__media__generate_image` or `mcp__media__generate_music` | `mcp__media__media_result` |

A job can be pending while the service starts. Keep checking the same ID.
Once Quip has saved the file, the same lookup can reopen it after a
reconnect without starting the generator.
Never resubmit just because a call timed out. Check the service first if
submission was interrupted. A manually started service can keep working
after you close a chat or disable MCP. ComfyUI needs its history and output
until Quip has fetched the result.

- Quip saves the full PNG (up to 16 MiB) or FLAC (up to 192 MiB) and
  a small job receipt in a per-chat directory. The path in a remote
  session belongs to the daemon host. The service may keep its own library,
  prompts, lyrics and copies. Quip starts its own ComfyUI with PNG metadata
  disabled. A manually configured ComfyUI can embed the prompt in the PNG.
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
  Saved files survive closing the terminal. The chat ID separates
  tool lookups. Processes with the same OS account can still read files.
