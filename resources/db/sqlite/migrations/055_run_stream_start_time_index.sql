-- A stream's newest runs, without reading its whole history on every poll.
CREATE INDEX run_stream_start_time_idx ON run(stream_id, start_time DESC);
