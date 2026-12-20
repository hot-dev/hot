-- Queue & throughput optimizations (transactional DDL):
-- 1. Split `resource_scope_integrity` triggers on high-churn tables into
--    `BEFORE INSERT` + guarded `BEFORE UPDATE WHEN (...)`, and replace generic
--    `to_jsonb(NEW)` serialization on `run`, `task`, `event`, and
--    `store_map_entry` with direct column checks.
-- 2. Move `count_call_bytes` and `count_store_bytes` INSERT/UPDATE triggers to
--    statement-level transition tables (`FOR EACH STATEMENT`) so batch writes
--    update `usage_storage` once per statement instead of once per row.
-- 3. Fast-path `count_task_usage` with a plain HOT `UPDATE` before falling back
--    to `SELECT org_id FROM hot.env` + `INSERT ... ON CONFLICT`.
-- 4. Shard `usage_run` across 16 slots (`slot 0..15`, keyed by
--    `abs(pg_backend_pid()) % 16`) so concurrent run admissions in one account
--    do not serialize on a single counter row.
-- 5. Set `fillfactor = 80` on high-churn tables to preserve PostgreSQL HOT
--    updates.

CREATE FUNCTION hot.enforce_event_scope() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM hot.stream s WHERE s.stream_id = NEW.stream_id AND s.env_id = NEW.env_id) THEN
        RAISE EXCEPTION 'Stream ownership mismatch' USING ERRCODE = '42501';
    END IF;
    RETURN NEW;
END $$;

CREATE FUNCTION hot.enforce_run_scope() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM hot.build b JOIN hot.project p ON p.project_id = b.project_id
                   WHERE b.build_id = NEW.build_id AND p.env_id = NEW.env_id) THEN
        RAISE EXCEPTION 'Build ownership mismatch' USING ERRCODE = '42501';
    END IF;
    IF NOT EXISTS (SELECT 1 FROM hot.stream s WHERE s.stream_id = NEW.stream_id AND s.env_id = NEW.env_id) THEN
        RAISE EXCEPTION 'Stream ownership mismatch' USING ERRCODE = '42501';
    END IF;
    IF NEW.origin_run_id IS NOT NULL AND NOT EXISTS
        (SELECT 1 FROM hot.run p WHERE p.run_id = NEW.origin_run_id AND p.env_id = NEW.env_id) THEN
        RAISE EXCEPTION 'Origin run ownership mismatch' USING ERRCODE = '42501';
    END IF;
    IF NEW.event_id IS NOT NULL AND NOT EXISTS
        (SELECT 1 FROM hot.event e WHERE e.event_id = NEW.event_id AND e.env_id = NEW.env_id) THEN
        RAISE EXCEPTION 'Event ownership mismatch' USING ERRCODE = '42501';
    END IF;
    RETURN NEW;
END $$;

CREATE FUNCTION hot.enforce_task_scope() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM hot.build b JOIN hot.project p ON p.project_id = b.project_id
                   WHERE b.build_id = NEW.build_id AND p.env_id = NEW.env_id) THEN
        RAISE EXCEPTION 'Build ownership mismatch' USING ERRCODE = '42501';
    END IF;
    IF NOT EXISTS (SELECT 1 FROM hot.stream s WHERE s.stream_id = NEW.stream_id AND s.env_id = NEW.env_id) THEN
        RAISE EXCEPTION 'Stream ownership mismatch' USING ERRCODE = '42501';
    END IF;
    IF NEW.origin_run_id IS NOT NULL AND NOT EXISTS
        (SELECT 1 FROM hot.run p WHERE p.run_id = NEW.origin_run_id AND p.env_id = NEW.env_id) THEN
        RAISE EXCEPTION 'Origin run ownership mismatch' USING ERRCODE = '42501';
    END IF;
    IF NEW.run_id IS NOT NULL AND NOT EXISTS
        (SELECT 1 FROM hot.run p WHERE p.run_id = NEW.run_id AND p.env_id = NEW.env_id) THEN
        RAISE EXCEPTION 'Task run ownership mismatch' USING ERRCODE = '42501';
    END IF;
    RETURN NEW;
