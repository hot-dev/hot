-- no-transaction
-- An environment's tasks in one status, newest first. The task list and the
-- dashboard's failed tasks read a page of them without reading the rest.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_task_env_status_created_at
    ON hot.task(env_id, task_status_id, created_at DESC);
