//! What the CLI tells someone who is setting up a project locally: the
//! command that sets a missing context variable, and the webhook URLs.
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn hot_binary() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_hot"))
}

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Projects alpha (the default) and beta, each with a webhook that needs a
/// context variable, and a database of their own that holds neither yet.
struct Workspace {
    dir: tempfile::TempDir,
    home: PathBuf,
}

impl Workspace {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join(".test-hot-home");
        std::fs::create_dir_all(&home).unwrap();
        let pkg = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../hot/pkg");
        std::os::unix::fs::symlink(pkg.canonicalize().unwrap(), home.join("pkg")).unwrap();
        let workspace = Self { dir, home };
        // Makes the database, and a project this configuration replaces.
        workspace.hot(&["init", "--name", "alpha"]);
        write(
            &workspace.dir.path().join("hot.hot"),
            "hot.project.alpha.src.paths [\"./alpha/src\"]\n\
             hot.project.beta.src.paths [\"./beta/src\"]\n\
             hot.set.project \"alpha\"\n\
             hot.api.port 4999\n",
        );
        for project in ["alpha", "beta"] {
            write(
                &workspace
                    .dir
                    .path()
                    .join(format!("{project}/src/{project}/hook.hot")),
                &format!(
                    "::{project}::hook ns\n\n\
                     HttpRequest ::hot::http/HttpRequest\n\
                     HttpResponse ::hot::http/HttpResponse\n\n\
                     on-lead\n\
                     meta {{\n\
                     \x20 webhook: {{service: \"{project}-leads\", path: \"/new\"}},\n\
                     \x20 ctx: {{\"{project}.token\": {{required: true}}}},\n\
                     }}\n\
                     fn (request: HttpRequest): HttpResponse {{\n\
                     \x20 HttpResponse({{status: 200, body: {{ok: true}}}})\n\
                     }}\n"
                ),
            );
        }
        workspace
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(self.dir.path())
            .env("HOT_HOME", &self.home)
            .env("NO_COLOR", "1")
            .env_remove("HOT_API_URL")
            .stdin(Stdio::null());
        command
    }

    /// Runs `hot`, which must succeed, and returns its standard output.
    fn hot(&self, args: &[&str]) -> String {
        let output = self.command(hot_binary()).args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", text(&output));
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Pastes a printed `hot ...` line into a shell.
    fn paste(&self, line: &str) -> String {
        let hot = hot_binary().parent().unwrap().display().to_string();
        let path = std::env::var("PATH").unwrap_or_default();
        let output = self
            .command("sh")
            .args(["-c", line])
            .env("PATH", format!("{hot}:{path}"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{line}: {}", text(&output));
        String::from_utf8_lossy(&output.stdout).into_owned()
    }
}

/// The indented `hot ctx set` command a message prints.
fn set_command(message: &str) -> &str {
    message
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("hot ctx set"))
        .unwrap_or_else(|| panic!("no set command: {message}"))
}

/// The one at the end of a warning's line.
fn set_command_in_warning(warning: &str) -> &str {
    let start = warning
        .find("hot ctx set")
        .unwrap_or_else(|| panic!("no set command: {warning}"));
    warning[start..].lines().next().unwrap()
}

/// Nothing has deployed these projects, as when someone sets the keys a new
/// project needs before its first `hot dev`.
#[test]
fn the_printed_ctx_command_sets_the_variable_when_pasted() {
    let workspace = Workspace::new();
    for (args, key) in [
        (vec!["ctx", "required", "--local"], "alpha.token"),
        // A project named on the command line stays named in the hint.
        (vec!["ctx", "required", "--local", "beta"], "beta.token"),
    ] {
        let before = workspace.hot(&args);
        assert!(before.contains("UNSET"), "{before}");
        workspace.paste(set_command(&before));
        let after = workspace.hot(&args);
        assert!(!after.contains("UNSET"), "{after}");
        assert!(after.contains(key), "{after}");
        assert!(!after.contains("hot ctx set"), "{after}");
    }
    let value = workspace.hot(&["ctx", "get", "beta.token", "-p", "beta", "--local"]);
    assert_eq!(value.trim(), "\"<value>\"");
}

#[test]
fn setting_a_variable_does_not_create_an_undefined_project() {
    let workspace = Workspace::new();
    let output = workspace
        .command(hot_binary())
        .args(["ctx", "set", "--local", "-p", "gamma", "a.key", "1"])
        .output()
        .unwrap();
    let out = text(&output);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(out.contains("Project 'gamma' not found"), "{out}");
    assert!(!workspace.hot(&["projects", "--local"]).contains("gamma"));
}

#[test]
fn a_local_deploy_prints_a_ctx_command_that_works_when_pasted() {
    let workspace = Workspace::new();
    let deploy = |project: &str| {
        let output = workspace
            .command(hot_binary())
            .args(["deploy", "--local", "-p", project])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", text(&output));
        text(&output)
    };
    let warning = deploy("beta");
    assert!(warning.contains("- beta.token"), "{warning}");
    workspace.paste(set_command(&warning));
    let after = deploy("beta");
    assert!(!after.contains("beta.token"), "{after}");
}

#[test]
fn webhooks_lists_whole_urls() {
    let workspace = Workspace::new();
    for project in ["alpha", "beta"] {
        workspace.hot(&["compile", project]);
    }
    let all = workspace.hot(&["webhooks", "--local"]);
    let beta = workspace.hot(&["webhooks", "--local", "-p", "beta"]);
    assert!(all.contains("/alpha-leads/new/"), "{all}");
    assert!(!beta.contains("alpha"), "{beta}");
    let url = beta
        .lines()
        .find(|line| line.contains("::beta::hook/on-lead"))
        .and_then(|line| line.split_whitespace().last())
        .unwrap_or_else(|| panic!("beta's webhook is not listed: {beta}"));
    let token = url
        .strip_prefix("http://localhost:4999/webhook/local/development/beta-leads/new/")
        .unwrap_or_else(|| panic!("{url}"));
    assert_eq!(token.len(), 12, "{url}");
    assert!(token.chars().all(|c| c.is_ascii_hexdigit()), "{url}");
    assert!(all.contains(url), "{all}");

    let none = workspace.hot(&["webhooks", "--local", "-p", "gamma"]);
    assert!(none.contains("No webhooks found for project 'gamma'"));
}

/// `hot webhooks` is a process of its own, so a port on `hot dev`'s command
/// line reaches it through the running server.
#[test]
fn webhooks_starts_with_the_address_of_the_running_dev_server() {
    let workspace = Workspace::new();
    let port = free_port();
    let args = ["dev", "--api.port", &port, "--app.port", &free_port()];
    let address = format!("http://localhost:{port}/webhook/");
    let (server, _) = workspace.start(&args, "Setting up live build");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let mut listed = String::new();
    while !listed.contains(&address) {
        assert!(std::time::Instant::now() < deadline, "{listed}");
        std::thread::sleep(std::time::Duration::from_millis(200));
        listed = workspace.hot(&["webhooks", "--local"]);
    }
    assert!(!listed.contains(":4999/"), "{listed}");

    // An address the user chose, such as a tunnel's, still wins.
    let output = workspace
        .command(hot_binary())
        .args(["webhooks", "--local"])
        .env("HOT_API_URL", "https://tunnel.example")
        .output()
        .unwrap();
    let chosen = text(&output);
    assert!(
        chosen.contains("https://tunnel.example/webhook/"),
        "{chosen}"
    );
    assert!(!chosen.contains(&address), "{chosen}");

    // Killed, so it leaves its address behind: nothing answers there.
    drop(server);
    let after = workspace.hot(&["webhooks", "--local"]);
    assert!(after.contains("http://localhost:4999/webhook/"), "{after}");
}

#[test]
fn webhooks_without_local_says_where_to_look() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(hot_binary())
        .current_dir(dir.path())
        .env("HOT_HOME", dir.path())
        .arg("webhooks")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("--local"), "{error}");
    assert!(error.contains("Webhooks page in Hot App"), "{error}");
}