END $$;

CREATE FUNCTION hot.enforce_store_map_entry_scope() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM hot.env e WHERE e.env_id = NEW.env_id AND e.org_id = NEW.org_id) THEN
        RAISE EXCEPTION 'Environment ownership mismatch' USING ERRCODE = '42501';
    END IF;
    RETURN NEW;
END $$;

DROP TRIGGER resource_scope_integrity ON hot.run;
CREATE TRIGGER resource_scope_integrity BEFORE INSERT ON hot.run
    FOR EACH ROW EXECUTE FUNCTION hot.enforce_run_scope();
CREATE TRIGGER resource_scope_integrity_update BEFORE UPDATE ON hot.run
    FOR EACH ROW
    WHEN (ROW(OLD.env_id, OLD.build_id, OLD.stream_id, OLD.origin_run_id, OLD.event_id)
          IS DISTINCT FROM ROW(NEW.env_id, NEW.build_id, NEW.stream_id, NEW.origin_run_id, NEW.event_id))
    EXECUTE FUNCTION hot.enforce_run_scope();

DROP TRIGGER resource_scope_integrity ON hot.task;
CREATE TRIGGER resource_scope_integrity BEFORE INSERT ON hot.task
    FOR EACH ROW EXECUTE FUNCTION hot.enforce_task_scope();
CREATE TRIGGER resource_scope_integrity_update BEFORE UPDATE ON hot.task
    FOR EACH ROW
    WHEN (ROW(OLD.env_id, OLD.build_id, OLD.stream_id, OLD.origin_run_id, OLD.run_id)
          IS DISTINCT FROM ROW(NEW.env_id, NEW.build_id, NEW.stream_id, NEW.origin_run_id, NEW.run_id))
    EXECUTE FUNCTION hot.enforce_task_scope();

DROP TRIGGER resource_scope_integrity ON hot.event;
CREATE TRIGGER resource_scope_integrity BEFORE INSERT ON hot.event
    FOR EACH ROW EXECUTE FUNCTION hot.enforce_event_scope();
CREATE TRIGGER resource_scope_integrity_update BEFORE UPDATE ON hot.event
    FOR EACH ROW
    WHEN (ROW(OLD.env_id, OLD.stream_id) IS DISTINCT FROM ROW(NEW.env_id, NEW.stream_id))
    EXECUTE FUNCTION hot.enforce_event_scope();

DROP TRIGGER resource_scope_integrity ON hot.store_map_entry;
CREATE TRIGGER resource_scope_integrity BEFORE INSERT ON hot.store_map_entry
    FOR EACH ROW EXECUTE FUNCTION hot.enforce_store_map_entry_scope();
CREATE TRIGGER resource_scope_integrity_update BEFORE UPDATE ON hot.store_map_entry
    FOR EACH ROW
    WHEN (ROW(OLD.env_id, OLD.org_id) IS DISTINCT FROM ROW(NEW.env_id, NEW.org_id))
    EXECUTE FUNCTION hot.enforce_store_map_entry_scope();

DROP TRIGGER resource_scope_integrity ON hot.service_key;
CREATE TRIGGER resource_scope_integrity BEFORE INSERT ON hot.service_key
    FOR EACH ROW EXECUTE FUNCTION hot.enforce_resource_scope();
CREATE TRIGGER resource_scope_integrity_update BEFORE UPDATE ON hot.service_key
    FOR EACH ROW
    WHEN (ROW(OLD.env_id, OLD.api_key_id) IS DISTINCT FROM ROW(NEW.env_id, NEW.api_key_id))
    EXECUTE FUNCTION hot.enforce_resource_scope();

DROP TRIGGER resource_scope_integrity ON hot.session;
CREATE TRIGGER resource_scope_integrity BEFORE INSERT ON hot.session
    FOR EACH ROW EXECUTE FUNCTION hot.enforce_resource_scope();
