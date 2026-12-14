-- A build that ignores the recipient could deliver a goal's instructions
-- to another turn. Leave ordinary inputs unassigned. In earlier journals
-- only the active goal could take input while it held its chat.
ALTER TABLE queued_inputs ADD COLUMN goal_id TEXT;
UPDATE queued_inputs SET goal_id = (
    SELECT g.id FROM branches b JOIN goal_heads g ON g.session_id = b.session_id
    WHERE b.id = queued_inputs.branch_id AND g.slot = 'active'
);