/// The keys `hot check` calls missing, from its JSON output.
fn missing_keys(workspace: &Workspace, args: &[&str]) -> Vec<String> {
    let out = workspace.hot(&[&["check", "--check.format", "json-min"], args].concat());
    let diagnostics: Vec<serde_json::Value> =
        serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("not JSON ({e}): {out}"));
    diagnostics
        .iter()
        .filter(|d| d["code"] == "missing-context")
        .map(|d| {
            let message = d["message"].as_str().unwrap();
            message.split('\'').nth(1).unwrap().to_string()
        })
        .collect()
}

/// Every file under `dir`, with its content.
fn snapshot(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut files = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(snapshot(&path));
        } else {
            files.insert(path.clone(), std::fs::read(&path).unwrap());
        }
    }
    files
}

#[test]
fn check_counts_variables_set_in_the_local_database() {
    let workspace = Workspace::new();
    // The database has no record of either project yet.
    assert_eq!(missing_keys(&workspace, &[]), ["alpha.token"]);
    let strict = |format: &str| {
        workspace
            .command(hot_binary())
            .args(["check", "--check.deny-warnings", "--check.format", format])
            .output()
            .unwrap()
    };
    assert_eq!(strict("pretty").status.code(), Some(1));

    workspace.hot(&["ctx", "set", "--local", "alpha.token", "\"private-value\""]);
    assert!(missing_keys(&workspace, &[]).is_empty());
    for format in ["pretty", "simple", "json"] {
        let output = strict(format);
        let out = text(&output);
        assert_eq!(output.status.code(), Some(0), "{format}: {out}");
        assert!(!out.contains("private-value"), "{format}: {out}");
    }
    // Another project's variable doesn't count.
    assert_eq!(missing_keys(&workspace, &["-p", "beta"]), ["beta.token"]);

    // A removed variable is missing again.
    workspace.hot(&["ctx", "delete", "--local", "alpha.token"]);
    assert_eq!(missing_keys(&workspace, &[]), ["alpha.token"]);
}

