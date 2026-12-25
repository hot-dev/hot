//! The run and stream listings read a project's rows in different ways, by what
//! else narrows them. Whichever way, a page holds the same rows in the same
//! order. Runs on SQLite, and on PostgreSQL when `HOT_TEST_POSTGRES_URI` is set.

use chrono::{DateTime, Duration, Utc};
use hot::db::alert::Alert;
use hot::db::file::list_files_by_env;
use hot::db::run::{RunScope, RunStatus, RunType};
use hot::db::stream::{Stream, StreamSummary};
use hot::db::task::{Task, TaskStatus};
use hot::db::{self, DatabasePool, DatabaseScope, Env, Run, TestData};
use uuid::Uuid;

const STREAMS: usize = 300;

struct RunRow {
    run_id: Uuid,
    stream_id: Uuid,
    project: usize,
    run_type: RunType,
    status: RunStatus,
    start_time: DateTime<Utc>,
}

struct Listed {
    db: DatabasePool,
    fixture: TestData,
    /// One in most streams, one in few, one in none, and one of another
    /// environment.
    projects: [Uuid; 4],
    names: [&'static str; 4],
    /// Newest first, as are `runs`.
    streams: Vec<(Uuid, DateTime<Utc>)>,
    runs: Vec<RunRow>,
}

macro_rules! execute {
    ($db:expr, $sql:expr, $($bind:expr),+) => {
        match $db {
            DatabasePool::Sqlite(pool) => {
                sqlx::query($sql)$(.bind($bind))+.execute(pool).await.map(|_| ())
            }
            DatabasePool::Postgres(pool) => {
                sqlx::query($sql)$(.bind($bind))+.execute(pool).await.map(|_| ())
            }
        }
        .expect($sql)
    };
}

async fn insert_stream(db: &DatabasePool, stream_id: Uuid, env_id: Uuid, at: DateTime<Utc>) {
    execute!(
        db,
        "INSERT INTO stream (stream_id, env_id, started_at, created_at, last_activity_at) \
         VALUES ($1, $2, $3, $4, $5)",
        stream_id,
        env_id,
        at,
        at,
        at
    );
}

async fn insert_run(db: &DatabasePool, run: &RunRow, env_id: Uuid, build_id: Uuid, user_id: Uuid) {
    execute!(
        db,
        "INSERT INTO run (run_id, env_id, stream_id, build_id, run_type_id, start_time, \
         status_id, by_user_id) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        run.run_id,
        env_id,
        run.stream_id,
        build_id,
        run.run_type.as_id(),
        run.start_time,
        run.status.as_id(),
        user_id
    );
}

async fn seed(db: DatabasePool) -> Listed {
    let fixture = db::insert_test_data(&db).await.expect("fixture");
    let (org_id, env_id, user_id) = (fixture.org_id, fixture.env_id, fixture.user_id);
    let db = db.with_scope(DatabaseScope::Organization { org_id });
    // The fixture's own run would only be in the way.
    execute!(&db, "DELETE FROM run WHERE run_id = $1", fixture.run_id);
    execute!(
        &db,
        "DELETE FROM stream WHERE stream_id = $1",
        fixture.stream_id
    );

    let other_env = Uuid::now_v7();
    Env::insert_env(&db, &other_env, &org_id, "listings", &user_id)
        .await
        .expect("another environment");
    let projects = [(); 4].map(|()| Uuid::now_v7());
    let names = ["busy", "rare", "none", "elsewhere"];
    let mut builds = Vec::new();
    for (project, name) in projects.iter().zip(names) {
        let env = if name == "elsewhere" {
            &other_env
        } else {
            &env_id
        };
        db::Project::insert_project(&db, project, env, name, &user_id)
            .await
            .expect("project");
        let ids = [Uuid::now_v7(), Uuid::now_v7()];
        for id in &ids {
            db::Build::insert_build(&db, id, project, "hash", 0, 1, &user_id)
                .await
                .expect("build");
        }
        builds.push(ids);
    }

    let newest = DateTime::from_timestamp(Utc::now().timestamp() - 3600, 0).unwrap();
    let (mut streams, mut runs) = (Vec::new(), Vec::new());
    for i in 0..STREAMS {
        let stream_id = Uuid::now_v7();
        // Two streams start together, and so do up to four runs.
        let started = newest - Duration::minutes(i as i64 / 2 * 2);
        insert_stream(&db, stream_id, env_id, started).await;
        streams.push((stream_id, started));
        let mut in_projects = Vec::new();
        if i % 7 != 3 && i % 11 != 0 {
            in_projects.extend(vec![0; 4 + i % 3]);
        }
        if [5, 120, 230, 231, 299].contains(&i) {
            in_projects.push(1);
        }
        for project in in_projects {
            let n = runs.len();
            let run = RunRow {
                run_id: Uuid::now_v7(),
                stream_id,
                project,
                run_type: [
                    RunType::Call,
                    RunType::Event,
                    RunType::Task,
                    RunType::Schedule,
                ][n % 4]
                    .clone(),
                status: [
                    RunStatus::Succeeded,
                    RunStatus::Failed,
                    RunStatus::Succeeded,
                    RunStatus::Running,
                    RunStatus::Cancelled,
                ][n % 5]
                    .clone(),
                // Runs of neighboring streams interleave.
                start_time: started + Duration::seconds((n as i64 / 4 * 97) % 600),
            };
            insert_run(&db, &run, env_id, builds[project][n % 2], user_id).await;
            runs.push(run);
        }
    }
    streams.sort_by_key(|(stream_id, started)| std::cmp::Reverse((*started, *stream_id)));
    // Runs that start together come latest first in PostgreSQL, and in SQLite as
    // they were inserted.
    let latest_first = matches!(db, DatabasePool::Postgres(_));
    runs.sort_by(|a, b| {
        let tied = a.run_id.cmp(&b.run_id);
        let tied = if latest_first { tied.reverse() } else { tied };
        b.start_time.cmp(&a.start_time).then(tied)
    });
    // SQLite reads a project's listings from its runs up to 1000 of them, and
    // from the environment's past that. Both ways are listed here.
    assert!(runs.iter().filter(|run| run.project == 0).count() > 1000);

    // The newest of all, but in the other environment.
    let elsewhere = RunRow {
        run_id: Uuid::now_v7(),
        stream_id: Uuid::now_v7(),
        project: 3,
        run_type: RunType::Call,
        status: RunStatus::Failed,
        start_time: Utc::now(),
    };
    insert_stream(&db, elsewhere.stream_id, other_env, elsewhere.start_time).await;
    insert_run(&db, &elsewhere, other_env, builds[3][0], user_id).await;

    Listed {
        db: db.with_scope(DatabaseScope::Environment { org_id, env_id }),
        fixture,
        projects,
        names,
        streams,
        runs,
    }
}

const PAGES: [(i64, i64); 9] = [
    (0, 0),
    (1, 0),
    (20, 0),
    (20, 20),
    (20, 150),
    (20, 190),
    (100, 200),
    (1000, 0),
    (20, i64::MAX),
];

fn page<T: Clone>(rows: &[T], limit: i64, offset: i64) -> Vec<T> {
    let offset = usize::try_from(offset).unwrap();
    let limit = usize::try_from(limit).unwrap();
    rows.iter().skip(offset).take(limit).cloned().collect()
}

async fn runs_match(listed: &Listed) {
    type Names = Option<&'static [&'static str]>;
    let filters: [(Names, Names); 7] = [
        (None, None),
        (Some(&[]), Some(&[])),
        (Some(&["failed"]), None),
        (Some(&["failed", "cancelled"]), Some(&["event", "schedule"])),
        (None, Some(&["call"])),
        (None, Some(&["task"])),
        (Some(&["bogus"]), None),
    ];
    let cutoffs = [
        None,
        Some(listed.streams[100].1),
        Some(Utc::now() + Duration::days(2)),
    ];
    for (project, project_id) in listed.projects.iter().enumerate() {
        for (statuses, types) in filters {
            for cutoff in cutoffs {
                let kept = |names: Names, name: &str| {
                    names.is_none_or(|names| names.is_empty() || names.contains(&name))
                };
                let expected: Vec<Uuid> = listed
                    .runs
                    .iter()
                    .filter(|run| {
                        run.project == project
                            && run.run_type != RunType::Task
                            && kept(statuses, run.status.as_str())
                            && kept(types, run.run_type.as_str())
                            && cutoff.is_none_or(|cutoff| run.start_time >= cutoff)
                    })
                    .map(|run| run.run_id)
                    .collect();
                let case = format!(
                    "{} {statuses:?} {types:?} {cutoff:?}",
                    listed.names[project]
                );
                let scope = RunScope::project(Some(project_id));
                let env_id = &listed.fixture.env_id;
                let count = Run::get_filtered_count_by_env(
                    &listed.db, env_id, statuses, types, cutoff, scope, None,
                )
                .await
                .expect(&case);
                assert_eq!(count as usize, expected.len(), "{case}");
                for (limit, offset) in PAGES {
                    let runs = Run::get_filtered_runs_by_env(
                        &listed.db,
                        env_id,
                        statuses,
                        types,
                        cutoff,
                        scope,
                        None,
                        Some(limit),
                        Some(offset),
                    )
                    .await
                    .expect(&case);
                    let ids: Vec<Uuid> = runs.iter().map(|run| run.run_id).collect();
                    assert_eq!(
                        ids,
                        page(&expected, limit, offset),
                        "{case} {limit} {offset}"
                    );
                    for run in runs {
                        assert_eq!(run.project_id, Some(*project_id), "{case}");
                        assert_eq!(
                            run.project_name.as_deref(),
                            Some(listed.names[project]),
                            "{case}"
                        );
                    }
                }
            }
        }
    }
}

