-- no-transaction
-- Queued tasks (`task_status_id = 1`) ordered by age for the queued-task
-- reconciler sweep without scanning historical completed tasks.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_task_queued_created_at
    ON hot.task (created_at) WHERE (task_status_id = 1);
