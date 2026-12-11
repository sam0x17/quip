# Session baseline

The JSONL inputs in [`fixtures/baseline`](../fixtures/baseline/) are synthetic v3 sessions, the tree-structured session format of Earendil's TypeScript coding agent, the reference agent for Quip's sessions and terminal interface. Their expected JSON files were captured by executing the installed reference agent's 1.8.0 APIs on those inputs. They provide an independent oracle for the Rust importer, session projector, system-prompt replay, and branch extraction.

The capture used Node 24.23.0, matching the Node 24 family selected by the legacy harness's launcher. The reference agent's coding-agent and AI packages, both in the `@earendil-works` npm scope, were version 1.8.0. [`provenance.json`](../fixtures/baseline/provenance.json) records the package names, the SHA-256 of every executed source module and the input/output files, plus the registry-advertised package integrity. It does not claim that the entire installed package was compared with the registry tarball. Both packages declare the MIT license; the upstream repository is published by [earendil-works](https://github.com/earendil-works).

No private conversation, credential store, model request, or shell tool execution was used. Strings, receipt values, paths, tool results, images, timestamps, and usage counters are fixtures. The image is a valid one-pixel PNG. Only the fork capture wrote a temporary session, under the task's ignored local directory, and the generated temporary file was removed afterward.

## Captured cases

| Input | Cases | What the oracle covers |
| --- | --- | --- |
| [branches-v3.input.jsonl](../fixtures/baseline/branches-v3.input.jsonl) | 6 | Branch-local model/thinking/context edits; latest edit wins; omission; string tool-result replacement; global names/labels; hidden custom context; metadata-only custom/usage entries; Unicode paths; image blocks; `!` versus `!!` shell context |
| [compactions-v3.input.jsonl](../fixtures/baseline/compactions-v3.input.jsonl) | 6 | Complete prompt/tool checkpoints; retained call/result group and edits; post-checkpoint prompt changes; an older compaction retained only as provenance; self-ID retain-none; settings derived from the full branch |
| [unknown-and-null-v3.input.jsonl](../fixtures/baseline/unknown-and-null-v3.input.jsonl) | 2 | Null/missing legacy content; unknown entry retention versus the reference agent's omission from context; empty title and label clearing |
| [fork-source-v3.input.jsonl](../fixtures/baseline/fork-source-v3.input.jsonl) | 1 | A label inside the extracted path and used as a compaction retention boundary |
| [fork-extracted-v3.input.jsonl](../fixtures/baseline/fork-extracted-v3.input.jsonl) | 1 | Actual `SessionManager.createBranchedSession` output: parent rechaining, retention-boundary remapping, recreated labels, and parent-session provenance |

Each input has a corresponding `*.expected.json` file. The expected file names, digests, and case counts are in the provenance manifest. There are 16 projection cases across five inputs. `fork-extracted-v3` is additionally a transformation oracle: its `transformation` field names the source input, source leaf, API, and normalization rules.

The native fork API generates a new session ID, header timestamp, output path, and label IDs. Those new values were normalized deterministically. Original entry IDs, entry timestamps, content, and native parent/compaction changes were preserved. This normalization is limited to nondeterministic metadata; the graph transformation was produced by the reference agent.

## Expected-file contract

`fixture_format` versions this test-fixture envelope independently of the v3 session format. `aliases` gives readable names for the stored entry IDs. A query's `leaf` is one of:

- `{"mode":"last_serialized_entry"}`: pass `undefined` as the reference agent's leaf argument, matching reopening the file.
- `{"mode":"explicit","entry_id":"..."}`: project that active branch.
- `{"mode":"explicit","entry_id":null}`: project the empty in-memory position before any entry.

For each query, the captured `expected` object contains:

| Field | Reference API / meaning |
| --- | --- |
| `selected_entry_ids` | `buildContextEntries`: the compaction-aware raw entries in selection order |
| `source_message_counts` | Each `buildSessionProjection` source entry and the number of messages it contributes; zero preserves metadata/omission provenance |
| `runtime_messages` | `buildSessionProjection().messages`, retaining the reference agent's runtime roles such as `custom`, `branchSummary`, `compactionSummary`, and `bashExecution` |
| `thinking_level`, `model` | The same projection's settings, derived from the entire active path |
| `llm_messages` | `convertToLlm(runtime_messages)`, including hidden custom messages and excluding `!!` shell messages |
| `collapsed_system_messages` | `resolveTranscript({messages: llm_messages}, false).messages`, for a provider without mid-conversation system messages |
| `current_system_message` | `getCurrentSystemMessage(runtime_messages)`, or JSON null when absent |
| `current_system_prompt` | `getCurrentSystemPrompt(runtime_messages)`, including ordered named sections |
| `current_tools` | `getCurrentTools(runtime_messages)`, after all tool deltas |

`global_metadata` comes from a separate `SessionManager.inMemory` instance loaded with the complete fixture. Its header, reopening leaf, name, and tree are intentionally independent of each query's active branch. Native APIs were also checked to leave the raw input records unchanged. `buildSessionContext().messages` matched the projector's messages for every query.

Consumers should compare JSON semantically while preserving array order. Named system sections require insertion-order preservation: their order affects rendered prompt text. Do not sort them before deriving `current_system_prompt`. `source_message_counts` partitions `runtime_messages` in order, so consumers can check provenance without repeating every raw source entry in the expected JSON.

## Import rules established by the baseline

1. `context_edit.replacement` is either null or an object containing `content`. A string replacement of an assistant/tool result becomes a text-block array. Edits apply only to the active selected path and never mutate the original source message.
2. `toolsRemoved` is an array of objects such as `{"name":"write"}`, not an array of strings. Some session-format examples are stale; the executed source and captured output determine this baseline.
3. System `content` values append with two newlines. Named sections replace in place, null deletes a section, and deleting then re-adding a section moves it to the end. Tool removals run before additions, and tool order follows insertion order.
4. A new compaction emits its checkpoint and summary first, then retained non-system entries, then later entries. Older retained compactions remain visible as source entries but emit no second checkpoint or summary. A self-referential `firstKeptEntryId` retains none of the earlier entries.
5. Model/thinking selection uses the full branch even when compaction removes those entries from model context. An assistant message's actual model overrides a prior `model_change`. Its `thinkingLevel` field does not replace the setting established by `thinking_level_change`.
6. Session names and labels resolve across all serialized entries. They are not branch-local. Reopening chooses the last serialized non-header entry; merely navigating to an older branch in memory does not persist that selection until another entry is appended.
7. `custom` entries and standalone usage are metadata. A hidden `custom_message` still contributes model context, but its display/details fields disappear in `convertToLlm`. Bash execution is a runtime message; `excludeFromContext` controls whether it reaches the model.
8. Branch extraction removes label entries from the selected path, rechains parent IDs, maps a label retention boundary to the next retained entry, and recreates applicable labels at the end. A JSONL reader that sorts by timestamp would misrepresent this operation.

The `unknown-and-null-v3` input deliberately exercises the reference agent's loose legacy behavior. It silently omits unknown entry types from model context and normalizes absent content, and that fixture includes an unmatched legacy tool result. This does not prove the conversation is safe to resume. Quip's approved plan requires preserving unknown raw entries and making unresolved context semantics read-only. The `strapon_policy` field states that separate requirement; it was not generated by the reference agent. Do not copy permissive parser behavior into automatic execution.

## Reproducing the capture

Use the exact package versions and verify the source hashes in the manifest. A live checkout of upstream `main` is not the recorded baseline. The manifest records the coding-agent package's registry tarball URL and advertised integrity for version 1.8.0.

The capture recipe is:

1. Parse each JSONL input with `parseSessionEntries` from `dist/core/session-manager.js`; separate the session header from its entries. Load a cloned input into `SessionManager.inMemory(header.cwd, undefined, records)` for global metadata.
2. Read each query's leaf mode and invoke `buildContextEntries`, `buildSessionProjection`, and `buildSessionContext` on the entry array. Assert that the two message-list APIs agree and that the original records have not changed.
3. Call `convertToLlm` from `dist/core/messages.js`, then the replay functions in the AI package's `dist/utils/transcript.js` in the order shown in the contract table. Serialize the returned data without changing message content or ordering.
4. For the transformation oracle, open a copy of `fork-source-v3.input.jsonl` with an explicit task-local session directory. Call `createBranchedSession` with the recorded source leaf. Read the resulting file, apply only its listed normalization rules, and compare it with `fork-extracted-v3.input.jsonl`. Verify that the source input is unchanged.
5. Hash the inputs, expected JSON, and executed source modules. Generate twice and require byte-identical fixture outputs after normalization.

The recorded capture was run twice with Node 24.23.0 and produced byte-identical fixture and provenance files. The embedded PNG's chunk checksums were validated. These checks establish the oracle's provenance and repeatability, not that the Rust implementation conforms yet. Rust tests must consume these fixtures independently.

This evidence covers session/projection behavior. It does not qualify inference, tokenization, complete usage-accounting UI behavior, interactive keybindings, provider HTTP payloads, or every upstream session operation. Those remain separate gates in the [implementation plan](implementation-plan.md).
