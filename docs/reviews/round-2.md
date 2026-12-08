# Review round 2

Reviewer: Claude Fable 5.2 (`claude-fable-5-2`), effort `max`, fresh Claude Code session with customizations and memory disabled.

Reviewed commit: `26e0ff3a51d90c8261dce1e7f5cadf8415e1985d`.

Reviewed plan SHA-256: `afa563754bbc503c1e933b5103c28efb4f0465476d1f06c65e15c39e5cdca702`.

The complete numbered plan was supplied twice for the two passes. No tools or prior reports were available to this reader. The report below is preserved as returned; line references apply to the recorded revision.

---

## Cold read: strapon implementation plan

No substantive implementation-plan blocker survived the audit. What remains is expository or optional.

### Process
- One reader, using only the supplied artifact: no tools, memory, instruction files, prior reviews, or delegation.
- **Pass 1:** first copy, lines 1–246 in order; 17 candidates recorded.
- **Pass 2:** second copy, lines 1–246 in order; every candidate tested against the text, one added.
- **Disconfirmation audit:** term search and in-context reread for each candidate still open. Outcome: 0 substantive, 4 expository (two notes below), 2 optional, 12 dropped.

### Overall impression
The plan is internally consistent and can be implemented in the order given. Each decision in §1 is traceable to a mechanism in §§4–10 and, where testable, to a gate in §§11–12. The deferred choices (Linux engine, pins, calibrated limits) are scheduled with an explicit blocked state and are not assumed.

### What works
- **Recovery is stated with its limits.** The `prepared -> started -> settled` journal, `outcome_unknown`, and the refusal to replay an unknown mutating operation (lines 114–116) claim crash recovery and explicitly not exactly-once effects. Line 234 judges preserved state, not exit codes.
- **The environment snapshot (lines 102–104)** closes the gap opened by moving tool execution into a service-managed daemon. It has its own tests (line 234) and a milestone-2 gate (line 222).
- **Goal transitions belong to the controller (lines 158–162).** The agent supplies judgment, the controller enforces observable conditions, and the main rules have named fake-provider gates.
- **The Linux gate is honest (lines 130–132).** No host is assumed, blocked is a legal state, and remote-only inference is ruled out as a substitute.
- **Figures agree across sections:** compaction arithmetic (lines 38, 144), the capacity heuristic (line 44), 13 browser tools (lines 59, 192), and seven built-ins (lines 58, 222).

### Reader friction (non-blocking)
1. **§8 goal record and wake rules (lines 156–168).** Three answers exist only by combining distant lines:
   - **Criteria authorship.** Lines 160 and 162 depend on a revisioned criteria record, and line 160 lets the user change criteria or reopen a goal. Line 156's command list has no verb for either, nor for its own replace/queue action. That the stated objective is revision 1 and only the user (for a child, its parent) revises it is the natural reading of lines 19, 160 and 162, but it is never stated. Stating it prevents an agent criteria-writing path that would satisfy every check in line 162.
   - **Turn abort under a goal.** Lines 14 and 160 imply an aborted turn leaves the goal active and a continuation follows. Line 106 calls that abort "cancel", and line 158 says "User pause/cancel never resumes automatically" about goals, so Escape could be implemented as an implicit pause. One sentence, plus a fixture beside "user pause survives restart", would pin it.
   - **Wake kinds.** Line 168 names results and questions as the kinds that wake a recipient. An asker waiting on an `answer` is covered only indirectly, by line 158's rule that `waiting` resumes on a durable event. State the rule for `answer`, `redirect`, and a child that ends without a result; milestone 3's deadlock tests depend on it.
2. **Service controls (lines 55, 118, 128, 178).** There are two stoppable layers: the daemon (lines 98–100) and the engine it controls (line 128). A forced stop appears at both, and line 178 says only "service controls". The safety rules for each layer are stated, but not which layer start/stop/restart/status address. Nor does it say what a running goal does after a deliberate engine stop: wait, or accrue three failures and block under line 158. One mapping sentence in §9 would settle it.

### Optional preferences
- **Extension SDK placement.** Line 80 puts the SDK in `strapon-tools`, so an external extension links the native tools and MCP client. Line 73's own split rule is already met by line 92's external authors; a small SDK crate, or the feature isolation used at line 86, would fit.
- **Snapshot lifetime.** Lines 102–104 fix who can read an environment snapshot but not how long it lives. Saying that purge (line 118) deletes snapshots no longer referenced would complete it.

### Net assessment
Remaining work is expository: three sentences in §8 and one in §9. None blocks milestone 0; the §9 sentence is wanted by milestone 1 and the §8 ones by milestone 3.

**READY**
