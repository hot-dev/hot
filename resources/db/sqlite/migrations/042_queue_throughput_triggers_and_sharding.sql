-- Paired SQLite migration for 042_queue_throughput_triggers_and_sharding.sql:
-- Shard `usage_run` schema identically (`slot smallint NOT NULL DEFAULT 0 CHECK (slot BETWEEN 0 AND 15)`
-- with `PRIMARY KEY (root_org_id, period_start, slot)`). SQLite has a single
-- writer so all admissions continue to increment `slot = 0`.
CREATE TABLE usage_run_new (
    root_org_id blob NOT NULL,
    period_start text NOT NULL,
    admitted bigint NOT NULL,
    slot smallint NOT NULL DEFAULT 0 CHECK (slot BETWEEN 0 AND 15),
    PRIMARY KEY (root_org_id, period_start, slot)
);
INSERT INTO usage_run_new (root_org_id, period_start, admitted, slot)
SELECT root_org_id, period_start, admitted, 0 FROM usage_run;
DROP TRIGGER IF EXISTS count_run_admission;
DROP TRIGGER IF EXISTS immutable_usage_run;
DROP TABLE usage_run;
ALTER TABLE usage_run_new RENAME TO usage_run;

CREATE TRIGGER count_run_admission AFTER INSERT ON run_admission
BEGIN
    UPDATE usage_run SET admitted = admitted + 1
    WHERE root_org_id = NEW.root_org_id
      AND julianday(period_start) <= julianday(NEW.admitted_at)
      AND slot = 0;
END;
CREATE TRIGGER immutable_usage_run BEFORE UPDATE OF root_org_id, period_start, slot ON usage_run
WHEN NEW.root_org_id IS NOT OLD.root_org_id OR NEW.period_start IS NOT OLD.period_start OR NEW.slot IS NOT OLD.slot
BEGIN SELECT RAISE(ABORT, 'Usage ownership is immutable'); END;
