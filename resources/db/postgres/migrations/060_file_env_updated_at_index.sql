-- no-transaction
-- An environment's file listing, most recently updated first.
CREATE INDEX CONCURRENTLY IF NOT EXISTS file_env_updated_at_idx ON hot.file(env_id, updated_at DESC)
    WHERE active = true;
