pub mod events;
pub mod latency;
pub mod runs;
pub mod streams;
pub mod tasks;

// Re-export handlers
pub use events::*;
pub use latency::*;
pub use runs::*;
pub use streams::*;
pub use tasks::*;

/// PostgreSQL: `project`'s rows of `table` (`run` or `task`) in the environment
/// `$1`, back to `since`. Charts scoped to a project start from these rather
/// than probe every run of the project, or of each event or stream they count.
///
/// Work is stamped on another host than the event and stream it belongs to, and
/// a run may be stamped just before its stream row is written, so rows go back
/// an hour further than `since`. `IS TRUE` keeps the planner off the build
/// index, which would read the project's whole history.
fn postgres_project_work(table: &str, project: &str, since: Option<&str>) -> String {
    let started = if table == "run" {
        "start_time"
    } else {
        "created_at"
    };
    let since = since
        .map(|since| format!("AND work.{started} >= {since} - INTERVAL '1 hour'"))
        .unwrap_or_default();
    format!(
        "FROM {table} work
         WHERE work.env_id = $1 {since}
           AND (work.build_id = ANY(ARRAY(SELECT build_id FROM build WHERE project_id = {project}))) IS TRUE"
    )
}

/// PostgreSQL filter on `event e`: events handled by `project`. MATERIALIZED
/// keeps a reused (generic) plan from reading the runs again for every event.
fn postgres_project_events_clause(project: &str, since: Option<&str>) -> String {
    let runs = postgres_project_work("run", project, since);
    format!(
        "AND e.event_id IN (
            WITH project_events AS MATERIALIZED (
                SELECT DISTINCT work.event_id {runs} AND work.event_id IS NOT NULL
            )
            SELECT event_id FROM project_events
        )"
    )
}

/// PostgreSQL filter on `stream s`: streams holding a run or task of `project`.
fn postgres_project_streams_clause(project: &str, since: Option<&str>) -> String {
    let runs = postgres_project_work("run", project, since);
    let tasks = postgres_project_work("task", project, since);
    format!(
        "AND s.stream_id IN (
            WITH project_streams AS MATERIALIZED (
                SELECT work.stream_id {runs}
                UNION
                SELECT work.stream_id {tasks}
            )
            SELECT stream_id FROM project_streams
        )"
    )
}
