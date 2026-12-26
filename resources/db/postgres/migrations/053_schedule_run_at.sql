-- When a one-time (`@at:`) schedule is due. The scheduler looks for due ones
-- every second, and reading the time out of `cron` made it cast and check
-- every active schedule each time: the cast is neither immutable, so it can't
-- be indexed, nor leakproof, so under forced row-level security the policy
-- runs for each row first. A timestamp comparison on a column is leakproof.
--
-- A trigger keeps the column, so a schedule that the previous release writes
-- during a rollout has it too. This migration only adds the column and its
-- trigger, so it commits at once and releases the table's lock; 054 fills in
-- the pending schedules and builds the index.
ALTER TABLE hot.schedule ADD COLUMN run_at timestamptz;

-- Null for a recurring schedule, and for a time PostgreSQL can't hold, which
-- must not fail the write. It is recomputed when a schedule is activated: one
-- that was inactive when this column was added has none yet.
CREATE FUNCTION hot.schedule_run_at() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.run_at := CASE WHEN NEW.cron LIKE '@at:%' THEN substring(NEW.cron FROM 5)::timestamptz END;
    RETURN NEW;
EXCEPTION WHEN data_exception THEN
    NEW.run_at := NULL;
    RETURN NEW;
END $$;
CREATE TRIGGER schedule_run_at BEFORE INSERT OR UPDATE OF cron, active, run_at ON hot.schedule
    FOR EACH ROW EXECUTE FUNCTION hot.schedule_run_at();
