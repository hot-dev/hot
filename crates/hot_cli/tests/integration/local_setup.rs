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