#[test]
fn check_leaves_the_database_as_it_is() {
    let workspace = Workspace::new();
    let db = workspace.home.join("db");
    let before = snapshot(&db);
    assert!(!before.is_empty(), "no database in {}", db.display());
    assert_eq!(missing_keys(&workspace, &[]), ["alpha.token"]);
    let after = snapshot(&db);
    for (path, content) in &before {
        // SQLite's readers share their locks through this scratch file.
        if !path.to_string_lossy().ends_with("-shm") {
            assert!(after.get(path) == Some(content), "{}", path.display());
        }
    }
}

/// A checkout with no database, an empty one, or a server that isn't there
/// still gets its check, with nothing but the warning.
#[test]
fn check_works_without_a_usable_database() {
    let workspace = Workspace::new();
    let missing = workspace.dir.path().join("none/hot.db");
    let empty = workspace.dir.path().join("empty.db");
    write(&empty, "");
    for uri in [
        format!("sqlite:{}", missing.display()),
        format!("sqlite:{}", empty.display()),
        "postgres://nobody@127.0.0.1:1/none".to_string(),
        "mysql://localhost/none".to_string(),
        String::new(),
    ] {
        let output = workspace
            .command(hot_binary())
            .args(["check", "--check.format", "simple"])
            .env("HOT_DB_URI", &uri)
            .output()
            .unwrap();
        let out = text(&output);
        assert_eq!(output.status.code(), Some(0), "{uri}: {out}");
        assert!(out.contains("[missing-context]"), "{uri}: {out}");
        assert_eq!(out.lines().count(), 1, "{uri}: {out}");
    }
    assert!(!missing.parent().unwrap().exists());
    assert_eq!(std::fs::read(&empty).unwrap(), b"");
}

struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

impl Workspace {
    fn dev_until_ready(&self) -> String {
        self.output_until(
            &[
                "dev",
                "--api.port",
                &free_port(),
                "--app.port",
                &free_port(),
            ],
            "Setting up live build",
        )
    }

