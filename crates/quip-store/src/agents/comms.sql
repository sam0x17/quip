-- Waking agent mail. Status mail, mail origins, delivery decisions and turn
-- attribution are new journal content that builds before this schema cannot
-- decode, so the step is taken before any of it is written: at the first
-- spawn, or when a journal that already has agents is opened.

-- When each message was accepted. Rows from before this step stay NULL, read
-- as accepted when the journal was upgraded, and keep the wake rule they were
-- accepted under (see `wakes!`).
ALTER TABLE agent_mail ADD COLUMN accepted_at INTEGER CHECK(accepted_at >= 0);
-- What accepting each message decided, as its sender was told, so a replay of
-- the same message tells it the same.
ALTER TABLE agent_mail ADD COLUMN delivery TEXT
    CHECK(delivery IS NULL OR json_valid(delivery));

-- Mail a model response has followed. Staged mail is consumed; it is read once
-- the session's next assistant message is appended after it.
ALTER TABLE mailbox_cursors ADD COLUMN read INTEGER NOT NULL DEFAULT 0
    CHECK(read >= 0 AND read <= consumed);
UPDATE mailbox_cursors SET read = consumed;

-- What started each coordinated turn and when it ran, for attribution, the
-- spacing between mail-started turns and their hourly cap.
ALTER TABLE agent_turns ADD COLUMN kind TEXT NOT NULL DEFAULT 'work'
    CHECK(kind IN ('work', 'answer'));
ALTER TABLE agent_turns ADD COLUMN mail_started INTEGER NOT NULL DEFAULT 0
    CHECK(mail_started IN (0, 1));
ALTER TABLE agent_turns ADD COLUMN wake TEXT CHECK(wake IS NULL OR json_valid(wake));
ALTER TABLE agent_turns ADD COLUMN started_at INTEGER CHECK(started_at >= 0);
ALTER TABLE agent_turns ADD COLUMN settled_at INTEGER CHECK(settled_at >= 0);
ALTER TABLE agent_turns ADD COLUMN responded INTEGER CHECK(responded IN (0, 1));
CREATE INDEX agent_turns_mail_started ON agent_turns(session_id, started_at)
    WHERE mail_started = 1;
-- When each mail-started turn began, for the hourly cap. A turn row is reused
-- by every claim of its run, such as each answer run that resumes one paused
-- run, so each start is logged here. Starts older than an hour are pruned.
CREATE TABLE agent_mail_starts (
    session_id TEXT NOT NULL,
    started_at INTEGER NOT NULL CHECK(started_at >= 0),
    run_id TEXT NOT NULL,
    FOREIGN KEY(run_id, session_id) REFERENCES runs(id, session_id)
) STRICT;
CREATE INDEX agent_mail_starts_session ON agent_mail_starts(session_id, started_at);

-- Consecutive update-only exchanges on each parent/child edge, counted on
-- either side. `step` is the node that ended the last step counted, so a
-- boundary checked again after a restart is not counted twice.
CREATE TABLE agent_edges (
    parent_id TEXT NOT NULL REFERENCES sessions(id),
    child_id TEXT NOT NULL REFERENCES sessions(id),
    chatter INTEGER NOT NULL DEFAULT 0 CHECK(chatter >= 0),
    step TEXT,
    PRIMARY KEY(parent_id, child_id)
) STRICT;

-- Replies are looked up by the message they name. Journals opened by recent
-- builds already have this index.
CREATE INDEX IF NOT EXISTS mail_reply_to ON mail(reply_to) WHERE reply_to IS NOT NULL;