async fn streams_match(listed: &Listed) {
    let projects_of = |stream_id: Uuid| {
        let mut projects: Vec<usize> = listed
            .runs
            .iter()
            .filter(|run| run.stream_id == stream_id)
            .map(|run| run.project)
            .collect();
        projects.sort();
        projects.dedup();
        projects
    };
    let env_id = &listed.fixture.env_id;
    let cutoffs = [
        None,
        Some(listed.streams[100].1),
        Some(listed.streams[250].1),
        Some(Utc::now() + Duration::days(2)),
    ];
    for project in [None, Some(0), Some(1), Some(2), Some(3)] {
        let project_id = project.map(|project: usize| &listed.projects[project]);
        for cutoff in cutoffs {
            // A digit that most of the streams' IDs contain.
            let id = listed.streams[230].0.simple().to_string();
            for search in [None, Some(&id[31..])] {
                let expected: Vec<Uuid> = listed
                    .streams
                    .iter()
                    .filter(|(stream_id, started)| {
                        project.is_none_or(|project| projects_of(*stream_id).contains(&project))
                            && cutoff.is_none_or(|cutoff| *started >= cutoff)
                            && search.is_none_or(|text| stream_id.to_string().contains(text))
                    })
                    .map(|(stream_id, _)| *stream_id)
                    .collect();
                let case = format!("{project:?} {cutoff:?} {search:?}");
                let count = StreamSummary::get_count_by_env_filtered(
                    &listed.db, env_id, project_id, cutoff, search,
                )
                .await
                .expect(&case);
                assert_eq!(count as usize, expected.len(), "{case}");
                for (limit, offset) in PAGES {
                    let streams = StreamSummary::get_streams_by_env_filtered(
                        &listed.db,
                        env_id,
                        project_id,
                        cutoff,
                        search,
                        Some(limit),
                        Some(offset),
                    )
                    .await
                    .expect(&case);
                    let ids: Vec<Uuid> = streams.iter().map(|stream| stream.stream_id).collect();
                    assert_eq!(
                        ids,
                        page(&expected, limit, offset),
                        "{case} {limit} {offset}"
                    );
                    if limit != 20 || offset > 20 || search.is_some() {
                        continue;
                    }
                    for stream in streams {
                        let mut names: Vec<String> = stream
                            .project_names
                            .as_ref()
                            .and_then(|names| names.as_array())
                            .expect(&case)
                            .iter()
                            .filter_map(|name| name.as_str().map(String::from))
                            .collect();
                        names.sort();
                        let expected: Vec<&str> = projects_of(stream.stream_id)
                            .into_iter()
                            .map(|project| listed.names[project])
                            .collect();
                        assert_eq!(names, expected, "{case}");
                        let alone = StreamSummary::get_stream(&listed.db, &stream.stream_id)
                            .await
                            .expect(&case);
                        assert_eq!(format!("{alone:?}"), format!("{stream:?}"), "{case}");
                    }
                }
            }
        }
    }
}