    /// Gives alpha a package that reads `mail.key` and one of two `sso.*`
    /// keys, none of them required, and code that calls it.
    fn use_a_package_with_keys(&self) {
        let root = self.dir.path();
        write(
            &root.join("hot/pkg/lib/hot/src/lib/mail.hot"),
            "::lib::mail ns\n\n\
             send-mail\n\
             meta {ctx: {\"mail.key\": {required: false}, \"mail.url\": {default: \"x\"}}}\n\
             fn (key: Str?): Str? { or(key, ::hot::ctx/get(\"mail.key\")) }\n\n\
             sign-in\n\
             meta {ctx: {\"sso.token\": {required: false}, \"sso.secret\": {required: false}}}\n\
             fn (): Str? { ::hot::ctx/get(\"sso.token\") }\n\n\
             unused meta {ctx: {\"unused.key\": {required: false}}} fn (): Int { 1 }\n",
        );
        let conf = root.join("hot.hot");
        let mut text = std::fs::read_to_string(&conf).unwrap();
        text.push_str(
            "hot.project.alpha.deps {\"example.com/lib\": {\"local\": \"./hot/pkg/lib\"}}\n",
        );
        std::fs::write(&conf, text).unwrap();
        self.call_the_package("");
    }

    fn call_the_package(&self, meta: &str) {
        write(
            &self.dir.path().join("alpha/src/alpha/mail.hot"),
            &format!(
                "::alpha::mail ns\n\n\
                 notify {meta} fn (): Vec {{ [::lib::mail/send-mail(null), ::lib::mail/sign-in()] }}\n"
            ),
        );
    }

    /// The notes about package keys in a check's JSON output.
    fn package_notes(&self) -> Vec<String> {
        let out = self.hot(&[
            "check",
            "--check.format",
            "json-min",
            "--check.deny-warnings",
        ]);
        let diagnostics: Vec<serde_json::Value> = serde_json::from_str(out.trim()).unwrap();
        diagnostics
            .iter()
            .map(|d| {
                assert_eq!(d["code"], "unset-package-key", "{d}");
                assert_eq!(d["severity"], 3, "{d}");
                d["message"].as_str().unwrap().to_string()
            })
            .collect()
    }
}

/// A package doesn't require its key, since a call can bring its own. An
/// unset one is mentioned, and never fails anything.
#[test]
fn an_unset_package_key_is_a_note() {
    let workspace = Workspace::new();
    workspace.use_a_package_with_keys();
    workspace.hot(&["ctx", "set", "--local", "alpha.token", "\"set\""]);
    assert_eq!(
        workspace.package_notes(),
        [
            "Not set: mail.key (used by ::lib::mail/send-mail). \
             A call that needs it fails without it",
            "None set: sso.secret, sso.token (used by ::lib::mail/sign-in). \
             Which ones you need depends on how you sign in: see the package's docs",
        ]
    );
    let check = workspace.hot(&["check", "--check.deny-warnings"]);
    assert!(check.contains("No issues found"), "{check}");
    assert!(check.contains("- mail.key"), "{check}");
    assert!(!check.contains("unused.key"), "{check}");
    assert!(!check.contains("mail.url"), "{check}");
    let raw = workspace.hot(&["check", "--check.raw"]);
    assert!(!raw.contains("mail.key"), "{raw}");

    let required = workspace.hot(&["ctx", "required", "--local"]);
    assert!(required.contains("SET    alpha.token"), "{required}");
    assert!(required.contains("UNSET  mail.key"), "{required}");
    assert!(required.contains("UNSET  sso.token"), "{required}");
    assert!(required.contains("Deploy will: succeed\n"), "{required}");

    let dev = workspace.dev_until_ready();
    assert!(dev.contains("- mail.key"), "{dev}");
    assert!(!dev.contains("required context variable"), "{dev}");

    // Setting it is enough, in the database or in a file, and one of
    // several is.
    workspace.paste(set_command(&check));
    let notes = workspace.package_notes();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("sso.token"), "{notes:?}");
    write(
        &workspace.dir.path().join("hot/ctx.hot"),
        "::hot::ctx/set({\"sso.token\": \"from-file\"})\n",
    );
    assert!(workspace.package_notes().is_empty());

    // For another project than the default, the command names it.
    write(
        &workspace.dir.path().join("beta/src/beta/mail.hot"),
        "::beta::mail ns\n\nnotify fn (): Str? { ::lib::mail/send-mail(null) }\n",
    );
    let conf = workspace.dir.path().join("hot.hot");
    let mut text = std::fs::read_to_string(&conf).unwrap();
    text.push_str("hot.project.beta.deps {\"example.com/lib\": {\"local\": \"./hot/pkg/lib\"}}\n");
    std::fs::write(&conf, text).unwrap();
    workspace.hot(&[
        "ctx",
        "set",
        "--local",
        "beta.token",
        "\"set\"",
        "-p",
        "beta",
    ]);
    let check = workspace.hot(&["check", "-p", "beta"]);
    workspace.paste(set_command(&check));
    let check = workspace.hot(&["check", "-p", "beta"]);
    assert!(!check.contains("mail.key"), "{check}");

    // Like a deploy, `ctx required` counts only what is in the database.
    workspace.hot(&["ctx", "set", "--local", "sso.token", "\"set\""]);
    let required = workspace.hot(&["ctx", "required", "--local"]);
    assert!(required.contains("SET    mail.key"), "{required}");
    assert!(required.contains("SET    sso.token"), "{required}");
    assert!(!required.contains("sso.secret"), "{required}");
}

