-- no-transaction
-- Reads a store entry at a key that is not a string by the key's hash (see
-- 064). Entries with string keys are not in this index, so writing them costs
-- nothing more.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_store_map_entry_key_hash
    ON hot.store_map_entry (org_id, env_id, store_name, key_hash) WHERE key_hash IS NOT NULL;
