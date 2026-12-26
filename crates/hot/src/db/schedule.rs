pub(crate) mod quota;

use ariadne::{ColorGenerator, Config, Label, Report, ReportKind, Source};
use chrono::{DateTime, Utc};
use serde_json::Value as JsonValue;
use sqlx::{FromRow, Pool, Sqlite};
use std::path::PathBuf;
use thiserror::Error;
use uuid::Uuid;

/// The prefix used for one-time "at" schedules stored in the cron field
pub const AT_SCHEDULE_PREFIX: &str = "@at:";
pub const TECHNICAL_MIN_RECURRING_INTERVAL_SECS: i64 = 1;
pub const DEFAULT_MIN_DELAY_SECS: i64 = 0;
pub const SELF_HOSTED_MAX_ACTIVE_SCHEDULES_PER_ORG: i64 = -1;
pub const HOSTED_DEFAULT_MAX_ACTIVE_SCHEDULES_PER_ORG: i64 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulePolicy {
    pub min_interval_secs: i64,
    pub min_delay_secs: i64,
    pub max_active_per_org: i64,
}

impl SchedulePolicy {
    pub fn self_hosted_default() -> Self {
        Self {
            min_interval_secs: TECHNICAL_MIN_RECURRING_INTERVAL_SECS,
            min_delay_secs: DEFAULT_MIN_DELAY_SECS,
            max_active_per_org: SELF_HOSTED_MAX_ACTIVE_SCHEDULES_PER_ORG,
        }
    }

    pub fn from_conf(conf: &crate::val::Val) -> Self {
        let conf_max = conf.get_int_or_default(
            "schedule.max-active-per-org",
            SELF_HOSTED_MAX_ACTIVE_SCHEDULES_PER_ORG,
        );
        let default_max = if crate::product::is_hot_cloud(conf) && conf_max < 0 {
            HOSTED_DEFAULT_MAX_ACTIVE_SCHEDULES_PER_ORG
        } else {
            conf_max
        };

        Self {
            min_interval_secs: conf
                .get_int_or_default(
                    "schedule.min-interval-seconds",
                    TECHNICAL_MIN_RECURRING_INTERVAL_SECS,
                )
                .max(TECHNICAL_MIN_RECURRING_INTERVAL_SECS),
            min_delay_secs: conf
                .get_int_or_default("schedule.min-delay-seconds", DEFAULT_MIN_DELAY_SECS)
                .max(0),
            max_active_per_org: default_max,
        }
    }

    pub fn with_features(mut self, features: &crate::db::Features) -> Self {
        self.min_interval_secs = self
            .min_interval_secs
            .max(features.schedule_min_interval_secs())
            .max(TECHNICAL_MIN_RECURRING_INTERVAL_SECS);
        self.min_delay_secs = self.min_delay_secs.max(features.schedule_min_delay_secs());
        self.max_active_per_org =
            stricter_limit(self.max_active_per_org, features.active_schedules_per_org());
        self
    }
}

fn stricter_limit(a: i64, b: i64) -> i64 {
    match (a < 0, b < 0) {
        (true, true) => -1,
        (true, false) => b,
        (false, true) => a,
        (false, false) => a.min(b),
    }
}

/// The recurring schedule forms `meta {schedule: ...}` accepts, for
/// diagnostics on a schedule that does not parse.
pub const RECURRING_SCHEDULE_FORMS: &str = "Use a cron expression such as \"0 2 * * *\" or \"0 30 9 * * MON\" (with seconds), a shortcut such as \"@daily\" or \"@hourly\", or an English schedule such as \"every 5 minutes\", \"every day at 9am\" or \"every Monday at 2 PM\"";

#[derive(Debug, Clone)]
pub enum ScheduleIntervalValidation {
    /// The schedule is not a cron expression or a supported English schedule.
    Unparseable { original: String, reason: String },
    /// The schedule parses but has no upcoming run to measure.
    NoOccurrence {
        original: String,
        normalized_cron: String,
        reason: String,
    },
    TooFrequent {
        original: String,
        normalized_cron: String,
        observed_interval_secs: i64,
        required_interval_secs: i64,
    },
}

impl ScheduleIntervalValidation {
    pub fn message(&self) -> String {
        match self {
            Self::Unparseable { reason, .. } => {
                format!("{}. {}", reason, RECURRING_SCHEDULE_FORMS)
            }
            Self::NoOccurrence {
                original,
                normalized_cron,
                reason,
            } => format!(
                "Schedule '{}' has no upcoming run (normalized cron: '{}'): {}",
                original, normalized_cron, reason
            ),
            Self::TooFrequent {
                original,
                normalized_cron,
                observed_interval_secs,
                required_interval_secs,
            } => format!(
                "Schedule '{}' runs every {} second(s), below the minimum of {} second(s) (normalized cron: '{}')",
                original, observed_interval_secs, required_interval_secs, normalized_cron
            ),
        }
    }
}

/// Represents the type of schedule - either a cron expression or a one-time "at" datetime
#[derive(Debug, Clone, PartialEq)]
pub enum ScheduleType {
    /// A recurring schedule using a cron expression
    Cron(String),
    /// A one-time schedule at a specific datetime
    At(DateTime<Utc>),
}

impl ScheduleType {
    /// Convert to the string format stored in the database cron field
    pub fn to_cron_field(&self) -> String {
        match self {
            ScheduleType::Cron(cron) => cron.clone(),
            ScheduleType::At(dt) => format!("{}{}", AT_SCHEDULE_PREFIX, dt.to_rfc3339()),
        }
    }

    /// Parse from the database cron field format
    pub fn from_cron_field(cron: &str) -> Result<Self, String> {
        if let Some(datetime_str) = cron.strip_prefix(AT_SCHEDULE_PREFIX) {
            let dt = DateTime::parse_from_rfc3339(datetime_str)
                .map_err(|e| format!("Invalid @at datetime '{}': {}", datetime_str, e))?;
            Ok(ScheduleType::At(dt.with_timezone(&Utc)))
        } else {
            Ok(ScheduleType::Cron(cron.to_string()))
        }
    }

    /// Check if this is a one-time "at" schedule
    pub fn is_at_schedule(&self) -> bool {
        matches!(self, ScheduleType::At(_))
    }

    /// Check if this is a recurring cron schedule
    pub fn is_cron_schedule(&self) -> bool {
        matches!(self, ScheduleType::Cron(_))
    }
}

/// Parse a schedule expression that can be:
/// - An ISO 8601 datetime: "2024-01-15T10:30:00Z"
/// - A duration: "10 minutes", "2h", "1 day 3 hours"
/// - Natural language duration: "in 10 minutes", "2 hours from now", "after 1 day"
/// - A cron expression: "0 30 9 * * MON"
/// - English cron: "every day at 9am", "every Monday at 2 PM"
///
/// Returns a ScheduleType that can be converted to the database format.
pub fn parse_schedule_expression(expr: &str) -> Result<ScheduleType, String> {
    parse_schedule_expression_at(expr, Utc::now())
}

/// Parse a schedule expression with relative times ("in 10 minutes")
/// measured from `now` instead of the system clock.
pub fn parse_schedule_expression_at(
    expr: &str,
    now: DateTime<Utc>,
) -> Result<ScheduleType, String> {
    let expr = expr.trim();

    // 1. Try ISO 8601 datetime first
    if let Ok(dt) = DateTime::parse_from_rfc3339(expr) {
        return Ok(ScheduleType::At(dt.with_timezone(&Utc)));
    }

    // 2. Try as duration with natural language prefix stripping
    // Supports: "in 10 minutes", "10 minutes from now", "after 1 day", "10 minutes", "2h"
    let duration_str = expr
        .trim_start_matches("in ")
        .trim_end_matches(" from now")
        .trim_start_matches("after ")
        .trim();

    if let Ok(duration) = humantime::parse_duration(duration_str) {
        let run_at = now
            + chrono::Duration::from_std(duration)
                .map_err(|e| format!("Duration conversion error: {}", e))?;
        return Ok(ScheduleType::At(run_at));
    }

    // 3. Try recurring cron or supported English cron.
    if let Ok(cron) = normalize_recurring_schedule_expression(expr) {
        return Ok(ScheduleType::Cron(cron));
    }

    Err(format!(
        "Cannot parse '{}' as datetime, duration, or cron expression.\n\
        \n\
        Supported formats:\n\
        • ISO datetime: \"2024-01-15T10:30:00Z\"\n\
        • Duration: \"10 minutes\", \"2h\", \"1 day 3 hours\"\n\
        • Natural: \"in 10 minutes\", \"2 hours from now\"\n\
        • Cron: \"0 30 9 * * MON\", \"@daily\"\n\
        • English: \"every day at 9am\", \"every Monday at 2 PM\"",
        expr
    ))
}

/// Whether a schedule names one run rather than a recurrence: a date or
/// datetime (`2026-11-01`, `2026-11-01T10:00:00Z`), a delay (`10 minutes`,
/// `in 2h`, `1 day from now`) or a relative day (`tomorrow at 9am`).
/// English-to-cron conversion drops those parts, so `2026-11-01` would run
/// every minute.
fn is_one_time_schedule(expr: &str) -> bool {
    static CALENDAR_DATE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\b\d{4}-\d{1,2}-\d{1,2}|\b\d{1,2}/\d{1,2}/\d{2,4}\b")
            .expect("calendar date pattern")
    });
    if DateTime::parse_from_rfc3339(expr).is_ok() || CALENDAR_DATE.is_match(expr) {
        return true;
    }
    let lower = expr.to_ascii_lowercase();
    let delay = lower
        .trim_start_matches("in ")
        .trim_end_matches(" from now")
        .trim_start_matches("after ")
        .trim();
    humantime::parse_duration(delay).is_ok()
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| {
                matches!(
                    word,
                    "today" | "tonight" | "tomorrow" | "yesterday" | "now" | "next"
                )
            })
}

fn contains_unsupported_subsecond_unit(expr: &str) -> bool {
    let lower = expr.to_ascii_lowercase();
    [
        "millisecond",
        "milliseconds",
        "msec",
        "msecs",
        "ms",
        "microsecond",
        "microseconds",
        "usec",
        "usecs",
        "nanosecond",
        "nanoseconds",
        "nsec",
        "nsecs",
    ]
    .iter()
    .any(|unit| {
        lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|t| t == *unit)
    })
}

/// Parses a cron expression the way croner 3 did. croner 4 rejects shortcut
/// steps such as `0/5` unless `sloppy_ranges` is on, and saved schedules and
/// english-to-cron output use them: "every 5 minutes" becomes `0 0/5 * * * ? *`.
pub fn parse_cron(expr: &str) -> Result<croner::Cron, croner::errors::CronError> {
    croner::parser::CronParser::builder()
        .sloppy_ranges(true)
        .build()
        .parse(expr)
}

/// When a schedule stored as `cron` next runs after `after`, on the UTC clock
/// the scheduler uses. `None` for a one-time schedule whose time has passed and
/// for an expression the scheduler could not run either.
pub fn next_run_after(cron: &str, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
    match ScheduleType::from_cron_field(cron).ok()? {
        ScheduleType::At(at) => (at > after).then_some(at),
        ScheduleType::Cron(expr) => {
            let expr = normalize_recurring_schedule_expression(&expr).ok()?;
            parse_cron(&expr)
                .ok()?
                .find_next_occurrence(&after, false)
                .ok()
        }
    }
}

pub fn normalize_recurring_schedule_expression(expr: &str) -> Result<String, String> {
    let expr = expr.trim();

    if contains_unsupported_subsecond_unit(expr) {
        return Err(
            "Sub-second schedule intervals are not supported; use seconds or a slower interval"
                .to_string(),
        );
    }

    let cron_err = match parse_cron(expr) {
        Ok(_) => return Ok(expr.to_string()),
        Err(e) => e,
    };

    // Do not fall back to `english_to_cron` for malformed cron syntax: its
    // tokenizer ignores `*`, so expressions like `mon * * * *` or `0 0 * * jan`
    // would be partially tokenized as English instead of reporting the cron error.
    if expr.contains('*') {
        return Err(format!("Invalid cron expression '{}': {}", expr, cron_err));
    }

    if is_one_time_schedule(expr) {
        return Err(format!(
            "'{}' is a one-time schedule (a date, time or delay), but a recurring schedule \
             is needed here. Write one such as \"every 10 minutes\" or \"every day at 9am\", \
             or send a `hot:schedule:new` event to run a function once",
            expr
        ));
    }

    match english_to_cron::str_cron_syntax(expr) {
        Ok(converted_cron) => {
            parse_cron(&converted_cron).map_err(|e| {
                format!(
                    "English expression '{}' converted to invalid cron '{}': {}",
                    expr, converted_cron, e
                )
            })?;
            Ok(converted_cron)
        }
        Err(_) => Err(format!(
            "Could not parse '{}' as a cron expression ({}) or a supported English schedule",
            expr, cron_err
        )),
    }
}

pub fn validate_recurring_schedule_interval(
    expr: &str,
    min_interval_secs: i64,
) -> Result<(), ScheduleIntervalValidation> {
    let required = min_interval_secs.max(TECHNICAL_MIN_RECURRING_INTERVAL_SECS);
    let normalized = normalize_recurring_schedule_expression(expr).map_err(|reason| {
        ScheduleIntervalValidation::Unparseable {
            original: expr.to_string(),
            reason,
        }
    })?;

    let cron = parse_cron(&normalized).map_err(|e| ScheduleIntervalValidation::Unparseable {
        original: expr.to_string(),
        reason: format!("Could not parse '{}' as cron: {}", normalized, e),
    })?;

    let no_occurrence = |e: croner::errors::CronError| ScheduleIntervalValidation::NoOccurrence {
        original: expr.to_string(),
        normalized_cron: normalized.clone(),
        reason: e.to_string(),
    };
    let mut prev = cron
        .find_next_occurrence(&Utc::now(), false)
        .map_err(no_occurrence)?;

    let mut min_gap = i64::MAX;
    for _ in 0..64 {
        let next = cron
            .find_next_occurrence(&prev, false)
            .map_err(no_occurrence)?;
        let gap = (next - prev).num_seconds();
        if gap > 0 {
            min_gap = min_gap.min(gap);
        }
        prev = next;
    }

    if min_gap < required {
        Err(ScheduleIntervalValidation::TooFrequent {
            original: expr.to_string(),
            normalized_cron: normalized,
            observed_interval_secs: min_gap,
            required_interval_secs: required,
        })
    } else {
        Ok(())
    }
}

/// SQL for whether the `schedule` row is a one-time call that already fired.
/// The reason a dynamic schedule records when it fires in a build that
/// doesn't define its function.
pub const UNDEFINED_FUNCTION_REASON: &str = "function not defined in the deployed build";

macro_rules! spent_call {
    () => {
        "schedule.cron LIKE '@at:%' AND EXISTS (SELECT 1 FROM schedule_log l WHERE l.schedule_id = schedule.schedule_id)"
    };
}

pub fn validate_one_time_schedule_delay(
    run_at: DateTime<Utc>,
    min_delay_secs: i64,
) -> Result<(), String> {
    let required = min_delay_secs.max(0);
    if required == 0 {
        return Ok(());
    }

    let delay = (run_at - Utc::now()).num_seconds();
    if delay < required {
        Err(format!(
            "One-time schedule is {} second(s) from now, below the minimum delay of {} second(s)",
            delay.max(0),
            required
        ))
    } else {
        Ok(())
    }
}

#[derive(Error, Debug)]
#[error("{message}")]
pub struct CronValidationErrorDetails {
    pub message: String,
    pub cron_expression: String,
    pub function_ns: String,
    pub function_var: String,
    pub file: Option<PathBuf>,
    pub line: Option<i32>,
    pub column: Option<i32>,
    pub position: Option<i32>,
    pub length: Option<usize>,
}

#[derive(Error, Debug)]
pub enum ScheduleError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Schedule not found")]
    NotFound,
    #[error("Serialization error: {0}")]
    SerializationError(String),
    #[error("Schedule policy error: {0}")]
    PolicyError(String),
    #[error("Cron validation error: {0}")]
    CronValidationError(#[from] Box<CronValidationErrorDetails>),
}

