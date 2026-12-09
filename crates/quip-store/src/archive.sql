-- Deleting a chat journals session_archived and session_unarchived events,
-- which builds before this schema cannot decode. The first deletion takes
-- this step, so those builds refuse the journal by its version, after the
-- usual pre-migration backup, instead of failing on the events. The index
-- serves the family lookups that deletion and restoration make.
CREATE INDEX sessions_family_archived ON sessions(root_id, archived);
