-- An environment's file listing, most recently updated first.
CREATE INDEX file_env_updated_at_idx ON file(env_id, updated_at DESC)
    WHERE active = 1;