CREATE TRIGGER resource_scope_integrity_update BEFORE UPDATE ON hot.session
    FOR EACH ROW
    WHEN (ROW(OLD.env_id, OLD.api_key_id) IS DISTINCT FROM ROW(NEW.env_id, NEW.api_key_id))
    EXECUTE FUNCTION hot.enforce_resource_scope();

DROP TRIGGER resource_scope_integrity ON hot.context;
CREATE TRIGGER resource_scope_integrity BEFORE INSERT ON hot.context
    FOR EACH ROW EXECUTE FUNCTION hot.enforce_resource_scope();
CREATE TRIGGER resource_scope_integrity_update BEFORE UPDATE ON hot.context
    FOR EACH ROW
    WHEN (ROW(OLD.env_id, OLD.project_id) IS DISTINCT FROM ROW(NEW.env_id, NEW.project_id))
    EXECUTE FUNCTION hot.enforce_resource_scope();

DROP TRIGGER resource_scope_integrity ON hot.blob_ref;
CREATE TRIGGER resource_scope_integrity BEFORE INSERT ON hot.blob_ref
    FOR EACH ROW EXECUTE FUNCTION hot.enforce_resource_scope();
CREATE TRIGGER resource_scope_integrity_update BEFORE UPDATE ON hot.blob_ref
    FOR EACH ROW
    WHEN (ROW(OLD.env_id, OLD.org_id, OLD.blob_object_id)
          IS DISTINCT FROM ROW(NEW.env_id, NEW.org_id, NEW.blob_object_id))
    EXECUTE FUNCTION hot.enforce_resource_scope();

-- Statement-level `usage_storage` triggers for `call` and `store_map_entry`.
CREATE FUNCTION hot.count_call_bytes_insert_stmt() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    target_slot smallint := (abs(pg_backend_pid()) % 16)::smallint;
    rec record;
    owner_org uuid;
BEGIN
    FOR rec IN
        SELECT env_id, SUM(GREATEST(size, 0))::bigint AS delta
        FROM inserted
        GROUP BY env_id
        HAVING SUM(GREATEST(size, 0)) <> 0
        ORDER BY env_id
    LOOP
        UPDATE hot.usage_storage SET call_bytes = call_bytes + rec.delta
        WHERE env_id = rec.env_id AND slot = target_slot;
        IF NOT FOUND THEN
            SELECT org_id INTO STRICT owner_org FROM hot.env WHERE env_id = rec.env_id;
            INSERT INTO hot.usage_storage AS u (env_id, org_id, slot, call_bytes)
            VALUES (rec.env_id, owner_org, target_slot, rec.delta)
            ON CONFLICT (env_id, slot) DO UPDATE SET call_bytes = u.call_bytes + EXCLUDED.call_bytes;
        END IF;
    END LOOP;
    RETURN NULL;
END $$;

CREATE FUNCTION hot.count_call_bytes_update_stmt() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    target_slot smallint := (abs(pg_backend_pid()) % 16)::smallint;
    rec record;
    owner_org uuid;
BEGIN
    FOR rec IN
        SELECT env_id, SUM(delta)::bigint AS delta
        FROM (
            SELECT env_id, GREATEST(size, 0)::bigint AS delta FROM new_rows
            UNION ALL
            SELECT env_id, -GREATEST(size, 0)::bigint AS delta FROM old_rows
        ) s
        GROUP BY env_id
        HAVING SUM(delta) <> 0
        ORDER BY env_id
    LOOP
        UPDATE hot.usage_storage SET call_bytes = call_bytes + rec.delta
        WHERE env_id = rec.env_id AND slot = target_slot;
        IF NOT FOUND THEN
            SELECT org_id INTO STRICT owner_org FROM hot.env WHERE env_id = rec.env_id;
            INSERT INTO hot.usage_storage AS u (env_id, org_id, slot, call_bytes)
            VALUES (rec.env_id, owner_org, target_slot, rec.delta)
            ON CONFLICT (env_id, slot) DO UPDATE SET call_bytes = u.call_bytes + EXCLUDED.call_bytes;
        END IF;
    END LOOP;
    RETURN NULL;