/// Read every page of a listing, and check that no row comes twice. Returns how
/// many came.
macro_rules! page_through {
    (|$offset:ident| $page:expr) => {{
        let mut ids: Vec<Uuid> = Vec::new();
        loop {
            let $offset = ids.len() as i64;
            let page: Vec<Uuid> = $page;
            if page.is_empty() {
                break;
            }
            ids.extend(page);
        }
        let rows = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), rows);
        rows as i64
    }};
}

/// Rows that share a timestamp have no order of their own. Paging still shows
/// each of them once.
async fn tied_rows_come_once(listed: &Listed) {
    const LIMIT: i64 = 20;
    let (db, fixture) = (&listed.db, &listed.fixture);
    let env_id = &fixture.env_id;
    let at = DateTime::from_timestamp(1_790_000_000, 0).unwrap();
    execute!(
        db,
        "UPDATE stream SET created_at = $1, started_at = $2",
        at,
        at
    );
    execute!(db, "UPDATE run SET start_time = $1", at);
    const ROWS: i64 = 130;
    for i in 0..ROWS {
        execute!(
            db,
            "INSERT INTO file (file_id, path, size, storage_backend, storage_path, org_id, \
             env_id, created_by_user_id, updated_at) VALUES ($1, $2, 1, 'local', $3, $4, $5, $6, $7)",
            Uuid::new_v4(),
            format!("listed/{i}"),
            format!("files/{i}"),
            fixture.org_id,
            fixture.env_id,
            fixture.user_id,
            at
        );
        execute!(
            db,
            "INSERT INTO alert (alert_id, org_id, env_id, channel, data, created_at) \
             VALUES ($1, $2, $3, 'listed', '{}', $4)",
            Uuid::new_v4(),
            fixture.org_id,
            fixture.env_id,
            at
        );
        // Task lists read each status on its own, then merge them.
        execute!(
            db,
            "INSERT INTO task (task_id, env_id, stream_id, build_id, task_status_id, \
             function_name, created_at) VALUES ($1, $2, $3, $4, $5, '::app/listed', $6)",
            Uuid::new_v4(),
            fixture.env_id,
            listed.streams[0].0,
            fixture.build_id,
            [
                TaskStatus::Queued,
                TaskStatus::Running,
                TaskStatus::Completed
            ][i as usize % 3]
                .as_id(),
            at
        );
    }

    for project_id in [None, Some(&listed.projects[0]), Some(&listed.projects[1])] {
        let scope = RunScope::project(project_id);
        for statuses in [None, Some(&["failed", "succeeded"][..])] {
            let rows = page_through!(|offset| {
                Run::get_filtered_runs_by_env(
                    db,
                    env_id,
                    statuses,
                    None,
                    None,
                    scope,
                    None,
                    Some(LIMIT),
                    Some(offset),
                )
                .await
                .expect("a page of runs")
                .iter()
                .map(|run| run.run_id)
                .collect()
            });
            let count =
                Run::get_filtered_count_by_env(db, env_id, statuses, None, None, scope, None)
                    .await
                    .expect("count runs");
            assert_eq!(rows, count, "{project_id:?} {statuses:?}");
        }
        let rows = page_through!(|offset| {
            StreamSummary::get_streams_by_env_filtered(
                db,
                env_id,
                project_id,
                None,
                None,
                Some(LIMIT),
                Some(offset),
            )
            .await
            .expect("a page of streams")
            .iter()
            .map(|stream| stream.stream_id)
            .collect()
        });
        let count = StreamSummary::get_count_by_env_filtered(db, env_id, project_id, None, None)
            .await
            .expect("count streams");
        assert_eq!(rows, count, "{project_id:?}");
    }
    let files = page_through!(|offset| {
        list_files_by_env(db, *env_id, None, None, Some(LIMIT), Some(offset))
            .await
            .expect("a page of files")
            .iter()
            .map(|file| file.file_id)
            .collect()
    });
    assert_eq!(files, ROWS);
    let alerts = page_through!(|offset| {
        Alert::get_by_org_paginated(db, &fixture.org_id, LIMIT, offset)
            .await
            .expect("a page of alerts")
            .iter()
            .map(|alert| alert.alert_id)
            .collect()
    });
    assert_eq!(alerts, ROWS);
    for (statuses, expected) in [
        (None, ROWS),
        (Some(&["queued", "running", "completed"][..]), ROWS),
        (Some(&["queued"][..]), (ROWS + 2) / 3),
    ] {
        for search in [None, Some("listed")] {
            let tasks = page_through!(|offset| {
                Task::get_filtered_by_env(db, env_id, statuses, None, None, search, LIMIT, offset)
                    .await
                    .expect("a page of tasks")
                    .iter()
                    .map(|task| task.task_id)
                    .collect()
            });
            assert_eq!(tasks, expected, "{statuses:?} {search:?}");
        }
    }
}

