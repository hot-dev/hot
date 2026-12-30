//! `hot run` starts from the program an earlier run saved, once the same
//! program has run twice, and gives what compiling it gives.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Folder {
    temp: tempfile::TempDir,
}

/// What a run printed, and whether it compiled its program.
#[derive(Debug, PartialEq)]
struct Ran {
    succeeded: bool,
    stdout: String,
    stderr: String,
    compiled: bool,
    /// Whether it had to compile, as it ran, what its program left out.
    completed: bool,
}

impl Ran {
    /// What the program printed first. After it comes the run's result, the
    /// last value of the program.
    fn first_line(&self) -> &str {
        self.stdout.lines().next().unwrap_or_default()
    }
}

impl Folder {
    fn new(files: &[(&str, &str)]) -> Self {
        let folder = Self {
            temp: tempfile::tempdir().unwrap(),
        };
        let home = folder.home();
        std::fs::create_dir_all(&home).unwrap();
        let pkg = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../hot/pkg");
        std::os::unix::fs::symlink(pkg.canonicalize().unwrap(), home.join("pkg")).unwrap();
        for (name, content) in files {
            folder.write(name, content);
        }
        folder
    }

    fn home(&self) -> PathBuf {
        self.temp.path().join("home")
    }

    fn write(&self, name: &str, content: &str) {
        let path = self.temp.path().join("work").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn saved(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.home().join("cache/run"))
            .map(|entries| entries.map(|entry| entry.unwrap().path()).collect())
            .unwrap_or_default()
    }

    fn run(&self, args: &[&str]) -> Ran {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hot"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("HOT_") {
                command.env_remove(name);
            }
        }
        let output = command
            .arg("run")
            .args(args)
            .current_dir(self.temp.path().join("work"))
            .env("HOT_HOME", self.home())
            .env("NO_COLOR", "1")
            .env("DEBUG_TIMING", "1")
            .stdin(Stdio::null())
            .output()
            .expect("run hot");
        let stderr = String::from_utf8_lossy(&output.stderr);
        // What `DEBUG_TIMING` prints.
        let is_timing = |line: &&str| {
            ["phase ", "⏱", "Package cache: ", "Parse cache: "]
                .iter()
                .any(|start| line.starts_with(start))
        };
        Ran {
            succeeded: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: stderr
                .lines()
                .filter(|line| !is_timing(line))
                .collect::<Vec<_>>()
                .join("\n"),
            compiled: stderr.contains("phase compile-program (total)"),
            completed: stderr.contains("phase compile-left-out"),
        }
    }

    /// Run three times: two that compile, and one from the saved program that
    /// gives the same. Only the first may find that it left too much out.
    fn run_until_saved(&self, args: &[&str]) -> Ran {
        let first = self.run(args);
        assert!(first.compiled, "{first:?}");
        let again = Ran {
            completed: false,
            ..first
        };
        assert_eq!(self.run(args), again);
        let expected = Ran {
            compiled: false,
            ..again
        };
        assert_eq!(self.run(args), expected);
        assert_eq!(self.run(args), expected);
        expected
    }
}

/// Reads what a run could lose on the way to a file and back: types and their
/// constructors, defaults and lazy arguments, closures, variants, constants of
/// each kind, functions looked up by name, and the syntax tree itself.
const VARIED: &str = r#"::varied ns

::meta ::hot::meta

Point type { x: Int, y: Int }
Small type Int where lt(%, 10)
Shape enum { Round(Point), Flat }

area fn match (shape: Shape): Int {
    Shape.Round => { mul(shape.x, 3) }
    Shape.Flat => { 0 }
}

scaled
meta { doc: "Scales.", core: false }
fn
(n: Int, by: Int): Int { mul(n, by) },
(n: Int): Int { scaled(n, 10) }

either fn (test: Any, lazy then: Any): Any { if(test, do then, "neither") }

origin Point({x: 1, y: 2})
by-name ::hot::lang/call(::varied/scaled, [4])
offset 7

