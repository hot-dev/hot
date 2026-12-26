//! How `hot run` records the end of a run that a parallel branch, or an
//! `exit`, brings about, interpreted and compiled.
use std::path::Path;
use std::process::{Command, Output, Stdio};

const ENGINES: &[(&str, &str)] = &[("HOT_JIT", "off"), ("HOT_JIT_THRESHOLD", "1")];

/// Runs `program` as a file, recording it in a database of its own.
fn run_recorded(
    dir: &Path,
    program: &str,
    engine: (&str, &str),
    emitter: &str,
) -> (Output, Vec<(i64, String)>) {
    std::fs::write(dir.join("run.hot"), program).unwrap();
    std::fs::write(dir.join("hot.hot"), "::hot::conf ns\n").unwrap();
    let home = dir.join(".test-hot-home");
    std::fs::create_dir_all(&home).unwrap();
    let pkg = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../hot/pkg");
    std::os::unix::fs::symlink(pkg.canonicalize().unwrap(), home.join("pkg")).unwrap();
    let uri = format!("sqlite:{}", dir.join("records.db").display());
    let output = Command::new(env!("CARGO_BIN_EXE_hot"))
        .args([
            "run",
            "run.hot",
            "--emitter.type",
            emitter,
            "--db.uri",
            &uri,
        ])
        .current_dir(dir)
        .env("HOT_HOME", &home)
        .env("NO_COLOR", "1")
        .env(engine.0, engine.1)
        .stdin(Stdio::null())
        .output()
        .expect("run hot");
    let runs = tokio::runtime::Runtime::new().unwrap().block_on(async {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect(&uri)
            .await
            .expect("open the run's database");
        sqlx::query_as("SELECT status_id, COALESCE(CAST(result AS TEXT), '') FROM run")
            .fetch_all(&pool)
            .await
            .unwrap()
    });
    (output, runs)
}

/// Runs `body` in a function under each engine, and checks its process's exit
/// code, its run's status and what its run's result says.
fn assert_ends(body: &str, code: Option<i32>, status: hot::db::RunStatus, says: &str) {
    for engine in ENGINES {
        let dir = tempfile::tempdir().unwrap();
        let program = format!("::app ns\nf fn (n: Int): Any {{ {body} }}\nf(3)\n");
        let (output, runs) = run_recorded(dir.path(), &program, *engine, "db");
        let shown = format!(
            "{engine:?} {body}: {runs:?}\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        match code {
            Some(code) => assert_eq!(output.status.code(), Some(code), "{shown}"),
            None => assert!(!output.status.success(), "{shown}"),
        }
        assert_eq!(runs.len(), 1, "{shown}");
        assert_eq!(runs[0].0, i64::from(status.as_id()), "{shown}");
        assert!(runs[0].1.contains(says), "{shown}");
    }
}

#[test]
fn an_exit_records_the_end_of_its_run() {
    use hot::db::RunStatus::{Failed, Succeeded};
    assert_ends("exit(n)", Some(3), Failed, "Process exited with code 3");
    assert_ends("exit(0)", Some(0), Succeeded, "");
    for flow in [
        "parallel { a exit(n) b add(n, 1) }",
        "r parallel { a exit(n) b exit(n) } r",
    ] {
        assert_ends(flow, Some(3), Failed, "Process exited with code 3");
    }
    assert_ends("parallel { a exit(0) b add(n, 1) }", Some(0), Succeeded, "");
}

/// The run's row is opened for `hot run` itself, so it has an end without an
/// emitter to write one.
#[test]
fn an_exit_ends_a_run_that_has_no_emitter() {
    use hot::db::RunStatus::{Failed, Succeeded};
    for (code, status) in [(3, Failed), (0, Succeeded)] {
        let dir = tempfile::tempdir().unwrap();
        let program = format!("::app ns\nexit({code})\n");
        let (output, runs) = run_recorded(dir.path(), &program, ENGINES[0], "none");
        assert_eq!(output.status.code(), Some(code));
        assert_eq!(runs, [(i64::from(status.as_id()), String::new())]);
    }
}

#[test]
fn a_cancel_in_a_parallel_branch_cancels_the_run() {
    use hot::db::RunStatus::{Cancelled, Failed};
    for flow in [
        r#"cancel("called off")"#,
        r#"parallel { a cancel("called off") b add(n, 1) }"#,
        r#"r parallel { a parallel { c cancel("called off") d 1 } b add(n, 1) } r"#,
    ] {
        assert_ends(flow, None, Cancelled, "called off");
    }
    assert_ends(
        r#"parallel { a fail("broke") b add(n, 1) }"#,
        None,
        Failed,
        "broke",
    );
}
