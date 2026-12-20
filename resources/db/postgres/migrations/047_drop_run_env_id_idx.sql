-- no-transaction
-- Redundant leading-column prefix of `idx_run_env_start_time` and
-- `idx_run_env_status_start_time`.
DROP INDEX CONCURRENTLY IF EXISTS hot.idx_run_env_id;
