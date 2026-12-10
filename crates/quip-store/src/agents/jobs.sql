-- Detached shell jobs: a bash call whose command kept running in the
-- background after the call settled. A job records the process identity a
-- restarted daemon re-attaches it by, and ends exited, timed out, killed or
-- lost; its end reaches its chat as status mail. The step is taken when the
-- first job detaches.
CREATE TABLE tool_jobs (
    job_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    root_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    tool_id TEXT NOT NULL UNIQUE,
    command TEXT NOT NULL,
    pid INTEGER NOT NULL CHECK(pid > 0),
    process_group INTEGER CHECK(process_group IS NULL OR process_group > 0),
    start_identity TEXT NOT NULL,
    boot_identity TEXT NOT NULL,
    started_at INTEGER NOT NULL CHECK(started_at >= 0),
    timeout_at INTEGER NOT NULL CHECK(timeout_at >= started_at),
    state TEXT NOT NULL CHECK(state IN ('running','exited','timed_out','killed','lost')),
    exit_code INTEGER,
    output_blob TEXT CHECK(output_blob IS NULL OR json_valid(output_blob)),
    ended_at INTEGER CHECK(ended_at IS NULL OR ended_at >= 0),
    CHECK((state = 'running') = (ended_at IS NULL))
) STRICT;
CREATE INDEX tool_jobs_running ON tool_jobs(session_id, job_id) WHERE state = 'running';
CREATE INDEX tool_jobs_root_running ON tool_jobs(root_id) WHERE state = 'running';
