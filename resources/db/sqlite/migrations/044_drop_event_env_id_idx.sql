-- Redundant leading-column prefix of `idx_event_env_created_at` and
-- `event_env_event_time_idx`.
DROP INDEX IF EXISTS idx_event_env_id;