/// A stream's own page lists its runs, in the same way.
async fn tied_runs_of_a_stream_come_once(listed: &Listed) {
    let (db, env_id) = (&listed.db, &listed.fixture.env_id);
    const ROWS: i64 = 130;
    let stream_id = Uuid::now_v7();
    let start_time = DateTime::from_timestamp(1_790_000_000, 0).unwrap();
    insert_stream(db, stream_id, *env_id, start_time).await;
    for _ in 0..ROWS {
        let run = RunRow {
            run_id: Uuid::new_v4(),
            stream_id,
            project: 0,
            run_type: RunType::Event,
            status: RunStatus::Succeeded,
            start_time,
        };
        insert_run(
            db,
            &run,
            *env_id,
            listed.fixture.build_id,
            listed.fixture.user_id,
        )
        .await;
    }
    let runs = page_through!(|offset| {
        Run::get_runs_by_stream(db, &stream_id, env_id, Some(20), Some(offset))
            .await
            .expect("a page of a stream's runs")
            .iter()
            .map(|run| run.run_id)
            .collect()
    });
    assert_eq!(runs, ROWS);
}

/// A listing goes by when a stream started, which is what it shows.
async fn streams_go_by_their_start(listed: &Listed) {
    execute!(
        &listed.db,
        "UPDATE stream SET created_at = $1",
        DateTime::from_timestamp(1_790_000_000, 0).unwrap()
    );
    streams_match(listed).await;
    let streams =
        Stream::get_streams_by_env(&listed.db, &listed.fixture.env_id, Some(20), Some(20))
            .await
            .expect("a page of streams");
    let ids: Vec<Uuid> = streams.iter().map(|stream| stream.stream_id).collect();
    let expected: Vec<Uuid> = listed.streams.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, page(&expected, 20, 20));
}