END $$;

DROP TRIGGER count_call_bytes_insert ON hot.call;
DROP TRIGGER count_call_bytes_update ON hot.call;
CREATE TRIGGER count_call_bytes_insert AFTER INSERT ON hot.call
    REFERENCING NEW TABLE AS inserted FOR EACH STATEMENT
    EXECUTE FUNCTION hot.count_call_bytes_insert_stmt();
CREATE TRIGGER count_call_bytes_update AFTER UPDATE ON hot.call
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT
    EXECUTE FUNCTION hot.count_call_bytes_update_stmt();

CREATE FUNCTION hot.count_store_bytes_insert_stmt() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    target_slot smallint := (abs(pg_backend_pid()) % 16)::smallint;
    rec record;
BEGIN
    FOR rec IN
        SELECT env_id, org_id, SUM(GREATEST(size, 0))::bigint AS delta
        FROM inserted
        GROUP BY env_id, org_id
        HAVING SUM(GREATEST(size, 0)) <> 0
        ORDER BY env_id
    LOOP
        UPDATE hot.usage_storage SET store_bytes = store_bytes + rec.delta
        WHERE env_id = rec.env_id AND slot = target_slot;
        IF NOT FOUND THEN
            INSERT INTO hot.usage_storage AS u (env_id, org_id, slot, store_bytes)
            VALUES (rec.env_id, rec.org_id, target_slot, rec.delta)
            ON CONFLICT (env_id, slot) DO UPDATE SET store_bytes = u.store_bytes + EXCLUDED.store_bytes;
        END IF;
    END LOOP;
    RETURN NULL;
END $$;

CREATE FUNCTION hot.count_store_bytes_update_stmt() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    target_slot smallint := (abs(pg_backend_pid()) % 16)::smallint;
    rec record;
BEGIN
    FOR rec IN
        SELECT env_id, org_id, SUM(delta)::bigint AS delta
        FROM (
            SELECT env_id, org_id, GREATEST(size, 0)::bigint AS delta FROM new_rows
            UNION ALL
            SELECT env_id, org_id, -GREATEST(size, 0)::bigint AS delta FROM old_rows
        ) s
        GROUP BY env_id, org_id
        HAVING SUM(delta) <> 0
        ORDER BY env_id
    LOOP
        UPDATE hot.usage_storage SET store_bytes = store_bytes + rec.delta
        WHERE env_id = rec.env_id AND slot = target_slot;
        IF NOT FOUND THEN
            INSERT INTO hot.usage_storage AS u (env_id, org_id, slot, store_bytes)
            VALUES (rec.env_id, rec.org_id, target_slot, rec.delta)
            ON CONFLICT (env_id, slot) DO UPDATE SET store_bytes = u.store_bytes + EXCLUDED.store_bytes;
        END IF;
    END LOOP;
    RETURN NULL;
END $$;

DROP TRIGGER count_store_bytes_insert ON hot.store_map_entry;
DROP TRIGGER count_store_bytes_update ON hot.store_map_entry;
CREATE TRIGGER count_store_bytes_insert AFTER INSERT ON hot.store_map_entry
    REFERENCING NEW TABLE AS inserted FOR EACH STATEMENT
    EXECUTE FUNCTION hot.count_store_bytes_insert_stmt();
CREATE TRIGGER count_store_bytes_update AFTER UPDATE ON hot.store_map_entry
    REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT
    EXECUTE FUNCTION hot.count_store_bytes_update_stmt();

-- Fast-path `count_task_usage`: try plain UPDATE first to avoid a `hot.env`
-- lookup and speculative INSERT on the 99.999% case where the env counter row
-- already exists.
CREATE OR REPLACE FUNCTION hot.count_task_usage() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    n record;
    o record;
    owner_env uuid;
    owner_org uuid;
    d_active bigint;
    d_res_cu bigint;
    d_res_ms bigint;
