-- no-transaction
-- Redundant leading-column prefix of `idx_task_env_created_at`,
-- `idx_task_env_status`, and `task_env_usage_at_idx`.
DROP INDEX CONCURRENTLY IF EXISTS hot.idx_task_env_id;
