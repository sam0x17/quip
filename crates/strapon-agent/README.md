# strapon-agent

Journal-backed turn execution, context reconstruction, and compaction for the [strapon](https://github.com/sam0x17/strapon) workspace. Publication is disabled while implementation is in progress.

`context::project_native` validates a chronological branch path and reconstructs its prompt, tools, edits, compaction checkpoints, and complete tool groups. The Pi v3 parser preserves original source text, graph metadata, and unknown entries; unsupported semantics produce explicit execution issues. It does not import records into the database or convert inline Pi images to native blobs yet.

`compaction` plans retention at whole-node/tool-group boundaries and streams bounded UTF-8 transcript chunks through a `SummaryProvider`. It returns a prepared checkpoint with the original branch revision. The caller must commit it using a journal compare-and-swap; failed or cancelled preparation changes no history. Token estimates are labeled conservative fallbacks, not exact tokenizer results.

`bridge` converts checked projections into model requests, resolves bounded image blobs, connects tool output storage, and preserves structured tool evidence separately from model-visible text. `OpenAiSummarizer` uses the provider transport with reasoning off and no tools, including the bounded retry after a truncated summary.

`executor` connects these components through an asynchronous journal interface. Model counting, generation, and summarization share inference admission; tools release that admission while they run. Only complete validated model responses can dispatch tools. Each effect requires a newly applied start receipt, and shell code waits until its process identity is journaled. Tool settlement and transcript append share a transaction. Interrupted output remains visible without entering executable context.

Cancellation signals the running tool and waits for cleanup. A blocking tool worker retains journal ownership through settlement even if its supervising future is dropped. Uncertain effects block the run for explicit reconciliation. The goal controller, coordinated subagents, and full scheduling policy remain unimplemented.
