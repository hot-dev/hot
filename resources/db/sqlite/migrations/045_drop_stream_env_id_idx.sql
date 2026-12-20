-- Redundant leading-column prefix of `idx_stream_env_last_activity_at` and
-- `idx_stream_env_started_at`.
DROP INDEX IF EXISTS idx_stream_env_id;
