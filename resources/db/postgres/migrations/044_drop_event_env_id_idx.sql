-- no-transaction
-- Redundant leading-column prefix of `idx_event_env_created_at` and
-- `event_env_event_time_idx`. Dropped concurrently so event writes never wait.
DROP INDEX CONCURRENTLY IF EXISTS hot.idx_event_env_id;