println(add(origin.x, origin.y))
println(map([1, 2, 3], (n) { add(n, offset) }))
println(reduce(range(0, 200), (sum, n) { add(sum, scaled(n, 2)) }, 0))
println([area(Shape.Round(Point({x: 5, y: 0}))), area(Shape.Flat)])
println(by-name)
println([1.5, "text", null, true, {a: [1, {b: 2}]}])
println(either(true, add(1, 1)))
println(::meta/get(scaled).doc)
println(is-type(Small(3), Small))
println(map(["a"], concat("::hot::str/upper", "case")))
println(`a ${offset} b`)
"#;

#[test]
fn a_saved_program_runs_as_the_compiled_one_does() {
    let folder = Folder::new(&[("varied.hot", VARIED)]);
    let ran = folder.run_until_saved(&["varied.hot"]);
    assert!(ran.succeeded, "{ran:?}");
    assert!(
        ran.stdout
            .starts_with("3\n[8, 9, 10]\n39800\n[15, 0]\n40\n"),
        "{ran:?}"
    );
    assert!(
        ran.stdout.contains("Scales.\ntrue\n[\"A\"]\na 7 b\n"),
        "{ran:?}"
    );
    assert_eq!(folder.saved().len(), 1);
}

#[test]
fn a_program_that_needs_what_it_left_out_is_saved_with_it() {
    let source = "::made ns\n\n\
         name concat(\"::hot::str/pad-\", \"start\")\n\
         println(::hot::lang/call(name, [\"7\", 3, \"0\"]))\n";
    let folder = Folder::new(&[("made.hot", source)]);
    let first = folder.run(&["made.hot"]);
    assert_eq!(first.first_line(), "007", "{first:?}");
    assert!(first.compiled && first.completed, "{first:?}");

    // An edit starts over, and is found out again.
    folder.write("made.hot", &source.replace("7", "8"));
    let edited = folder.run(&["made.hot"]);
    assert_eq!(edited.first_line(), "008", "{edited:?}");
    assert!(edited.completed, "{edited:?}");

    for compiled in [true, false, false] {
        let expected = Ran {
            compiled,
            completed: false,
            succeeded: true,
            stdout: edited.stdout.clone(),
            stderr: edited.stderr.clone(),
        };
        assert_eq!(folder.run(&["made.hot"]), expected);
    }
    assert_eq!(folder.saved().len(), 1);
}

#[test]
fn what_a_native_calls_is_not_left_out() {
    // `update` stands for a call of `assoc`, and `in` calls `in-results`
    // where it meets a Result. Neither program names what is called.
    for (source, expected) in [
        (
            "println(update({a: 1}, \"a\", (v) { ok(add(v, 1)) }))\n",
            "{a: 2}",
        ),
        ("println(in(1, [ok(1), 2]))\n", "true"),
    ] {
        let folder = Folder::new(&[("native.hot", &format!("::native ns\n\n{source}"))]);
        let first = folder.run(&["native.hot"]);
        assert!(first.succeeded && !first.completed, "{first:?}");
        assert_eq!(first.first_line(), expected, "{first:?}");
    }
}

#[test]
fn a_program_that_fails_as_it_runs_fails_the_same_when_saved() {
    let source = "::failing ns\n\n\
         check fn (n: Int): Int { if(gt(n, 1), fail(\"too many\", {n: n}), n) }\n\
         println(\"before\")\n\
         check(2)\n";
    let ran = Folder::new(&[("failing.hot", source)]).run_until_saved(&["failing.hot"]);
    assert!(!ran.succeeded);
    assert_eq!(ran.stdout, "before\n");
    assert!(ran.stderr.contains("too many"), "{ran:?}");
}

