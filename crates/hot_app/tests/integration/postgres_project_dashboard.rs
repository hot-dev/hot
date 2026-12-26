//! A project's dashboard charts and agent health on PostgreSQL, read through
//! the restricted runtime login and checked against their plain definitions.
//!
//! `privileged_fixture` says when this test skips and when it fails: without
//! `HOT_TEST_POSTGRES_URI` it skips, and it must name a login that can create
//! databases and roles.

use crate::privileged_fixture::{self, PrivilegedDb, TestResult};
use axum::http::StatusCode;
use hot::db::{self, DatabaseScope, agent::AgentStats};
use hot_app::test_support::TestClient;
use serde_json::Value;
use sqlx::Executor;
use uuid::Uuid;

#[tokio::test]
async fn project_charts_and_agent_health_match_their_definitions() -> TestResult {
    let Ok(admin_uri) = std::env::var("HOT_TEST_POSTGRES_URI") else {
        eprintln!("skipping PostgreSQL project dashboard test: HOT_TEST_POSTGRES_URI not set");
        return Ok(());
    };
    let postgres = PrivilegedDb::create(&admin_uri, "hot_app_dashboard").await?;
    // Clean up after a failed assertion too, then report it.
    let outcome = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
        charts_and_agent_health(&postgres),
    ))
    .await;
    let cleaned = postgres.destroy().await;
    privileged_fixture::report(outcome, cleaned)
}

/// Sum of a chart's numbers.
fn total(values: &Value) -> f64 {
    values
        .as_array()
        .expect("chart values")
        .iter()
        .map(|value| value.as_f64().expect("a number"))
        .sum()
}

