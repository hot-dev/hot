-- When a one-time (`@at:`) schedule is due, in UTC and one text form, so the
-- scheduler's look for due ones every second is a range of an index (see 054)
-- instead of a scan of every active schedule. Null for a recurring schedule,
-- and for a time SQLite can't read. Triggers keep it, as PostgreSQL's does;
-- it is recomputed when a schedule is activated because one that was inactive
-- when this column was added has none yet.
ALTER TABLE schedule ADD COLUMN run_at text;

CREATE TRIGGER schedule_run_at_insert AFTER INSERT ON schedule WHEN NEW.cron LIKE '@at:%'
BEGIN
    UPDATE schedule SET run_at = strftime('%Y-%m-%dT%H:%M:%f+00:00', upper(substr(NEW.cron, 5)))
    WHERE schedule_id = NEW.schedule_id;
END;
CREATE TRIGGER schedule_run_at_update AFTER UPDATE OF cron, active ON schedule
BEGIN
    UPDATE schedule SET run_at = CASE WHEN NEW.cron LIKE '@at:%' THEN strftime('%Y-%m-%dT%H:%M:%f+00:00', upper(substr(NEW.cron, 5))) END
    WHERE schedule_id = NEW.schedule_id AND (run_at IS NOT NULL OR NEW.cron LIKE '@at:%');
END;
