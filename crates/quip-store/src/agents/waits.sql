-- Wait timeouts. A wait records when it was registered and, if the call set
-- timeout_seconds, when it times out. Waits registered before this step have
-- neither and never time out. The step is taken with the waking-mail step:
-- at the first spawn, or when a journal that already has agents is opened.
ALTER TABLE agent_waits ADD COLUMN registered_at INTEGER CHECK(registered_at >= 0);
ALTER TABLE agent_waits ADD COLUMN timeout_at INTEGER
    CHECK(timeout_at IS NULL OR (registered_at IS NOT NULL AND timeout_at > registered_at));
