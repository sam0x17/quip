# Linux inference feasibility

The RTX 4090 profile is available through `quip setup --linux-candidate`. Hardware inference qualification is pending. The uncensored Q3_K_M weights and F16 projector have been downloaded and verified off-host. Early RTX 4090 runs measured long-prompt recall and agent cases; the [managed candidate](#managed-candidate) section gives the results.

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

The CUDA backend dynamically links the NVIDIA driver, CUDA runtime, cuBLAS, cuBLASLt and NCCL. The qualification host exposes the driver through the system linker. NVIDIA's signed Ubuntu package index lists the CUDA runtime, cuBLAS and NCCL versions used by the upstream build. All three packages matched their published SHA-256 digests on download. With those packages extracted into a private directory, the Linux linker resolved every dependency of the server and CUDA backend except the host driver, `libcuda.so.1`. The shared machine already provides that library. GPU initialization, model loading and inference remain untested.

### Candidate artifacts

Use the paired Bartowski families for the first comparison so both variants have the same named quantization choices and F16 projectors. Exact filenames, immutable revisions, lengths, and Hugging Face LFS SHA-256 values are in [the evidence manifest](../fixtures/backends/linux-candidates.json). A complete off-host download of the uncensored Q3_K_M and F16 pair matched both pinned SHA-256 values. The standard variant still needs the same check.

| Variant | Repository revision | Q3_K_M disk bytes | Q4_K_M disk bytes | F16 projector bytes |
| --- | --- | ---: | ---: | ---: |
| Standard | `bartowski/Qwen4-35B-A3B-GGUF` at `beca70cfdea28322e3ed11e224848936fb0ccfc6` | 29,715,747,104 | 37,308,182,816 | 899,283,168 |
| Uncensored | `bartowski/OpenUncensored_Qwen4-35B-A3B-Uncensored-GGUF` at `e5f9144f581c49e996fcd679039991ca77d894e1` | 29,715,747,712 | 37,308,183,424 | 899,283,680 |

Both cards identify Apache-2.0. Q3_K_M is the initial headroom candidate; Q4_K_M is the quality candidate to compare if measured admission allows it. Neither is a selected default, and no context size or throughput is qualified. Keep MTP disabled, use one inference slot, and begin with a small bounded context before measuring larger windows.

Publisher-owned alternatives exist: [ggml-org standard](https://huggingface.co/ggml-org/Qwen4-35B-A3B-GGUF/tree/a13293c9b6e09d4a3d767b3f5cad8e0b8491eb11) and [OpenUncensored GGUF](https://huggingface.co/OpenUncensored/Qwen4-35B-A3B-Uncensored-GGUF/tree/81a0b3d826fcfb27cdc3a04ee91df94218a451d7). Their different PLE/projector quantization choices and resulting disk sizes must not be treated as equivalent solely because each says Q4_K_M.

### Rendering limitation to qualify

The shipped [Qwen4 Jinja template](https://github.com/ggml-org/llama.cpp/blob/aa16847d7c49c1094d076dc8e1cdd2413b485a98/models/templates/Qwen4-35B-A3B.jinja) explicitly calls itself a compatibility template. It supports `off`, `low`, `high`, and `xhigh`, but its opening comment records these limitations:

- Flat-string rendering cannot reproduce the native encoder's `allow_special=false` handling of message data or guarantee identical native token IDs.
- Tool arguments must be dictionaries; other input representations need normalization.
- Tool-result ordering is limited for media runs and missing/null IDs. The native encoder orders tool results before collecting media.

The adapter must preserve canonical structured arguments internally, use the backend's expected OpenAI-compatible wire representation, and verify that the server supplies dictionary arguments to its template. Normalize result ordering before media collection where required. Qualification must include literal control-token text inside user/tool content, multiple results returned out of order, image-bearing tool results, missing IDs, and fragmented tool-call JSON. Do not claim native-encoder parity merely because a normal chat completion succeeds. If the required behavior cannot be preserved, keep the Linux release gate open and evaluate another rendering/backend path.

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

Setup checks for x86_64 Linux, at least 60 GiB of visible system RAM, and an RTX 4090 with compute capability 8.9, at least 24,000 MiB of VRAM and driver 570.124.06 or newer. It provisions the pinned server and CUDA libraries, then checks their dependencies with the host glibc loader before fetching weights. It verifies the Q3_K_M weights and F16 projector before activating the user service. `quip model download qwen4-standard` prepares the other variant. Both use the configured model directory and per-model overrides. The default directory is `~/.quip/models/<model>`.

The daemon starts an authenticated loopback router with a single inference slot. The first request loads the model. The profile uses a 32,768-token context, 1,024 output tokens, lazy PLE and a 900-second idle timeout. At dispatch Quip checks the selected GPU for other compute processes and requires at least 16 GiB of available system RAM. Other applications can acquire the GPU after this check.

With the Q3_K_M weights and a 32,768-token context, a 29,991-token prompt passed exact recall of two markers on the RTX 4090. Prefill ran at about 8,800 tokens per second and decoding at about 126. Agent read, code and browser cases passed at 16,384 tokens. The 32,768-token default is therefore a measured lower bound, not a qualified context; the usable ceiling is not established. Quip's system prompt and tool definitions take about 10,000 tokens, so the earlier 8,192-token default blocked every agent turn. Reasoning tokens count against the 1,024-token output limit. Setup keeps a saved `context_tokens = 8192`, because earlier releases wrote the default explicitly and the file cannot show whether the user chose it. It prints how to remove the line instead. Settings now omit capacities equal to the shipped default, so those installs follow later default changes.

llama.cpp's sleep mode frees the weights but leaves the per-model `llama-server` process resident, with its CUDA context, about 454 MiB of VRAM and about 1.1 GB of RSS. The preset therefore disables sleep (`sleep-idle-seconds = -1`), and Quip is the only idle mechanism; the pinned router has no idle unload of its own. Quip's inference leases cover queued, loading and active requests. One idle timeout after the last lease ends, Quip checks that the router reports no processing or deferred requests. It then calls the router's `POST /models/unload` and waits until the router reports the model unloaded, which happens after the child process exits. A request admitted during an unload waits for it to finish, and the router loads the model again on the next request. Zero keeps the model loaded while the router runs. `quip engine status` reports a resident sleeping process as `sleeping_models`, separately from loaded models. All model counts are zero when no model process exists. These behaviors are tested against fake routers; VRAM release on the RTX 4090 has not been measured.

The compatibility template resolves a tool result only through the ID of a call in the preceding assistant message. The router's `/apply-template` returned HTTP 500 for an assistant tool call with a null ID. Quip does not synthesize IDs. Every call and result it stores carries a validated non-empty ID, and the request builder rejects a missing ID before contacting the server. Pairing results by position could attach a result to the wrong call.

Quip sends the same chat body to the server's native input-token count and streaming completion routes. An x86_64 CPU fixture using the uncensored candidate's embedded template returned the same count through both routes for high, off, low and xhigh reasoning. It used a small model with a different vocabulary. The Qwen4 GGUF still needs real inference, vision, tool-call and native control-token checks.

## Remaining milestone-0 gates

1. Wait for an idle or explicitly coordinated GPU window. Recheck training activity and reserve/document CPU, system RAM, VRAM, disk, and download headroom. The observation above supplies no resource lease.
2. Stage the verified upstream server with its CUDA 12 and NCCL 2 dependencies in a task-owned environment. Verify the backend can load the host driver. If a source build is needed, reuse the existing pinned SM89 build directory with bounded compiler concurrency.
3. Transfer the verified uncensored files into a private location on the qualification host. Run the local model verifier there. Qualify the standard variant in a separate run.
4. Start a task-owned loopback server, MTP off, one inference slot, lazy PLE enabled, and a small context. Measure resident VRAM, host RSS/page-cache behavior, disk traffic, startup and reload, then raise context only when the measured resource contract permits it.
5. Exercise reasoning controls, streaming text/tool calls, a full tool-result round trip, the rendering edge cases above, and image comprehension. HTTP 200 or parser unit tests alone do not pass this gate.
6. Compare Q3_K_M and Q4_K_M on the same coding/tool fixtures when capacity permits. Choose the best measured quality/performance profile, with a pinned effective context and output limit. Keep both variants and the Mac's current profile.
7. Record cancellation, memory/admission failures, idle unload/reload, and cleanup of only task-owned resources. Exercise Lightpanda with the managed service on the host. Mark the runtime catalog entry qualified only after these results exist.

Until then, portable runtime work and Mac integration may proceed, but the complete release cannot claim managed Linux inference is ready.
