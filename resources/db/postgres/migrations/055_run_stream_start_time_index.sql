-- no-transaction
-- A stream's newest runs, without reading its whole history on every poll.
-- The index may be there already if an earlier run ended before it was recorded.
CREATE INDEX CONCURRENTLY IF NOT EXISTS run_stream_start_time_idx ON hot.run(stream_id, start_time DESC);