BEGIN
    SELECT * INTO n FROM hot.task_usage(CASE WHEN TG_OP='DELETE' THEN OLD ELSE NEW END);
    SELECT * INTO o FROM hot.task_usage(CASE WHEN TG_OP='INSERT' THEN NEW ELSE OLD END);
    IF (CASE TG_OP
        WHEN 'INSERT' THEN (n.active_containers,n.reserved_compute_units,n.reserved_duration_ms,n.compute_units,n.duration_ms)=(0,0,0,0,0)
        WHEN 'DELETE' THEN (o.active_containers,o.reserved_compute_units,o.reserved_duration_ms,o.compute_units,o.duration_ms)=(0,0,0,0,0)
        ELSE (n.active_containers,n.reserved_compute_units,n.reserved_duration_ms)=(o.active_containers,o.reserved_compute_units,o.reserved_duration_ms)
            AND ((n.compute_units,n.duration_ms,o.compute_units,o.duration_ms)=(0,0,0,0)
                OR (n.compute_units,n.duration_ms,n.usage_at) IS NOT DISTINCT FROM (o.compute_units,o.duration_ms,o.usage_at))
    END) THEN
        RETURN NULL;
    END IF;
    owner_env := CASE WHEN TG_OP='DELETE' THEN OLD.env_id ELSE NEW.env_id END;
    d_active := CASE WHEN TG_OP='DELETE' THEN -o.active_containers WHEN TG_OP='INSERT' THEN n.active_containers ELSE n.active_containers-o.active_containers END;
    d_res_cu := CASE WHEN TG_OP='DELETE' THEN -o.reserved_compute_units WHEN TG_OP='INSERT' THEN n.reserved_compute_units ELSE n.reserved_compute_units-o.reserved_compute_units END;
    d_res_ms := CASE WHEN TG_OP='DELETE' THEN -o.reserved_duration_ms WHEN TG_OP='INSERT' THEN n.reserved_duration_ms ELSE n.reserved_duration_ms-o.reserved_duration_ms END;

    UPDATE hot.usage_task u SET
        active_containers = u.active_containers + d_active,
        reserved_compute_units = u.reserved_compute_units + d_res_cu,
        reserved_duration_ms = u.reserved_duration_ms + d_res_ms,
        compute_units = u.compute_units
            - CASE WHEN TG_OP<>'INSERT' AND o.usage_at>=u.period_start THEN o.compute_units ELSE 0 END
            + CASE WHEN TG_OP<>'DELETE' AND n.usage_at>=u.period_start THEN n.compute_units ELSE 0 END,
        duration_ms = u.duration_ms
            - CASE WHEN TG_OP<>'INSERT' AND o.usage_at>=u.period_start THEN o.duration_ms ELSE 0 END
            + CASE WHEN TG_OP<>'DELETE' AND n.usage_at>=u.period_start THEN n.duration_ms ELSE 0 END,
        rollover_compute_units = u.rollover_compute_units
            - CASE WHEN TG_OP<>'INSERT' AND o.usage_at>=u.rollover_period THEN o.compute_units ELSE 0 END
            + CASE WHEN TG_OP<>'DELETE' AND n.usage_at>=u.rollover_period THEN n.compute_units ELSE 0 END,
        rollover_duration_ms = u.rollover_duration_ms
            - CASE WHEN TG_OP<>'INSERT' AND o.usage_at>=u.rollover_period THEN o.duration_ms ELSE 0 END
            + CASE WHEN TG_OP<>'DELETE' AND n.usage_at>=u.rollover_period THEN n.duration_ms ELSE 0 END
    WHERE u.env_id = owner_env;
    IF FOUND THEN
        RETURN NULL;
    END IF;

    SELECT org_id INTO STRICT owner_org FROM hot.env WHERE env_id = owner_env;
    INSERT INTO hot.usage_task AS u (env_id,org_id,active_containers,reserved_compute_units,reserved_duration_ms)
    VALUES (owner_env,owner_org,d_active,d_res_cu,d_res_ms)
    ON CONFLICT (env_id) DO UPDATE SET
        active_containers = u.active_containers + EXCLUDED.active_containers,
        reserved_compute_units = u.reserved_compute_units + EXCLUDED.reserved_compute_units,
        reserved_duration_ms = u.reserved_duration_ms + EXCLUDED.reserved_duration_ms,
        compute_units = u.compute_units
            - CASE WHEN TG_OP<>'INSERT' AND o.usage_at>=u.period_start THEN o.compute_units ELSE 0 END
            + CASE WHEN TG_OP<>'DELETE' AND n.usage_at>=u.period_start THEN n.compute_units ELSE 0 END,
        duration_ms = u.duration_ms
            - CASE WHEN TG_OP<>'INSERT' AND o.usage_at>=u.period_start THEN o.duration_ms ELSE 0 END
            + CASE WHEN TG_OP<>'DELETE' AND n.usage_at>=u.period_start THEN n.duration_ms ELSE 0 END,
        rollover_compute_units = u.rollover_compute_units
            - CASE WHEN TG_OP<>'INSERT' AND o.usage_at>=u.rollover_period THEN o.compute_units ELSE 0 END
            + CASE WHEN TG_OP<>'DELETE' AND n.usage_at>=u.rollover_period THEN n.compute_units ELSE 0 END,
        rollover_duration_ms = u.rollover_duration_ms
            - CASE WHEN TG_OP<>'INSERT' AND o.usage_at>=u.rollover_period THEN o.duration_ms ELSE 0 END
            + CASE WHEN TG_OP<>'DELETE' AND n.usage_at>=u.rollover_period THEN n.duration_ms ELSE 0 END;
    RETURN NULL;
