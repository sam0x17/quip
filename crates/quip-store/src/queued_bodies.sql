-- Queue records and take receipts may now hold a text blob reference
-- where an older reader requires a string. Fence those readers before
-- the first such write. Existing inline records need no rewrite.
SELECT 1;
