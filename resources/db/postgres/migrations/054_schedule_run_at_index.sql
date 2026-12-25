-- The due time of the one-time schedules pending since before 053, and the
-- index the scheduler finds due ones in. Writing `cron` back unchanged runs
-- 053's trigger. The policies apply to a schema owner without BYPASSRLS, so
-- update in the scope the scheduler itself runs in, also after 001's session
-- turned row security off.
--
-- Both wait for the writes under way, once, here. Taking the index build's lock
-- only after the update would deadlock with a server that is updating one of
-- the schedules the update has locked: the build waits for that server's lock
-- on the table, and the server for the row. Reads go on.
LOCK TABLE hot.schedule IN SHARE ROW EXCLUSIVE MODE;
SET LOCAL row_security = on;
DO $$
DECLARE m text:=COALESCE(current_setting('hot.scope_mode',true),''); op text:=COALESCE(current_setting('hot.scope_operation',true),'');
    org text:=COALESCE(current_setting('hot.scope_org',true),''); env text:=COALESCE(current_setting('hot.scope_env',true),'');
BEGIN
    PERFORM hot.apply_scope('maintenance','','','[]','[]','scheduler','');
    UPDATE hot.schedule SET cron = cron
    WHERE active = true AND run_at IS NULL AND cron LIKE '@at:%';
    PERFORM hot.apply_scope(m,org,env,'[]','[]',op,'');
END $$;

CREATE INDEX idx_schedule_active_run_at ON hot.schedule USING btree (run_at) WHERE ((active = true) AND (run_at IS NOT NULL));
