# Linux inference feasibility

The RTX 4090 profile is available through `quip setup --linux-candidate`. On December 9, 2026, both Q3_K_M variants were qualified on the RTX 4090 up to a 184,320-token context, with every layer resident on the GPU. Agent, vision, reasoning, long-context and idle-release checks passed at that context. Q4_K_M would not fit on the GPU. Quip now asks llama.cpp for every layer on the GPU with its fit logic off, so a model and context that do not fit fail to load instead of moving tensors to the CPU, and it checks placement after each load ([GPU placement](#gpu-placement)). The runtime catalog entry stays unqualified until the shipped context is decided. The [RTX 4090 qualification](#rtx-4090-qualification) section gives the results.

Use **llama.cpp as the first qualification candidate** on the shared RTX 4090 host. It has dedicated support for the exact Qwen4 architecture, matching-source GGUF families for both configured variants, and lazy loading of the large PLE embedding table. vLLM remains a possible alternative, but its current official NVIDIA recipe does not establish a 24 GiB configuration. This is a candidate choice, not release-backend selection.

The machine was busy during the read-only probe: 11,294 MiB of 24,564 MiB VRAM used, 58% GPU utilization, and 24,424,252 KiB available system RAM. Those are observations, not reservations or permission to start another GPU workload. Connection details remain in ignored local configuration.

## Exact model identity

Both existing Mac configs declare `Qwen4MoeForConditionalGeneration` and `qwen4_moe`, with 40 language layers, 256 experts/8 selected, QSA sparse attention, hyper-connections, a vision tower, and PLE n-gram embeddings. The advertised context is 1,048,576 tokens.

The nominal 35B architecture also includes a roughly 20.48B-parameter PLE table and an MTP module. The complete original checkpoints report about 56.82B parameters. A quantized file's disk size therefore cannot be treated as its GPU-resident footprint.

| Existing variant | Pinned MLX revision | Source family named by its card |
| --- | --- | --- |
| `zviratko/Qwen4-35B-A3B-Uncensored-oQ8e-mtp` | `8bc9462d38ad77ac86149115145712cccc5f51d3` | `OpenUncensored/Qwen4-35B-A3B-Uncensored` |
| `mlx-community/Qwen4-35B-A3B-oQ8e-mtp` | `a6ecad024f2202ba0f0969d5f98d2e4498494619` | `Qwen/Qwen4-35B-A3B` |

The cards establish source-family correspondence. They do not record the original float-checkpoint revisions needed to prove bitwise source-tensor identity across MLX and GGUF conversions. Preserve that distinction when comparing model quality.

The original standard source at `c93e56b88723044caa5fb44d752795e41f7a0cc8` and uncensored source at `0b86787a3396095bc19ab2746ac58040ee53cc01` both identify Apache-2.0 licensing. The Mac setup and its oMLX compatibility patch remain unchanged.

Sources: [pinned uncensored MLX card](https://huggingface.co/zviratko/Qwen4-35B-A3B-Uncensored-oQ8e-mtp/blob/8bc9462d38ad77ac86149115145712cccc5f51d3/README.md), [pinned standard MLX card](https://huggingface.co/mlx-community/Qwen4-35B-A3B-oQ8e-mtp/blob/a6ecad024f2202ba0f0969d5f98d2e4498494619/README.md), [standard source](https://huggingface.co/Qwen/Qwen4-35B-A3B/tree/c93e56b88723044caa5fb44d752795e41f7a0cc8), [uncensored source](https://huggingface.co/OpenUncensored/Qwen4-35B-A3B-Uncensored/tree/0b86787a3396095bc19ab2746ac58040ee53cc01).

## llama.cpp candidate

The evaluated source is `aa16847d7c49c1094d076dc8e1cdd2413b485a98` (MIT), tagged `b13085`. The latest stable release observed was `v1.1.1`, commit `1579b02545274244eb159d204218d8dfab37baf0`.

Dedicated Qwen4 support landed in [PR #33626](https://github.com/ggml-org/llama.cpp/pull/33626), merge `74e7f44650e264c311e777cd894e24f9847dc050`. The evaluated source contains:

- An explicit `Qwen4MoeForConditionalGeneration` [converter registration](https://github.com/ggml-org/llama.cpp/blob/aa16847d7c49c1094d076dc8e1cdd2413b485a98/conversion/qwen4exp.py#L17), with a corresponding vision conversion using the Qwen3-VL tower.
- A [Qwen4 execution implementation](https://github.com/ggml-org/llama.cpp/blob/aa16847d7c49c1094d076dc8e1cdd2413b485a98/src/models/qwen4exp.cpp) for QSA, Gated DeltaNet, hyper-connections, and PLE.
- [Chat-parser tests](https://github.com/ggml-org/llama.cpp/blob/aa16847d7c49c1094d076dc8e1cdd2413b485a98/tests/test-chat.cpp#L2918) covering reasoning, tool calls, multiple calls, and [fragmented streaming](https://github.com/ggml-org/llama.cpp/blob/aa16847d7c49c1094d076dc8e1cdd2413b485a98/tests/test-chat.cpp#L9765).
- [`--lazy-mode auto`](https://github.com/ggml-org/llama.cpp/blob/aa16847d7c49c1094d076dc8e1cdd2413b485a98/common/arg.cpp#L2697), which keeps eligible large tensors disk-backed and fetches rows on demand. It requires mmap. This can reduce resident memory for PLE, but does not eliminate host page-cache, I/O, or working-set costs.

### Upstream CUDA server

The upstream CUDA 12.8.1 build produced a Linux x86_64 server at the evaluated revision. The AMD64 OCI manifest is `ghcr.io/ggml-org/llama.cpp@sha256:5f0ce00b9b329be78ae0810af460ae9e254a5dbd3247d440f6fd8cf68f11b60f`. The manifest, configuration, two application layers and their uncompressed contents matched their digests. The server reported build 13085, source `aa16847d7`, and GNU 14.2.0. NVIDIA's `cuobjdump --list-elf --gpu-architecture sm_89` found 153 SM89 cubins in the CUDA backend's fat binary. [Upstream build job](https://github.com/ggml-org/llama.cpp/actions/runs/47985437431/job/147206884137) · [Artifact digests](../fixtures/backends/linux-candidates.json)

Under Linux x86_64 emulation on the Mac, the server listed its flags and reported zero available GPU devices. In a container limited to half a CPU and 384 MiB RAM, it started with an empty model directory and returned HTTP 200 with `{"status":"ok"}` from `/health`. The container used the two application layers and GNU OpenMP from Debian. The next hardware test can use the upstream binary without compiling CUDA on the shared machine.

The CUDA backend dynamically links the NVIDIA driver, CUDA runtime, cuBLAS, cuBLASLt and NCCL. The qualification host exposes the driver through the system linker. NVIDIA's signed Ubuntu package index lists the CUDA runtime, cuBLAS and NCCL versions used by the upstream build. All three packages matched their published SHA-256 digests on download. With those packages extracted into a private directory, the Linux linker resolved every dependency of the server and CUDA backend except the host driver, `libcuda.so.1`. The shared machine already provides that library. On the RTX 4090, setup's private copy of these libraries initialized the GPU, loaded both Q3_K_M variants and served inference. The [RTX 4090 qualification](#rtx-4090-qualification) has the measurements.

### Candidate artifacts

Use the paired Bartowski families for the first comparison so both variants have the same named quantization choices and F16 projectors. Exact filenames, immutable revisions, lengths, and Hugging Face LFS SHA-256 values are in [the evidence manifest](../fixtures/backends/linux-candidates.json). A complete off-host download of the uncensored Q3_K_M and F16 pair matched both pinned SHA-256 values. On the qualification host, setup verified both variants' Q3_K_M and F16 files against the same manifest.

| Variant | Repository revision | Q3_K_M disk bytes | Q4_K_M disk bytes | F16 projector bytes |
| --- | --- | ---: | ---: | ---: |
| Standard | `bartowski/Qwen4-35B-A3B-GGUF` at `beca70cfdea28322e3ed11e224848936fb0ccfc6` | 29,715,747,104 | 37,308,182,816 | 899,283,168 |
| Uncensored | `bartowski/OpenUncensored_Qwen4-35B-A3B-Uncensored-GGUF` at `e5f9144f581c49e996fcd679039991ca77d894e1` | 29,715,747,712 | 37,308,183,424 | 899,283,680 |

Both cards identify Apache-2.0. Setup downloads Q3_K_M, and on the RTX 4090 it fits with every layer on the GPU up to 184,320 context tokens. Q4_K_M was the quality candidate. Its GPU-resident tensors leave too little room on a 24 GiB card, so it was ruled out without being loaded ([Q4_K_M](#q4_k_m)). The catalog lists both as one model's quantization ladder, Q4_K_M first. Q4_K_M has its file sizes and GPU-resident bytes for planning but no download pins, so nothing downloads it ([capacity planning](#capacity-planning)). Keep MTP disabled and use one inference slot.

Publisher-owned alternatives exist: [ggml-org standard](https://huggingface.co/ggml-org/Qwen4-35B-A3B-GGUF/tree/a13293c9b6e09d4a3d767b3f5cad8e0b8491eb11) and [OpenUncensored GGUF](https://huggingface.co/OpenUncensored/Qwen4-35B-A3B-Uncensored-GGUF/tree/81a0b3d826fcfb27cdc3a04ee91df94218a451d7). Their different PLE/projector quantization choices and resulting disk sizes must not be treated as equivalent solely because each says Q4_K_M.

### Rendering limitation to qualify

The shipped [Qwen4 Jinja template](https://github.com/ggml-org/llama.cpp/blob/aa16847d7c49c1094d076dc8e1cdd2413b485a98/models/templates/Qwen4-35B-A3B.jinja) explicitly calls itself a compatibility template. It supports `off`, `low`, `high`, and `xhigh`, but its opening comment records these limitations:

- Flat-string rendering cannot reproduce the native encoder's `allow_special=false` handling of message data or guarantee identical native token IDs.
- Tool arguments must be dictionaries; other input representations need normalization.
- Tool-result ordering is limited for media runs and missing/null IDs. The native encoder orders tool results before collecting media.

The adapter must preserve canonical structured arguments internally, use the backend's expected OpenAI-compatible wire representation, and verify that the server supplies dictionary arguments to its template. Normalize result ordering before media collection where required. Qualification must include literal control-token text inside user/tool content, multiple results returned out of order, image-bearing tool results, missing IDs, and fragmented tool-call JSON. Do not claim native-encoder parity merely because a normal chat completion succeeds. If the required behavior cannot be preserved, keep the Linux release gate open and evaluate another rendering/backend path. The RTX 4090 runs measured these cases against the native reference; [RTX 4090 qualification](#rtx-4090-qualification) lists the results.

## vLLM comparison

Evaluated source: `cc5391ef5811f1f7efe7629a073b7f995bc43739`, Apache-2.0. Latest stable observed: `v0.34.0`, commit `62d4bc3c7e33b1b6c906e233e6af2d3506c482ca`.

Current source registers the exact [Qwen4Moe architecture alias](https://github.com/vllm-project/vllm/blob/cc5391ef5811f1f7efe7629a073b7f995bc43739/vllm/model_executor/models/registry.py#L647) and [adapts `qwen4_moe` configs](https://github.com/vllm-project/vllm/blob/cc5391ef5811f1f7efe7629a073b7f995bc43739/vllm/transformers_utils/config.py#L447). It includes a [native Qwen4 renderer](https://github.com/vllm-project/vllm/blob/cc5391ef5811f1f7efe7629a073b7f995bc43739/vllm/renderers/qwen4.py), [tool/reasoning parser](https://github.com/vllm-project/vllm/blob/cc5391ef5811f1f7efe7629a073b7f995bc43739/vllm/parser/qwen4.py), and vision support. The parser recognizes a tool call from its control token and honors Qwen4's reasoning-off parameters.

The [official Qwen4 recipe at this pin](https://github.com/vllm-project/vllm/blob/cc5391ef5811f1f7efe7629a073b7f995bc43739/recipes/models/Qwen/Qwen4-35B-A3B.yaml) requires unreleased `0.36.0`/nightly or a dedicated Qwen4 image. Its documented profiles are:

| Profile | GPU-resident weights | Host PLE table | Recipe minimum VRAM |
| --- | ---: | ---: | ---: |
| Official FP8 | 39.7 GB | 20.5 GB | 48 GB |
| Official BF16 | 72.7 GB | 41 GB | 88 GB |

RTX 4090 is not an advertised hardware profile in that recipe. This does not prove vLLM cannot run a smaller custom quantization: community standard AWQ/GPTQ artifacts exist, and generic QSA code includes paths below Hopper. For example, `Ar4ikov/Qwen4-35B-A3B-AWQ-INT4-W4A16-ASYM-ngram-FP8` at `3350f9ac4ccd4fdeb2f2525e31456d71462bfec9` identifies the standard source and Apache-2.0. Its Ada execution, peak memory, model quality, and a corresponding conversion of the same uncensored family were not established here. A bounded model search did not find a matching uncensored AWQ/GPTQ pair; that search is not an absence proof.

For now, vLLM requires more qualification work than the paired GGUF route. Do not install the official FP8 recipe on this host expecting it to fit its 24 GiB GPU.

## Lightpanda and host prerequisites

The existing Lightpanda pin has a Linux x86_64 binary:

- Version `1.0.7`, source tag commit `a2814cbe8786478ac717ca7cce21f58125b869cb`, AGPL-3.0.
- Asset `lightpanda-x86_64-linux`, 77,473,096 bytes.
- GitHub-reported SHA-256: `955491863b0eec8c92a2093697205d331a8944174965ba3f772c67492e3a4d16`.
- [Release and asset](https://github.com/lightpanda-io/browser/releases/tag/1.0.7).

The downloaded release matched this digest. In Linux x86_64 emulation the browser initialized stdio MCP, exposed all 13 tools and read a loopback page with external networking disabled.

The host probe found Ubuntu 26.04.1 LTS, NVIDIA driver `595.91.07`, Python 3.14.4, and Docker on PATH. `vllm`, `llama-server`, `uv`, and `nvcc` were not found on PATH; this is not an exhaustive inventory of private environments. The root filesystem reported about 769 GiB free. The shared host has the system driver and ordinary Docker runtimes. Quip can now provision the pinned user-space CUDA dependencies privately. The host supplies the NVIDIA driver and ordinary system libraries, including OpenMP and OpenSSL.

## Managed candidate

Setup checks for x86_64 Linux, at least 60 GiB of visible system RAM, and an RTX 4090 with compute capability 8.9, at least 24,000 MiB of VRAM and driver 570.124.06 or newer. Before any download it lists every requirement the machine misses, with the required and found values, for example `NVIDIA GPU: need an RTX 4090 (compute 8.9, at least 24,000 MiB, driver 570.124.06 or newer); found NVIDIA GeForce RTX 3080 (compute 8.6, 10,240 MiB, driver 560.35.03)`. A second, best-effort `nvidia-smi` query reads the compute mode, MIG mode and whether the GPU drives a display. A MIG-enabled GPU, or one whose compute mode allows no CUDA context, is refused; exclusive-process mode and an attached display are only noted. If that query fails, for example because an older `nvidia-smi` does not know a field, those checks are skipped and noted, and the GPU stays eligible. Setup prints these notes before downloads, `quip doctor` adds them to its `managed_backend_host` line, which on x86_64 Linux now runs the same requirement check, and the daemon logs them when it starts. Another process holding an exclusive-process GPU is not a refusal: like any other compute job, it makes dispatches wait. A GPU with compute capability 8.9 and enough memory and driver, but a model other than the RTX 4090, is reported as unqualified; the eligibility check can accept and mark it, the engine then selects the same GPU, and the setup flag that allows it comes later. On a host with several GPUs, the check covers the one the engine uses, the qualified GPU with the lowest UUID; both choose it through one function. It provisions the pinned server and CUDA libraries, then checks their dependencies with the host glibc loader before fetching weights. It verifies the Q3_K_M weights and F16 projector before activating the user service. After hashing the weights, and again when a rerun reuses them, it reads their GGUF header and refuses them when their GPU-resident bytes differ from the pin ([capacity planning](#capacity-planning)). `quip model download qwen4-standard` prepares the other variant. Both use the configured model directory and per-model overrides. The default directory is `~/.quip/models/<model>`.

The daemon starts an authenticated loopback router with a single inference slot. Before the first request, Quip loads the model through the router and checks where its tensors went ([GPU placement](#gpu-placement)). Each start uses a new `managed-llama/generation-*` directory, and once the new router is healthy Quip removes the earlier ones; a removal failure is logged and does not stop the engine. The profile uses a 32,768-token context unless a capacity receipt for the host sets one, output of an eighth of the context up to 32,768 tokens (4,096 at 32,768), lazy PLE and a 900-second idle timeout. Each engine start reads the receipt and the host facts again, so a new measurement applies at the next `quip engine restart`, and a receipt measured before a driver change stops applying there. At dispatch Quip requires at least 16 GiB of available system RAM, and waits while another compute process uses the selected GPU or the GPU lacks the free memory a load needs ([GPU admission and waiting](#gpu-admission-and-waiting)). Other applications can acquire the GPU after this check.

With the Q3_K_M weights and a 32,768-token context, a 29,991-token prompt passed exact recall of two markers on the RTX 4090. The agent read, code and browser cases also passed through Quip, and reasoning and streamed tool-call requests sent directly to the router passed. The default stays at 32,768 tokens. The measured ceiling is 184,320, but it holds only if no other process uses the GPU while the model loads ([RTX 4090 qualification](#rtx-4090-qualification)). Setup kept a saved 184,320 when it upgraded the binary. Quip's system prompt and tool definitions take about 10,000 tokens, so the earlier 8,192-token default blocked every agent turn. Reasoning tokens count against the output limit, which was 1,024 tokens in these runs. Setup keeps a saved `context_tokens = 8192`, because earlier releases wrote the default explicitly and the file cannot show whether the user chose it. It prints how to remove the line instead. Settings omit capacities the user did not choose, so those installs follow later default changes. An explicit value stays in the file as a pin, even when it equals the default.

llama.cpp's sleep mode frees the weights but leaves the per-model `llama-server` process resident, with its CUDA context, about 454 MiB of VRAM and about 1.1 GB of RSS. The preset therefore disables sleep (`sleep-idle-seconds = -1`), and Quip is the only idle mechanism; the pinned router has no idle unload of its own. Quip's inference leases cover queued, loading and active requests. One idle timeout after the last lease ends, Quip checks that the router reports no processing or deferred requests. It then calls the router's `POST /models/unload` and waits until the router reports the model unloaded, which happens after the child process exits. Requests sent to the router directly also count: a change in the worker's `llamacpp:prompt_tokens_total`, `llamacpp:tokens_predicted_total`, `llamacpp:prompt_seconds_total`, `llamacpp:tokens_predicted_seconds_total` or `llamacpp:n_decode_total` counters on `/metrics`, or a model loaded without a Quip request, starts the idle period again, so a direct client is not unloaded mid-use. The pinned server prints these totals with six significant digits, so past a million tokens a small request can leave the token totals unchanged; the seconds totals keep millisecond resolution up to about 1,000 seconds of prompt processing or generation and 10 ms up to 10,000, so they still show it. When `/metrics` cannot be read, the idle period runs as before. A request admitted during an unload waits for it to finish, and Quip loads the model again before the next request. Zero keeps the model loaded while the router runs. `quip engine status` reports a resident sleeping process as `sleeping_models`, separately from loaded models. All model counts are zero when no model process exists. Fake routers test these behaviors. On the RTX 4090, an unload ended the worker process and released its VRAM, and the next request reloaded the model with the same placement.

### GPU placement

The router preset sets `device = CUDA0`, `n-gpu-layers = all` and `fit = off`, with no `fit-target`. llama.cpp's fit logic adjusts only arguments that are not set, so a load that does not fit fails with a CUDA allocation error instead of moving tensors to the CPU without a report. The CPU-only test profile keeps `device = none` and `ngl = 0`.

Loads no longer happen as a side effect of the first request. After GPU admission ([GPU admission and waiting](#gpu-admission-and-waiting)), the dispatch check asks the router to load an unloaded model with `POST /models/load` and polls `/v1/models` until the model is loaded or reported unloaded with `failed: true` and an exit code. Token counts and generation both follow that check. The router runs with `--no-models-autoload`, so that load is the only way a worker starts: if the worker exits after the check, the router refuses the turn's next request with HTTP 400 ("model is not loaded") instead of loading the model again unchecked, and the run is blocked with `llama.cpp no longer has the model loaded; resume the run so Quip loads and checks it again`. The pinned router refused such requests in an x86_64 container test. A failed load that never fit blocks the run with an error built from the exit code and the GPU's free memory at that moment, never from router output, for example: `model name=qwen4-standard failed to load: its llama.cpp worker exited with code 1; the GPU had 24,072 MiB free. The weights and the 262,144-token context must fit in free GPU memory; free GPU memory or lower context_tokens`. The wait follows the loading progress the router forwards from the worker on `/models/sse`, so a cold read from slow storage is not cut short. A load that reports no progress for 300 seconds, or is still loading after an hour (the provider's read timeout), is unloaded and named, and so are a router that stops answering and a refused load request. The next dispatch tries again.

Each load is then checked with three signals that carry no payload data:

1. The memory report the worker sends the router when it becomes ready, forwarded in the router's `status_change` event on `/models/sse`. Quip keeps one authenticated event stream per router, reads only `status_change` events for its model and keeps only the `model` bytes of the `CUDA0` and `Host` rows. Full offload means `CUDA0` holds at least 99% of the weight bytes the pinned server allocates on the GPU and `Host` at most the weights file's remaining bytes plus 5%. For Q3_K_M that is 16,363 MiB: the 16,827 MiB of GPU-resident tensors without the 464 MiB multi-token prediction block, which the pinned server does not allocate while speculative decoding is off. The projector is not in the report. These rules are tied to the pinned server revision, and a test fails when the pin changes until they are rechecked.
2. The worker's file-backed RSS right after load, from `/proc/<pid>/status`. Full offload kept 0.16 to 0.84 GiB of the model file resident and a spilled load 15.7 GiB. The limit is 25% of the weight bytes on the GPU, about 4.0 GiB. The worker is the router's only child, identified by PID and start time.
3. The worker's VRAM, from `nvidia-smi --query-compute-apps`, once an earlier full load of the same preset and context recorded it. After each full load with no other compute process on the GPU, the engine records the worker's VRAM and the GPU's free memory in `managed-llama/vram-loads.json`, keyed by the context size and a digest of the backend build, the GPU and driver, the preset without `ctx-size` and `predict`, the router's arguments, the weight placement, and the names and sizes of the weights and projector files. A worker within the larger of 0.5% and 128 MiB of the record counts as full, and one below that band as spilled. The band sits between the measurements: full 184,320-token loads held 22,908 to 22,966 MiB, including the creep after new request shapes, and the spilled 196,608-token load held 23,090 MiB where a full one needed about 23,265 MiB, 175 MiB more. A worker above the band abstains. Without a record the signal is absent. When the memory report and the RSS both say full, they outrank a record the worker falls below, and the new load replaces that record, so a record left by a change the key does not cover cannot keep failing loads.

A load is full when every available signal says so and at least two are available, or when only the RSS signal is available and says so. Any spill signal makes it spilled, and every other combination is unknown. A spilled or unknown load is unloaded through the router. An unknown load blocks the run, since another load would be just as unverifiable. A spilled load waits as described under [GPU admission and waiting](#gpu-admission-and-waiting), for example: `llama.cpp loaded qwen4-standard with part of it on the CPU instead of the GPU (the worker holds 16,076 MiB of the model file in memory; full offload stays under 4,090 MiB), so Quip unloaded it. … Waiting for more free GPU memory or a change in the GPU's compute processes; Quip loads it again at most once every 5 minutes.` Fake routers test each outcome.

### GPU admission and waiting

Before a load, Quip reads the GPU without creating a CUDA context: `memory.free`, and the compute processes with their memory, split into the router's process group and everything else. It loads only when no other compute process uses the GPU and `memory.free` is at least the expected worker VRAM plus a 1,024 MiB reserve, llama.cpp's fit target. The expected VRAM is the last full load's record for this preset and context; the reserve is capped at what that load left free, so a load that fit never waits for more. Without a record, the requirement is the planning estimate of [capacity planning](#capacity-planning): the worker's predicted VRAM at the configured context, plus the 1,024 MiB reserve and 32 MiB for the growth after a new request shape. That is 20,081 MiB at 32,768 tokens and 24,000 MiB at 184,320, and the wait message calls it an estimate: `GPU has 21,300 MiB free; the 184,320-token context needs an estimated 24,000 MiB.` When no compute process accounts for the shortfall, it adds that the context does not fit this GPU unless a display or other non-compute use releases memory. An estimate above the GPU's total memory blocks the run without a load, since no wait can help: `the 262,144-token context needs an estimated 25,765 MiB of free GPU memory, more than the GPU's 24,564 MiB in total; lower context_tokens`. A backend build without an estimate needs only the weights and projector on the GPU (17,221 MiB for Q3_K_M), 512 MiB of overhead and the reserve, a lower bound without the KV cache: `the weights and projector need at least 18,757 MiB before the 184,320-token context`. On the RTX 4090 a 184,320-token full load held 22,944 MiB and left about 1,120 MiB free, so after one it needs 23,968 MiB.

Otherwise the dispatch waits inside the dispatch check: the run stays running in its waiting-for-model phase, and the GPU is read again every 5 seconds. A loaded model also waits while another compute process runs. The waiting dispatch does not hold the model: the idle period runs during the wait, so a loaded model is unloaded one idle timeout after the last request and loaded again once the GPU is free. Readings pause while an idle unload runs, and the wait ends only after it finishes. An idle timeout of zero keeps the model loaded through the wait. The wait names the cause, for example `GPU has 21,466 MiB free; the 184,320-token context needs 23,968 MiB. Process 48213 (python3) uses 2,600 MiB.` When no compute process accounts for the memory in use, it says `No compute process accounts for the memory in use: it is non-compute GPU memory use (display or graphics).` `quip engine status`, `quip status` and `quip doctor` report the message as `gpu_wait`, and the terminal chat shows it in its footer; the chat asks only a managed llama.cpp engine, with a 2-second limit. Cancelling the turn ends the wait at once and pauses the run as for any cancel; the wait settles no goal attempt. Stopping the engine with `--force` revokes the run's route as before. A plain engine or daemon stop or restart, and a settings application, is refused while a turn waits, and the refusal names the wait.

A spilled load, or a load whose worker exits, waits the same way when the same load fit before or another compute process was in either reading. It loads again only after free memory rose above the lower of the two readings around the failure or the set of compute processes changed, and at most once every 5 minutes, because each load may read the weights from disk. The engine keeps the last failure until a load succeeds, so the next turn waits for the same change instead of loading again at once. A load that fails with neither a record nor another compute process blocks the run, because the configured context does not fit, even when the estimate admitted it. Less than 16 GiB of available system RAM and an unreadable GPU block the run at the dispatch's first reading. Once a dispatch waits, a dip in available RAM adds to the wait, and an unreadable GPU blocks the run only after 12 failed readings in a row, one minute. Quip still cannot see memory another process takes between the reading and the load.

On December 9, 2026, the pinned `b13085` router accepted the keys on the RTX 4090; its worker command line carried `--n-gpu-layers all --fit off`. With the standard Q3_K_M weights:

| Context tokens | Load | Worker VRAM (MiB) | Free VRAM (MiB) | `CUDA0` model bytes | File-backed RSS |
| ---: | --- | ---: | ---: | ---: | ---: |
| 184,320 | Loaded in 2.0 s | 22,886 | 1,180 | 17,157,376,512 | 0.16 GiB |
| 196,608 | Loaded in 20.8 s | 23,208 | 858 | 17,157,376,512 | 0.16 GiB |
| 262,144 | Failed in 2.0 s with exit code 1 | none | 24,072 | none | none |

`Host` held 12,060,602,368 bytes in both loads, exactly the host-side tensor bytes in the GGUF header. `CUDA0` held 17,157,376,512 bytes, 30,720 bytes of buffer padding above the 17,157,345,792 tensor bytes outside the multi-token prediction block (`blk.40`, 486,792,192 bytes), which is not allocated while speculative decoding is off. The 1% tolerance leaves 163 MiB below the measured figure and is about half the smallest layer-sized spill: the expert tensors of one layer take 330 to 528 MiB. Only the standard variant was loaded with fit off; the two variants' tensor tables (names, shapes, types and offsets) hash identically, and their worker VRAM matched at 184,320 tokens in the earlier passes, so a cold load of the other variant was not repeated. At 196,608 tokens, the size where the qualification's fit logic moved tensors to the CPU, every layer stayed on the GPU with fit off and a short request succeeded, leaving 840 MiB free. Long-prompt recall was not rerun at that size, so the qualified ceiling stays 184,320. At 262,144 the projector allocation failed, the router reported the failure with exit code 1, a request to it got HTTP 500 naming the failed load, and the router served the next load normally. No compute process outside the test router appeared and swap use did not change.

The compatibility template resolves a tool result only through the ID of a call in the preceding assistant message. The router's `/apply-template` returned HTTP 500 for an assistant tool call with a null ID. Quip does not synthesize IDs. Every call and result it stores carries a validated non-empty ID, and the request builder rejects a missing ID before contacting the server. Pairing results by position could attach a result to the wrong call.

Quip sends the same chat body to the server's native input-token count and streaming completion routes. An x86_64 CPU fixture using the uncensored candidate's embedded template returned the same count through both routes for high, off, low and xhigh reasoning. It used a small model with a different vocabulary. On the RTX 4090, both Qwen4 GGUF variants then passed real inference, vision, streamed tool-call and reasoning checks. The native control-token differences are listed below.

### Capacity planning

`quip probe --plan` predicts the managed profile from host facts and the GGUF headers' facts without loading the model. The prediction chooses what setup would download and where a probe would start. It never sets a limit, and no command runs a probe yet.

Quip reads a GGUF header itself, under the rules of `gguf.cpp` at the pinned `b13085`: versions 2 and 3, unique non-empty keys and tensor names, a power-of-two `general.alignment`, at most four dimensions, known tensor types whose rows are whole blocks, and aligned, contiguous tensor data that ends inside the file. It stops at 64 MiB of header, 65,536 tensors or 4,096 metadata entries; the Q3_K_M header takes 11.0 MB. The pinned build keeps `token_embd.weight` and `per_layer_token_embd.weight` on the host and puts every other tensor on the GPU. The last `nextn_predict_layers` blocks are the multi-token prediction block. Golden tests rebuild the tensor tables of the Q3_K_M, Q4_K_M and projector files and reproduce the qualification's accounting.

Each tier's GPU-resident bytes are pinned with its files, like their sizes and digests:

| File | GPU-resident bytes | Prediction block | Pinned for download |
| --- | ---: | ---: | --- |
| Q3_K_M weights | 17,644,137,984 (16,826.8 MiB) | 486,792,192 | Yes |
| Q4_K_M weights | 22,676,516,352 (21,626.0 MiB) | 486,792,192 | No, planning facts only |
| F16 projector | 899,263,424 (857.6 MiB) | none | Yes |

Both variants' files have the same values. Setup reads each verified weights file's header and refuses it when the result differs from the pin. The error names the file, the GPU-resident and prediction-block bytes it read under the placement of llama.cpp `aa16847d7`, and the pinned values, and ends `the backend's placement rules or the file changed`.

The planner predicts the worker's GPU memory with every layer on the GPU as three parts:

- the weights the pinned server allocates: the GPU-resident tensors without the prediction block, 16,363 MiB for Q3_K_M and 21,162 MiB for Q4_K_M;
- the projector, 858 MiB;
- context memory, the KV cache, compute buffers and CUDA context. It depends on the architecture and backend build, not on the quantization. Fitted to the December 9 measurements, it is 1,136 MiB at 8,192 tokens, 1,359 MiB at 16,384 and 1,804 MiB at 32,768, and from 65,536 tokens 878 MiB plus 26.9 KiB per token, linear between those points.

These coefficients are planning estimates labeled with the architecture and backend build. Another build has none, and its plan says Quip has no GPU memory estimate for it. The [Q4_K_M](#q4_k_m) section's 672 and 895 MiB counted the prediction block as weights; the totals are the same. The worker may use the free GPU memory less a 1,024 MiB reserve, llama.cpp's fit target, and 32 MiB for the one-time growth after a new request shape. The predicted ceiling is the largest multiple of 4,096 tokens whose prediction fits, up to the 1,048,576-token model limit. With the qualification's 24,066 MiB free, 23,010 MiB is available, and Q3_K_M's ceiling is 184,320 tokens with 22,944 MiB predicted, both as measured. At 188,416 it predicts 23,052 MiB, the measured worker that left 1,014 MiB free.

The planner walks the ladder from the highest quality rank. It chooses the highest-ranked tier with download pins that fits a 32,768-token context and, after a 10% margin on the memory left beyond weights and projector, still holds 131,072 tokens and half the smallest tier's ceiling after the same margin. With Q4_K_M pinned, 28,141 MiB free leaves Q4_K_M 139,264 tokens after the margin, less than half of Q3_K_M's 303,104, so Q3_K_M wins. At 28,800 MiB, Q4_K_M's 184,320 tokens would be half of Q3_K_M's 364,544 without the margin, but the margin leaves 159,744 against half of 323,584. Otherwise it chooses the pinned tier that fits the most context. A tier that would win without pins is reported, not chosen. On a hypothetical 32 GiB card with 32,000 MiB free, Q4_K_M would fit 303,104 tokens and Q3_K_M 487,424; the plan says Q4_K_M is not available for download in this release and chooses Q3_K_M. When no pinned tier fits, the plan names the requirement:

```
needs 20,081 MiB of free GPU memory for a 32,768-token context with Q3_K_M (weights 16,363 + projector 858 + context 1,804 + reserve 1,056); this GPU has 14,950 MiB free
```

Setup does not print this requirement before downloading yet. The plan reads `memory.free` and the GPU's compute processes. A process that runs an executable from Quip's own provisioned environments, `/proc/<pid>/exe` under `<state>/llama-environments`, is Quip's router or worker; a probe stops it first, so the plan adds its memory back: `GPU memory: 24,066 MiB free with Quip's worker unloaded (5,041 MiB free now)`. Other compute processes stay, and the plan says it uses the memory free beside them. Linux always plans one instance with one inference slot. One router drives one GPU. A second resident copy of Q3_K_M needs 17,220 MiB for weights and projector alone, while one copy at 32,768 tokens leaves about 5,041 MiB on the RTX 4090. Several slots would share one KV cache, which breaks the one-request context window that compaction and capacity receipts assume. The plan also shows the planned 32,768-token fallback for an automatic profile without a matching receipt, the shipped default. On the qualification host with an idle GPU, the plan reads:

```
Predicted decision
  Quantization: Q3_K_M
  Context: 184,320 tokens, limited by predicted GPU memory at full offload
  Instances: 1 with 1 inference slot each
  Output: 23,040 tokens
  GPU memory: 24,066 MiB free, 23,010 MiB available to the worker, 22,944 MiB predicted
  Quantization ladder, best quality first:
  - Q4_K_M (rank 2, planning data only): needs 24,880 MiB of free GPU memory for a 32,768-token context with Q4_K_M (weights 21,162 + projector 858 + context 1,804 + reserve 1,056); this GPU has 24,066 MiB free
  - Q3_K_M (rank 1): chosen, 184,320 tokens
```

This output comes from a test with a fake GPU inventory; the plan has not run on the RTX 4090.

A capacity probe will measure with its own router, which the runtime can now start but no command starts yet. It takes the engine lease, so the production router must have stopped, and runs in `managed-llama/probe-<run>/generation-*`. Its preset is production's at the candidate context, with the output limit a launch derives for it and the same placement keys, so a context that does not fit fails at load instead of spilling. It adds `--models-memory-margin 1024`: with one model there is nothing for the margin to unload, and the flag makes `GET /v1/models` carry `memory.min`, llama.cpp's own estimate at the preset's context from a short-lived measure child, and `memory.effective`, what the loaded worker allocated, both without the projector. Production leaves the flag out because the measure child creates a CUDA context at every router start. Because the margin is the router's option and never reaches the worker, a probe worker's VRAM record has production's key. The probe router has no idle release, discards its output like production, and runs in its own process group, which its measure child and worker join. Quip lowers that group to nice 19 with `setpriority` right after the spawn, which reaches a child the router has already started, and every later one inherits it. Under the BFQ and CFQ schedulers the default I/O priority follows the nice value, so a cold load's reads drop to the lowest best-effort level; the idle I/O class would need `unsafe` code and is not used. The router does not start beside another job: before the spawn Quip reads the GPU and refuses when any other process computes on it, available system memory is under 16 GiB, or free VRAM is under the placed weights and projector plus llama.cpp's 512 MiB fallback overhead and the 1,024 MiB reserve, and the oracle reads it again before each load. That need is a lower bound, since the context's KV cache is what the probe measures. A probe engine runs alone, and stopping the router kills its whole process group, so a worker left by a router that crashed dies too, and the stop returns only once no process of the group runs. The probe's oracle loads the model with `POST /models/load` and follows the load as a dispatch does, so a failed load reports the worker's exit code. It checks placement with the memory report and the file-backed RSS, unloads a load that is not entirely on the GPU and fails it with the placement facts, then reads the memory figures and sends the recall request with `ignore_eos`. Fake-router tests cover each outcome; none of this has run on the RTX 4090.

While a probe measures, Quip samples the host once a second: the selected GPU's `memory.free`, utilization and compute processes, `MemAvailable`, memory pressure, the `pswpin` and `pswpout` counters, and the probe worker's `RssFile` and `/proc/<pid>/io` `read_bytes`. A compute process in the probe router's process group is the probe's own while the group's leader keeps the start time it had when the probe began watching, and any other is foreign. A probe starts only when three samples over 10 seconds show no foreign compute process, utilization under 10%, at least 16 GiB available and memory pressure `some avg10` under 5. A step stops when a foreign compute process appears, which also stops the router's process group at once, or when `memory.free` falls under the 1,024 MiB reserve, available memory under 8 GiB, memory pressure `full avg10` rises over 5, or swap-in stays above 2,048 pages a second for 10 seconds. Those other aborts cancel the request or load, and the router's process group is stopped too when, 2 seconds later, `memory.free` is still under the reserve or available memory under 8 GiB, or the probe's VRAM, the GPU memory in use or the worker's resident memory has risen more than 64 MiB past its highest reading in those 2 seconds; the worker's resident memory alone would miss a KV cache growing on the GPU. Swap-out alone never stops a step: the qualification's cold loads swapped out up to 5 GiB while available memory stayed above 37 GiB, and the report records the swap traffic instead. Before a load, `fincore` predicts how much of the weights is in the page cache. An automatic probe starts only with at least 90% cached, so never without `fincore` or without weight files to check. An explicit or setup probe states the cost and goes on: `The first load may read up to 18.5 GB from disk (about 90 s) and push other processes' memory to swap.` After the load, the worker's `read_bytes` decides whether it was cold, and the report keeps that beside the prediction, since a load can find more or less in the page cache than predicted. The time budget plans 90 seconds for a cold load and 5 for a warm one until it measures one. These rules run against a fake `/proc` tree and a scripted GPU in tests; no probe has run on the RTX 4090.

## RTX 4090 qualification

On December 9, 2026, a coordinated window on the shared host ran both Q3_K_M variants through `quip setup --linux-candidate` and the managed router. A guard stopped each run if a compute process outside Quip's router appeared; none did. The first pass used Quip `a99f87e`. The second used `ef0ef39`, which adds router-based idle unload, image admission by vision tokens and the 32,768-token default. Both passes used the upstream `b13085` server, with the same launch arguments apart from sleep.

The qualification builds passed no layer count. llama.cpp's fit logic placed tensors when the model loaded and tried to leave 1,024 MiB of VRAM free (`fit-target`). Quip now turns fit off ([GPU placement](#gpu-placement)). The router's output goes to `/dev/null`, and `/props`, `/slots` and `/metrics` report no placement, so residency was inferred from three measurements:

- Worker VRAM had to fall on the linear growth fitted from the passing sizes, about 26.9 KiB per context token above 64K.
- Worker file-backed RSS had to stay below 1 GiB. An offloaded worker kept about 15.7 GiB of the model file resident.
- nvidia-smi had to report more than 1,024 MiB free.

The GGUF headers put 16,827 MiB of Q3_K_M weights on the GPU for either variant, plus 858 MiB for the F16 projector. The 10,987 MiB PLE table stays lazy on the host, and the token embedding stays on the CPU.

Context ceiling, standard Q3_K_M, one long-prompt recall per size:

| Context tokens | Prompt tokens | Prefill tok/s | Worker VRAM (MiB) | Free VRAM (MiB) | Placement |
| ---: | ---: | ---: | ---: | ---: | --- |
| 65,536 | 59,968 | 8,443 | 19,830 | 4,236 | GPU |
| 131,072 | 124,974 | 7,982 | 21,544 | 2,522 | GPU |
| 163,840 | 156,989 | 7,629 | 22,406 | 1,660 | GPU |
| 180,224 | 172,985 | 7,483 | 22,836 | 1,230 | GPU |
| **184,320** | 176,991 | 7,451 | 22,944 | 1,122 | GPU; the ceiling |
| 188,416 | 180,990 | 7,395 | 23,052 | 1,014 | GPU, but under 1 GiB free |
| 196,608 | 189,988 | 6,693 | 23,090 | 976 | Tensors moved to the CPU |
| 262,144 | 249,990 | 4,643 | 23,100 | 966 | Tensors moved to the CPU; decoding 38% slower than at 32,768 |

Every size returned both markers exactly, including the two that loaded with tensors on the CPU. The uncensored variant has the same tensor layout. At 184,320 it used the same 22,944 to 22,966 MiB and stayed on the GPU with both builds. Decoding 256 tokens at 184,320 ran at 128 to 136 tokens per second at a 30K-token depth and 111 to 112 at 177K.

Checks at 184,320 with `ef0ef39`:

- On the uncensored variant, the read, code (four held-out tests), browser (Lightpanda) and image cases passed through Quip. High and off reasoning and a streamed tool call with its result replayed passed when sent directly to the router. The code case passed 6 of 6 times with this build and 8 of 9 across both builds. In the failure the model searched the whole filesystem with `find /` instead of its working directory, the tool ran until it was terminated, and the run ended blocked.
- Image questions through Quip passed on both variants, with about 10,160 input tokens. `a99f87e` counted image bytes as tokens during admission, so this case was not run with it. A randomized two-image question sent directly to the router was answered correctly on both variants and with both builds.
- A 176,993-token prompt returned both markers exactly, with prefill at about 7,500 tokens per second.
- Rendering matched the native reference for text-only results with explicit IDs, results with no IDs and both media orderings. Three cases differ, as the template's comment predicts:
  - Literal control-token text in user or tool content became one control token where the native encoder produces three ordinary tokens.
  - A result that names its call only through an `id` field keeps input order where the native encoder reorders it.
  - A null tool ID gets HTTP 500 from `/apply-template`.

  Both variants and both builds gave identical results.
- Ctrl-C on a print client paused the run, leaving it resumable. This was tested right after the turn was accepted and while its request was active. An independent run then completed on the same router, and no request remained active.
- With a 60-second idle timeout, Quip unloaded the model through the router. The worker process exited, VRAM use fell to 12 MiB with no compute process, every `quip engine status` count was zero and the router reported the model unloaded. The next request reloaded it from the page cache in 2.5 seconds. A full Quip read turn, including the reload, took 4.3 seconds. Placement was unchanged after reload. With `a99f87e`, llama.cpp's sleep left the worker as a compute process holding 454 MiB, and waking took 14.2 seconds.
- Setup on the new build reused the verified weights in 3 to 6 seconds without hashing them again. It kept the saved 184,320-token context and restarted the service on the new binary. `quip doctor` reported lingering on.

A cold load reads about 18 GB. On the shared host, each cold load of the uncensored weights grew swap use by 1.4 to 5.0 GiB, and available memory never fell below 37 GiB. Warm loads took 2 to 10 seconds without swapping.

### Q4_K_M

Q4_K_M was not loaded. Its GGUF headers put 21,626 MiB of tensors on the GPU, or 22,483 MiB with the F16 projector; the uncensored file is the same size. Apart from weights and projector, the Q3_K_M worker used about 672 MiB at an 8K context and about 895 MiB at 16K. That overhead does not depend on the quantization, so a Q4_K_M worker would need about 23,155 MiB at 8K and 23,380 MiB at 16K. Keeping 1,024 MiB free leaves room for about 23,042 MiB. At any context that holds Quip's 10,000-token agent prompt, llama.cpp would move expert tensors to the CPU. Q4_K_M would need a 32 GiB card, a smaller projector, or accepted CPU offload. The planner reaches the same result: Q4_K_M needs 23,156 MiB at 8,192 tokens, where 23,010 MiB is available, and 24,880 MiB of free memory at the 32,768-token minimum. A Q8 projector of about 430 MiB would leave room for 16,384 tokens, and a projector on the CPU for 32,768, below the 131,072-token quality floor.

### Open findings

- With the qualification builds, CPU offload was silent: 188,416 tokens stayed on the GPU and 196,608 did not, and the requests still succeeded. Quip now loads with fit off, so a load that does not fit fails, and a load with tensors on the CPU is unloaded ([GPU placement](#gpu-placement)). Quip now compares free VRAM with the expected size before a load and waits for GPU memory and for other compute processes ([GPU admission and waiting](#gpu-admission-and-waiting)). It cannot see memory taken between its reading and the load.
- The default stays at 32,768 tokens. No capacity receipt records the measured ceiling, so `quip doctor` still describes the configured limit as not measured on this host.
- During the qualification the idle controller counted only Quip's inference leases, and the re-run saw the model unloaded under a direct client. It now also counts changes in the router's token counters and loads it did not request; this is tested against fake routers only.
- After `quip engine stop`, automatic loading stays inhibited through `quip setup`, which still prints "Quip is ready". `quip doctor` does not report the inhibition.

## Remaining milestone-0 gates

The December 9 runs covered staging the server, verifying both variants on the host, resource measurements, reasoning, tool, rendering and image checks, cancellation, idle unload and reload, and Lightpanda with the managed service. What remains:

1. Tensor placement is now visible: an oversized load fails and a degraded one is unloaded. Quip checks free VRAM against the last full load before loading and waits for GPU memory instead of blocking the run. Still open: confirming the wait, the worker VRAM records and the direct-client idle handling on the RTX 4090.
2. Decide the shipped context: record a capacity receipt from a hardware probe, or keep 32,768 and document raising it to the measured 184,320 on an otherwise idle GPU. `quip probe --plan` predicts 184,320 for an idle RTX 4090 but records nothing.
3. Measure the idle unload delay after a real Quip turn. Report engine inhibition in setup and `quip doctor`.
4. Mark the runtime catalog entry qualified only after these results exist. Q4_K_M stays out of scope for 24 GiB cards.

Until then, portable runtime work and Mac integration may proceed, but the complete release cannot claim managed Linux inference is ready.