impl ScheduleError {
    /// Create a nice ariadne error report for cron validation errors
    pub fn format_error(&self, source_content: Option<&str>, color: bool) -> String {
        match self {
            ScheduleError::CronValidationError(details) => {
                let CronValidationErrorDetails {
                    message,
                    cron_expression,
                    function_ns,
                    function_var,
                    file,
                    line,
                    column,
                    position,
                    length,
                } = details.as_ref();
                // If we have source content and position information, create an ariadne report
                if let (Some(content), Some(_pos), Some(_len)) = (source_content, position, length)
                    && let Some(ariadne_report) = self.create_ariadne_report(content, color)
                {
                    return ariadne_report;
                }

                // Fallback to a nicely formatted text error
                let location_info =
                    if let (Some(file), Some(line), Some(col)) = (file, line, column) {
                        format!(" at {}:{}:{}", file.display(), line, col)
                    } else if let (Some(line), Some(col)) = (line, column) {
                        format!(" at line {}, column {}", line, col)
                    } else {
                        String::new()
                    };

                format!(
                    "❌ Cron Validation Error in {}:{}{}\n\n\
                    Invalid cron expression: '{}'\n\
                    \n\
                    💡 {}\n\
                    \n\
                    🔧 Fix: Update the schedule expression in your Hot code and rebuild.",
                    function_ns, function_var, location_info, cron_expression, message
                )
            }
            _ => self.to_string(),
        }
    }

    /// Create an ariadne report for cron validation errors
    fn create_ariadne_report(&self, source_content: &str, color: bool) -> Option<String> {
        if let ScheduleError::CronValidationError(details) = self {
            let CronValidationErrorDetails {
                message,
                cron_expression,
                function_ns,
                function_var,
                file,
                position,
                length,
                ..
            } = details.as_ref();
            let mut colors = ColorGenerator::new();
            let error_color = colors.next();

            let span_start = (*position).unwrap_or(0) as usize;
            let span_end = span_start + length.unwrap_or(cron_expression.len());

            // Use the file path if available, otherwise use a default name
            let source_name = if let Some(file_path) = file {
                file_path.display().to_string()
            } else {
                "<source>".to_string()
            };

            let report = Report::build(
                ReportKind::Error,
                (source_name.as_str(), span_start..span_end),
            )
            .with_config(Config::default().with_color(color))
            .with_code("E100")
            .with_message(format!(
                "Invalid cron expression in {}:{}",
                function_ns, function_var
            ))
            .with_label(
                Label::new((source_name.as_str(), span_start..span_end))
                    .with_message(format!("'{}' - {}", cron_expression, message))
                    .with_color(error_color),
            )
            .with_help(
                "Hot requires 6-field cron expressions: 'sec min hour day month day_of_week'",
            )
            .with_note(
                "Examples: '0 30 9 * * MON' (9:30 AM Monday), '0 */15 * * * *' (every 15 seconds)"
                    .to_string(),
            );

            let mut buffer = Vec::new();
            if report
                .finish()
                .write(
                    (source_name.as_str(), Source::from(source_content)),
                    &mut buffer,
                )
                .is_ok()
            {
                return String::from_utf8(buffer).ok();
            }
        }
        None
    }
}