#[test]
fn a_change_to_any_file_the_program_loads_is_compiled() {
    let folder = Folder::new(&[
        ("main.hot", "::main ns\n\nprintln(::other/value)\n"),
        ("other.hot", "::other ns\n\nvalue 1\n"),
    ]);
    assert_eq!(folder.run_until_saved(&["main.hot"]).first_line(), "1");

    folder.write("other.hot", "::other ns\n\nvalue 2\n");
    let edited = folder.run(&["main.hot"]);
    assert!(edited.compiled);
    assert_eq!(edited.first_line(), "2");

    folder.write("added.hot", "::added ns\n\nvalue 3\n");
    folder.write("main.hot", "::main ns\n\nprintln(::added/value)\n");
    assert_eq!(folder.run_until_saved(&["main.hot"]).first_line(), "3");

    std::fs::remove_file(folder.temp.path().join("work/added.hot")).unwrap();
    let removed = folder.run(&["main.hot"]);
    assert!(!removed.succeeded, "{removed:?}");

    // One script has one file, however often it changes.
    assert_eq!(folder.saved().len(), 1);
}

#[test]
fn each_script_of_a_folder_runs_its_own_program() {
    let folder = Folder::new(&[
        ("one.hot", "::one ns\n\nname \"one\"\nname\n"),
        ("two.hot", "::two ns\n\nname \"two\"\nname\n"),
    ]);
    let one = folder.run_until_saved(&["one.hot"]);
    let two = folder.run_until_saved(&["two.hot"]);
    assert_eq!((one.first_line(), two.first_line()), ("\"one\"", "\"two\""));
    assert_eq!(folder.run(&["one.hot"]), one);
    // A script's name is in its errors, so each way to write it has its own.
    assert_eq!(folder.run_until_saved(&["./one.hot"]), one);
    assert_eq!(folder.run(&["one.hot"]), one);
    assert_eq!(folder.run(&["./one.hot"]), one);
}

#[test]
fn a_required_context_variable_is_checked_on_every_run() {
    let folder = Folder::new(&[
        (
            "keyed.hot",
            "::keyed ns\n\n\
             ::ctx ::hot::ctx\n\n\
             read meta { ctx: { \"my.key\": { required: true } } }\n\
             fn (): Any { ::ctx/get(\"my.key\") }\n\
             println(is-null(read()))\n",
        ),
        (
            "set.ctx.hot",
            "::hot::run::ctx ns\n\n::hot::ctx/set({\"my.key\": \"secret-value\"})\n",
        ),
    ]);
    let with_key = ["--ctx", "set.ctx.hot", "keyed.hot"];
    let missing = folder.run(&["keyed.hot"]);
    assert!(!missing.succeeded);
    assert!(missing.stderr.contains("my.key"), "{missing:?}");

    let ran = folder.run_until_saved(&with_key);
    assert!(ran.succeeded, "{ran:?}");
    assert_eq!(ran.first_line(), "false");
    assert_eq!(folder.run(&["keyed.hot"]), missing);
}

#[test]
fn a_damaged_saved_program_is_compiled_again() {
    let folder = Folder::new(&[("main.hot", "::main ns\n\nprintln(\"ran\")\n")]);
    folder.run_until_saved(&["main.hot"]);
    let [saved] = &folder.saved()[..] else {
        panic!("one saved program");
    };
    let whole = std::fs::read(saved).unwrap();
    let mut flipped = whole.clone();
    let middle = flipped.len() / 2;
    flipped[middle] ^= 0xff;
    for damaged in [&whole[..whole.len() / 2], &flipped] {
        std::fs::write(saved, damaged).unwrap();
        let ran = folder.run(&["main.hot"]);
        assert!(ran.compiled && ran.succeeded, "{ran:?}");
        assert_eq!(ran.first_line(), "ran");
    }
    folder.run_until_saved_again(&["main.hot"]);
}

impl Folder {
    /// The run before was compiled and noted: the next one saves.
    fn run_until_saved_again(&self, args: &[&str]) {
        assert!(self.run(args).compiled);
        assert!(!self.run(args).compiled);
    }
}
