-- Session records written after this step can carry an environment binding
-- (revision, source and directory override), and the journal can hold
-- session_directory_changed events and environment_bound receipts. A build
-- before this step would drop the binding the next time it rewrote a session
-- and cannot decode the new records, so it must refuse the journal by its
-- version. The first refresh or directory override takes this step, after the
-- usual pre-migration backup. The index serves snapshot reference counts.
CREATE INDEX sessions_environment ON sessions(json_extract(record, '$.environment'))
    WHERE json_extract(record, '$.environment') IS NOT NULL;