async fn listings_match(db: DatabasePool) {
    let listed = seed(db).await;
    runs_match(&listed).await;
    streams_match(&listed).await;
    streams_go_by_their_start(&listed).await;
    tied_rows_come_once(&listed).await;
    tied_runs_of_a_stream_come_once(&listed).await;
}

#[tokio::test]
async fn sqlite_project_listings_keep_their_rows_and_order() {
    let conf = hot::val!({"uri": "sqlite::memory:"});
    let db = db::create_db_pool(&conf).await.expect("connect");
    let DatabasePool::Sqlite(pool) = &db else {
        panic!("Expected SQLite")
    };
    let migrations = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../resources/db/sqlite/migrations");
    sqlx::migrate::Migrator::new(migrations)
        .await
        .expect("migrations")
        .run(pool)
        .await
        .expect("migrate");
    listings_match(db).await;
}

#[tokio::test]
async fn postgres_project_listings_keep_their_rows_and_order() {
    let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
        eprintln!("skipping: HOT_TEST_POSTGRES_URI not set");
        return;
    };
    let admin = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&admin_uri)
        .await
        .expect("connect to the fixture database");
    let name = format!("hot_listings_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .expect("create the test database");
    let (server, _) = admin_uri.rsplit_once('/').expect("a database in the URI");
    let conf = hot::val!({"uri": format!("{server}/{name}"), "rls": {"enforce": false}});
    db::run_migrations(&conf).await.expect("migrate");
    let db = db::create_db_pool(&conf).await.expect("connect");
    listings_match(db).await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {name} WITH (FORCE)"
    )))
    .execute(&admin)
    .await
    .expect("drop the test database");
}
