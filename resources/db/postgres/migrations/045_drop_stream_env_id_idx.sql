-- no-transaction
-- Redundant leading-column prefix of `idx_stream_env_last_activity_at` and
-- `idx_stream_env_started_at`. Dropped concurrently so stream writes never wait.
DROP INDEX CONCURRENTLY IF EXISTS hot.idx_stream_env_id;
