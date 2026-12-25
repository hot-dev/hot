-- Reads by a store key that is not a string. PostgreSQL adds a key hash column
-- here, fills it in in 065 and indexes it in 066. SQLite needs none of it: keys
-- are stored as JSON text, and a read finds that text in the unique
-- (org_id, env_id, store_name, key) index.
SELECT 1;