/// Declaring the key on a function of one's own answers the note.
#[test]
fn a_key_the_project_declares_itself_has_no_note() {
    let workspace = Workspace::new();
    workspace.use_a_package_with_keys();
    workspace.hot(&["ctx", "set", "--local", "alpha.token", "\"set\""]);
    workspace.call_the_package(
        "meta {ctx: {\"mail.key\": {required: false}, \"sso.token\": {required: false}}}",
    );
    assert!(workspace.package_notes().is_empty());
}

#[test]
fn eval_needs_only_the_keys_its_expression_reaches() {
    let workspace = Workspace::new();
    assert_eq!(workspace.hot(&["eval", "add(1, 2)"]).trim(), "3");
    let output = workspace
        .command(hot_binary())
        .args(["eval", "[::alpha::hook/on-lead]"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "{}", text(&output));
    let out = text(&output);
    assert!(out.contains("'alpha.token'"), "{out}");
}

/// The warning is where the function is, not at the top of its file.
#[test]
fn a_missing_key_warning_points_at_the_function() {
    let workspace = Workspace::new();
    let out = workspace.hot(&["check", "--check.format", "simple"]);
    let hook = "alpha/src/alpha/hook.hot";
    let source = std::fs::read_to_string(workspace.dir.path().join(hook)).unwrap();
    let line = source.lines().position(|l| l == "on-lead").unwrap() + 1;
    assert!(out.contains(&format!("{hook}:{line}:1: ")), "{out}");
}

#[test]
fn a_new_dev_key_is_reported_as_unignored_only_when_it_is() {
    let workspace = Workspace::new();
    let gitignore = workspace.dir.path().join(".gitignore");
    let set = |ignored: &str| {
        std::fs::remove_file(workspace.dir.path().join("hot/dev.key")).ok();
        write(&gitignore, ignored);
        let output = workspace
            .command(hot_binary())
            .args(["ctx", "set", "--local", "alpha.token", "\"set\""])
            .output()
            .unwrap();
        let out = text(&output);
        assert!(output.status.success(), "{out}");
        assert!(out.contains("Stored in hot/dev.key"), "{out}");
        out.contains("Add hot/dev.key to .gitignore")
    };
    assert!(!set("hot/dev.key\n"));
    assert!(!set("*.key\n"));
    assert!(set("target/\n"));
}

fn free_port() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port().to_string()
}

impl Workspace {
    /// Runs a command that doesn't end by itself until its output has `text`,
    /// and returns the output up to then.
    fn output_until(&self, args: &[&str], text: &str) -> String {
        self.start(args, text).1
    }

