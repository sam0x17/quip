# strapon-runtime

Daemon and local client transport for strapon.

`serve` exposes the persistent journal without enabling inference. `serve_with_executor` also supervises turns using an explicit `ExecutionConfig`. Accepted work belongs to the daemon and continues after its client disconnects. The runtime loads the session's captured environment for tools, queues inference through shared admission, and fences failed actors before releasing ownership.

Starting, resuming, and requesting a pause use durable command IDs. Pause intent is persisted before signaling the worker; retrying an old cancellation cannot stop a resumed epoch. Interrupted runs and uncertain effects remain inspectable after restart. This layer does not yet install a user service, manage engine loading, or automatically recover goal continuations.

Part of the [strapon workspace](https://github.com/sam0x17/strapon). Implementation is in progress; see the workspace's implementation plan and progress log for supported behavior. Publication is disabled.
