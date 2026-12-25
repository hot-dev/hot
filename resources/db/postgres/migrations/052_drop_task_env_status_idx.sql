-- no-transaction
-- Redundant leading-column prefix of `idx_task_env_status_created_at`.
DROP INDEX CONCURRENTLY IF EXISTS hot.idx_task_env_status;