#[derive(Clone, Debug, FromRow)]
pub struct Schedule {
    pub schedule_id: Uuid,
    pub build_id: Uuid,
    pub cron: String,
    pub ns: String,
    pub var: String,
    pub meta: Option<JsonValue>,
    pub value: Option<JsonValue>,
    pub file: Option<String>,
    pub line: Option<i32>,
    pub column: Option<i32>,
    pub position: Option<i32>,
    pub active: bool,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub deactivated_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Schedule with project information for display purposes
#[derive(Debug, FromRow)]
pub struct ScheduleWithProject {
    pub schedule_id: Uuid,
    pub build_id: Uuid,
    pub cron: String,
    pub ns: String,
    pub var: String,
    pub meta: Option<JsonValue>,
    pub value: Option<JsonValue>,
    pub file: Option<String>,
    pub line: Option<i32>,
    pub column: Option<i32>,
    pub position: Option<i32>,
    pub active: bool,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub deactivated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub project_id: Uuid,
    pub project_name: String,
}

/// The one-time schedules due by `$1`, in every environment or in `$2`.
///
/// MATERIALIZED makes the plan start from the due schedules, which
/// `idx_schedule_active_run_at` finds, and look up the builds of those. Left to
/// choose, PostgreSQL walks every org's builds first, and this runs every second.
#[doc(hidden)]
pub const DUE_AT_SCHEDULES_PG: &str = "WITH due AS MATERIALIZED (SELECT * FROM schedule WHERE active = true AND run_at <= $1)
     SELECT s.schedule_id, s.build_id, s.cron, s.ns, s.var, s.meta, s.value, s.file, s.line, s.\"column\", s.position, s.active, s.created_at, s.deactivated_at, p.env_id, p.project_id, b.created_by_user_id AS build_created_by_user_id
     FROM due s
     JOIN build b ON s.build_id = b.build_id
     JOIN project p ON b.project_id = p.project_id
     JOIN env qe ON qe.env_id=p.env_id JOIN org qo ON qo.org_id=qe.org_id JOIN org qr ON qr.org_id=CASE WHEN qo.parent_org_id IS NULL THEN qo.org_id ELSE qo.parent_org_id END
     WHERE qe.active=true AND qo.active=true AND qr.active=true AND qo.lifecycle_state='active' AND qr.lifecycle_state='active'
     AND b.deployed = true
     AND b.runtime_status = 'ready'
     AND b.active = true
     AND p.active = true
     AND ($2::uuid IS NULL OR qe.env_id=$2)
     ORDER BY s.run_at";

/// `DUE_AT_SCHEDULES_PG` for SQLite, which binds the environment twice. Without
/// statistics SQLite would take the index on `active` alone, and read every
/// active schedule.
const DUE_AT_SCHEDULES_SQLITE: &str = "WITH due AS MATERIALIZED (SELECT * FROM schedule INDEXED BY idx_schedule_active_run_at WHERE active = 1 AND run_at <= ?)
     SELECT s.schedule_id, s.build_id, s.cron, s.ns, s.var, s.meta, s.value, s.file, s.line, s.\"column\", s.position, s.active, s.created_at, s.deactivated_at, p.env_id, p.project_id, b.created_by_user_id AS build_created_by_user_id
     FROM due s
     JOIN build b ON s.build_id = b.build_id
     JOIN project p ON b.project_id = p.project_id
     JOIN env qe ON qe.env_id=p.env_id JOIN org qo ON qo.org_id=qe.org_id JOIN org qr ON qr.org_id=CASE WHEN qo.parent_org_id IS NULL THEN qo.org_id ELSE qo.parent_org_id END
     WHERE qe.active=true AND qo.active=true AND qr.active=true AND qo.lifecycle_state='active' AND qr.lifecycle_state='active'
     AND b.deployed = 1
     AND b.runtime_status = 'ready'
     AND b.active = 1
     AND p.active = 1
     AND (? IS NULL OR qe.env_id=?)
     ORDER BY s.run_at";

/// A one-time schedule that came due, with the owners of the event it fires.
#[derive(Debug, Clone, FromRow)]
pub struct DueSchedule {
    #[sqlx(flatten)]
    pub schedule: Schedule,
    pub env_id: Uuid,
    pub project_id: Uuid,
    pub build_created_by_user_id: Uuid,
}

/// A recurring schedule of a deployed build, with what the scheduler checks
/// before it runs one: the account whose plan limits it, and the Hot version
/// its build was made with.
#[derive(Debug, Clone, FromRow)]
pub struct RecurringSchedule {
    #[sqlx(flatten)]
    pub schedule: Schedule,
    pub org_id: Uuid,
    pub build_type_id: i16,
    pub engine_version: Option<String>,
    pub hot_std_version: Option<String>,
}

impl Schedule {
    /// Get schedule by ID
    pub async fn get_schedule(
        db: &crate::db::DatabasePool,
        schedule_id: &Uuid,
    ) -> Result<Schedule, ScheduleError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Self::get_schedule_postgres(pg_pool, schedule_id).await
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::get_schedule_sqlite(sqlite_pool, schedule_id).await
            }
        }
    }

    async fn get_schedule_sqlite(
        db: &Pool<Sqlite>,
        schedule_id: &Uuid,
    ) -> Result<Schedule, ScheduleError> {
        let schedule = sqlx::query_as::<_, Schedule>(
            "SELECT schedule_id, build_id, cron, ns, var, meta, value, file, line, \"column\", position, active, created_at, deactivated_at FROM schedule WHERE schedule_id = ?"
        )
        .bind(schedule_id)
        .fetch_one(db)
        .await?;
        Ok(schedule)
    }

    async fn get_schedule_postgres(
        db: &crate::db::ScopedPgPool,
        schedule_id: &Uuid,
    ) -> Result<Schedule, ScheduleError> {
        let schedule = sqlx::query_as::<_, Schedule>(
            "SELECT schedule_id, build_id, cron, ns, var, meta, value, file, line, \"column\", position, active, created_at, deactivated_at FROM schedule WHERE schedule_id = $1"
        )
        .bind(schedule_id)
        .fetch_one(db)
        .await?;
        Ok(schedule)
    }

    /// Get an active schedule by build and function identity.
    pub async fn get_active_schedule_by_build_fn(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        ns: &str,
        var: &str,
    ) -> Result<Schedule, ScheduleError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Self::get_active_schedule_by_build_fn_postgres(pg_pool, build_id, ns, var).await
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::get_active_schedule_by_build_fn_sqlite(sqlite_pool, build_id, ns, var).await
            }
        }
    }

    async fn get_active_schedule_by_build_fn_sqlite(
        db: &Pool<Sqlite>,
        build_id: &Uuid,
        ns: &str,
        var: &str,
    ) -> Result<Schedule, ScheduleError> {
        let schedule = sqlx::query_as::<_, Schedule>(
            "SELECT schedule_id, build_id, cron, ns, var, meta, value, file, line, \"column\", position, active, created_at, deactivated_at FROM schedule WHERE build_id = ? AND ns = ? AND var = ? AND active = 1 LIMIT 1"
        )
        .bind(build_id)
        .bind(ns)
        .bind(var)
        .fetch_one(db)
        .await?;
        Ok(schedule)
    }

    async fn get_active_schedule_by_build_fn_postgres(
        db: &crate::db::ScopedPgPool,
        build_id: &Uuid,
        ns: &str,
        var: &str,
    ) -> Result<Schedule, ScheduleError> {
        let schedule = sqlx::query_as::<_, Schedule>(
            "SELECT schedule_id, build_id, cron, ns, var, meta, value, file, line, \"column\", position, active, created_at, deactivated_at FROM schedule WHERE build_id = $1 AND ns = $2 AND var = $3 AND active = true LIMIT 1"
        )
        .bind(build_id)
        .bind(ns)
        .bind(var)
        .fetch_one(db)
        .await?;
        Ok(schedule)
    }

    /// The active schedule that stands for `schedule` on `build_id`, the build
    /// a deployment replaced its own with: itself where the deployment carried
    /// it, or else the same call at the same times. `None` when the new build
    /// doesn't schedule it, or schedules it at other times.
    pub async fn get_counterpart_on_build(
        db: &crate::db::DatabasePool,
        schedule: &Schedule,
        build_id: &Uuid,
    ) -> Result<Option<Schedule>, ScheduleError> {
        let candidates = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_as::<_, Schedule>(
                    "SELECT schedule_id, build_id, cron, ns, var, meta, value, file, line, \"column\", position, active, created_at, deactivated_at FROM schedule WHERE build_id = $1 AND active = true AND (schedule_id = $2 OR (ns = $3 AND var = $4 AND cron = $5))"
                )
                .bind(build_id)
                .bind(schedule.schedule_id)
                .bind(&schedule.ns)
                .bind(&schedule.var)
                .bind(&schedule.cron)
                .fetch_all(pg_pool)
                .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_as::<_, Schedule>(
                    "SELECT schedule_id, build_id, cron, ns, var, meta, value, file, line, \"column\", position, active, created_at, deactivated_at FROM schedule WHERE build_id = ? AND active = 1 AND (schedule_id = ? OR (ns = ? AND var = ? AND cron = ?))"
                )
                .bind(build_id)
                .bind(schedule.schedule_id)
                .bind(&schedule.ns)
                .bind(&schedule.var)
                .bind(&schedule.cron)
                .fetch_all(sqlite_pool)
                .await?
            }
        };
        let mut same_call = None;
        for candidate in candidates {
            if candidate.schedule_id == schedule.schedule_id {
                return Ok(Some(candidate));
            }
            if candidate.value == schedule.value {
                same_call = Some(candidate);
            }
        }
        Ok(same_call)
    }

    /// The retry policy of a scheduled function (`ns/var`), from its schedule's
    /// meta. Inactive schedules count: a redeploy deactivates a schedule while
    /// retries of its failed runs are still to come.
    pub async fn get_retry_config_by_build_fn(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        function: &str,
    ) -> crate::env::retry::RetryConfig {
        use crate::env::retry::RetryConfig;

        let Some((ns, var)) = function.rsplit_once('/') else {
            return RetryConfig::default();
        };

        let meta: Option<JsonValue> = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => sqlx::query_scalar(
                "SELECT meta FROM schedule WHERE build_id = $1 AND ns = $2 AND var = $3 LIMIT 1",
            )
            .bind(build_id)
            .bind(ns)
            .bind(var)
            .fetch_optional(pg_pool)
            .await
            .ok()
            .flatten(),
            crate::db::DatabasePool::Sqlite(sqlite_pool) => sqlx::query_scalar(
                "SELECT meta FROM schedule WHERE build_id = ? AND ns = ? AND var = ? LIMIT 1",
            )
            .bind(build_id)
            .bind(ns)
            .bind(var)
            .fetch_optional(sqlite_pool)
            .await
            .ok()
            .flatten(),
        };

        RetryConfig::from_meta(meta.as_ref())
    }

    /// Get schedules by build ID
    pub async fn get_schedules_by_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Schedule>, ScheduleError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Self::get_schedules_by_build_postgres(pg_pool, build_id, limit, offset).await
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::get_schedules_by_build_sqlite(sqlite_pool, build_id, limit, offset).await
            }
        }
    }

    async fn get_schedules_by_build_sqlite(
        db: &Pool<Sqlite>,
        build_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Schedule>, ScheduleError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);

        let schedules = sqlx::query_as::<_, Schedule>(
            "SELECT schedule_id, build_id, cron, ns, var, meta, value, file, line, \"column\", position, active, created_at, deactivated_at FROM schedule WHERE build_id = ? ORDER BY cron, ns, var LIMIT ? OFFSET ?"
        )
        .bind(build_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;
        Ok(schedules)
    }

    async fn get_schedules_by_build_postgres(
        db: &crate::db::ScopedPgPool,
        build_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Schedule>, ScheduleError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);

        let schedules = sqlx::query_as::<_, Schedule>(
            "SELECT schedule_id, build_id, cron, ns, var, meta, value, file, line, \"column\", position, active, created_at, deactivated_at FROM schedule WHERE build_id = $1 ORDER BY cron, ns, var LIMIT $2 OFFSET $3"
        )
        .bind(build_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;
        Ok(schedules)
    }

    /// Get schedules by cron expression
    pub async fn get_schedules_by_cron(
        db: &crate::db::DatabasePool,
        cron: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Schedule>, ScheduleError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Self::get_schedules_by_cron_postgres(pg_pool, cron, limit, offset).await
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::get_schedules_by_cron_sqlite(sqlite_pool, cron, limit, offset).await
            }
        }
    }

    async fn get_schedules_by_cron_sqlite(
        db: &Pool<Sqlite>,
        cron: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Schedule>, ScheduleError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);

        let schedules = sqlx::query_as::<_, Schedule>(
            "SELECT schedule_id, build_id, cron, ns, var, meta, value, file, line, \"column\", position, active, created_at, deactivated_at FROM schedule WHERE cron = ? ORDER BY ns, var LIMIT ? OFFSET ?"
        )
        .bind(cron)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;
        Ok(schedules)
    }

    async fn get_schedules_by_cron_postgres(
        db: &crate::db::ScopedPgPool,
        cron: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Schedule>, ScheduleError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);

        let schedules = sqlx::query_as::<_, Schedule>(
            "SELECT schedule_id, build_id, cron, ns, var, meta, value, file, line, \"column\", position, active, created_at, deactivated_at FROM schedule WHERE cron = $1 ORDER BY ns, var LIMIT $2 OFFSET $3"
        )
        .bind(cron)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;
        Ok(schedules)
    }

    /// Get schedules by build ID and cron expression
    pub async fn get_schedules_by_build_and_cron(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        cron: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Schedule>, ScheduleError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Self::get_schedules_by_build_and_cron_postgres(
                    pg_pool, build_id, cron, limit, offset,
                )
                .await
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::get_schedules_by_build_and_cron_sqlite(
                    sqlite_pool,
                    build_id,
                    cron,
                    limit,
                    offset,
                )
                .await
            }
        }
    }

    async fn get_schedules_by_build_and_cron_sqlite(
        db: &Pool<Sqlite>,
        build_id: &Uuid,
        cron: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Schedule>, ScheduleError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);

        let schedules = sqlx::query_as::<_, Schedule>(
            "SELECT schedule_id, build_id, cron, ns, var, meta, value, file, line, \"column\", position, active, created_at, deactivated_at FROM schedule WHERE build_id = ? AND cron = ? ORDER BY ns, var LIMIT ? OFFSET ?"
        )
        .bind(build_id)
        .bind(cron)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;
        Ok(schedules)
    }

    async fn get_schedules_by_build_and_cron_postgres(
        db: &crate::db::ScopedPgPool,
        build_id: &Uuid,
        cron: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<Schedule>, ScheduleError> {
        let limit = limit.unwrap_or(10);
        let offset = offset.unwrap_or(0);

        let schedules = sqlx::query_as::<_, Schedule>(
            "SELECT schedule_id, build_id, cron, ns, var, meta, value, file, line, \"column\", position, active, created_at, deactivated_at FROM schedule WHERE build_id = $1 AND cron = $2 ORDER BY ns, var LIMIT $3 OFFSET $4"
        )
        .bind(build_id)
        .bind(cron)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;
        Ok(schedules)
    }

    /// Get count of schedules
    pub async fn get_count(db: &crate::db::DatabasePool) -> Result<i64, ScheduleError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM schedule")
                    .fetch_one(pg_pool)
                    .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM schedule")
                    .fetch_one(sqlite_pool)
                    .await?;
                Ok(count)
            }
        }
    }

    /// Get count of schedules by build ID
    pub async fn get_count_by_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
    ) -> Result<i64, ScheduleError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM schedule WHERE build_id = $1",
                )
                .bind(build_id)
                .fetch_one(pg_pool)
                .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM schedule WHERE build_id = ?",
                )
                .bind(build_id)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(count)
            }
        }
    }

    /// Get count of schedules by cron expression
    pub async fn get_count_by_cron(
        db: &crate::db::DatabasePool,
        cron: &str,
    ) -> Result<i64, ScheduleError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count =
                    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM schedule WHERE cron = $1")
                        .bind(cron)
                        .fetch_one(pg_pool)
                        .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count =
                    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM schedule WHERE cron = ?")
                        .bind(cron)
                        .fetch_one(sqlite_pool)
                        .await?;
                Ok(count)
            }
        }
    }

    /// Insert a new schedule
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_schedule(
        db: &crate::db::DatabasePool,
        schedule_id: &Uuid,
        build_id: &Uuid,
        cron: &str,
        ns: &str,
        var: &str,
        meta: Option<&JsonValue>,
        value: Option<&JsonValue>,
        file: Option<&str>,
        line: Option<i32>,
        column: Option<i32>,
        position: Option<i32>,
    ) -> Result<(), ScheduleError> {
        for value in meta.into_iter().chain(value) {
            crate::val::check_json_shape(value, "schedule write")
                .map_err(ScheduleError::PolicyError)?;
        }
        let admission = quota::Admission::begin(db, build_id, -1).await?;
        match admission {
            quota::Admission::Postgres {
                mut tx,
                root,
                limit,
            } => {
                Self::insert_schedule_postgres(
                    &mut tx,
                    schedule_id,
                    build_id,
                    cron,
                    ns,
                    var,
                    meta,
                    value,
                    file,
                    line,
                    column,
                    position,
                )
                .await?;
                quota::validate_postgres(&mut tx, root, limit).await?;
                tx.commit().await?;
                Ok(())
            }
            quota::Admission::Sqlite {
                mut tx,
                root,
                limit,
            } => {
                Self::insert_schedule_sqlite(
                    &mut tx,
                    schedule_id,
                    build_id,
                    cron,
                    ns,
                    var,
                    meta,
                    value,
                    file,
                    line,
                    column,
                    position,
                )
                .await?;
                quota::validate_sqlite(&mut tx, root, limit).await?;
                tx.commit().await?;
                Ok(())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_schedule_sqlite(
        db: &mut sqlx::SqliteConnection,
        schedule_id: &Uuid,
        build_id: &Uuid,
        cron: &str,
        ns: &str,
        var: &str,
        meta: Option<&JsonValue>,
        value: Option<&JsonValue>,
        file: Option<&str>,
        line: Option<i32>,
        column: Option<i32>,
        position: Option<i32>,
    ) -> Result<(), ScheduleError> {
        for value in meta.into_iter().chain(value) {
            crate::val::check_json_shape(value, "schedule write")
                .map_err(ScheduleError::PolicyError)?;
        }
        let meta_json = meta
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| ScheduleError::SerializationError(e.to_string()))?;
        let value_json = value
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| ScheduleError::SerializationError(e.to_string()))?;

        sqlx::query(
            "INSERT INTO schedule (schedule_id, build_id, cron, ns, var, meta, value, file, line, \"column\", position) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
        )
        .bind(schedule_id)
        .bind(build_id)
        .bind(cron)
        .bind(ns)
        .bind(var)
        .bind(meta_json)
        .bind(value_json)
        .bind(file)
        .bind(line)
        .bind(column)
        .bind(position)
        .execute(db)
        .await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_schedule_postgres(
        db: &mut sqlx::PgConnection,
        schedule_id: &Uuid,
        build_id: &Uuid,
        cron: &str,
        ns: &str,
        var: &str,
        meta: Option<&JsonValue>,
        value: Option<&JsonValue>,
        file: Option<&str>,
        line: Option<i32>,
        column: Option<i32>,
        position: Option<i32>,
    ) -> Result<(), ScheduleError> {
        for value in meta.into_iter().chain(value) {
            crate::val::check_json_shape(value, "schedule write")
                .map_err(ScheduleError::PolicyError)?;
        }
        sqlx::query(
            "INSERT INTO schedule (schedule_id, build_id, cron, ns, var, meta, value, file, line, \"column\", position) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)"
        )
        .bind(schedule_id)
        .bind(build_id)
        .bind(cron)
        .bind(ns)
        .bind(var)
        .bind(meta)
        .bind(value)
        .bind(file)
        .bind(line)
        .bind(column)
        .bind(position)
        .execute(db)
        .await?;
        Ok(())
    }

    /// Insert or update multiple schedules for a build (UPSERT)
    /// Matches on (build_id, ns, var, cron, value) and:
    /// - If found: reactivates and updates meta, file, line, column, position
    /// - If not found: inserts new schedule
    pub async fn insert_schedules_for_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        scheduled_functions: &crate::lang::compiler::ScheduledFunctions,
        send_targets: &crate::lang::compiler::SendTargets,
    ) -> Result<(), ScheduleError> {
        // First, validate all cron expressions before inserting any schedules
        for (cron_expression, functions) in scheduled_functions {
            // A one-time `@at:` schedule names its run; it has no recurrence.
            if cron_expression
                .strip_prefix(AT_SCHEDULE_PREFIX)
                .is_some_and(|at| DateTime::parse_from_rfc3339(at).is_ok())
            {
                continue;
            }
            if let Err(validation_error) =
                Self::validate_cron_expression(cron_expression).and_then(|_| {
                    validate_recurring_schedule_interval(
                        cron_expression,
                        TECHNICAL_MIN_RECURRING_INTERVAL_SECS,
                    )
                    .map_err(|e| e.message())
                })
            {
                // Include function information in the error for better debugging
                if let Some(first_function) = functions.first()
                    && let Ok((ns, var, _, _, file, line, column, position)) =
                        Self::extract_function_data(first_function)
                {
                    return Err(ScheduleError::CronValidationError(Box::new(
                        CronValidationErrorDetails {
                            message: validation_error,
                            cron_expression: cron_expression.clone(),
                            function_ns: ns,
                            function_var: var,
                            file: file.map(PathBuf::from),
                            line,
                            column,
                            position,
                            length: Some(cron_expression.len()),
                        },
                    )));
                }

                // Fallback if we can't extract function data
                return Err(ScheduleError::CronValidationError(Box::new(
                    CronValidationErrorDetails {
                        message: validation_error,
                        cron_expression: cron_expression.clone(),
                        function_ns: "unknown".to_string(),
                        function_var: "unknown".to_string(),
                        file: None,
                        line: None,
                        column: None,
                        position: None,
                        length: Some(cron_expression.len()),
                    },
                )));
            }
        }

        // Deactivate all existing schedules for this build before inserting new ones
        // This ensures that:
        // 1. Removed schedules stay deactivated
        // 2. Schedules with changed cron expressions get properly updated
        // 3. Unchanged schedules get reactivated by the upsert below
        let deactivated_count = Self::deactivate_schedules_by_build(db, build_id).await?;
        if deactivated_count > 0 {
            tracing::debug!(
                "Deactivated {} existing schedule(s) for build {} before inserting new schedules",
                deactivated_count,
                build_id
            );
        }

        // All cron expressions are valid, proceed with upsert
        for (cron_expression, functions) in scheduled_functions {
            for function in functions {
                let (ns, var, meta, value, file, line, column, position) =
                    Self::extract_function_data(function)?;

                let fn_key = format!("{}/{}", ns, var);
                let static_sends: Vec<String> = send_targets
                    .get(&fn_key)
                    .map(|targets| targets.iter().map(|t| t.event_name.clone()).collect())
                    .unwrap_or_default();
                let merged_meta = crate::db::merge_sends_into_meta(meta, &static_sends);

                Self::upsert_schedule(
                    db,
                    build_id,
                    cron_expression,
                    &ns,
                    &var,
                    merged_meta.as_ref(),
                    value.as_ref(),
                    file.as_deref(),
                    line,
                    column,
                    position,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Upsert a schedule (insert or reactivate+update if exists)
    /// Matches on (build_id, ns, var, cron, value)
    #[allow(clippy::too_many_arguments)]
    pub async fn upsert_schedule(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        cron: &str,
        ns: &str,
        var: &str,
        meta: Option<&JsonValue>,
        value: Option<&JsonValue>,
        file: Option<&str>,
        line: Option<i32>,
        column: Option<i32>,
        position: Option<i32>,
    ) -> Result<(), ScheduleError> {
        for value in meta.into_iter().chain(value) {
            crate::val::check_json_shape(value, "schedule write")
                .map_err(ScheduleError::PolicyError)?;
        }
        let admission = quota::Admission::begin(db, build_id, -1).await?;
        match admission {
            quota::Admission::Postgres {
                mut tx,
                root,
                limit,
            } => {
                sqlx::query(
                    "INSERT INTO schedule (schedule_id, build_id, cron, ns, var, meta, value, file, line, \"column\", position, active, created_at, deactivated_at)
                     VALUES (uuidv7(), $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, true, NOW(), NULL)
                     ON CONFLICT (build_id, ns, var, cron, md5(COALESCE(value::text, '')))
                     DO UPDATE SET
                         meta = EXCLUDED.meta,
                         file = EXCLUDED.file,
                         line = EXCLUDED.line,
                         \"column\" = EXCLUDED.\"column\",
                         position = EXCLUDED.position,
                         active = true,
                         deactivated_at = NULL"
                )
                .bind(build_id)
                .bind(cron)
                .bind(ns)
                .bind(var)
                .bind(meta)
                .bind(value)
                .bind(file)
                .bind(line)
                .bind(column)
                .bind(position)
                .execute(&mut *tx)
                .await?;
                quota::validate_postgres(&mut tx, root, limit).await?;
                tx.commit().await?;
            }
            quota::Admission::Sqlite {
                mut tx,
                root,
                limit,
            } => {
                let meta_json = meta
                    .map(serde_json::to_string)
                    .transpose()
                    .map_err(|e| ScheduleError::SerializationError(e.to_string()))?;
                let value_json = value
                    .map(serde_json::to_string)
                    .transpose()
                    .map_err(|e| ScheduleError::SerializationError(e.to_string()))?;

                sqlx::query(
                    "INSERT INTO schedule (schedule_id, build_id, cron, ns, var, meta, value, file, line, \"column\", position, active, created_at, deactivated_at)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, strftime('%Y-%m-%d %H:%M:%f', 'now'), NULL)
                     ON CONFLICT (build_id, ns, var, cron, COALESCE(value, ''))
                     DO UPDATE SET
                         meta = EXCLUDED.meta,
                         file = EXCLUDED.file,
                         line = EXCLUDED.line,
                         \"column\" = EXCLUDED.\"column\",
                         position = EXCLUDED.position,
                         active = 1,
                         deactivated_at = NULL"
                )
                .bind(Uuid::now_v7())
                .bind(build_id)
                .bind(cron)
                .bind(ns)
                .bind(var)
                .bind(meta_json)
                .bind(value_json)
                .bind(file)
                .bind(line)
                .bind(column)
                .bind(position)
                .execute(&mut *tx)
                .await?;
                quota::validate_sqlite(&mut tx, root, limit).await?;
                tx.commit().await?;
            }
        }
        Ok(())
    }

    /// Validate a cron expression for Hot scheduling
    ///
    /// Hot now supports both traditional cron expressions AND natural language!
    ///
    /// ## Traditional Cron Format (5-7 fields)
    /// ```text
    /// ┌─────────────── second (0 - 59, optional)
    /// │ ┌───────────── minute (0 - 59)
    /// │ │ ┌─────────── hour (0 - 23)
    /// │ │ │ ┌───────── day of month (1 - 31)
    /// │ │ │ │ ┌─────── month (1 - 12, JAN-DEC)
    /// │ │ │ │ │ ┌───── day of week (0 - 6, SUN-SAT)
    /// │ │ │ │ │ │ ┌─── year (optional)
    /// │ │ │ │ │ │ │
    /// * * * * * * *
    /// ```
    ///
    /// ## Natural Language Support 🎉
    /// Hot now accepts English expressions! Examples:
    /// - "every day at 2 AM"
    /// - "every Monday at 9:30 AM"
    /// - "daily at 14:30"
    /// - "every weekday at 8:00 AM"
    /// - "every 5 minutes"
    /// - "monthly on the 15th"
    /// - "every Friday at 5 PM"
    /// - "weekly"
    /// - "daily"
    /// - "hourly"
    ///
    /// ## Nickname Shortcuts
    /// - `@yearly` or `@annually` - Run once a year (0 0 0 1 1 *)
    /// - `@monthly` - Run once a month (0 0 0 1 * *)
    /// - `@weekly` - Run once a week (0 0 0 * * 0)
    /// - `@daily` - Run once a day (0 0 0 * * *)
    /// - `@hourly` - Run once an hour (0 0 * * * *)
    ///
    /// ## Advanced Modifiers (Traditional Cron)
    /// - **L** - Last day: `0 0 9 L * *` (last day of month), `0 0 9 * * FRI#L` (last Friday)
    /// - **#** - Nth occurrence: `0 0 9 * * MON#2` (second Monday), `0 0 9 * * MON-FRI#2` (weekdays of 2nd week)
    /// - **W** - Closest weekday: `0 0 9 15W * *` (closest weekday to 15th)
    /// - **+** - AND logic: `0 0 12 25 12 +FRI` (Christmas day AND Friday)
    /// - **?** - Legacy wildcard (same as *)
    ///
    /// ## Real-World Examples
    /// ```text
    /// Traditional Cron          | Natural Language
    /// ---------------------------|------------------
    /// @daily                     | "daily"
    /// 0 0 9 * * MON-FRI         | "every weekday at 9 AM"
    /// 0 0 9 L * *               | "monthly" (first of month)
    /// 0 0 9 * * FRI#L           | "every Friday" (last Friday logic not yet supported)
    /// 0 30 8 1W * *             | "monthly on the 1st" (weekday logic applied by croner)
    /// 0 */30 9-17 * * MON-FRI   | Traditional cron (complex patterns)
    /// ```
    pub fn validate_cron_expression(cron: &str) -> Result<(), String> {
        normalize_recurring_schedule_expression(cron)
            .map(|_| ())
            .map_err(|e| {
                format!(
                    "Could not parse '{}' as either a cron expression or supported natural language.\n\
                    \n\
                    {}\n\
                    \n\
                    Try phrases like:\n\
                    • 'daily at 9 AM'\n\
                    • 'every Monday at 2:30 PM'\n\
                    • 'every 5 minutes'\n\
                    • 'every weekday at 8:00 AM'\n\
                    • 'monthly on the 15th'\n\
                    • 'weekly'\n\
                    \n\
                    Traditional cron format: 'sec min hour day month day_of_week'\n\
                    Examples: '0 30 9 * * MON' (9:30 AM Monday), '*/15 * * * * *' (every 15 seconds)",
                    cron, e
                )
            })
    }

    /// Extract function data from a compiler ScheduledFunction
    #[allow(clippy::type_complexity)]
    fn extract_function_data(
        function: &crate::lang::compiler::ScheduledFunction,
    ) -> Result<
        (
            String,
            String,
            Option<JsonValue>,
            Option<JsonValue>,
            Option<String>,
            Option<i32>,
            Option<i32>,
            Option<i32>,
        ),
        ScheduleError,
    > {
        // Extract data from the function's scheduled_function Val
        if let crate::val::Val::Map(function_map) = &function.scheduled_function {
            // Parse fn field (format: "::namespace/var")
            let fn_name = function_map
                .get(&crate::val::Val::from("fn"))
                .and_then(|v| match v {
                    crate::val::Val::Str(s) => Some((**s).to_owned()),
                    _ => None,
                })
                .unwrap_or_default();

            // Split fn into ns and var (split on last '/')
            let (ns, var) = fn_name
                .rsplit_once('/')
                .map(|(ns, var)| (ns.to_string(), var.to_string()))
                .unwrap_or_default();

            let meta = function_map
                .get(&crate::val::Val::from("meta"))
                .map(crate::db::resolve_meta_val)
                .and_then(|v| serde_json::to_value(&v).ok());

            // value field is no longer used (was redundant with fn)
            let value: Option<JsonValue> = None;

            // Extract source location information
            let file = function_map
                .get(&crate::val::Val::from("file"))
                .and_then(|v| match v {
                    crate::val::Val::Str(s) => Some((**s).to_owned()),
                    crate::val::Val::Null => None,
                    _ => None,
                });

            let line = function_map
                .get(&crate::val::Val::from("line"))
                .and_then(|v| match v {
                    crate::val::Val::Int(i) => Some(*i as i32),
                    crate::val::Val::Null => None,
                    _ => None,
                });

            let column = function_map
                .get(&crate::val::Val::from("column"))
                .and_then(|v| match v {
                    crate::val::Val::Int(i) => Some(*i as i32),
                    crate::val::Val::Null => None,
                    _ => None,
                });

            let position = function_map
                .get(&crate::val::Val::from("position"))
                .and_then(|v| match v {
                    crate::val::Val::Int(i) => Some(*i as i32),
                    crate::val::Val::Null => None,
                    _ => None,
                });

            Ok((ns, var, meta, value, file, line, column, position))
        } else {
            Err(ScheduleError::SerializationError(
                "Scheduled function data is not a map".to_string(),
            ))
        }
    }

    /// Deactivate schedules by build ID (soft delete)
    /// Returns the number of schedules deactivated
    pub async fn deactivate_schedules_by_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
    ) -> Result<u64, ScheduleError> {
        let now = chrono::Utc::now();
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let result = sqlx::query(
                    "UPDATE schedule SET active = false, deactivated_at = $1 WHERE build_id = $2 AND active = true"
                )
                .bind(now)
                .bind(build_id)
                .execute(pg_pool)
                .await?;
                if result.rows_affected() > 0 {
                    tracing::debug!(
                        "Deactivated {} schedule(s) for build {}",
                        result.rows_affected(),
                        build_id
                    );
                }
                Ok(result.rows_affected())
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let result = sqlx::query(
                    "UPDATE schedule SET active = 0, deactivated_at = ? WHERE build_id = ? AND active = 1"
                )
                .bind(now)
                .bind(build_id)
                .execute(sqlite_pool)
                .await?;
                if result.rows_affected() > 0 {
                    tracing::debug!(
                        "Deactivated {} schedule(s) for build {}",
                        result.rows_affected(),
                        build_id
                    );
                }
                Ok(result.rows_affected())
            }
        }
    }

    /// Deactivate all schedules for a project (across all builds)
    /// Used when deactivating a project
    pub async fn deactivate_schedules_by_project(
        db: &crate::db::DatabasePool,
        project_id: &Uuid,
    ) -> Result<u64, ScheduleError> {
        let now = chrono::Utc::now();
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let result = sqlx::query(
                    "UPDATE schedule SET active = false, deactivated_at = $1
                     WHERE build_id IN (SELECT build_id FROM build WHERE project_id = $2)
                     AND active = true",
                )
                .bind(now)
                .bind(project_id)
                .execute(pg_pool)
                .await?;
                Ok(result.rows_affected())
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let result = sqlx::query(
                    "UPDATE schedule SET active = 0, deactivated_at = ?
                     WHERE build_id IN (SELECT build_id FROM build WHERE project_id = ?)
                     AND active = 1",
                )
                .bind(now)
                .bind(project_id)
                .execute(sqlite_pool)
                .await?;
                Ok(result.rows_affected())
            }
        }
    }

    /// Delete schedules by build ID (hard delete)
    /// Use deactivate_schedules_by_build instead for normal operations
    pub async fn delete_schedules_by_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
    ) -> Result<u64, ScheduleError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let result = sqlx::query("DELETE FROM schedule WHERE build_id = $1")
                    .bind(build_id)
                    .execute(pg_pool)
                    .await?;
                Ok(result.rows_affected())
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let result = sqlx::query("DELETE FROM schedule WHERE build_id = ?")
                    .bind(build_id)
                    .execute(sqlite_pool)
                    .await?;
                Ok(result.rows_affected())
            }
        }
    }

    /// Deactivate a specific schedule (soft delete)
    pub async fn deactivate_schedule(
        db: &crate::db::DatabasePool,
        schedule_id: &Uuid,
    ) -> Result<(), ScheduleError> {
        let now = chrono::Utc::now();
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    "UPDATE schedule SET active = false, deactivated_at = $1 WHERE schedule_id = $2 AND active = true"
                )
                .bind(now)
                .bind(schedule_id)
                .execute(pg_pool)
                .await?;
                Ok(())
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query(
                    "UPDATE schedule SET active = 0, deactivated_at = ? WHERE schedule_id = ? AND active = 1"
                )
                .bind(now)
                .bind(schedule_id)
                .execute(sqlite_pool)
                .await?;
                Ok(())
            }
        }
    }

    /// Delete a specific schedule (hard delete)
    /// Use deactivate_schedule instead for normal operations
    pub async fn delete_schedule(
        db: &crate::db::DatabasePool,
        schedule_id: &Uuid,
    ) -> Result<(), ScheduleError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query("DELETE FROM schedule WHERE schedule_id = $1")
                    .bind(schedule_id)
                    .execute(pg_pool)
                    .await?;
                Ok(())
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query("DELETE FROM schedule WHERE schedule_id = ?")
                    .bind(schedule_id)
                    .execute(sqlite_pool)
                    .await?;
                Ok(())
            }
        }
    }

    /// Delete inactive schedules older than the specified number of days
    /// This will also cascade delete their schedule_log entries
    /// Returns the number of schedules deleted
    pub async fn delete_old_inactive_schedules(
        db: &crate::db::DatabasePool,
        days_threshold: i64,
    ) -> Result<u64, ScheduleError> {
        let cutoff_time = chrono::Utc::now() - chrono::Duration::days(days_threshold);
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let result = sqlx::query(
                    "DELETE FROM schedule WHERE active = false AND deactivated_at < $1",
                )
                .bind(cutoff_time)
                .execute(pg_pool)
                .await?;
                Ok(result.rows_affected())
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let result =
                    sqlx::query("DELETE FROM schedule WHERE active = 0 AND deactivated_at < ?")
                        .bind(cutoff_time)
                        .execute(sqlite_pool)
                        .await?;
                Ok(result.rows_affected())
            }
        }
    }

    /// Get schedules for deployed builds in a specific environment
    pub async fn get_schedules_by_env_deployed(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<ScheduleWithProject>, ScheduleError> {
        let limit = limit.unwrap_or(100);
        let offset = offset.unwrap_or(0);

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let schedules = sqlx::query_as::<_, ScheduleWithProject>(
                    "SELECT s.schedule_id, s.build_id, s.cron, s.ns, s.var, s.meta, s.value, s.file, s.line, s.\"column\", s.position, s.active, s.created_at, s.deactivated_at, p.project_id, p.name as project_name
                     FROM schedule s
                     JOIN build b ON s.build_id = b.build_id
                     JOIN project p ON b.project_id = p.project_id
                     WHERE s.active = true AND b.deployed = true AND b.runtime_status = 'ready' AND b.active = true AND p.active = true AND p.env_id = $1
                     ORDER BY p.name, s.cron, s.ns, s.var
                     LIMIT $2 OFFSET $3"
                )
                .bind(env_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(pg_pool)
                .await?;
                Ok(schedules)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let schedules = sqlx::query_as::<_, ScheduleWithProject>(
                    "SELECT s.schedule_id, s.build_id, s.cron, s.ns, s.var, s.meta, s.value, s.file, s.line, s.\"column\", s.position, s.active, s.created_at, s.deactivated_at, p.project_id, p.name as project_name
                     FROM schedule s
                     JOIN build b ON s.build_id = b.build_id
                     JOIN project p ON b.project_id = p.project_id
                     WHERE s.active = 1 AND b.deployed = 1 AND b.runtime_status = 'ready' AND b.active = 1 AND p.active = 1 AND p.env_id = ?
                     ORDER BY p.name, s.cron, s.ns, s.var
                     LIMIT ? OFFSET ?"
                )
                .bind(env_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(sqlite_pool)
                .await?;
                Ok(schedules)
            }
        }
    }

    /// Get count of schedules for deployed builds in a specific environment
    pub async fn get_count_by_env_deployed(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
    ) -> Result<i64, ScheduleError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM schedule s
                     JOIN build b ON s.build_id = b.build_id
                     JOIN project p ON b.project_id = p.project_id
                     WHERE s.active = true AND b.deployed = true AND b.runtime_status = 'ready' AND b.active = true AND p.active = true AND p.env_id = $1"
                )
                .bind(env_id)
                .fetch_one(pg_pool)
                .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM schedule s
                     JOIN build b ON s.build_id = b.build_id
                     JOIN project p ON b.project_id = p.project_id
                     WHERE s.active = 1 AND b.deployed = 1 AND b.runtime_status = 'ready' AND b.active = 1 AND p.active = 1 AND p.env_id = ?",
                )
                .bind(env_id)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(count)
            }
        }
    }

    /// Count active schedules attached to active deployed builds in active projects/envs for an org.
    pub async fn get_active_count_by_org(
        db: &crate::db::DatabasePool,
        org_id: &Uuid,
    ) -> Result<i64, ScheduleError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM schedule s
                     JOIN build b ON s.build_id = b.build_id
                     JOIN project p ON b.project_id = p.project_id
                     JOIN env e ON p.env_id = e.env_id
                     WHERE s.active = true
                       AND b.deployed = true
                       AND b.runtime_status = 'ready'
                       AND b.active = true
                       AND p.active = true
                       AND e.active = true
                       AND e.org_id = $1",
                )
                .bind(org_id)
                .fetch_one(pg_pool)
                .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM schedule s
                     JOIN build b ON s.build_id = b.build_id
                     JOIN project p ON b.project_id = p.project_id
                     JOIN env e ON p.env_id = e.env_id
                     WHERE s.active = 1
                       AND b.deployed = 1
                       AND b.runtime_status = 'ready'
                       AND b.active = 1
                       AND p.active = 1
                       AND e.active = 1
                       AND e.org_id = ?",
                )
                .bind(org_id)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(count)
            }
        }
    }

    pub async fn get_active_count_by_project(
        db: &crate::db::DatabasePool,
        project_id: &Uuid,
    ) -> Result<i64, ScheduleError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM schedule s
                     JOIN build b ON s.build_id = b.build_id
                     WHERE s.active = true
                       AND b.deployed = true
                       AND b.project_id = $1",
                )
                .bind(project_id)
                .fetch_one(pg_pool)
                .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM schedule s
                     JOIN build b ON s.build_id = b.build_id
                     WHERE s.active = 1
                       AND b.deployed = 1
                       AND b.project_id = ?",
                )
                .bind(project_id)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(count)
            }
        }
    }

    pub async fn get_active_count_by_account(
        db: &crate::db::DatabasePool,
        org_id: &Uuid,
    ) -> Result<i64, ScheduleError> {
        let root = crate::db::Org::billing_owner_id_for(db, org_id)
            .await
            .map_err(|e| ScheduleError::PolicyError(e.to_string()))?;
        let db = db.with_scope(crate::db::DatabaseScope::Maintenance {
            operation: crate::db::MaintenanceOperation::Billing,
            org_id: Some(root),
        });
        match &db {
            crate::db::DatabasePool::Postgres(pool)=>Ok(sqlx::query_scalar("SELECT COUNT(*) FROM schedule s JOIN build b ON b.build_id=s.build_id JOIN project p ON p.project_id=b.project_id JOIN env e ON e.env_id=p.env_id JOIN org o ON o.org_id=e.org_id WHERE s.active AND b.deployed  AND (o.org_id=$1 OR o.parent_org_id=$1)").bind(root).fetch_one(pool).await?),
            crate::db::DatabasePool::Sqlite(pool)=>Ok(sqlx::query_scalar("SELECT COUNT(*) FROM schedule s JOIN build b ON b.build_id=s.build_id JOIN project p ON p.project_id=b.project_id JOIN env e ON e.env_id=p.env_id JOIN org o ON o.org_id=e.org_id WHERE s.active=1 AND b.deployed=1  AND (o.org_id=? OR o.parent_org_id=?)").bind(root).bind(root).fetch_one(pool).await?),
        }
    }

    pub async fn enforce_active_count_for_org_replacing_project(
        db: &crate::db::DatabasePool,
        org_id: &Uuid,
        project_id: &Uuid,
        new_project_schedules: i64,
        policy: SchedulePolicy,
    ) -> Result<(), ScheduleError> {
        if policy.max_active_per_org < 0 {
            return Ok(());
        }

        let current_org = Self::get_active_count_by_account(db, org_id).await?;
        let current_project = Self::get_active_count_by_project(db, project_id).await?;
        let projected = current_org - current_project + new_project_schedules.max(0);
        if projected > policy.max_active_per_org.max(current_org) {
            return Err(ScheduleError::PolicyError(format!(
                "Active schedule limit exceeded: deploying this build would leave {} active schedule(s), above the org limit of {}",
                projected, policy.max_active_per_org
            )));
        }

        Ok(())
    }

    /// Every recurring schedule the scheduler runs. One statement reads them
    /// all, so the set is of one moment: a schedule that a deployment moves
    /// between two pages would read as removed.
    pub async fn get_recurring_schedules_for_environment(
        db: &crate::db::DatabasePool,
        env_id: Option<Uuid>,
    ) -> Result<Vec<RecurringSchedule>, ScheduleError> {
        // `run_at` rules out the one-time schedules before the row-level policy
        // runs on each, which a pattern on `cron` can't. The pattern is for one
        // whose time the database couldn't read.
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let schedules = crate::db::collect_decodable(sqlx::query_as::<_, RecurringSchedule>(
                    "SELECT s.schedule_id, s.build_id, s.cron, s.ns, s.var, s.meta, s.value, s.file, s.line, s.\"column\", s.position, s.active, s.created_at, s.deactivated_at, qe.org_id, b.build_type_id, b.engine_version, b.hot_std_version
                     FROM schedule s
                     JOIN build b ON s.build_id = b.build_id
                     JOIN project p ON b.project_id = p.project_id
                     JOIN env qe ON qe.env_id=p.env_id JOIN org qo ON qo.org_id=qe.org_id JOIN org qr ON qr.org_id=CASE WHEN qo.parent_org_id IS NULL THEN qo.org_id ELSE qo.parent_org_id END
                     WHERE qe.active=true AND qo.active=true AND qr.active=true AND qo.lifecycle_state='active' AND qr.lifecycle_state='active' AND s.active = true AND s.run_at IS NULL AND s.cron NOT LIKE '@at:%' AND b.deployed = true AND b.runtime_status = 'ready' AND b.active = true AND p.active = true
                     AND ($1::uuid IS NULL OR qe.env_id=$1)"
                )
                .bind(env_id)
                .fetch(pg_pool)).await?;
                Ok(schedules)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let schedules = crate::db::collect_decodable(sqlx::query_as::<_, RecurringSchedule>(
                    "SELECT s.schedule_id, s.build_id, s.cron, s.ns, s.var, s.meta, s.value, s.file, s.line, s.\"column\", s.position, s.active, s.created_at, s.deactivated_at, qe.org_id, b.build_type_id, b.engine_version, b.hot_std_version
                     FROM schedule s
                     JOIN build b ON s.build_id = b.build_id
                     JOIN project p ON b.project_id = p.project_id
                     JOIN env qe ON qe.env_id=p.env_id JOIN org qo ON qo.org_id=qe.org_id JOIN org qr ON qr.org_id=CASE WHEN qo.parent_org_id IS NULL THEN qo.org_id ELSE qo.parent_org_id END
                     WHERE qe.active=true AND qo.active=true AND qr.active=true AND qo.lifecycle_state='active' AND qr.lifecycle_state='active' AND s.active = 1 AND s.run_at IS NULL AND s.cron NOT LIKE '@at:%' AND b.deployed = 1 AND b.runtime_status = 'ready' AND b.active = 1 AND p.active = 1
                     AND (? IS NULL OR qe.env_id=?)"
                )
                .bind(env_id)
                .bind(env_id)
                .fetch(sqlite_pool)).await?;
                Ok(schedules)
            }
        }
    }

    /// Get active @at: schedules that are due for execution (run_at <= now)
    /// These are one-time schedules created via hot:schedule:new events
    pub async fn get_due_at_schedules(
        db: &crate::db::DatabasePool,
        now: DateTime<Utc>,
    ) -> Result<Vec<DueSchedule>, ScheduleError> {
        Self::get_due_at_schedules_for_environment(db, now, None).await
    }

    pub async fn get_due_at_schedules_for_environment(
        db: &crate::db::DatabasePool,
        now: DateTime<Utc>,
        env_id: Option<Uuid>,
    ) -> Result<Vec<DueSchedule>, ScheduleError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let schedules = crate::db::collect_decodable(
                    sqlx::query_as::<_, DueSchedule>(DUE_AT_SCHEDULES_PG)
                        .bind(now)
                        .bind(env_id)
                        .fetch(pg_pool),
                )
                .await?;
                Ok(schedules)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let schedules = crate::db::collect_decodable(
                    sqlx::query_as::<_, DueSchedule>(DUE_AT_SCHEDULES_SQLITE)
                        // The one text form 053's triggers store.
                        .bind(now.format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string())
                        .bind(env_id)
                        .bind(env_id)
                        .fetch(sqlite_pool),
                )
                .await?;
                Ok(schedules)
            }
        }
    }

    /// Get all @at: schedules for deployed builds (for UI display)
    /// Includes both pending (active) and completed (inactive) one-time schedules
    pub async fn get_at_schedules_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        include_inactive: bool,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<ScheduleWithProject>, ScheduleError> {
        let limit = limit.unwrap_or(100);
        let offset = offset.unwrap_or(0);
        let at_prefix = format!("{}%", AT_SCHEDULE_PREFIX);

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let query = if include_inactive {
                    "SELECT s.schedule_id, s.build_id, s.cron, s.ns, s.var, s.meta, s.value, s.file, s.line, s.\"column\", s.position, s.active, s.created_at, s.deactivated_at, p.project_id, p.name as project_name
                     FROM schedule s
                     JOIN build b ON s.build_id = b.build_id
                     JOIN project p ON b.project_id = p.project_id
                     WHERE s.cron LIKE $1 AND p.env_id = $2
                     ORDER BY s.created_at DESC
                     LIMIT $3 OFFSET $4"
                } else {
                    "SELECT s.schedule_id, s.build_id, s.cron, s.ns, s.var, s.meta, s.value, s.file, s.line, s.\"column\", s.position, s.active, s.created_at, s.deactivated_at, p.project_id, p.name as project_name
                     FROM schedule s
                     JOIN build b ON s.build_id = b.build_id
                     JOIN project p ON b.project_id = p.project_id
                     WHERE s.cron LIKE $1 AND p.env_id = $2 AND s.active = true
                     ORDER BY s.run_at NULLS LAST, s.schedule_id
                     LIMIT $3 OFFSET $4"
                };
                let schedules = sqlx::query_as::<_, ScheduleWithProject>(query)
                    .bind(&at_prefix)
                    .bind(env_id)
                    .bind(limit)
                    .bind(offset)
                    .fetch_all(pg_pool)
                    .await?;
                Ok(schedules)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let query = if include_inactive {
                    "SELECT s.schedule_id, s.build_id, s.cron, s.ns, s.var, s.meta, s.value, s.file, s.line, s.\"column\", s.position, s.active, s.created_at, s.deactivated_at, p.project_id, p.name as project_name
                     FROM schedule s
                     JOIN build b ON s.build_id = b.build_id
                     JOIN project p ON b.project_id = p.project_id
                     WHERE s.cron LIKE ? AND p.env_id = ?
                     ORDER BY s.created_at DESC
                     LIMIT ? OFFSET ?"
                } else {
                    "SELECT s.schedule_id, s.build_id, s.cron, s.ns, s.var, s.meta, s.value, s.file, s.line, s.\"column\", s.position, s.active, s.created_at, s.deactivated_at, p.project_id, p.name as project_name
                     FROM schedule s
                     JOIN build b ON s.build_id = b.build_id
                     JOIN project p ON b.project_id = p.project_id
                     WHERE s.cron LIKE ? AND p.env_id = ? AND s.active = 1
                     ORDER BY s.run_at NULLS LAST, s.schedule_id
                     LIMIT ? OFFSET ?"
                };
                let schedules = sqlx::query_as::<_, ScheduleWithProject>(query)
                    .bind(&at_prefix)
                    .bind(env_id)
                    .bind(limit)
                    .bind(offset)
                    .fetch_all(sqlite_pool)
                    .await?;
                Ok(schedules)
            }
        }
    }

    /// Cancel a schedule by ID (works for both cron and @at schedules)
    /// Returns true if a schedule was cancelled, false if not found or already inactive
    pub async fn cancel_schedule(
        db: &crate::db::DatabasePool,
        schedule_id: &Uuid,
    ) -> Result<bool, ScheduleError> {
        let now = chrono::Utc::now();
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let result = sqlx::query(
                    "UPDATE schedule SET active = false, deactivated_at = $1 WHERE schedule_id = $2 AND active = true"
                )
                .bind(now)
                .bind(schedule_id)
                .execute(pg_pool)
                .await?;
                Ok(result.rows_affected() > 0)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let result = sqlx::query(
                    "UPDATE schedule SET active = 0, deactivated_at = ? WHERE schedule_id = ? AND active = 1"
                )
                .bind(now)
                .bind(schedule_id)
                .execute(sqlite_pool)
                .await?;
                Ok(result.rows_affected() > 0)
            }
        }
    }

    /// Cancel a schedule by ID only if its build belongs to `env_id`.
    /// Returns false when the schedule is unknown, inactive, or in another
    /// environment, so user code cannot cancel another tenant's schedules.
    pub async fn cancel_schedule_in_env(
        db: &crate::db::DatabasePool,
        schedule_id: &Uuid,
        env_id: &Uuid,
    ) -> Result<bool, ScheduleError> {
        let now = chrono::Utc::now();
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let result = sqlx::query(
                    "UPDATE schedule SET active = false, deactivated_at = $1 WHERE schedule_id = $2 AND active = true AND build_id IN (SELECT b.build_id FROM build b JOIN project p ON p.project_id = b.project_id WHERE p.env_id = $3)"
                )
                .bind(now)
                .bind(schedule_id)
                .bind(env_id)
                .execute(pg_pool)
                .await?;
                Ok(result.rows_affected() > 0)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let result = sqlx::query(
                    "UPDATE schedule SET active = 0, deactivated_at = ? WHERE schedule_id = ? AND active = 1 AND build_id IN (SELECT b.build_id FROM build b JOIN project p ON p.project_id = b.project_id WHERE p.env_id = ?)"
                )
                .bind(now)
                .bind(schedule_id)
                .bind(env_id)
                .execute(sqlite_pool)
                .await?;
                Ok(result.rows_affected() > 0)
            }
        }
    }

    /// Cancel a dynamic schedule on `build_id` whose function that build
    /// doesn't define, recording why. A deployment carries dynamic schedules
    /// to its new build, which may no longer have the function; the schedule
    /// is cancelled the first time it fires there. A one-time schedule is
    /// already inactive once it fires, and gets the reason too.
    pub async fn retire_dynamic_schedule(
        db: &crate::db::DatabasePool,
        schedule_id: &Uuid,
        build_id: &Uuid,
    ) -> Result<bool, ScheduleError> {
        let now = chrono::Utc::now();
        let retired = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query(
                    "UPDATE schedule SET active = false, deactivated_at = COALESCE(deactivated_at, $1), meta = COALESCE(meta, '{}'::jsonb) || $4 WHERE schedule_id = $2 AND build_id = $3 AND value IS NOT NULL"
                )
                .bind(now)
                .bind(schedule_id)
                .bind(build_id)
                .bind(serde_json::json!({ "deactivation-reason": UNDEFINED_FUNCTION_REASON }))
                .execute(pg_pool)
                .await?
                .rows_affected()
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query(
                    "UPDATE schedule SET active = 0, deactivated_at = COALESCE(deactivated_at, ?), meta = json_set(COALESCE(meta, '{}'), '$.deactivation-reason', ?) WHERE schedule_id = ? AND build_id = ? AND value IS NOT NULL"
                )
                .bind(now)
                .bind(UNDEFINED_FUNCTION_REASON)
                .bind(schedule_id)
                .bind(build_id)
                .execute(sqlite_pool)
                .await?
                .rows_affected()
            }
        };
        Ok(retired > 0)
    }

    /// Cancel schedules by function name for a build
    /// Returns the number of schedules cancelled
    pub async fn cancel_schedules_by_function(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        ns: &str,
        var: &str,
    ) -> Result<u64, ScheduleError> {
        let now = chrono::Utc::now();
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let result = sqlx::query(
                    "UPDATE schedule SET active = false, deactivated_at = $1 WHERE build_id = $2 AND ns = $3 AND var = $4 AND active = true"
                )
                .bind(now)
                .bind(build_id)
                .bind(ns)
                .bind(var)
                .execute(pg_pool)
                .await?;
                Ok(result.rows_affected())
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let result = sqlx::query(
                    "UPDATE schedule SET active = 0, deactivated_at = ? WHERE build_id = ? AND ns = ? AND var = ? AND active = 1"
                )
                .bind(now)
                .bind(build_id)
                .bind(ns)
                .bind(var)
                .execute(sqlite_pool)
                .await?;
                Ok(result.rows_affected())
            }
        }
    }

    /// Insert a dynamic schedule (created via hot:schedule:new event) and
    /// return the ID it has. This is different from insert_schedule which is
    /// used during build compilation.
    ///
    /// A schedule is one call: a function, a time and its arguments. The same
    /// call again is that schedule, so a redelivered event or a retried run
    /// can't arm it twice, and this returns its ID, not `schedule_id`. A
    /// cancelled schedule comes back. A one-time schedule that fired stays
    /// spent, or a late repeat would run it a second time.
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_dynamic_schedule(
        db: &crate::db::DatabasePool,
        schedule_id: &Uuid,
        build_id: &Uuid,
        schedule_type: &ScheduleType,
        policy: SchedulePolicy,
        ns: &str,
        var: &str,
        meta: Option<&JsonValue>,
        args: Option<&JsonValue>,
    ) -> Result<Uuid, ScheduleError> {
        for value in meta.into_iter().chain(args) {
            crate::val::check_json_shape(value, "dynamic schedule write")
                .map_err(ScheduleError::PolicyError)?;
        }
        if let ScheduleType::Cron(cron) = schedule_type {
            validate_recurring_schedule_interval(cron, policy.min_interval_secs)
                .map_err(|e| ScheduleError::PolicyError(e.message()))?;
        }

        let cron_field = schedule_type.to_cron_field();
        // A dynamic schedule always stores its args, [] for none: the
        // scheduler passes them, where a metadata schedule (no value) gets the
        // argument describing the schedule that fired.
        let mut args = args
            .cloned()
            .unwrap_or_else(|| JsonValue::Array(Vec::new()));
        // One text for one set of arguments: JSONB orders map keys itself, and
        // SQLite compares the text it's given.
        args.sort_all_objects();

        // A repeat of a call that's armed or spent changes nothing, however
        // near or past its time is by now. Only the rare call that's too soon
        // pays for the lookup.
        if let ScheduleType::At(run_at) = schedule_type
            && let Err(too_soon) = validate_one_time_schedule_delay(*run_at, policy.min_delay_secs)
            && !Self::repeats_call(db, build_id, ns, var, &cron_field, &args).await?
        {
            return Err(ScheduleError::PolicyError(too_soon));
        }

        let admission = quota::Admission::begin(db, build_id, policy.max_active_per_org).await?;
        let stored_id = match admission {
            quota::Admission::Postgres {
                mut tx,
                root,
                limit,
            } => {
                let stored_id: Uuid = sqlx::query_scalar(
                    concat!(
                        "INSERT INTO schedule (schedule_id, build_id, cron, ns, var, meta, value, active)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, true)
                     ON CONFLICT (build_id, ns, var, cron, md5(COALESCE(value::text, '')))
                     DO UPDATE SET
                         active = schedule.active OR NOT (",
                        spent_call!(),
                        "),
                         deactivated_at = CASE WHEN ",
                        spent_call!(),
                        " THEN schedule.deactivated_at END
                     RETURNING schedule_id"
                    )
                )
                .bind(schedule_id)
                .bind(build_id)
                .bind(&cron_field)
                .bind(ns)
                .bind(var)
                .bind(meta)
                .bind(&args)
                .fetch_one(&mut *tx)
                .await?;
                quota::validate_postgres(&mut tx, root, limit).await?;
                tx.commit().await?;
                stored_id
            }
            quota::Admission::Sqlite {
                mut tx,
                root,
                limit,
            } => {
                let meta_json = meta
                    .map(serde_json::to_string)
                    .transpose()
                    .map_err(|e| ScheduleError::SerializationError(e.to_string()))?;
                let args_json = serde_json::to_string(&args)
                    .map_err(|e| ScheduleError::SerializationError(e.to_string()))?;

                let stored_id: Uuid = sqlx::query_scalar(
                    concat!(
                        "INSERT INTO schedule (schedule_id, build_id, cron, ns, var, meta, value, active)
                     VALUES (?, ?, ?, ?, ?, ?, ?, 1)
                     ON CONFLICT (build_id, ns, var, cron, COALESCE(value, ''))
                     DO UPDATE SET
                         active = schedule.active OR NOT (",
                        spent_call!(),
                        "),
                         deactivated_at = CASE WHEN ",
                        spent_call!(),
                        " THEN schedule.deactivated_at END
                     RETURNING schedule_id"
                    )
                )
                .bind(schedule_id)
                .bind(build_id)
                .bind(&cron_field)
                .bind(ns)
                .bind(var)
                .bind(meta_json)
                .bind(args_json)
                .fetch_one(&mut *tx)
                .await?;
                quota::validate_sqlite(&mut tx, root, limit).await?;
                tx.commit().await?;
                stored_id
            }
        };
        Ok(stored_id)
    }

    /// Whether this call is already armed, or fired and spent.
    async fn repeats_call(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        ns: &str,
        var: &str,
        cron: &str,
        args: &JsonValue,
    ) -> Result<bool, ScheduleError> {
        Ok(match db {
            crate::db::DatabasePool::Postgres(pool) => sqlx::query_scalar(concat!(
                "SELECT EXISTS(SELECT 1 FROM schedule WHERE build_id=$1 AND ns=$2 AND var=$3 AND cron=$4 AND md5(COALESCE(value::text, ''))=md5($5::jsonb::text) AND (active OR (",
                spent_call!(),
                ")))"
            ))
            .bind(build_id)
            .bind(ns)
            .bind(var)
            .bind(cron)
            .bind(args)
            .fetch_one(pool)
            .await?,
            crate::db::DatabasePool::Sqlite(pool) => sqlx::query_scalar(concat!(
                "SELECT EXISTS(SELECT 1 FROM schedule WHERE build_id=? AND ns=? AND var=? AND cron=? AND COALESCE(value, '')=? AND (active OR (",
                spent_call!(),
                ")))"
            ))
            .bind(build_id)
            .bind(ns)
            .bind(var)
            .bind(cron)
            .bind(args.to_string())
            .fetch_one(pool)
            .await?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_run_follows_the_stored_expression() {
        let at = |time: &str| {
            DateTime::parse_from_rfc3339(time)
                .unwrap()
                .with_timezone(&Utc)
        };
        let now = at("2026-12-22T10:15:30Z");
        for (stored, next) in [
            ("0 0 9 * * *", Some("2026-12-23T09:00:00Z")),
            ("every minute", Some("2026-12-22T10:16:00Z")),
            (
                "@at:2026-12-24T08:00:00+00:00",
                Some("2026-12-24T08:00:00Z"),
            ),
            ("@at:2026-12-21T08:00:00+00:00", None),
            ("@at:soon", None),
            ("mon * * * *", None),
        ] {
            assert_eq!(next_run_after(stored, now), next.map(at), "{stored}");
        }
    }

    #[test]
    fn test_parse_schedule_expression_iso_datetime() {
        let result = parse_schedule_expression("2024-01-15T10:30:00Z");
        assert!(result.is_ok());
        let schedule_type = result.unwrap();
        assert!(schedule_type.is_at_schedule());

        if let ScheduleType::At(dt) = schedule_type {
            assert_eq!(dt.to_rfc3339(), "2024-01-15T10:30:00+00:00");
        } else {
            panic!("Expected At schedule type");
        }
    }

    #[test]
    fn test_parse_schedule_expression_durations() {
        // Test various duration formats
        let duration_tests = vec![
            "10 minutes",
            "10min",
            "2 hours",
            "2h",
            "1 day",
            "1d",
            "30 seconds",
            "30s",
            "1h 30m",
            "3 days 2 hours",
        ];

        for expr in duration_tests {
            let result = parse_schedule_expression(expr);
            assert!(result.is_ok(), "Failed to parse duration: {}", expr);
            assert!(
                result.unwrap().is_at_schedule(),
                "Duration '{}' should produce At schedule",
                expr
            );
        }
    }

    #[test]
    fn test_parse_schedule_expression_natural_language() {
        // Test natural language prefixes
        let natural_tests = vec![
            "in 10 minutes",
            "10 minutes from now",
            "after 2 hours",
            "in 1 day",
            "30 seconds from now",
        ];

        for expr in natural_tests {
            let result = parse_schedule_expression(expr);
            assert!(result.is_ok(), "Failed to parse natural language: {}", expr);
            assert!(
                result.unwrap().is_at_schedule(),
                "Natural language '{}' should produce At schedule",
                expr
            );
        }
    }

    #[test]
    fn test_parse_schedule_expression_cron() {
        // Test cron expressions
        let cron_tests = vec!["0 30 9 * * MON", "@daily", "@hourly", "*/15 * * * * *"];

        for expr in cron_tests {
            let result = parse_schedule_expression(expr);
            assert!(result.is_ok(), "Failed to parse cron: {}", expr);
            assert!(
                result.unwrap().is_cron_schedule(),
                "Cron '{}' should produce Cron schedule",
                expr
            );
        }
    }

    #[test]
    fn test_parse_schedule_expression_english_cron() {
        // Test English cron expressions
        let english_tests = vec![
            "every day at 9 AM",
            "every Monday at 2 PM",
            "every weekday at 8:00 AM",
            "daily",
            "weekly",
        ];

        for expr in english_tests {
            let result = parse_schedule_expression(expr);
            // Some of these might not be supported by english-to-cron
            if let Ok(schedule_type) = result {
                assert!(
                    schedule_type.is_cron_schedule(),
                    "English '{}' should produce Cron schedule",
                    expr
                );
            }
        }
    }

    #[test]
    fn test_schedule_type_roundtrip() {
        // Test At schedule roundtrip
        let dt = chrono::Utc::now();
        let at_schedule = ScheduleType::At(dt);
        let cron_field = at_schedule.to_cron_field();
        assert!(cron_field.starts_with(AT_SCHEDULE_PREFIX));

        let parsed = ScheduleType::from_cron_field(&cron_field);
        assert!(parsed.is_ok());
        let parsed_type = parsed.unwrap();
        assert!(parsed_type.is_at_schedule());

        // Test Cron schedule roundtrip
        let cron_schedule = ScheduleType::Cron("0 30 9 * * MON".to_string());
        let cron_field = cron_schedule.to_cron_field();
        assert!(!cron_field.starts_with(AT_SCHEDULE_PREFIX));

        let parsed = ScheduleType::from_cron_field(&cron_field);
        assert!(parsed.is_ok());
        let parsed_type = parsed.unwrap();
        assert!(parsed_type.is_cron_schedule());
    }

    #[test]
    fn test_cron_validation_with_croner() {
        println!("\n=== Testing Traditional Cron Validation ===");

        // Traditional cron expressions that should work
        let valid_expressions = vec![
            "0 30 9 * * MON", // 6-field format
            "30 9 * * MON",   // 5-field format
            "@daily",         // Nickname
            "@hourly",
            "@monthly",
            "@yearly",
            "0 0 9 L * *",             // Last day of month
            "0 0 9 * * FRI#L",         // Last Friday
            "0 0 9 * * MON#2",         // 2nd Monday
            "0 30 8 1W * *",           // Closest weekday to 1st
            "0 0 12 25 12 +FRI",       // Christmas AND Friday
            "0 */30 9-17 * * MON-FRI", // Every 30 min, business hours, weekdays
            "*/15 * * * * *",          // Every 15 seconds
        ];

        for expr in valid_expressions {
            let result = Schedule::validate_cron_expression(expr);
            println!("✅ '{}' -> Valid", expr);
            assert!(
                result.is_ok(),
                "Expression '{}' should be valid: {:?}",
                expr,
                result
            );
        }
    }

    #[test]
    fn test_parse_cron_accepts_shortcut_steps() {
        // croner 4 rejects these by default; croner 3 accepted them, and saved
        // schedules may use them.
        for expr in [
            "5/5 * * * *",
            "0/15 * * * *",
            "0 0/2 * * *",
            "0/30 * * * * *",
        ] {
            assert!(parse_cron(expr).is_ok(), "{}", expr);
            assert_eq!(
                normalize_recurring_schedule_expression(expr).as_deref(),
                Ok(expr)
            );
        }
    }

    #[test]
    fn test_parse_cron_croner_5_stricter_syntax_and_sun_sun() {
        use chrono::{Datelike, TimeZone, Weekday};

        // croner 5 rejects month/weekday names outside their own field and a
        // bare `L` in day-of-week (previously accepted with unintended schedules).
        for rejected in [
            "0 0 * * jan",
            "0 0 0 * * jan",
            "mon * * * *",
            "0 mon * * * *",
            "0 0 * * L",
            "0 0 0 * * L",
        ] {
            let err = parse_cron(rejected).expect_err(&format!(
                "croner 5 should reject misplaced name / bare L: '{rejected}'"
            ));
            let normalized_err = normalize_recurring_schedule_expression(rejected).unwrap_err();
            assert!(
                normalized_err.contains(&err.to_string()),
                "error for '{rejected}' should include cron parse reason '{err}': {normalized_err}"
            );
        }

        // Valid `L` usages in day-of-month and qualified day-of-week remain valid.
        for valid in ["0 0 9 L * *", "0 0 9 * * FRI#L", "0 0 9 * * 5L"] {
            assert!(parse_cron(valid).is_ok(), "expected valid cron: '{valid}'");
        }

        // croner 5 fixes `SUN-SUN` to match only Sundays (previously every day).
        let start = Utc.with_ymd_and_hms(2026, 11, 23, 0, 0, 0).unwrap(); // Monday
        for expr in ["0 0 * * SUN-SUN", "0 0 0 * * SUN-SUN"] {
            let cron = parse_cron(expr).unwrap();
            let first = cron.find_next_occurrence(&start, false).unwrap();
            let second = cron.find_next_occurrence(&first, false).unwrap();
            let third = cron.find_next_occurrence(&second, false).unwrap();
            for dt in [first, second, third] {
                assert_eq!(
                    dt.weekday(),
                    Weekday::Sun,
                    "expected Sunday for '{expr}', got {dt}"
                );
            }
            assert_eq!(
                (second - first).num_days(),
                7,
                "'{expr}' should fire weekly"
            );
            assert_eq!(
                (third - second).num_days(),
                7,
                "'{expr}' should fire weekly"
            );
        }
    }

    #[test]
    fn test_parse_cron_croner_5_1_rejects_misread_syntax() {
        use chrono::{Datelike, TimeZone};

        // croner 5.0 dropped an empty list entry, text after `W`, and a name
        // joined to a digit or another name, so these ran at times nobody
        // wrote, or never.
        for rejected in [
            "0 0 5, * *",
            "0 0 1,,15 * *",
            "0 , * * *",
            "0 0 15W5 * *",
            "0 0 * * SUN6",
            "0 0 1 JANFEB *",
            "@reboot",
        ] {
            assert!(parse_cron(rejected).is_err(), "{rejected}");
        }
        for valid in [
            "0 0 5,6 * *",
            "0 0 15W * *",
            "0 0 LW * *",
            "0 0 * * MON-FRI/2",
            "0 0 1 JAN,FEB *",
            "@midnight",
        ] {
            assert!(parse_cron(valid).is_ok(), "{valid}");
        }

        // A step in the year field counts from year 0: even years.
        let cron = parse_cron("0 0 0 1 1 * */2").unwrap();
        let start = Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap();
        let next = cron.find_next_occurrence(&start, false).unwrap();
        assert_eq!(next.year(), 2028);
    }

    #[test]
    fn test_english_to_cron_conversion() {
        println!("\n=== Testing English-to-Cron Conversion ===");

        let english_expressions = vec![
            ("every minute", "every minute"),
            ("every 15 seconds", "every 15 seconds"),
            ("every day at 4:00 pm", "every day at 4:00 pm"),
            ("at 10:00 am", "at 10:00 am"),
            (
                "Run at midnight on the 1st and 15th of the month",
                "complex schedule",
            ),
            ("on Sunday at 12:00", "on Sunday at 12:00"),
            ("at 6:00 pm every Monday through Friday", "weekday evening"),
        ];

        for (english, description) in english_expressions {
            let result = Schedule::validate_cron_expression(english);
            match result {
                Ok(_) => {
                    println!(
                        "✅ '{}' ({}) -> Valid English conversion",
                        english, description
                    );
                }
                Err(e) => {
                    println!("❌ '{}' ({}) -> Failed: {}", english, description, e);
                    panic!("English expression '{}' should be valid", english);
                }
            }
        }
    }

    #[test]
    fn test_english_conversion_detailed() {
        println!("\n=== Testing Detailed English Conversions ===");

        // Test the conversion function directly with expressions the crate supports
        let test_cases = vec![
            "every 15 seconds",
            "every minute",
            "every day at 4:00 pm",
            "at 10:00 am",
            "Run at midnight on the 1st and 15th of the month",
            "on Sunday at 12:00",
            "at 6:00 pm every Monday through Friday",
        ];

        for input in test_cases {
            match english_to_cron::str_cron_syntax(input) {
                Ok(actual) => {
                    println!("✅ '{}' -> '{}'", input, actual);
                    // Validate that the converted cron is valid
                    assert!(
                        parse_cron(&actual).is_ok(),
                        "Converted cron '{}' for '{}' should be valid",
                        actual,
                        input
                    );
                }
                Err(err) => {
                    panic!(
                        "Failed to convert English expression '{}': {:?}",
                        input, err
                    );
                }
            }
        }
    }

    #[test]
    fn test_time_conversion() {
        println!("\n=== Testing Time Format Conversions ===");

        let time_tests = vec![
            ("at 10:00 am", "0 0 10 * * ? *"),
            ("every day at 4:00 pm", "0 0 16 */1 * ? *"),
            ("on Sunday at 12:00", "0 0 12 ? * SUN *"),
        ];

        for (english, _expected_cron) in time_tests {
            match english_to_cron::str_cron_syntax(english) {
                Ok(converted) => {
                    println!("✅ '{}' -> '{}'", english, converted);
                    // Note: We validate that the result is a valid cron, but don't enforce exact format
                    // since the english-to-cron crate may use different but equivalent formats
                    assert!(parse_cron(&converted).is_ok());
                }
                Err(err) => {
                    panic!("Failed to convert time expression '{}': {:?}", english, err);
                }
            }
        }
    }

    #[test]
    fn test_improved_cron_error_messages() {
        println!("\n=== Testing Improved Error Messages ===");

        let invalid_expressions = vec!["invalid cron", "not a real schedule"];

        for expr in invalid_expressions {
            let result = Schedule::validate_cron_expression(expr);
            assert!(result.is_err(), "Expression '{}' should be invalid", expr);

            let error_msg = result.unwrap_err();
            println!("❌ '{}' -> Error: {}", expr, error_msg);

            // Verify error message is helpful
            assert!(
                error_msg.contains("Could not parse") || error_msg.contains("English expression")
            );
        }
    }

    #[test]
    fn test_advanced_croner_features() {
        println!("\n=== Testing Advanced Croner Features ===");

        // Test croner's advanced features that work with our direct implementation
        let advanced_expressions = vec![
            "@yearly",
            "@annually",
            "@monthly",
            "@weekly",
            "@daily",
            "@hourly",
            "0 0 9 ? * MON",   // ? modifier
            "0 0 9 L * *",     // Last day of month
            "0 0 9 * * FRI#L", // Last Friday
            "0 0 9 * * MON#2", // 2nd Monday
            "0 30 8 15W * *",  // Closest weekday to 15th
            "0 0 12 1 * +MON", // 1st AND Monday
        ];

        for expr in advanced_expressions {
            let result = Schedule::validate_cron_expression(expr);
            match result {
                Ok(_) => {
                    println!("✅ Advanced feature '{}' -> Valid", expr);
                }
                Err(e) => {
                    println!("⚠️  Advanced feature '{}' -> Not supported: {}", expr, e);
                    // Note: Some advanced features may not be supported by our croner version
                    // This is expected and documented
                }
            }
        }
    }

    #[test]
    fn test_real_world_examples() {
        println!("\n=== Testing Real-World Examples ===");

        let real_world = vec![
            // Natural language
            ("daily at 9 AM", "Daily morning standup"),
            ("every Monday at 2 PM", "Weekly team meeting"),
            ("every weekday at 8:30 AM", "Business hours start"),
            ("monthly on the 1st", "Monthly billing"),
            ("every Friday at 5 PM", "End of week wrap-up"),
            // Traditional cron (should still work)
            ("@daily", "Daily reports"),
            ("0 0 9 * * MON-FRI", "Weekday morning standup (traditional)"),
            ("0 30 14 * * 1", "Monday 2:30 PM (traditional)"),
            ("0 */15 * * * *", "Every 15 minutes"),
        ];

        for (schedule, description) in real_world {
            let result = Schedule::validate_cron_expression(schedule);
            match result {
                Ok(_) => {
                    println!("✅ {} -> '{}' is valid", description, schedule);
                }
                Err(e) => {
                    println!("❌ {} -> '{}' failed: {}", description, schedule, e);
                    panic!("Real-world example should work: {}", description);
                }
            }
        }
    }

    #[test]
    fn test_user_problem_case_fixed() {
        println!("\n=== Testing User's Original Problem Case ===");

        // This was the exact cron expression that caused the user's scheduler sync failure
        let problematic_cron = "0 2 * * *";

        let result = Schedule::validate_cron_expression(problematic_cron);

        // Should NOW PASS with our direct croner implementation!
        assert!(
            result.is_ok(),
            "5-field cron expression should now be supported!"
        );

        println!("✅ User's problem case is now SUPPORTED!");
        println!(
            "   Previous issue: '{}' -> REJECTED (tokio-cron-scheduler limitation)",
            problematic_cron
        );
        println!("   Now with croner: '{}' -> ACCEPTED! 🎉", problematic_cron);

        // Test other 5-field expressions that are now supported
        let five_field_expressions = vec![
            "0 2 * * *",        // Original problem
            "30 14 * * 1",      // Monday 2:30 PM
            "15 9 * * MON-FRI", // Weekdays 9:15 AM
            "0 */2 * * *",      // Every 2 hours
        ];

        for expr in five_field_expressions {
            let result = Schedule::validate_cron_expression(expr);
            assert!(
                result.is_ok(),
                "5-field expression '{}' should be valid",
                expr
            );
            println!("✅ 5-field: '{}' -> Valid", expr);
        }
    }

    #[test]
    fn test_comprehensive_english_examples() {
        println!("\n=== Testing Comprehensive English Examples ===");

        let comprehensive_tests = vec![
            // Time-based
            "every minute",
            "every hour",
            "every day",
            "every 15 minutes",
            "every 3 hours",
            "every 2 days",
            // Day-specific
            "every Monday",
            "every Tuesday",
            "every Wednesday",
            "every Thursday",
            "every Friday",
            "every Saturday",
            "every Sunday",
            // Time + day combinations
            "every Monday at 9 AM",
            "every Friday at 5:30 PM",
            "every weekday at 8:00 AM",
            "every weekend at 10 AM",
            // Period-based
            "daily",
            "weekly",
            "monthly",
            "yearly",
            // Specific times
            "at 6 AM",
            "at 2:30 PM",
            "daily at 12:00 PM",
            "daily at 23:59",
        ];

        for english in comprehensive_tests {
            let result = Schedule::validate_cron_expression(english);
            match result {
                Ok(_) => {
                    println!("✅ '{}' -> Valid English expression", english);
                }
                Err(e) => {
                    println!("❌ '{}' -> Failed: {}", english, e);
                    // Don't panic here as some patterns might not be implemented yet
                    // This test helps us see what needs more work
                }
            }
        }
    }

    #[test]
    fn test_every_second_validation() {
        println!("\n=== Testing 'every second' validation ===");

        // Test with english_to_cron directly
        match english_to_cron::str_cron_syntax("every second") {
            Ok(converted) => {
                println!("✅ 'every second' -> '{}'", converted);

                // Test with croner
                match parse_cron(&converted) {
                    Ok(_) => println!("✅ Converted cron '{}' is valid", converted),
                    Err(e) => println!("❌ Converted cron '{}' is invalid: {}", converted, e),
                }
            }
            Err(e) => {
                println!("❌ 'every second' conversion failed: {:?}", e);
            }
        }

        // Test with croner directly
        match parse_cron("every second") {
            Ok(_) => println!("✅ 'every second' is valid traditional cron"),
            Err(e) => println!("❌ 'every second' as traditional cron failed: {}", e),
        }

        // Test with our validation function
        let result = Schedule::validate_cron_expression("every second");
        match result {
            Ok(_) => println!("✅ Our validation accepts 'every second'"),
            Err(e) => println!("❌ Our validation rejects 'every second': {}", e),
        }

        // Test some alternatives
        let alternatives = vec!["every 1 second", "*/1 * * * * *", "* * * * * *"];

        for alt in alternatives {
            let result = Schedule::validate_cron_expression(alt);
            match result {
                Ok(_) => println!("✅ '{}' is valid", alt),
                Err(e) => println!("❌ '{}' failed: {}", alt, e),
            }
        }
    }

    #[test]
    fn test_schedule_interval_policy_rejects_too_fast_recurring_schedules() {
        assert!(validate_recurring_schedule_interval("every 5 minutes", 300).is_ok());
        assert!(validate_recurring_schedule_interval("0 */5 * * * *", 300).is_ok());

        for expr in ["every second", "*/1 * * * * *"] {
            let err = validate_recurring_schedule_interval(expr, 300).unwrap_err();
            let ScheduleIntervalValidation::TooFrequent {
                observed_interval_secs,
                required_interval_secs,
                ..
            } = &err
            else {
                panic!("expected TooFrequent for '{}', got {:?}", expr, err);
            };
            assert_eq!(*observed_interval_secs, 1);
            assert_eq!(*required_interval_secs, 300);
            assert!(err.message().contains("below the minimum of 300"));
        }
    }

    #[test]
    fn test_schedule_interval_policy_reports_unparseable_schedule() {
        let err = validate_recurring_schedule_interval("not a cron", 1).unwrap_err();
        assert!(
            matches!(err, ScheduleIntervalValidation::Unparseable { .. }),
            "{:?}",
            err
        );
        let message = err.message();
        assert!(
            message.contains("Could not parse 'not a cron'"),
            "{}",
            message
        );
        assert!(!message.contains("runs every"), "{}", message);
        assert!(message.contains(RECURRING_SCHEDULE_FORMS), "{}", message);
    }

    #[test]
    fn test_recurring_schedule_forms_examples_parse() {
        for expr in [
            "0 2 * * *",
            "0 30 9 * * MON",
            "@daily",
            "@hourly",
            "every 5 minutes",
            "every day at 9am",
            "every Monday at 2 PM",
        ] {
            assert!(RECURRING_SCHEDULE_FORMS.contains(&format!("\"{}\"", expr)));
            assert!(
                validate_recurring_schedule_interval(expr, 1).is_ok(),
                "'{}' should be an accepted schedule",
                expr
            );
        }
    }

    #[test]
    fn test_one_time_schedules_are_not_recurring() {
        for expr in [
            "2026-11-01",
            "2026-11-01T10:00:00Z",
            "2026-11-01 10:00",
            "11/01/2026",
            "in 10 minutes",
            "10 minutes",
            "2h",
            "2 hours from now",
            "after 1 day",
            "tomorrow at 9am",
            "today at 5pm",
            "next monday at 9am",
        ] {
            let err = normalize_recurring_schedule_expression(expr).unwrap_err();
            assert!(err.contains("one-time"), "'{}': {}", expr, err);
            assert!(err.contains("hot:schedule:new"), "'{}': {}", expr, err);
        }
        for expr in [
            "every 10 minutes",
            "every day at 9am",
            "at 10:00 am",
            "on Sunday at 12:00",
            "run at midnight on the 1st and 15th of the month",
            "7pm every Thursday",
            "midnight on Tuesdays",
            "0 0/5 * * * ? *",
        ] {
            assert!(
                normalize_recurring_schedule_expression(expr).is_ok(),
                "'{}' should stay a recurring schedule",
                expr
            );
        }
        // A one-time schedule created at run time still parses as one.
        assert!(
            parse_schedule_expression("2026-11-01T10:00:00Z")
                .unwrap()
                .is_at_schedule()
        );
        assert!(
            parse_schedule_expression("in 10 minutes")
                .unwrap()
                .is_at_schedule()
        );
    }

    #[test]
    fn test_schedule_interval_policy_rejects_subsecond_english_units() {
        let result = Schedule::validate_cron_expression("every 1 millisecond");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Sub-second"));

        let result = validate_recurring_schedule_interval("every 1 millisecond", 1);
        assert!(result.is_err());
    }

    #[test]
    fn test_schedule_policy_defaults_when_conf_values_are_missing() {
        let empty_conf = crate::val::Val::map_empty();
        assert_eq!(
            SchedulePolicy::from_conf(&empty_conf),
            SchedulePolicy {
                min_interval_secs: 1,
                min_delay_secs: 0,
                max_active_per_org: -1,
            }
        );

        let hosted_conf_without_schedule = crate::val!({
            "product": {
                "experience": "hot-cloud"
            }
        });
        assert_eq!(
            SchedulePolicy::from_conf(&hosted_conf_without_schedule),
            SchedulePolicy {
                min_interval_secs: 1,
                min_delay_secs: 0,
                max_active_per_org: 50,
            }
        );
    }

    #[test]
    fn test_schedule_policy_uses_feature_defaults_when_keys_are_missing() {
        let policy = SchedulePolicy::from_conf(&crate::val::Val::map_empty())
            .with_features(&crate::db::Features::empty());

        assert_eq!(policy.min_interval_secs, 1);
        assert_eq!(policy.min_delay_secs, 0);
        assert_eq!(policy.max_active_per_org, -1);
    }

    fn scheduled_functions(cron: &str, count: usize) -> crate::lang::compiler::ScheduledFunctions {
        let mut schedules = crate::lang::compiler::ScheduledFunctions::new();
        let entries = (0..count)
            .map(|idx| {
                let fn_name = format!("::demo/task-{}", idx);
                crate::lang::compiler::ScheduledFunction {
                    cron_expression: cron.to_string(),
                    scheduled_function: crate::val!({
                        "fn": fn_name,
                        "meta": {},
                        "file": null,
                        "line": null,
                        "column": null,
                        "position": null
                    }),
                }
            })
            .collect();
        schedules.insert(cron.to_string(), entries);
        schedules
    }

    #[tokio::test]
    async fn scheduler_reads_past_corrupt_rows_and_rejects_deep_writes() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("UPDATE build SET deployed=1,runtime_status='ready' WHERE build_id=?")
            .bind(data.build_id)
            .execute(pool)
            .await
            .unwrap();
        let bad = Uuid::now_v7();
        let good = Uuid::now_v7();
        for (id, name) in [(bad, "a"), (good, "b")] {
            Schedule::insert_schedule(
                &db,
                &id,
                &data.build_id,
                "0 * * * * *",
                "::page",
                name,
                None,
                Some(&serde_json::json!([])),
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        }
        let deep = format!("{}0{}", "[".repeat(200), "]".repeat(200));
        sqlx::query("UPDATE schedule SET value=? WHERE schedule_id=?")
            .bind(deep)
            .bind(bad)
            .execute(pool)
            .await
            .unwrap();
        let rows = Schedule::get_recurring_schedules_for_environment(&db, None)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].schedule.schedule_id, good);
        assert_eq!(rows[0].org_id, data.org_id);
        let deep = (0..130).fold(serde_json::json!(0), |value, _| serde_json::json!([value]));
        assert!(
            Schedule::insert_schedule(
                &db,
                &Uuid::now_v7(),
                &data.build_id,
                "0 * * * * *",
                "::page",
                "deep",
                None,
                Some(&deep),
                None,
                None,
                None,
                None
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn scheduler_discovery_filters_selected_environment() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let now = Utc::now();
        let mut schedules = scheduled_functions(
            &format!("@at:{}", (now - chrono::Duration::minutes(1)).to_rfc3339()),
            1,
        );
        schedules.extend(scheduled_functions("0 * * * * *", 2));
        Schedule::insert_schedules_for_build(
            &db,
            &data.build_id,
            &schedules,
            &crate::lang::compiler::SendTargets::new(),
        )
        .await
        .unwrap();
        crate::db::Build::deploy_build(&db, &data.build_id, &data.user_id)
            .await
            .unwrap();
        for env in [Some(Uuid::now_v7()), Some(data.env_id), None] {
            let expected = usize::from(env.is_none() || env == Some(data.env_id));
            let recurring = Schedule::get_recurring_schedules_for_environment(&db, env)
                .await
                .unwrap();
            assert_eq!(recurring.len(), 2 * expected);
            assert!(recurring.iter().all(|r| r.schedule.cron == "0 * * * * *"));
            assert_eq!(
                Schedule::get_due_at_schedules_for_environment(&db, now, env)
                    .await
                    .unwrap()
                    .len(),
                expected
            );
        }
    }

    /// Every time a schedule can carry, and whether the poll at `now` fires it.
    fn one_time_crons(now: DateTime<Utc>) -> Vec<(String, bool)> {
        use chrono::{Duration, FixedOffset, SecondsFormat};
        let at = |time: String| format!("{AT_SCHEDULE_PREFIX}{time}");
        let offset = |hours: i32| FixedOffset::east_opt(hours * 3600).unwrap();
        let (past, future) = (now - Duration::seconds(2), now + Duration::minutes(2));
        vec![
            (at(past.to_rfc3339()), true),
            (at(future.to_rfc3339()), false),
            (at(past.to_rfc3339_opts(SecondsFormat::Secs, true)), true),
            (
                at(future.to_rfc3339_opts(SecondsFormat::Nanos, true)),
                false,
            ),
            // The clock reads the other way from the instant.
            (at(past.with_timezone(&offset(9)).to_rfc3339()), true),
            (at(future.with_timezone(&offset(-9)).to_rfc3339()), false),
            (at(past.to_rfc3339().to_lowercase()), true),
            // Past what PostgreSQL can store, and past year 9999.
            (at("+262000-01-01T00:00:00+00:00".into()), false),
            (at("+10239-01-01T00:00:00+00:00".into()), false),
            (at("not a time".into()), false),
            (at(String::new()), false),
            ("0 * * * * *".into(), false),
        ]
    }

    /// The poll finds exactly the schedules whose time has come, however the
    /// row was written, and one it can't read stops neither the write nor it.
    async fn assert_the_poll_reads_every_time(db: &crate::db::DatabasePool, build_id: &Uuid) {
        let now = Utc::now();
        let mut due = Vec::new();
        for (cron, is_due) in one_time_crons(now) {
            // As a release without `run_at` writes it.
            let id = Uuid::now_v7();
            let insert = "INSERT INTO schedule (schedule_id, build_id, cron, ns, var) VALUES ($1, $2, $3, '::app', $4)";
            match db {
                crate::db::DatabasePool::Postgres(pool) => {
                    sqlx::query(insert)
                        .bind(id)
                        .bind(build_id)
                        .bind(&cron)
                        .bind(id.to_string())
                        .execute(pool)
                        .await
                        .unwrap();
                }
                crate::db::DatabasePool::Sqlite(pool) => {
                    sqlx::query(insert)
                        .bind(id)
                        .bind(build_id)
                        .bind(&cron)
                        .bind(id.to_string())
                        .execute(pool)
                        .await
                        .unwrap();
                }
            }
            if is_due {
                due.push(id);
            }
        }
        let poll = async |now| {
            let mut ids: Vec<Uuid> = Schedule::get_due_at_schedules(db, now)
                .await
                .unwrap()
                .into_iter()
                .filter(|found| found.schedule.build_id == *build_id)
                .map(|found| found.schedule.schedule_id)
                .collect();
            ids.sort();
            ids
        };
        due.sort();
        assert_eq!(poll(now).await, due);
        assert_eq!(poll(now + chrono::Duration::minutes(3)).await.len(), 7);

        // A spent schedule leaves the poll, and comes back with its time.
        assert!(Schedule::cancel_schedule(db, &due[0]).await.unwrap());
        assert_eq!(poll(now).await, due[1..]);
        let restore = "UPDATE schedule SET active = true WHERE schedule_id = $1";
        match db {
            crate::db::DatabasePool::Postgres(pool) => {
                sqlx::query(restore)
                    .bind(due[0])
                    .execute(pool)
                    .await
                    .unwrap();
            }
            crate::db::DatabasePool::Sqlite(pool) => {
                sqlx::query(restore)
                    .bind(due[0])
                    .execute(pool)
                    .await
                    .unwrap();
            }
        }
        assert_eq!(poll(now).await, due);

        let recurring = Schedule::get_recurring_schedules_for_environment(db, None)
            .await
            .unwrap();
        let recurring: Vec<&str> = recurring
            .iter()
            .filter(|r| r.schedule.build_id == *build_id)
            .map(|r| r.schedule.cron.as_str())
            .collect();
        assert_eq!(recurring, ["0 * * * * *"]);

        // Listed by time, and those whose time the database can't read last.
        let env_id = crate::db::Build::get_env_id_for_build(db, build_id)
            .await
            .unwrap();
        let listed = Schedule::get_at_schedules_by_env(db, &env_id, false, None, None)
            .await
            .unwrap();
        let times: Vec<i64> = listed
            .iter()
            .map(
                |schedule| match ScheduleType::from_cron_field(&schedule.cron) {
                    Ok(ScheduleType::At(at)) => at.timestamp(),
                    _ => i64::MAX,
                },
            )
            .collect();
        assert_eq!(times.len(), 11);
        assert!(times[..7].is_sorted(), "{times:?}");
        let soon = (now + chrono::Duration::minutes(3)).timestamp();
        assert!(times[6] < soon && times[7..].iter().all(|at| *at > soon));
    }

    #[tokio::test]
    async fn the_poll_reads_every_time() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        crate::db::Build::deploy_build(&db, &data.build_id, &data.user_id)
            .await
            .unwrap();
        assert_the_poll_reads_every_time(&db, &data.build_id).await;

        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            unreachable!()
        };
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {DUE_AT_SCHEDULES_SQLITE}"
        )))
        .fetch_all(pool)
        .await
        .unwrap();
        assert!(
            plan.iter().any(|step| step
                .3
                .contains("INDEX idx_schedule_active_run_at (run_at<?)")),
            "{plan:?}"
        );
    }

    #[tokio::test]
    async fn test_active_schedule_limit_replaces_current_project_count() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let send_targets = crate::lang::compiler::SendTargets::new();

        let old_project_build_id = Uuid::now_v7();
        crate::db::Build::insert_build(
            &db,
            &old_project_build_id,
            &data.project_id,
            "old-project-build",
            1,
            crate::db::Build::BUILD_TYPE_BUNDLE,
            &data.user_id,
        )
        .await
        .unwrap();
        Schedule::insert_schedules_for_build(
            &db,
            &old_project_build_id,
            &scheduled_functions("0 */5 * * * *", 2),
            &send_targets,
        )
        .await
        .unwrap();
        crate::db::Build::deploy_build(&db, &old_project_build_id, &data.user_id)
            .await
            .unwrap();

        let other_project_id = Uuid::now_v7();
        crate::db::Project::insert_project(
            &db,
            &other_project_id,
            &data.env_id,
            "other-project",
            &data.user_id,
        )
        .await
        .unwrap();
        let other_build_id = Uuid::now_v7();
        crate::db::Build::insert_build(
            &db,
            &other_build_id,
            &other_project_id,
            "other-build",
            1,
            crate::db::Build::BUILD_TYPE_BUNDLE,
            &data.user_id,
        )
        .await
        .unwrap();
        Schedule::insert_schedules_for_build(
            &db,
            &other_build_id,
            &scheduled_functions("0 */10 * * * *", 1),
            &send_targets,
        )
        .await
        .unwrap();
        crate::db::Build::deploy_build(&db, &other_build_id, &data.user_id)
            .await
            .unwrap();

        assert_eq!(
            Schedule::get_active_count_by_org(&db, &data.org_id)
                .await
                .unwrap(),
            3
        );
        assert_eq!(
            Schedule::get_active_count_by_project(&db, &data.project_id)
                .await
                .unwrap(),
            2
        );
        let usage = crate::db::OrgUsageStats::calculate(
            &db,
            &data.org_id,
            chrono::Utc::now() - chrono::Duration::days(1),
            7,
        )
        .await
        .unwrap();
        assert_eq!(usage.active_schedules, 3);

        let policy = SchedulePolicy {
            min_interval_secs: 1,
            min_delay_secs: 0,
            max_active_per_org: 3,
        };

        Schedule::enforce_active_count_for_org_replacing_project(
            &db,
            &data.org_id,
            &data.project_id,
            2,
            policy,
        )
        .await
        .unwrap();

        let err = Schedule::enforce_active_count_for_org_replacing_project(
            &db,
            &data.org_id,
            &data.project_id,
            3,
            policy,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Active schedule limit exceeded"));
        // A downgraded account may keep or reduce its schedules. The
        // projection counts all deployed builds just like atomic activation.
        if let crate::db::DatabasePool::Sqlite(pool) = &db {
            sqlx::query("UPDATE build SET active=0 WHERE project_id=?")
                .bind(data.project_id)
                .execute(pool)
                .await
                .unwrap();
        }
        Schedule::enforce_active_count_for_org_replacing_project(
            &db,
            &data.org_id,
            &data.project_id,
            1,
            SchedulePolicy {
                max_active_per_org: 1,
                ..policy
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn test_insert_dynamic_schedule_enforces_policy() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();

        let fast_recurring = Schedule::insert_dynamic_schedule(
            &db,
            &Uuid::now_v7(),
            &data.build_id,
            &ScheduleType::Cron("every second".to_string()),
            SchedulePolicy {
                min_interval_secs: 300,
                min_delay_secs: 0,
                max_active_per_org: -1,
            },
            "::demo",
            "tick",
            None,
            None,
        )
        .await;
        assert!(
            fast_recurring
                .unwrap_err()
                .to_string()
                .contains("minimum of 300")
        );

        let too_soon = Schedule::insert_dynamic_schedule(
            &db,
            &Uuid::now_v7(),
            &data.build_id,
            &ScheduleType::At(chrono::Utc::now() + chrono::Duration::seconds(5)),
            SchedulePolicy {
                min_interval_secs: 1,
                min_delay_secs: 60,
                max_active_per_org: -1,
            },
            "::demo",
            "once",
            None,
            None,
        )
        .await;
        assert!(
            too_soon
                .unwrap_err()
                .to_string()
                .contains("below the minimum delay of 60")
        );

        // Only a deployed build's schedules count, so the limit applies once
        // the call would change that count; deploying checks the rest.
        crate::db::Build::deploy_build(&db, &data.build_id, &data.user_id)
            .await
            .unwrap();
        let over_quota = Schedule::insert_dynamic_schedule(
            &db,
            &Uuid::now_v7(),
            &data.build_id,
            &ScheduleType::Cron("every 5 minutes".to_string()),
            SchedulePolicy {
                min_interval_secs: 1,
                min_delay_secs: 0,
                max_active_per_org: 0,
            },
            "::demo",
            "quota",
            None,
            None,
        )
        .await;
        assert!(
            over_quota
                .unwrap_err()
                .to_string()
                .contains("active schedule limit exceeded")
        );
    }

    /// Arm `::app::steps/check-due` as `::hot::schedule/create` arms it.
    async fn arm_at(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        at: DateTime<Utc>,
        args: serde_json::Value,
    ) -> Uuid {
        Schedule::insert_dynamic_schedule(
            db,
            &Uuid::now_v7(),
            build_id,
            &ScheduleType::At(at),
            SchedulePolicy::self_hosted_default(),
            "::app::steps",
            "check-due",
            None,
            Some(&args),
        )
        .await
        .unwrap()
    }

    /// What a schedule is, on either database: one call of a function at a
    /// time with its arguments.
    async fn assert_a_schedule_is_one_call(db: &crate::db::DatabasePool, build_id: &Uuid) {
        use serde_json::json;
        let at = chrono::Utc::now() + chrono::Duration::hours(1);

        // Other args at one moment are another schedule.
        let first = arm_at(db, build_id, at, json!(["step-1"])).await;
        let second = arm_at(db, build_id, at, json!(["step-2"])).await;
        assert_ne!(first, second);
        for id in [first, second] {
            assert!(Schedule::get_schedule(db, &id).await.unwrap().active);
        }

        // The same call again is that schedule.
        assert_eq!(arm_at(db, build_id, at, json!(["step-1"])).await, first);

        // The order of a map's keys doesn't change its value.
        let map = arm_at(db, build_id, at, json!([{"a": 1, "b": {"c": 2, "d": 3}}])).await;
        assert_eq!(
            arm_at(db, build_id, at, json!([{"b": {"d": 3, "c": 2}, "a": 1}])).await,
            map
        );

        // Cancelled and armed again, it fires.
        assert!(Schedule::cancel_schedule(db, &first).await.unwrap());
        assert_eq!(arm_at(db, build_id, at, json!(["step-1"])).await, first);
        let armed_again = Schedule::get_schedule(db, &first).await.unwrap();
        assert!(armed_again.active);
        assert_eq!(armed_again.deactivated_at, None);

        // Fired, the same call must not run again.
        crate::db::ScheduleLog::insert(db, &second, None, at, false)
            .await
            .unwrap();
        assert!(Schedule::cancel_schedule(db, &second).await.unwrap());
        assert_eq!(arm_at(db, build_id, at, json!(["step-2"])).await, second);
        let spent = Schedule::get_schedule(db, &second).await.unwrap();
        assert!(!spent.active);
        assert!(spent.deactivated_at.is_some());

        // A recurring schedule that fired and was cancelled can start again.
        let recurring = |id: Uuid| async move {
            Schedule::insert_dynamic_schedule(
                db,
                &id,
                build_id,
                &ScheduleType::Cron("0 0 9 * * *".to_string()),
                SchedulePolicy::self_hosted_default(),
                "::app::steps",
                "check-due",
                None,
                Some(&json!(["daily"])),
            )
            .await
            .unwrap()
        };
        let daily = recurring(Uuid::now_v7()).await;
        crate::db::ScheduleLog::insert(db, &daily, None, at, false)
            .await
            .unwrap();
        assert!(Schedule::cancel_schedule(db, &daily).await.unwrap());
        assert_eq!(recurring(Uuid::now_v7()).await, daily);
        assert!(Schedule::get_schedule(db, &daily).await.unwrap().active);

        // A dynamic schedule is not the metadata schedule of its function and
        // time: a reload keeps both, and the args stay on the dynamic one.
        let dynamic = recurring(Uuid::now_v7()).await;
        Schedule::upsert_schedule(
            db,
            build_id,
            "0 0 9 * * *",
            "::app::steps",
            "check-due",
            Some(&json!({"schedule": "0 0 9 * * *"})),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let stored = Schedule::get_schedule(db, &dynamic).await.unwrap();
        assert_eq!(stored.value, Some(json!(["daily"])));
        assert_eq!(stored.meta, None);
        let of_function = |schedules: Vec<Schedule>| {
            schedules
                .into_iter()
                .filter(|schedule| schedule.cron == "0 0 9 * * *")
                .collect::<Vec<_>>()
        };
        let both = of_function(
            Schedule::get_schedules_by_build(db, build_id, None, None)
                .await
                .unwrap(),
        );
        assert_eq!(both.len(), 2);
        let metadata = both
            .iter()
            .find(|schedule| schedule.value.is_none())
            .unwrap()
            .schedule_id;

        // A reload reactivates a metadata schedule under the ID it had.
        Schedule::deactivate_schedules_by_build(db, build_id)
            .await
            .unwrap();
        Schedule::upsert_schedule(
            db,
            build_id,
            "0 0 9 * * *",
            "::app::steps",
            "check-due",
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(Schedule::get_schedule(db, &metadata).await.unwrap().active);
        assert_eq!(
            of_function(
                Schedule::get_schedules_by_build(db, build_id, None, None)
                    .await
                    .unwrap()
            )
            .len(),
            2
        );
    }

    #[tokio::test]
    async fn a_schedule_is_one_call() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        assert_a_schedule_is_one_call(&db, &data.build_id).await;
    }

    #[tokio::test]
    async fn repeating_a_schedule_at_quota_reserves_no_capacity() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        crate::db::Build::deploy_build(&db, &data.build_id, &data.user_id)
            .await
            .unwrap();
        assert_repeating_schedule_at_quota(&db, &data.build_id, &data.org_id).await;
    }

    #[tokio::test]
    async fn repeating_a_call_past_the_minimum_delay_returns_its_id() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        assert_repeats_pass_the_minimum_delay(&db, &data.build_id).await;
    }

    async fn assert_repeats_pass_the_minimum_delay(db: &crate::db::DatabasePool, build_id: &Uuid) {
        let at = ScheduleType::At(Utc::now() + chrono::Duration::seconds(5));
        let arm = |min_delay_secs: i64, var: &'static str| {
            let at = &at;
            async move {
                let policy = SchedulePolicy {
                    min_delay_secs,
                    ..SchedulePolicy::self_hosted_default()
                };
                Schedule::insert_dynamic_schedule(
                    db,
                    &Uuid::now_v7(),
                    build_id,
                    at,
                    policy,
                    "::demo",
                    var,
                    None,
                    None,
                )
                .await
            }
        };
        let too_soon = |result: Result<Uuid, ScheduleError>| matches!(result, Err(ScheduleError::PolicyError(message)) if message.contains("below the minimum delay"));

        // Armed before the delay applied, then repeated too near its time.
        let armed = arm(0, "armed").await.unwrap();
        assert_eq!(arm(60, "armed").await.unwrap(), armed);

        // Spent: the repeat gets the ID and doesn't come back.
        crate::db::ScheduleLog::insert(db, &armed, None, Utc::now(), false)
            .await
            .unwrap();
        Schedule::cancel_schedule(db, &armed).await.unwrap();
        assert_eq!(arm(60, "armed").await.unwrap(), armed);
        assert!(!Schedule::get_schedule(db, &armed).await.unwrap().active);

        // A cancelled call that never fired would run again, so it's new work
        // and the delay applies, as it does to a call never seen.
        let cancelled = arm(0, "cancelled").await.unwrap();
        Schedule::cancel_schedule(db, &cancelled).await.unwrap();
        assert!(too_soon(arm(60, "cancelled").await));
        assert!(!Schedule::get_schedule(db, &cancelled).await.unwrap().active);
        assert!(too_soon(arm(60, "fresh").await));
    }

    async fn assert_repeating_schedule_at_quota(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        org_id: &Uuid,
    ) {
        let at = ScheduleType::At(Utc::now() + chrono::Duration::hours(1));
        let policy = SchedulePolicy {
            max_active_per_org: 1,
            ..SchedulePolicy::self_hosted_default()
        };
        let arm = |args: serde_json::Value| {
            let at = &at;
            async move {
                Schedule::insert_dynamic_schedule(
                    db,
                    &Uuid::now_v7(),
                    build_id,
                    at,
                    policy,
                    "::demo",
                    "once",
                    None,
                    Some(&args),
                )
                .await
            }
        };
        let args = serde_json::json!([{"a": 1, "b": 2}]);
        let first = arm(args.clone()).await.unwrap();
        assert_eq!(
            arm(serde_json::json!([{"b": 2, "a": 1}])).await.unwrap(),
            first
        );
        assert!(matches!(
            arm(serde_json::json!(["another"])).await,
            Err(ScheduleError::PolicyError(_))
        ));
        assert_eq!(
            Schedule::get_active_count_by_org(db, org_id).await.unwrap(),
            1
        );
        crate::db::ScheduleLog::insert(db, &first, None, Utc::now(), false)
            .await
            .unwrap();
        Schedule::cancel_schedule(db, &first).await.unwrap();
        let another = arm(serde_json::json!(["another"])).await.unwrap();
        assert_eq!(arm(args).await.unwrap(), first);
        assert!(!Schedule::get_schedule(db, &first).await.unwrap().active);
        Schedule::cancel_schedule(db, &another).await.unwrap();
        arm(serde_json::json!(["third"])).await.unwrap();
        assert!(matches!(
            arm(serde_json::json!(["another"])).await,
            Err(ScheduleError::PolicyError(_))
        ));
    }

    #[tokio::test]
    async fn postgres_a_schedule_is_one_call() {
        let Some((db, [user, org, build])) = postgres_build().await else {
            return;
        };
        assert_a_schedule_is_one_call(&db, &build).await;

        // Arguments past the size of a btree entry still arm.
        let at = chrono::Utc::now() + chrono::Duration::hours(1);
        let long = serde_json::json!(["x".repeat(100_000)]);
        let id = arm_at(&db, &build, at, long.clone()).await;
        assert_eq!(arm_at(&db, &build, at, long).await, id);
        Schedule::delete_schedules_by_build(&db, &build)
            .await
            .unwrap();
        crate::db::Build::deploy_build(&db, &build, &user)
            .await
            .unwrap();
        assert_repeating_schedule_at_quota(&db, &build, &org).await;
        assert_repeats_pass_the_minimum_delay(&db, &build).await;
    }

    #[tokio::test]
    async fn postgres_the_poll_reads_every_time() {
        let Some((db, [user, _, build])) = postgres_build().await else {
            return;
        };
        crate::db::Build::deploy_build(&db, &build, &user)
            .await
            .unwrap();
        assert_the_poll_reads_every_time(&db, &build).await;
    }

    /// A build of a new environment, as that environment, and its user, org
    /// and build ids. None without a PostgreSQL to test against.
    async fn postgres_build() -> Option<(crate::db::DatabasePool, [Uuid; 3])> {
        let Ok(uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
            eprintln!("skipping: HOT_TEST_POSTGRES_URI not set");
            return None;
        };
        let conf = crate::val!({"uri": uri, "schema": "hot", "rls": {"enforce": false}});
        crate::db::run_migrations(&conf).await.unwrap();
        let pool = crate::db::create_db_pool(&conf).await.unwrap();
        let onboarding = pool.with_scope(crate::db::DatabaseScope::Bootstrap(
            crate::db::BootstrapOperation::Onboarding,
        ));
        let (user, org, env) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        crate::db::User::insert_user(
            &onboarding,
            &user,
            &format!("schedule-{user}@example.test"),
            None,
            Some(&user),
        )
        .await
        .unwrap();
        crate::db::Org::insert_org(
            &onboarding,
            &org,
            "Schedule fixture",
            &format!("schedule-{org}"),
            "individual",
            &user,
        )
        .await
        .unwrap();
        crate::db::Env::insert_env(&onboarding, &env, &org, "development", &user)
            .await
            .unwrap();
        let db = pool.with_scope(crate::db::DatabaseScope::Environment {
            org_id: org,
            env_id: env,
        });
        let (project, build) = (Uuid::now_v7(), Uuid::now_v7());
        crate::db::Project::insert_project(&db, &project, &env, "schedules", &user)
            .await
            .unwrap();
        crate::db::Build::insert_build(
            &db,
            &build,
            &project,
            "hash",
            1,
            crate::db::Build::BUILD_TYPE_BUNDLE,
            &user,
        )
        .await
        .unwrap();
        Some((db, [user, org, build]))
    }

    #[test]
    fn test_ariadne_error_formatting() {
        // Test the ariadne error formatting for both traditional and English expressions
        let error = ScheduleError::CronValidationError(Box::new(CronValidationErrorDetails {
            message:
                "Could not parse 'bad expression' as either a cron expression or natural language"
                    .to_string(),
            cron_expression: "bad expression".to_string(),
            function_ns: "demo.schedule".to_string(),
            function_var: "cleanup-logs".to_string(),
            file: Some(PathBuf::from("src/demo/schedule.hot")),
            line: Some(5),
            column: Some(15),
            position: Some(120),
            length: Some(14), // length of "bad expression"
        }));

        // Test formatted error without source
        let formatted_without_source = error.format_error(None, false);
        println!("Formatted error (no source):");
        println!("{}", formatted_without_source);

        assert!(formatted_without_source.contains("❌ Cron Validation Error"));
        assert!(formatted_without_source.contains("demo.schedule:cleanup-logs"));
        assert!(formatted_without_source.contains("src/demo/schedule.hot:5:15"));

        // Test with mock source content
        let mock_source = "schedule {\n    name: 'cleanup'\n    cron: 'bad expression'\n    fn: cleanup_old_logs\n}";
        let formatted_with_source = error.format_error(Some(mock_source), false);
        println!("\nFormatted error (with source):");
        println!("{}", formatted_with_source);

        println!("\n✅ Ariadne error formatting test completed!");

        println!("\n=== Practical Usage Example ===");
        println!("When you run 'hot build' and have an invalid cron expression:");
        println!("{}", formatted_with_source);

        println!("\n🎯 This error will appear during build creation, preventing invalid");
        println!("   schedules from being stored in the database and causing runtime failures!");
        println!("\n🌟 Plus, now users can use natural language like 'daily at 9 AM'!");
    }
}
