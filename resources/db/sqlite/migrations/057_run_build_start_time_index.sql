-- A project's runs, streams and their counts, from its builds. `run_id` settles
-- the order of runs that started together, from page to page. The columns after
-- it answer the filters, so that counting never reads the run rows.
CREATE INDEX run_build_start_time_idx
    ON run(build_id, start_time DESC, run_id DESC, env_id, run_type_id, status_id, stream_id);