async fn charts_and_agent_health(postgres: &PrivilegedDb) -> TestResult {
    let admin = &postgres.admin;
    let [user, org, env, a, b, empty] = [(); 6].map(|_| Uuid::new_v4());
    // 600 events over 90 days, four to a stream. Project a has two builds; its
    // runs handle every third event, some of them twice, the retry a day later.
    // Project b handles another third, and some of a's events as well. The rest
    // are unhandled, or only ran a task in their stream.
    admin
        .execute(sqlx::AssertSqlSafe(format!(
            "SET search_path = hot, public;
             INSERT INTO \"user\"(user_id,email,name,created_by_user_id)
             VALUES ('{user}','{user}@dashboard.example.test','Administrator','{user}');
             INSERT INTO org(org_id,name,slug,org_type,created_by_user_id)
             VALUES ('{org}','Dashboard','dash-{user}','organization','{user}');
             INSERT INTO org_user(org_id,user_id,org_user_role_id,created_by_user_id)
             VALUES ('{org}','{user}',2,'{user}');
             INSERT INTO env(env_id,org_id,name,created_by_user_id) VALUES ('{env}','{org}','main','{user}');
             INSERT INTO project(project_id,env_id,name,created_by_user_id)
             VALUES ('{a}','{env}','a','{user}'),('{b}','{env}','b','{user}'),('{empty}','{env}','empty','{user}');
             CREATE TEMP TABLE b(n int, id uuid);
             INSERT INTO b VALUES (0,gen_random_uuid()),(1,gen_random_uuid()),(2,gen_random_uuid());
             INSERT INTO build(build_id,project_id,hash,size,deployed,runtime_status,created_by_user_id)
             SELECT id, CASE WHEN n < 2 THEN '{a}'::uuid ELSE '{b}'::uuid END, 'h'||n, 0, n <> 0, 'ready', '{user}' FROM b;
             INSERT INTO agent(build_id,env_id,namespace,type_name,name)
             SELECT id, '{env}'::uuid, '::demo', t, NULL FROM b, unnest(ARRAY['Busy','Idle']) t WHERE n = 1
             UNION ALL SELECT id, '{env}'::uuid, '::demo', 'Retired', NULL FROM b WHERE n = 0
             UNION ALL SELECT id, '{env}'::uuid, '::demo', 'Other', 'Other agent' FROM b WHERE n = 2;
             CREATE TEMP TABLE e AS
             SELECT i, gen_random_uuid() AS id, i / 4 AS s,
                    now() - i * interval '3.6 hours' - interval '7 minutes' AS at
             FROM generate_series(0, 599) i;
             CREATE TEMP TABLE s AS SELECT s AS n, gen_random_uuid() AS id, min(at) AS at FROM e GROUP BY s;
             INSERT INTO stream(stream_id,env_id,created_at) SELECT id, '{env}', at FROM s;
             INSERT INTO event(event_id,env_id,stream_id,event_type,event_data,event_time,created_at,created_by_user_id,handled)
             SELECT e.id, '{env}', s.id,
                    CASE WHEN i % 7 = 0 THEN 'hot:deploy:activated' ELSE 'demo:' || i % 3 END,
                    '{{}}', e.at, e.at, '{user}', i % 3 <> 2
             FROM e JOIN s ON s.n = e.s;
             INSERT INTO run(env_id,stream_id,build_id,run_type_id,event_id,start_time,stop_time,status_id,agent_type)
             SELECT '{env}', s.id, b.id, 2, e.id, e.at + r.late, e.at + r.late + interval '1 second',
                    CASE WHEN i % 5 = 0 THEN 3 ELSE 2 END,
                    CASE WHEN i % 4 < 2 THEN '::demo/' || CASE b.n WHEN 0 THEN 'Retired' WHEN 1 THEN 'Busy' ELSE 'Other' END END
             FROM e JOIN s ON s.n = e.s
             JOIN (VALUES (0, interval '20 milliseconds'), (1, interval '1 day')) r(retry, late) ON r.retry = 0 OR i % 15 = 0
             JOIN b ON (i % 3 = 0 AND b.n = i / 3 % 2) OR (i % 3 = 1 AND b.n = 2) OR (i % 9 = 0 AND b.n = 2);
             INSERT INTO task(env_id,stream_id,build_id,function_name,created_at)
             SELECT '{env}', s.id, b.id, '::demo/work', s.at + interval '1 second'
             FROM s JOIN b ON b.n = s.n % 4;
             -- Handled either side of the 7-day cutoff by a worker whose clock is
             -- behind the database's.
             INSERT INTO stream(stream_id,env_id,created_at)
             VALUES ('{org}','{env}',now() - interval '7 days' + interval '5 minutes');
             INSERT INTO event(event_id,env_id,stream_id,event_type,event_data,event_time,created_at,created_by_user_id,handled)
             VALUES ('{org}','{env}','{org}','demo:skew','{{}}',now(),now() - interval '7 days' + interval '5 minutes','{user}',true);
             INSERT INTO run(env_id,stream_id,build_id,run_type_id,event_id,start_time)
             SELECT '{env}','{org}',id,2,'{org}',now() - interval '7 days' - interval '5 minutes' FROM b WHERE n = 1;"
        )))
        .await?;

    let runtime =
        db::create_db_pool(&hot::val!({"uri":postgres.runtime_uri.clone(),"schema":"hot"})).await?;
    let mut client = TestClient::new_with_db(
        runtime.clone(),
        hot::val!({"app":{"host":"localhost","port":4680},"db":{"uri":postgres.runtime_uri.clone(),"schema":"hot"}}),
    )
    .await;
    client.login_as(&user);

    let projects = [None, Some(a), Some(b), Some(empty)];
    for (range, days) in [
        ("P1D", Some(1)),
        ("P7D", Some(7)),
        ("P30D", Some(30)),
        ("all", None),
    ] {
        for project in projects {
            let case = format!("{range} of {project:?}");
            let mut query = format!("time_range={range}&time_unit=day");
            if let Some(project) = project {
                query.push_str(&format!("&project_id={project}"));
            }
            let mut read = async |chart: &str| -> Value {
                let response = client.get(&format!("/data/{chart}?{query}")).await;
                response.assert_status(StatusCode::OK);
                serde_json::from_str(&response.body).expect("a JSON chart")
            };
            let within = |column: &str| match days {
                Some(days) => format!("{column} >= now() - interval '{days} days'"),
                None => "true".to_string(),
            };
            let of_project = |row: &str| match project {
                Some(project) => format!(
                    "EXISTS (SELECT 1 FROM hot.build b WHERE b.build_id = {row}.build_id AND b.project_id = '{project}')"
                ),
                None => "true".to_string(),
            };
            let ran = "EXISTS (SELECT 1 FROM hot.run r WHERE r.event_id = e.event_id)";
            let events = format!(
                "FROM hot.event e WHERE {} AND ({} OR EXISTS (SELECT 1 FROM hot.run r WHERE r.event_id = e.event_id AND {}))",
                within("e.created_at"),
                project.is_none(),
                of_project("r"),
            );
            let expects = "e.event_type <> 'hot:deploy:activated'";
            let (all, handled, unhandled, charted, streams): (i64, i64, i64, i64, i64) =
                sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "SELECT count(*), count(*) FILTER (WHERE {ran}), count(*) FILTER (WHERE {expects} AND NOT {ran}),
                            count(*) FILTER (WHERE e.handled OR ({expects} AND {})),
                            (SELECT count(*) FROM hot.stream s WHERE {} AND ({} OR EXISTS (
                                SELECT 1 FROM hot.run r WHERE r.stream_id = s.stream_id AND {})
                                OR EXISTS (SELECT 1 FROM hot.task t WHERE t.stream_id = s.stream_id AND {})))
                     {events}",
                    project.is_none(),
                    within("s.created_at"),
                    project.is_none(),
                    of_project("r"),
                    of_project("t"),
                )))
                .fetch_one(admin)
                .await?;
            assert_eq!(
                all > 0,
                project != Some(empty),
                "{case}: the fixture has events"
            );

            let metrics = read("stream-metrics").await;
            let metric = |name: &str| metrics[name].as_i64().expect(name);
            assert_eq!(
                [
                    metric("total_events"),
                    metric("handled_events"),
                    metric("unhandled_events"),
                    metric("total_streams"),
                ],
                [all, handled, unhandled, streams],
                "{case}: stream-metrics"
            );
            for (chart, expected) in [
                ("event-activity-timeline", charted),
                ("event-type-timeline", all),
            ] {
                let read = read(chart).await;
                let sum: f64 = read["series"]
                    .as_array()
                    .expect("series")
                    .iter()
                    .map(|series| total(&series["data"]))
                    .sum();
                assert_eq!(sum, expected as f64, "{case}: {chart}");
            }
            let activity = read("stream-activity-timeline").await;
            assert_eq!(total(&activity["count"]), streams as f64, "{case}: streams");

            if project.is_some() {
                let (runs, handled): (f64, f64) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "SELECT coalesce(sum(runs), 0)::float8, coalesce(sum(events), 0)::float8 FROM (
                       SELECT avg(runs) AS runs, avg(events) AS events FROM (
                         SELECT s.created_at,
                                (SELECT count(*) FROM hot.run r WHERE r.stream_id = s.stream_id AND {0}) AS runs,
                                (SELECT count(DISTINCT r.event_id) FROM hot.run r WHERE r.stream_id = s.stream_id AND {0}) AS events
                         FROM hot.stream s WHERE {1} AND (EXISTS (SELECT 1 FROM hot.run r WHERE r.stream_id = s.stream_id AND {0})
                              OR EXISTS (SELECT 1 FROM hot.task t WHERE t.stream_id = s.stream_id AND {2}))
                       ) stream GROUP BY date_trunc('day', created_at AT TIME ZONE 'UTC')) day",
                    of_project("r"),
                    within("s.created_at"),
                    of_project("t"),
                )))
                .fetch_one(admin)
                .await?;
                let composition = read("stream-composition").await;
                for (name, expected) in [("avg_runs", runs), ("avg_events", handled)] {
                    assert!(
                        (total(&composition[name]) - expected).abs() < 1e-6,
                        "{case}: {name} {} is not {expected}",
                        composition[name]
                    );
                }
            }
        }
    }

    // Each deployed agent's runs, whether or not it has any; an agent only an
    // earlier build had is not listed.
    let scoped = runtime.with_scope(DatabaseScope::Environment {
        org_id: org,
        env_id: env,
    });
    for (project, expected) in [
        (None, vec!["::demo/Busy", "::demo/Idle", "::demo/Other"]),
        (Some(a), vec!["::demo/Busy", "::demo/Idle"]),
        (Some(b), vec!["::demo/Other"]),
        (Some(empty), vec![]),
    ] {
        for days in [Some(7), Some(45), None] {
            let cutoff = days.map(|days| chrono::Utc::now() - chrono::Duration::days(days));
            let mut health =
                AgentStats::get_per_agent_health(&scoped, &env, cutoff, project.as_ref()).await?;
            assert!(
                health.is_sorted_by_key(|agent| std::cmp::Reverse(agent.total_runs)),
                "busiest first"
            );
            health.sort_by(|x, y| x.qualified_name.cmp(&y.qualified_name));
            let names: Vec<&str> = health.iter().map(|x| x.qualified_name.as_str()).collect();
            assert_eq!(names, expected, "{project:?} {days:?}");
            for agent in health {
                let counts: (i64, i64, i64) = sqlx::query_as(
                    "SELECT count(*), count(*) FILTER (WHERE status_id = 2), count(*) FILTER (WHERE status_id = 3)
                     FROM hot.run WHERE agent_type = $1 AND start_time >= coalesce($2, '-infinity')",
                )
                .bind(&agent.qualified_name)
                .bind(cutoff)
                .fetch_one(admin)
                .await?;
                assert_eq!(
                    (agent.total_runs, agent.ok_runs, agent.err_runs),
                    counts,
                    "{} {days:?}",
                    agent.qualified_name
                );
                assert_eq!(counts.0 > 0, agent.qualified_name != "::demo/Idle");
            }
        }
    }
    Ok(())
}
