-- A system section in a record written after this step can be a reference to
-- a blob ({"blob": {...}}) instead of text. A build before this step cannot
-- decode such a record, so it must refuse the journal by its version rather
-- than fail partway through a chat. The first record with such a section
-- takes this step, after the usual pre-migration backup. It changes no table.
SELECT 1;
