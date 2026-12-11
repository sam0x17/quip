-- Work turns owed by one-turn answer runs. While a shared agent that changes
-- files keeps a chat's directory busy, mail that would start the chat's work
-- turn starts an answer run instead. A run that staged that mail, and that
-- the user did not stop, owes the chat the work turn, which starts once the
-- directory is free. The flag is cleared when the chat's next turn starts, or
-- when its agent leaves the pending and waiting states, so the index holds
-- only turns still owed. The step is taken with the other agent steps: at the
-- first spawn or detached job, or when a journal that has agents is opened.
ALTER TABLE agent_turns ADD COLUMN owes_turn INTEGER NOT NULL DEFAULT 0
    CHECK(owes_turn IN (0, 1));
CREATE INDEX agent_turns_owed ON agent_turns(session_id) WHERE owes_turn = 1;
