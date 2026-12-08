CREATE TABLE ephemeral_effects (
    invocation_id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('started','succeeded','failed','outcome_unknown'))
) STRICT;
CREATE INDEX ephemeral_effects_uncertain ON ephemeral_effects(invocation_id)
    WHERE state = 'outcome_unknown';
CREATE INDEX ephemeral_effects_run ON ephemeral_effects(run_id);