END $$;

-- Shard `usage_run` across 16 slots so concurrent run admissions within an
-- account do not serialize on a single counter row.
ALTER TABLE hot.usage_run
    ADD COLUMN slot smallint NOT NULL DEFAULT 0 CHECK (slot BETWEEN 0 AND 15);
ALTER TABLE hot.usage_run
    DROP CONSTRAINT usage_run_pkey,
    ADD PRIMARY KEY (root_org_id, period_start, slot);

DROP TRIGGER immutable_resource_scope ON hot.usage_run;
CREATE TRIGGER immutable_resource_scope BEFORE UPDATE ON hot.usage_run
    FOR EACH ROW WHEN ((OLD.root_org_id, OLD.period_start, OLD.slot) IS DISTINCT FROM (NEW.root_org_id, NEW.period_start, NEW.slot))
    EXECUTE FUNCTION hot.prevent_scope_reassignment('root_org_id','period_start','slot');

CREATE OR REPLACE FUNCTION hot.count_run_admission() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    target_slot smallint := (abs(pg_backend_pid()) % 16)::smallint;
    p_start timestamptz;
BEGIN
    UPDATE hot.usage_run SET admitted = admitted + 1
    WHERE root_org_id = NEW.root_org_id AND period_start <= NEW.admitted_at AND slot = target_slot;
    IF FOUND THEN
        RETURN NULL;
    END IF;
    FOR p_start IN
        SELECT DISTINCT period_start FROM hot.usage_run
        WHERE root_org_id = NEW.root_org_id AND period_start <= NEW.admitted_at
    LOOP
        INSERT INTO hot.usage_run(root_org_id, period_start, slot, admitted)
        VALUES (NEW.root_org_id, p_start, target_slot, 1)
        ON CONFLICT (root_org_id, period_start, slot)
        DO UPDATE SET admitted = hot.usage_run.admitted + 1;
    END LOOP;
    RETURN NULL;
END $$;

-- Preserve PostgreSQL HOT update headroom on high-churn tables.
ALTER TABLE hot.stream SET (fillfactor = 80);
ALTER TABLE hot.task SET (fillfactor = 80);
ALTER TABLE hot.usage_storage SET (fillfactor = 80);
ALTER TABLE hot.usage_run SET (fillfactor = 80);
ALTER TABLE hot.usage_task SET (fillfactor = 80);
ALTER TABLE hot.account_request_window SET (fillfactor = 80);
