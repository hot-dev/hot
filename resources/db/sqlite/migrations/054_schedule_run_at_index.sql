-- The due time of the one-time schedules pending since before 053, and the
-- index the scheduler finds due ones in. Writing `cron` back unchanged runs
-- 053's trigger.
UPDATE schedule SET cron = cron
WHERE active = 1 AND run_at IS NULL AND cron LIKE '@at:%';

CREATE INDEX idx_schedule_active_run_at ON schedule(run_at) WHERE active = 1 AND run_at IS NOT NULL;