    /// The same, leaving the command running until the caller drops it.
    fn start(&self, args: &[&str], text: &str) -> (Running, String) {
        let log = self.dir.path().join("running.log");
        let file = std::fs::File::create(&log).unwrap();
        let running = Running(
            self.command(hot_binary())
                .args(args)
                .stdout(file.try_clone().unwrap())
                .stderr(file)
                .spawn()
                .unwrap(),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            let out = std::fs::read_to_string(&log).unwrap_or_default();
            if out.contains(text) {
                return (running, out);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{args:?} never printed {text:?}: {out}"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}

#[test]
fn watch_counts_variables_from_the_database_and_the_context_file() {
    let workspace = Workspace::new();
    let watch = || workspace.output_until(&["watch", "--check.format", "json-min"], "Watching ");
    assert!(watch().contains("alpha.token"));
    write(
        &workspace.dir.path().join("hot/ctx.hot"),
        "::hot::ctx/set({\"alpha.token\": \"from-file\"})\n",
    );
    assert!(!watch().contains("alpha.token"));
    std::fs::remove_file(workspace.dir.path().join("hot/ctx.hot")).unwrap();
    workspace.hot(&["ctx", "set", "--local", "alpha.token", "\"stored\""]);
    assert!(!watch().contains("alpha.token"));
}

#[test]
fn dev_warns_only_about_variables_that_are_not_set() {
    let workspace = Workspace::new();
    let dev = || workspace.dev_until_ready();
    let before = dev();
    assert!(
        before.contains("1 required context variable is not set"),
        "{before}"
    );
    assert!(before.contains("- alpha.token"), "{before}");
    assert!(!before.contains("validation failed"), "{before}");
    workspace.paste(set_command(&before));
    let after = dev();
    assert!(!after.contains("alpha.token"), "{after}");
    assert!(!after.contains("context variable"), "{after}");

    // A real source error is still one.
    write(
        &workspace.dir.path().join("alpha/src/alpha/broken.hot"),
        "::alpha::broken ns\n\nbroken fn (): Int { no-such-fn(1) }\n",
    );
    let broken = workspace.output_until(&["dev"], "Continuing in local dev mode");
    assert!(broken.contains("Source validation failed"), "{broken}");
    assert!(broken.contains("no-such-fn"), "{broken}");
}

/// Code run from the command line sees the variables `hot ctx set --local` and
/// Hot App save, as code `hot dev` runs does.
#[test]
fn run_eval_and_repl_use_variables_from_the_local_database() {
    let workspace = Workspace::new();
    // In a folder of its own: `hot run` reads every file beside the one it runs.
    write(
        &workspace.dir.path().join("scripts/once.hot"),
        "::once ns\n\nhandlers [::alpha::hook/on-lead]\n\nvalue ::hot::ctx/get(\"alpha.token\")\n",
    );
    let output = |args: &[&str]| workspace.command(hot_binary()).args(args).output().unwrap();
    let handlers = "[::alpha::hook/on-lead]";
    for args in [["eval", handlers], ["run", "scripts/once.hot"]] {
        let output = output(&args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let error = text(&output);
        assert!(error.contains("variable 'alpha.token'"), "{error}");
    }

    workspace.hot(&["ctx", "set", "--local", "alpha.token", "\"from-database\""]);
    workspace.hot(&["eval", handlers]);
    let read = "::hot::ctx/get(\"alpha.token\")";
    for args in [["eval", read], ["run", "scripts/once.hot"]] {
        let out = workspace.hot(&args);
        assert_eq!(out.trim(), "\"from-database\"", "{args:?}");
    }
    let session = |command: &mut Command, input: &str| {
        use std::io::Write;
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        drop(stdin);
        text(&child.wait_with_output().unwrap())
    };
    let out = session(
        workspace.command(hot_binary()).arg("repl"),
        &format!("{read}\n"),
    );
    assert!(out.contains("from-database"), "{out}");
    let out = session(&mut workspace.command(hot_binary()), read);
    assert!(out.contains("from-database"), "{out}");

    // Another project's variable doesn't count.
    let output = output(&["eval", "[::beta::hook/on-lead]", "-p", "beta"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output).contains("variable 'beta.token'"));
}

/// The precedence is `hot dev`'s: a saved variable overrides the context
/// file's, which holds for the rest.
#[test]
fn a_saved_variable_overrides_the_context_file() {
    let workspace = Workspace::new();
    write(
        &workspace.dir.path().join("hot/ctx.hot"),
        "::hot::run::ctx ns\n\n\
         ::hot::ctx/set({\"alpha.token\": \"from-file\", \"alpha.other\": \"file-only\"})\n",
    );
    let both = "[::hot::ctx/get(\"alpha.token\"), ::hot::ctx/get(\"alpha.other\")] |> join(\" \")";
    assert_eq!(
        workspace.hot(&["eval", both]).trim(),
        "\"from-file file-only\""
    );
    workspace.hot(&["ctx", "set", "--local", "alpha.token", "\"from-database\""]);
    assert_eq!(
        workspace.hot(&["eval", both]).trim(),
        "\"from-database file-only\""
    );
}

/// Code that doesn't need an unreadable variable still runs. Code that does
/// is told it is missing, after a warning that says why.
#[test]
fn a_variable_that_cannot_be_decrypted_is_left_out_with_a_warning() {
    let workspace = Workspace::new();
    workspace.hot(&["ctx", "set", "--local", "alpha.token", "\"from-database\""]);
    workspace.hot(&["ctx", "set", "--local", "unused", "\"private-value\""]);
    write(
        &workspace.dir.path().join("hot/ctx.hot"),
        "::hot::run::ctx ns\n\n::hot::ctx/set(\"alpha.token\", \"from-file\")\n",
    );
    let eval = |code: &str| {
        workspace
            .command(hot_binary())
            .args(["eval", code])
            .output()
            .unwrap()
    };
    let key = workspace.dir.path().join("hot/dev.key");
    for replacement in [Some("ab".repeat(32)), None] {
        match &replacement {
            Some(other) => std::fs::write(&key, other).unwrap(),
            None => std::fs::remove_file(&key).unwrap(),
        }
        let output = eval("::hot::ctx/get(\"alpha.token\")");
        assert_eq!(output.status.code(), Some(0), "{}", text(&output));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "\"from-file\""
        );
        let warnings = String::from_utf8_lossy(&output.stderr);
        for name in ["'alpha.token'", "'unused'"] {
            assert!(warnings.contains(name), "{warnings}");
        }
        assert!(warnings.contains("hot ctx set --local"), "{warnings}");
        assert!(!key.exists() || replacement.is_some(), "made a new key");
    }

    // The printed command saves it for the project that ran.
    workspace.hot(&[
        "ctx",
        "set",
        "--local",
        "beta.token",
        "\"old\"",
        "-p",
        "beta",
    ]);
    std::fs::write(&key, "cd".repeat(32)).unwrap();
    let read = ["eval", "::hot::ctx/get(\"beta.token\")", "-p", "beta"];
    let output = workspace.command(hot_binary()).args(read).output().unwrap();
    workspace.paste(&set_command_in_warning(&text(&output)).replace("<value>", "new"));
    assert_eq!(workspace.hot(&read).trim(), "\"new\"");

    std::fs::remove_file(workspace.dir.path().join("hot/ctx.hot")).unwrap();
    let output = eval("[::alpha::hook/on-lead]");
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output).contains("Missing required context variable 'alpha.token'"));
}

#[test]
fn a_failed_eval_does_not_print_a_secret() {
    let workspace = Workspace::new();
    workspace.hot(&["ctx", "set", "--local", "alpha.token", "\"private-value\""]);
    for code in [
        "fail(::hot::ctx/get(\"alpha.token\"))",
        "err(::hot::ctx/get(\"alpha.token\"))",
    ] {
        let output = workspace
            .command(hot_binary())
            .args(["eval", code])
            .output()
            .unwrap();
        let out = text(&output);
        assert!(out.contains("<secret>"), "{code}: {out}");
        assert!(!out.contains("private-value"), "{code}: {out}");
    }
}
