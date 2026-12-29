//! End-to-end tests: a client talks JSON-RPC to the server over in-memory
//! pipes, as an editor does over stdio.
//!
//! The server changes the process working directory to the project root, so
//! sessions run one at a time.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

static SESSIONS: Mutex<()> = Mutex::new(());
static HOT_HOME: Once = Once::new();

const TIMEOUT: Duration = Duration::from_secs(60);

fn use_repo_hot_std() {
    HOT_HOME.call_once(|| {
        if std::env::var_os("HOT_HOME").is_none() {
            let home = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../hot");
            // SAFETY: set once, before any server thread reads it.
            unsafe { std::env::set_var("HOT_HOME", home) };
        }
    });
}

fn write(root: &Path, path: &str, text: &str) -> PathBuf {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    std::fs::canonicalize(path).unwrap()
}

fn uri(path: &Path) -> String {
    url::Url::from_file_path(path).unwrap().to_string()
}

fn utf16_len(s: &str) -> u32 {
    s.encode_utf16().count() as u32
}

/// The position of the first `needle` in `text`, plus `delta` UTF-16 units.
fn pos(text: &str, needle: &str, delta: u32) -> Value {
    let at = text
        .find(needle)
        .unwrap_or_else(|| panic!("{needle} not in text"));
    let line = text[..at].matches('\n').count();
    let line_start = text[..at].rfind('\n').map(|i| i + 1).unwrap_or(0);
    json!({"line": line, "character": utf16_len(&text[line_start..at]) + delta})
}

struct Client {
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    rx: mpsc::UnboundedReceiver<Value>,
    next_id: i64,
    /// Notifications received, in order.
    notes: Vec<Value>,
    _session: std::sync::MutexGuard<'static, ()>,
}

impl Client {
    async fn start(root: &Path) -> Self {
        Self::start_with(root, json!({})).await.0
    }

    /// Start a session as a client with `capabilities`. Returns the
    /// server's capabilities with it.
    async fn start_with(root: &Path, capabilities: Value) -> (Self, Value) {
        use_repo_hot_std();
        let session = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        let (client_io, server_io) = tokio::io::duplex(1 << 22);
        let (server_read, server_write) = tokio::io::split(server_io);
        tokio::spawn(hot_lsp::serve(server_read, server_write));
        let (client_read, writer) = tokio::io::split(client_io);
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut reader = BufReader::new(client_read);
            loop {
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let line = line.trim();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(v) = line.strip_prefix("Content-Length:") {
                        length = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).await.is_err() {
                    return;
                }
                if tx.send(serde_json::from_slice(&body).unwrap()).is_err() {
                    return;
                }
            }
        });
        let mut client = Self {
            writer,
            rx,
            next_id: 1,
            notes: Vec::new(),
            _session: session,
        };
        let result = client
            .request(
                "initialize",
                json!({
                    "processId": null,
                    "rootUri": uri(root),
                    "workspaceFolders": [{"uri": uri(root), "name": "test"}],
                    "capabilities": capabilities,
                }),
            )
            .await;
        assert!(result.get("capabilities").is_some(), "{result}");
        client.notify("initialized", json!({})).await;
        (client, result["capabilities"].clone())
    }

    async fn send(&mut self, message: Value) {
        let body = serde_json::to_vec(&message).unwrap();
        self.writer
            .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
            .await
            .unwrap();
        self.writer.write_all(&body).await.unwrap();
        self.writer.flush().await.unwrap();
    }

    async fn next_message(&mut self) -> Value {
        match tokio::time::timeout(TIMEOUT, self.rx.recv()).await {
            Ok(Some(message)) => message,
            Ok(None) => panic!("the server closed the connection"),
            Err(_) => {
                let seen: Vec<String> = self
                    .notes
                    .iter()
                    .map(|n| {
                        format!(
                            "{} {} {:?}",
                            n["method"],
                            n["params"]["uri"],
                            n["params"]["diagnostics"]
                                .as_array()
                                .map(|d| codes(d))
                                .unwrap_or_default()
                        )
                    })
                    .collect();
                panic!(
                    "timed out waiting for the server; received:\n{}",
                    seen.join("\n")
                )
            }
        }
    }

    async fn notify(&mut self, method: &str, params: Value) {
        let mut message = json!({"jsonrpc": "2.0", "method": method});
        if !params.is_null() {
            message["params"] = params;
        }
        self.send(message).await;
    }

    /// Send a request and return its `result`, or its `error` under an
    /// `"error"` key.
    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let mut message = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if !params.is_null() {
            message["params"] = params;
        }
        self.send(message).await;
        loop {
            let message = self.next_message().await;
            if message.get("id") == Some(&json!(id)) && message.get("method").is_none() {
                if let Some(error) = message.get("error") {
                    return json!({"error": error});
                }
                return message["result"].clone();
            }
            self.notes.push(message);
        }
    }

    async fn open(&mut self, path: &Path, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": uri(path), "languageId": "hot", "version": 1, "text": text}}),
        )
        .await;
    }

    async fn change(&mut self, path: &Path, version: i32, text: &str) {
        self.notify(
            "textDocument/didChange",
            json!({"textDocument": {"uri": uri(path), "version": version}, "contentChanges": [{"text": text}]}),
        )
        .await;
    }

    async fn save(&mut self, path: &Path) {
        self.notify(
            "textDocument/didSave",
            json!({"textDocument": {"uri": uri(path)}}),
        )
        .await;
    }

    fn mark(&self) -> usize {
        self.notes.len()
    }

    /// Wait for a diagnostics publish for `path`, after notification
    /// `since`, that satisfies `pred`. Returns its diagnostics.
    async fn diagnostics(
        &mut self,
        path: &Path,
        since: usize,
        pred: impl Fn(&[Value]) -> bool,
    ) -> Vec<Value> {
        let target = uri(path);
        let mut checked = since;
        loop {
            while checked < self.notes.len() {
                let note = &self.notes[checked];
                checked += 1;
                if note["method"] == "textDocument/publishDiagnostics"
                    && note["params"]["uri"] == target
                {
                    let diagnostics = note["params"]["diagnostics"].as_array().unwrap().clone();
                    if pred(&diagnostics) {
                        return diagnostics;
                    }
                }
            }
            let message = self.next_message().await;
            self.notes.push(message);
        }
    }

    /// Every diagnostics publish for `path` after notification `since`.
    fn publishes(&self, path: &Path, since: usize) -> Vec<Vec<Value>> {
        let target = uri(path);
        self.notes[since..]
            .iter()
            .filter(|n| {
                n["method"] == "textDocument/publishDiagnostics" && n["params"]["uri"] == target
            })
            .map(|n| n["params"]["diagnostics"].as_array().unwrap().clone())
            .collect()
    }

    async fn at(&mut self, method: &str, path: &Path, position: Value) -> Value {
        let mut params = json!({"textDocument": {"uri": uri(path)}, "position": position});
        if method == "textDocument/references" {
            params["context"] = json!({"includeDeclaration": true});
        }
        self.request(method, params).await
    }

    async fn hover_text(&mut self, path: &Path, position: Value) -> String {
        let hover = self.at("textDocument/hover", path, position).await;
        hover["contents"]["value"]
            .as_str()
            .unwrap_or("")
            .to_string()
    }

    async fn completion_labels(&mut self, path: &Path, position: Value) -> Vec<String> {
        let result = self.at("textDocument/completion", path, position).await;
        let items = result
            .as_array()
            .cloned()
            .or_else(|| result["items"].as_array().cloned())
            .unwrap_or_default();
        items
            .iter()
            .map(|i| i["label"].as_str().unwrap().to_string())
            .collect()
    }

    async fn shutdown(mut self) {
        let result = self.request("shutdown", Value::Null).await;
        assert!(result.get("error").is_none(), "{result}");
        self.notify("exit", Value::Null).await;
    }
}

fn codes(diagnostics: &[Value]) -> Vec<String> {
    diagnostics
        .iter()
        .map(|d| d["code"].as_str().unwrap_or("").to_string())
        .collect()
}

fn has_code(code: &'static str) -> impl Fn(&[Value]) -> bool {
    move |d| codes(d).iter().any(|c| c == code)
}

const HOT_HOT: &str = r#"::hot::conf ns

hot.set.project "app"
hot.project.app.src.paths ["./hot/src"]
hot.project.app.test.paths ["./hot/test"]
"#;

const MAIN: &str = r#"::app::main ns  // the main namespace

::util ::app::util // helpers
sh ::app::util/shout

Color enum { Red, Green, Blue }

User type { id: Str, name: Str }

make-user fn (id: Str): User { User({id: id, name: "x"}) }

// total is documented here: call total to sum
total fn (xs: Vec<Int>): Int { reduce(xs, add(%1, %2), 0) }

label fn (): Str { "total" }

shadow fn (total: Int): Int { total }

greet fn (name: Str): Str {
  t add(length("é — 🎉"), total([1]))
  u make-user("1")
  sh(::util/shout(`${name} ${t}`))
}
"#;

const UTIL: &str = r#"::app::util meta {doc: "Utilities"} ns

shout fn (s: Str): Str { uppercase(s) }
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_project_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    write(&root, "hot.hot", HOT_HOT);
    let main = write(&root, "hot/src/app/main.hot", MAIN);
    let util = write(&root, "hot/src/app/util.hot", UTIL);
    let other_text = "::app::other ns\n\nsum fn (): Int { ::app::main/total([1, 2]) }\n";
    let other = write(&root, "hot/src/app/other.hot", other_text);
    let diag = write(
        &root,
        "hot/src/app/diag.hot",
        "::app::diag ns\n\nbad fn (): Int { add(length(\"日本🎉\"), nope-fn(1)) }\n",
    );
    let checks = write(
        &root,
        "hot/src/app/checks.hot",
        "::app::checks ns\n\njob meta {schedule: \"not a cron\"} fn (event: Map): Int { 1 }\n\nbig meta {box: {min-size: \"gigantic\"}} fn (x: Int): Int { x }\n",
    );
    write(
        &root,
        "hot/test/app/helpers.hot",
        "::app::helpers ns\n\nfixture fn (): Int { 1 }\n",
    );
    let test_file = write(
        &root,
        "hot/test/app/main.test.hot",
        "::app::main-test ns\n\nuses fn (): Int { ::app::helpers/fixture() }\n",
    );

    // The server starts outside the project; the client names the root.
    let mut client = Client::start(&root).await;
    let since = client.mark();
    client.open(&main, MAIN).await;

    // Diagnostics cover every project file, including ones not open, with
    // the check's validations, in UTF-16 columns.
    let diagnostics = client
        .diagnostics(&diag, since, has_code("unresolved-variable"))
        .await;
    let line = "bad fn (): Int { add(length(\"日本🎉\"), nope-fn(1)) }";
    let start = &diagnostics[0]["range"]["start"];
    assert_eq!(start["line"], 2);
    assert_eq!(
        start["character"],
        utf16_len(&line[..line.find("nope-fn").unwrap()])
    );
    let main_diagnostics = client.diagnostics(&main, since, |_| true).await;
    assert!(main_diagnostics.is_empty(), "{main_diagnostics:?}");
    // Test files see the helpers in other test files.
    let since = client.mark();
    let test_text = std::fs::read_to_string(&test_file).unwrap();
    client.open(&test_file, &test_text).await;
    let test_diagnostics = client.diagnostics(&test_file, since, |_| true).await;
    assert!(test_diagnostics.is_empty(), "{test_diagnostics:?}");

    // Every position on a line with é, an em dash and an emoji answers
    // without taking the server down.
    let t_line = MAIN.lines().find(|l| l.contains("t add(")).unwrap();
    let line_no = MAIN.lines().position(|l| l.contains("t add(")).unwrap();
    for character in 0..utf16_len(t_line) + 3 {
        let position = json!({"line": line_no, "character": character});
        for method in [
            "textDocument/hover",
            "textDocument/completion",
            "textDocument/signatureHelp",
            "textDocument/definition",
            "textDocument/references",
        ] {
            let result = client.at(method, &main, position.clone()).await;
            assert!(
                result.get("error").is_none(),
                "{method} at {character}: {result}"
            );
        }
    }

    // After the emoji: hover, definition and references use UTF-16.
    let at_total = pos(MAIN, "total([1])", 2);
    assert!(
        client
            .hover_text(&main, at_total.clone())
            .await
            .contains("### ::app::main/total")
    );
    let definition = client
        .at("textDocument/definition", &main, at_total.clone())
        .await;
    assert_eq!(definition["uri"], uri(&main));
    assert_eq!(definition["range"]["start"], pos(MAIN, "total fn", 0));

    let references = client.at("textDocument/references", &main, at_total).await;
    let mut found: Vec<(String, Value)> = references
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["uri"].as_str().unwrap().to_string(),
                l["range"]["start"].clone(),
            )
        })
        .collect();
    found.sort_by_key(|(u, s)| (u.clone(), s.to_string()));
    let mut expected = vec![
        (uri(&main), pos(MAIN, "total fn", 0)),
        (uri(&main), pos(MAIN, "total([1])", 0)),
        (uri(&other), pos(other_text, "total", 0)),
    ];
    expected.sort_by_key(|(u, s)| (u.clone(), s.to_string()));
    // Not the comment, the string or the parameter named `total`.
    assert_eq!(found, expected);

    // Core names resolve to the namespace the core registry names.
    assert!(
        client
            .hover_text(&main, pos(MAIN, "reduce(", 1))
            .await
            .contains("### ::hot::coll/reduce")
    );
    assert!(
        client
            .hover_text(&main, pos(MAIN, "add(%1", 1))
            .await
            .contains("### ::hot::math/add")
    );
    // A namespace line with a comment, an alias with a comment, a var
    // import, and a namespace declared with meta.
    assert!(
        client
            .hover_text(&main, pos(MAIN, "shout(`", 1))
            .await
            .contains("### ::app::util/shout")
    );
    assert!(
        client
            .hover_text(&main, pos(MAIN, "sh(", 0))
            .await
            .contains("### ::app::util/shout")
    );
    client.open(&util, UTIL).await;
    assert!(
        client
            .hover_text(&util, pos(UTIL, "uppercase", 1))
            .await
            .contains("uppercase")
    );
    // A local shadows a definition of the same name.
    assert!(
        client
            .hover_text(&main, pos(MAIN, "total }", 0))
            .await
            .contains("parameter")
    );

    // Completion contexts.
    let probe = |snippet: &str| {
        format!(
            "{MAIN}\nprobe fn (xs: Vec<Int>): Int {{\n  local-val 1\n  u make-user(\"1\")\n{snippet}\n  1\n}}\n"
        )
    };
    let mut version = 2;
    let mut complete = async |client: &mut Client, snippet: &str| {
        let text = probe(snippet);
        version += 1;
        client.change(&main, version, &text).await;
        client
            .completion_labels(&main, pos(&text, snippet, utf16_len(snippet)))
            .await
    };
    let labels = complete(&mut client, "  x ::hot::").await;
    assert!(labels.contains(&"coll".to_string()), "{labels:?}");
    let labels = complete(&mut client, "  x ::util/").await;
    assert_eq!(labels, ["shout"]);
    let labels = complete(&mut client, "  x Color.").await;
    assert_eq!(labels, ["Red", "Green", "Blue"]);
    let labels = complete(&mut client, "  x u.").await;
    assert_eq!(labels, ["id", "name"]);
    let labels = complete(&mut client, "  x User({").await;
    assert_eq!(labels, ["id", "name"]);
    let labels = complete(&mut client, "  x local-").await;
    assert_eq!(labels, ["local-val"]);
    let labels = complete(&mut client, "  x tot").await;
    assert!(labels.contains(&"total".to_string()), "{labels:?}");
    let labels = complete(&mut client, "  x red").await;
    assert!(labels.contains(&"reduce".to_string()), "{labels:?}");

    // Signature help finds the innermost open call.
    let mut signature = async |client: &mut Client, snippet: &str| {
        let text = probe(snippet);
        version += 1;
        client.change(&main, version, &text).await;
        let help = client
            .at(
                "textDocument/signatureHelp",
                &main,
                pos(&text, snippet, utf16_len(snippet)),
            )
            .await;
        (
            help["signatures"][0]["label"]
                .as_str()
                .unwrap_or("")
                .to_string(),
            help["activeParameter"].clone(),
        )
    };
    let (label, active) = signature(&mut client, "  reduce(xs, add(1, 2), ").await;
    assert!(label.starts_with("reduce("), "{label}");
    assert_eq!(active, 2);
    let (label, _) = signature(&mut client, "  x ::util/shout(").await;
    assert!(label.starts_with("shout(s: Str)"), "{label}");
    let (label, active) = signature(&mut client, "  x get({a: 1}, \"a(\", ").await;
    assert!(label.starts_with("get("), "{label}");
    assert_eq!(active, 2);

    // Diagnostics follow the files a file depends on.
    version += 1;
    let broken = MAIN.replace("::util/shout(`", "::util/missing(`");
    let since = client.mark();
    client.change(&main, version, &broken).await;
    client
        .diagnostics(&main, since, has_code("unresolved-function"))
        .await;
    let since = client.mark();
    client
        .change(
            &util,
            2,
            &format!("{UTIL}\nmissing fn (s: Str): Str {{ s }}\n"),
        )
        .await;
    client.diagnostics(&main, since, |d| d.is_empty()).await;

    // Emptying a document clears its diagnostics, and saving doesn't bring
    // the old text back.
    let diag_text = std::fs::read_to_string(&diag).unwrap();
    client.open(&diag, &diag_text).await;
    let since = client.mark();
    client.change(&diag, 2, "").await;
    client.diagnostics(&diag, since, |d| d.is_empty()).await;
    // The check of the text it opened with may finish before this one, so
    // only what follows must be free of that text's errors.
    let cleared = client.mark();
    // With the type error gone, the check's validations run.
    let check_codes = codes(&client.diagnostics(&checks, since, |d| d.len() >= 2).await);
    assert!(
        check_codes.contains(&"invalid-schedule".to_string()),
        "{check_codes:?}"
    );
    assert!(
        check_codes.contains(&"invalid-box-size".to_string()),
        "{check_codes:?}"
    );
    let since = client.mark();
    client.save(&diag).await;
    // The next change would replace the save's check: wait for its result.
    client.diagnostics(&diag, since, |_| true).await;
    client
        .change(
            &diag,
            3,
            "::app::diag ns\n\nworse fn (): Int { other-missing() }\n",
        )
        .await;
    client
        .diagnostics(&diag, since, |d| {
            d.iter()
                .any(|d| d["message"].as_str().unwrap().contains("other-missing"))
        })
        .await;
    assert!(
        client
            .publishes(&diag, cleared)
            .iter()
            .flatten()
            .all(|d| !d["message"].as_str().unwrap().contains("nope-fn"))
    );

    // Formatting and workspace symbols.
    let messy = "::app::fmt ns\n\nf fn (): Int {   \n    1\n}\n\n\n";
    let formatted = hot::lang::fmt::format_str(messy, 4).unwrap();
    assert_ne!(formatted, messy);
    let fmt_file = write(&root, "hot/src/app/fmt.hot", messy);
    client.open(&fmt_file, messy).await;
    let edits = client
        .request(
            "textDocument/formatting",
            json!({"textDocument": {"uri": uri(&fmt_file)}, "options": {"tabSize": 4, "insertSpaces": true}}),
        )
        .await;
    assert_eq!(edits[0]["newText"], formatted.as_str());
    let symbols = client
        .request("workspace/symbol", json!({"query": "make-us"}))
        .await;
    assert_eq!(symbols[0]["name"], "make-user");
    assert_eq!(symbols[0]["containerName"], "::app::main");

    client.shutdown().await;
}

/// A configuration that doesn't parse is a diagnostic on hot.hot; the server
/// still starts and answers.
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let conf = write(
        &root,
        "hot.hot",
        "::hot::conf ns\n\nhot.set.project \"app\n",
    );
    let text = "::scratch ns\n\nf fn (): Int { add(1, 2) }\n";
    let file = write(&root, "hot/src/scratch.hot", text);

    let mut client = Client::start(&root).await;
    let since = client.mark();
    client.open(&file, text).await;
    let diagnostics = client.diagnostics(&conf, since, |d| !d.is_empty()).await;
    assert_eq!(diagnostics[0]["severity"], 1);
    let file_diagnostics = client.diagnostics(&file, since, |_| true).await;
    assert!(file_diagnostics.is_empty(), "{file_diagnostics:?}");
    assert!(
        client
            .hover_text(&file, pos(text, "add(", 1))
            .await
            .contains("### ::hot::math/add")
    );
    client.shutdown().await;
}

/// An error that names no file goes to hot.hot, not to the open document.
#[tokio::test(flavor = "multi_thread")]
async fn errors_without_a_location_go_to_the_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let conf = write(
        &root,
        "hot.hot",
        "::hot::conf ns\n\nhot.set.project \"app\"\nhot.project.app.src.paths [\"./hot/src\"]\nhot.project.app.deps {\"example.com/gone\": {local: \"./nowhere\"}}\n",
    );
    let text = "::app ns\n\nf fn (): Int { 1 }\n";
    let file = write(&root, "hot/src/app.hot", text);

    let mut client = Client::start(&root).await;
    let since = client.mark();
    client.open(&file, text).await;
    let diagnostics = client.diagnostics(&conf, since, |d| !d.is_empty()).await;
    assert!(
        diagnostics[0]["message"]
            .as_str()
            .unwrap()
            .contains("example.com/gone"),
        "{diagnostics:?}"
    );
    let file_diagnostics = client.diagnostics(&file, since, |_| true).await;
    assert!(file_diagnostics.is_empty(), "{file_diagnostics:?}");
    client.shutdown().await;
}

const SHOP: &str = r#"::app::shop ns

Port type Int where between(%, 1, 65535)
Point type { x: Int, y: Int }
Range type { low: Int, high: Int }
    where lte(%.low, %.high)

withdraw fn (amount: Int, balance: Int)
    where lte(%.amount, %.balance)
    : Int where gte(%, 0)
{
    limit: Int 3 where gt(%, 0)
    sub(balance, min(amount, limit))
}

origin fn (x: Int): Point { Point(x: x, y: 0) }

describe fn match (r: Result): Any {
    Result.Ok (value) => { value }
    _ => { null }
}
"#;

/// Constraints, named arguments and spaced match arms, through the
/// protocol: what the server answers for the language as it is written now.
#[tokio::test(flavor = "multi_thread")]
async fn constraints_and_named_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    write(&root, "hot.hot", HOT_HOT);
    let shop = write(&root, "hot/src/app/shop.hot", SHOP);

    let mut client = Client::start(&root).await;
    let since = client.mark();
    client.open(&shop, SHOP).await;
    let diagnostics = client.diagnostics(&shop, since, |_| true).await;
    assert!(diagnostics.is_empty(), "{diagnostics:?}");

    // A signature over several lines keeps its parameters.
    let hover = client.hover_text(&shop, pos(SHOP, "sub(balance", 4)).await;
    assert!(hover.contains("balance: Int"), "{hover}");
    // A typed binding is a local, with its constraint.
    let hover = client.hover_text(&shop, pos(SHOP, "limit))", 0)).await;
    assert!(hover.contains("limit: Int where gt(%, 0)"), "{hover}");
    // A named refinement and a precondition are shown.
    let hover = client.hover_text(&shop, pos(SHOP, "Port type", 0)).await;
    assert!(hover.contains("where between(%, 1, 65535)"), "{hover}");
    let hover = client.hover_text(&shop, pos(SHOP, "withdraw fn", 0)).await;
    assert!(hover.contains("where lte(%.amount, %.balance)"), "{hover}");
    // A `where` line is not a variable.
    let hover = client
        .at("textDocument/hover", &shop, pos(SHOP, "where lte(%.low", 1))
        .await;
    assert!(hover.is_null(), "{hover}");
    // A named argument's label is the field, and a match arm binds.
    let hover = client.hover_text(&shop, pos(SHOP, "x: x, y: 0", 0)).await;
    assert!(hover.contains("field of `::app::shop/Point`"), "{hover}");
    let hover = client.hover_text(&shop, pos(SHOP, "{ value }", 2)).await;
    assert!(hover.contains("match arm binding"), "{hover}");

    // While typing a constructor call: its fields, by name.
    let typing = format!("{SHOP}\nnext fn (): Point {{\n    Point(x: 1, \n}}\n");
    client.change(&shop, 2, &typing).await;
    let at_argument = pos(&typing, "Point(x: 1, ", 12);
    let labels = client.completion_labels(&shop, at_argument.clone()).await;
    assert_eq!(labels, ["y"]);
    let help = client
        .at("textDocument/signatureHelp", &shop, at_argument)
        .await;
    assert_eq!(help["signatures"][0]["label"], "Point(x: Int, y: Int)");
    assert_eq!(help["activeParameter"], 1);

    // A client that takes no symbol tree gets a list, each symbol with what
    // contains it.
    client.change(&shop, 3, SHOP).await;
    let symbols = client
        .request(
            "textDocument/documentSymbol",
            json!({"textDocument": {"uri": uri(&shop)}}),
        )
        .await;
    let listed: Vec<(&str, &str)> = symbols
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["name"].as_str().unwrap(),
                s["containerName"].as_str().unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            ("::app::shop", ""),
            ("Port", "::app::shop"),
            ("Point", "::app::shop"),
            ("x", "Point"),
            ("y", "Point"),
            ("Range", "::app::shop"),
            ("low", "Range"),
            ("high", "Range"),
            ("withdraw", "::app::shop"),
            ("origin", "::app::shop"),
            ("describe", "::app::shop"),
        ]
    );
    // The invariant on the line after the type's body is part of the type.
    assert_eq!(
        symbols[5]["location"]["range"]["end"]["line"],
        pos(SHOP, "where lte(%.low", 0)["line"]
    );

    client.shutdown().await;
}

const ORDERS: &str = r#"::app::orders ns

::shop ::app::shop
origin ::app::shop/origin

Size type "🎉" | "b"

pay fn (amount: Int): Int {
    start origin(1)
    ::shop/withdraw(amount, add(start.x, 100))
}
"#;

/// The edits of a rename, as `(file name, line, start column, end column,
/// new text)`, sorted. Takes either form of workspace edit.
fn edits_of(edit: &Value) -> Vec<(String, u64, u64, u64, String)> {
    let mut out = Vec::new();
    let mut push = |uri: &str, edits: &Value| {
        let name = uri.rsplit('/').next().unwrap().to_string();
        for e in edits.as_array().unwrap() {
            assert_eq!(e["range"]["start"]["line"], e["range"]["end"]["line"]);
            out.push((
                name.clone(),
                e["range"]["start"]["line"].as_u64().unwrap(),
                e["range"]["start"]["character"].as_u64().unwrap(),
                e["range"]["end"]["character"].as_u64().unwrap(),
                e["newText"].as_str().unwrap().to_string(),
            ));
        }
    };
    if let Some(changes) = edit["documentChanges"].as_array() {
        for change in changes {
            push(
                change["textDocument"]["uri"].as_str().unwrap(),
                &change["edits"],
            );
        }
    } else if let Some(changes) = edit["changes"].as_object() {
        for (uri, edits) in changes {
            push(uri, edits);
        }
    }
    out.sort();
    out
}

/// The line and columns of the first `needle` in `text`, as an edit of it
/// to `new` in file `name` reads.
fn edit_at(
    name: &str,
    text: &str,
    needle: &str,
    delta: u32,
    old: &str,
    new: &str,
) -> (String, u64, u64, u64, String) {
    let at = pos(text, needle, delta);
    let start = at["character"].as_u64().unwrap();
    (
        name.to_string(),
        at["line"].as_u64().unwrap(),
        start,
        start + utf16_len(old) as u64,
        new.to_string(),
    )
}

/// The outline of a document and renames, through the protocol.
#[tokio::test(flavor = "multi_thread")]
async fn outline_and_rename() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    write(&root, "hot.hot", HOT_HOT);
    let shop = write(&root, "hot/src/app/shop.hot", SHOP);
    let orders = write(&root, "hot/src/app/orders.hot", ORDERS);

    let (mut client, capabilities) = Client::start_with(
        &root,
        json!({
            "textDocument": {"documentSymbol": {"hierarchicalDocumentSymbolSupport": true}},
            "workspace": {"workspaceEdit": {"documentChanges": true}},
        }),
    )
    .await;
    assert_eq!(capabilities["documentSymbolProvider"], true);
    assert_eq!(capabilities["renameProvider"]["prepareProvider"], true);
    let since = client.mark();
    client.open(&orders, ORDERS).await;
    let diagnostics = client.diagnostics(&orders, since, |_| true).await;
    assert!(diagnostics.is_empty(), "{diagnostics:?}");

    // The outline: the namespace, with what it declares inside it.
    let symbols = client
        .request(
            "textDocument/documentSymbol",
            json!({"textDocument": {"uri": uri(&orders)}}),
        )
        .await;
    let namespace = &symbols[0];
    assert_eq!(namespace["name"], "::app::orders");
    assert_eq!(namespace["kind"], 3);
    let children = namespace["children"].as_array().unwrap();
    let names: Vec<&str> = children
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Size", "pay"]);
    // Columns are UTF-16: the member after the emoji.
    let size = &children[0];
    assert_eq!(size["kind"], 10);
    let member = &size["children"][1];
    assert_eq!(member["name"], "\"b\"");
    assert_eq!(member["range"]["start"], pos(ORDERS, "\"b\"", 0));
    let pay = &children[1];
    assert_eq!(pay["kind"], 12);
    assert_eq!(pay["detail"], "(amount: Int): Int");
    assert_eq!(pay["selectionRange"]["start"], pos(ORDERS, "pay fn", 0));
    assert_eq!(pay["selectionRange"]["end"], pos(ORDERS, "pay fn", 3));
    assert_eq!(pay["range"]["start"], pos(ORDERS, "pay fn", 0));
    assert_eq!(pay["range"]["end"]["line"], 10);
    assert_eq!(namespace["range"]["end"], pay["range"]["end"]);

    // Rename a function from a use in another file. The file that defines
    // it isn't open.
    let at_withdraw = pos(ORDERS, "withdraw(amount", 2);
    let prepared = client
        .at("textDocument/prepareRename", &orders, at_withdraw.clone())
        .await;
    assert_eq!(prepared["placeholder"], "withdraw");
    assert_eq!(
        prepared["range"]["start"],
        pos(ORDERS, "withdraw(amount", 0)
    );
    let rename = |position: Value, new: &str| json!({"textDocument": {"uri": uri(&orders)}, "position": position, "newName": new});
    let edit = client
        .request("textDocument/rename", rename(at_withdraw.clone(), "debit"))
        .await;
    assert!(edit.get("error").is_none(), "{edit}");
    assert_eq!(
        edits_of(&edit),
        [
            edit_at(
                "orders.hot",
                ORDERS,
                "withdraw(amount",
                0,
                "withdraw",
                "debit"
            ),
            edit_at("shop.hot", SHOP, "withdraw fn", 0, "withdraw", "debit"),
        ]
    );
    // An open document's edits name its version. A closed file has none.
    for change in edit["documentChanges"].as_array().unwrap() {
        let document = &change["textDocument"];
        if document["uri"] == uri(&orders) {
            assert_eq!(document["version"], 1);
        } else {
            assert!(document["version"].is_null(), "{document}");
        }
    }

    // A parameter: its declaration, its uses and `%.amount` in the
    // precondition.
    let since = client.mark();
    client.open(&shop, SHOP).await;
    client.diagnostics(&shop, since, |_| true).await;
    let at_amount = pos(SHOP, "min(amount", 4);
    let edit = client
        .request(
            "textDocument/rename",
            json!({"textDocument": {"uri": uri(&shop)}, "position": at_amount.clone(), "newName": "sum"}),
        )
        .await;
    assert_eq!(
        edits_of(&edit),
        [
            edit_at("shop.hot", SHOP, "amount: Int", 0, "amount", "sum"),
            edit_at("shop.hot", SHOP, "%.amount", 2, "amount", "sum"),
            edit_at("shop.hot", SHOP, "min(amount", 4, "amount", "sum"),
        ]
    );
    let references = client
        .at("textDocument/references", &shop, pos(SHOP, "%.amount", 2))
        .await;
    assert_eq!(references.as_array().unwrap().len(), 3, "{references}");
    let hover = client.hover_text(&shop, pos(SHOP, "%.amount", 2)).await;
    assert!(hover.contains("amount: Int"), "{hover}");

    // Refused, with the reason: a name that is taken, text that is not a
    // name, a field, an import of another name's definition.
    let refused = |result: Value| -> String {
        result["error"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("not refused: {result}"))
            .to_string()
    };
    let at_start = pos(ORDERS, "start origin", 0);
    let error = refused(
        client
            .request("textDocument/rename", rename(at_start.clone(), "add"))
            .await,
    );
    assert!(error.contains("already used"), "{error}");
    let error = refused(
        client
            .request("textDocument/rename", rename(at_start.clone(), "two words"))
            .await,
    );
    assert!(error.contains("is not a name"), "{error}");
    let error = refused(
        client
            .request("textDocument/rename", rename(at_withdraw, "origin"))
            .await,
    );
    assert!(error.contains("already"), "{error}");
    let error = refused(
        client
            .at(
                "textDocument/prepareRename",
                &orders,
                pos(ORDERS, "start.x", 6),
            )
            .await,
    );
    assert!(error.contains("can't all be found"), "{error}");
    let error = refused(
        client
            .at(
                "textDocument/prepareRename",
                &orders,
                pos(ORDERS, "add(start", 0),
            )
            .await,
    );
    assert!(error.contains("outside this project"), "{error}");
    // Nothing to rename where there is no name.
    let nothing = client
        .at(
            "textDocument/prepareRename",
            &orders,
            pos(ORDERS, "fn (amount", 0),
        )
        .await;
    assert!(nothing.is_null(), "{nothing}");
    // A local renames in its own document.
    let edit = client
        .request("textDocument/rename", rename(at_start, "first"))
        .await;
    assert_eq!(
        edits_of(&edit),
        [
            edit_at("orders.hot", ORDERS, "start origin", 0, "start", "first"),
            edit_at("orders.hot", ORDERS, "start.x", 0, "start", "first"),
        ]
    );

    // A rename waits for the check of the text as it is, and refuses text
    // that doesn't parse.
    let renamed = ORDERS.replace("start", "begin");
    client.change(&orders, 2, &renamed).await;
    let edit = client
        .request(
            "textDocument/rename",
            rename(pos(&renamed, "begin origin", 0), "first"),
        )
        .await;
    assert_eq!(edits_of(&edit).len(), 2, "{edit}");
    let broken = format!("{renamed}\nbroken fn (a: Int {{\n");
    client.change(&orders, 3, &broken).await;
    let error = refused(
        client
            .request(
                "textDocument/rename",
                rename(pos(&broken, "begin origin", 0), "first"),
            )
            .await,
    );
    assert!(error.contains("syntax error"), "{error}");

    client.shutdown().await;
}

const PAINT: &str = r#"::app::paint ns

Shade enum { Light, Dark }
Pixel type { x: Int, shade: Shade }

mix fn (a: Pixel, amount: Int)
    where lte(%.amount, 100)
    : Pixel
{
    note `é 🎉 ${amount} of ${a.x}`
    Pixel(x: add(a.x, amount), shade: Shade.Dark)
}
"#;

/// Semantic tokens as `(line, "word:type.modifier")`, decoded from the
/// protocol's relative UTF-16 positions against `text`.
fn decode_tokens(data: &Value, text: &str, legend: &Value) -> Vec<(usize, String)> {
    let lines: Vec<Vec<u16>> = text.lines().map(|l| l.encode_utf16().collect()).collect();
    let data: Vec<usize> = data
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap() as usize)
        .collect();
    let (mut line, mut column) = (0, 0);
    let mut out = Vec::new();
    for token in data.chunks(5) {
        if token[0] > 0 {
            line += token[0];
            column = token[1];
        } else {
            column += token[1];
        }
        let word = String::from_utf16(&lines[line][column..column + token[2]]).unwrap();
        let mut class = legend["tokenTypes"][token[3]].as_str().unwrap().to_string();
        let modifiers = legend["tokenModifiers"].as_array().unwrap();
        for (bit, modifier) in modifiers.iter().enumerate() {
            if token[4] >> bit & 1 == 1 {
                class.push('.');
                class.push_str(modifier.as_str().unwrap());
            }
        }
        out.push((line, format!("{word}:{class}")));
    }
    out
}

/// Semantic tokens, through the protocol.
#[tokio::test(flavor = "multi_thread")]
async fn semantic_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    write(&root, "hot.hot", HOT_HOT);
    let paint = write(&root, "hot/src/app/paint.hot", PAINT);

    let (mut client, capabilities) = Client::start_with(
        &root,
        json!({"workspace": {"semanticTokens": {"refreshSupport": true}}}),
    )
    .await;
    let provider = &capabilities["semanticTokensProvider"];
    assert_eq!(provider["full"], true);
    assert_eq!(provider["range"], true);
    let legend = provider["legend"].clone();
    let since = client.mark();
    client.open(&paint, PAINT).await;
    let diagnostics = client.diagnostics(&paint, since, |_| true).await;
    assert!(diagnostics.is_empty(), "{diagnostics:?}");

    let document = json!({"uri": uri(&paint)});
    let full = client
        .request(
            "textDocument/semanticTokens/full",
            json!({"textDocument": document}),
        )
        .await;
    let tokens = decode_tokens(&full["data"], PAINT, &legend);
    let line = |n: usize| -> Vec<&str> {
        tokens
            .iter()
            .filter(|(line, _)| *line == n)
            .map(|(_, token)| token.as_str())
            .collect()
    };
    assert_eq!(
        line(0),
        ["app:namespace", "paint:namespace", "ns:keyword.declaration"]
    );
    assert_eq!(
        line(2),
        [
            "Shade:enum.declaration",
            "enum:keyword.declaration",
            "Light:enumMember.declaration",
            "Dark:enumMember.declaration"
        ]
    );
    assert_eq!(
        line(3),
        [
            "Pixel:struct.declaration",
            "type:keyword.declaration",
            "x:property.declaration",
            "Int:type.defaultLibrary",
            "shade:property.declaration",
            "Shade:enum"
        ]
    );
    assert_eq!(
        line(5),
        [
            "mix:function.declaration",
            "fn:keyword.declaration",
            "a:parameter.declaration",
            "Pixel:struct",
            "amount:parameter.declaration",
            "Int:type.defaultLibrary"
        ]
    );
    // `where` is a keyword, and `%.amount` the parameter.
    assert_eq!(
        line(6),
        [
            "where:keyword.declaration",
            "lte:function.defaultLibrary",
            "%:parameter.defaultLibrary",
            "amount:parameter"
        ]
    );
    // In template expressions, after an emoji: UTF-16 columns.
    assert_eq!(
        line(9),
        [
            "note:variable.declaration",
            "amount:parameter",
            "a:parameter",
            "x:property"
        ]
    );
    // A named argument's label is a property, and its value a name.
    assert_eq!(
        line(10),
        [
            "Pixel:struct",
            "x:property",
            "add:function.defaultLibrary",
            "a:parameter",
            "x:property",
            "amount:parameter",
            "shade:property",
            "Shade:enum",
            "Dark:enumMember"
        ]
    );

    // A range: the tokens of its lines.
    let ranged = client
        .request(
            "textDocument/semanticTokens/range",
            json!({
                "textDocument": document,
                "range": {"start": {"line": 6, "character": 0}, "end": {"line": 6, "character": 40}},
            }),
        )
        .await;
    let ranged = decode_tokens(&ranged["data"], PAINT, &legend);
    assert_eq!(ranged.len(), 4, "{ranged:?}");
    assert!(ranged.iter().all(|(line, _)| *line == 6), "{ranged:?}");

    // What a name is depends on the check, so the server asks the client
    // to fetch tokens again after one.
    assert!(
        client
            .notes
            .iter()
            .any(|note| note["method"] == "workspace/semanticTokens/refresh"),
        "no refresh request"
    );

    // Text that doesn't parse still gets tokens.
    let typing = format!("{PAINT}\nnext fn (p: Pixel) {{\n    p.\n");
    client.change(&paint, 2, &typing).await;
    let full = client
        .request(
            "textDocument/semanticTokens/full",
            json!({"textDocument": document}),
        )
        .await;
    let tokens = decode_tokens(&full["data"], &typing, &legend);
    let last: Vec<&str> = tokens
        .iter()
        .filter(|(line, _)| *line == 13)
        .map(|(_, token)| token.as_str())
        .collect();
    assert_eq!(last, ["fn:keyword.declaration", "Pixel:struct"]);

    client.shutdown().await;
}

/// A check of what the last one checked does all a check does: a document
/// that opens gets its diagnostics, a problem that came and went is taken
/// back, and a rename doesn't wait for another check.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_of_unchanged_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    write(&root, "hot.hot", HOT_HOT);
    let main = write(&root, "hot/src/main.hot", MAIN);
    let util = write(&root, "hot/src/util.hot", UTIL);
    let (mut client, _) = Client::start_with(
        &root,
        json!({"workspace": {"workspaceEdit": {"documentChanges": true}}}),
    )
    .await;
    let since = client.mark();
    client.open(&main, MAIN).await;
    let found = client.diagnostics(&main, since, |_| true).await;
    assert!(found.is_empty(), "{found:?}");

    // Another document opens, and one is saved as it was.
    let since = client.mark();
    client.open(&util, UTIL).await;
    let found = client.diagnostics(&util, since, |_| true).await;
    assert!(found.is_empty(), "{found:?}");
    let since = client.mark();
    client.save(&main).await;
    client.diagnostics(&main, since, |_| true).await;
    let renamed = client
        .request(
            "textDocument/rename",
            json!({
                "textDocument": {"uri": uri(&main)},
                "position": pos(MAIN, "::util/shout", 8),
                "newName": "louder",
            }),
        )
        .await;
    let changes = renamed["documentChanges"].as_array().expect("edits");
    assert_eq!(changes.len(), 2, "{renamed}");

    // A type error reaches the file that uses the function; undoing the
    // edit takes it back. So does a syntax error.
    for (version, broken) in [
        (2, UTIL.replace("shout fn", "whisper fn")),
        (4, UTIL.replace("uppercase(s) }", "uppercase((s }")),
    ] {
        let parses = broken.contains("whisper");
        let (shows, hides) = if parses {
            (&main, &util)
        } else {
            (&util, &main)
        };
        let since = client.mark();
        client.change(&util, version, &broken).await;
        client.diagnostics(shows, since, |d| !d.is_empty()).await;
        assert!(client.publishes(hides, since).iter().all(Vec::is_empty));
        let since = client.mark();
        client.change(&util, version + 1, UTIL).await;
        client.diagnostics(shows, since, |d| d.is_empty()).await;
    }
    client.shutdown().await;
}

const NEEDS_KEYS: &str = r#"::app::keys ns

read-keys
meta {ctx: {
  "file.key": {required: true},
  "stored.key": {required: true},
  "later.key": {required: true}
}}
fn (): Str { "unused" }
"#;

/// A project whose code needs three context keys, and its database's URI.
fn project_that_needs_keys(root: &Path) -> (PathBuf, String) {
    // `root` is canonical, which on Windows means a `\\?\` prefix. Its `?` would
    // start the URI's parameters.
    let db_path = root.join("keys.db").display().to_string();
    let db_uri = format!(
        "sqlite:{}",
        db_path.strip_prefix(r"\\?\").unwrap_or(&db_path)
    );
    write(
        root,
        "hot.hot",
        &format!("{HOT_HOT}hot.db.uri \"{}\"\n", db_uri.replace('\\', "/")),
    );
    write(
        root,
        "hot/ctx.hot",
        "::hot::ctx/set({\"file.key\": \"x\"})\n",
    );
    (write(root, "hot/src/keys.hot", NEEDS_KEYS), db_uri)
}

/// The keys `missing-context` warnings name.
fn missing_keys(diagnostics: &[Value]) -> Vec<String> {
    diagnostics
        .iter()
        .filter(|d| d["code"] == "missing-context")
        .map(|d| {
            let message = d["message"].as_str().unwrap();
            message.split('\'').nth(1).unwrap().to_string()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn context_keys_set_in_the_database_are_not_missing() {
    use hot::db::{Context, DatabaseScope, Env, Project};
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let (file, db_uri) = project_that_needs_keys(&root);
    let conf = hot::val!({"db": {"uri": db_uri}});
    hot::db::run_migrations(&conf).await.unwrap();
    let db = hot::db::create_db_pool(&conf).await.unwrap();
    let (org_id, user_id, _) = hot::db::insert_default_data(&db).await.unwrap();
    let env_id = Env::get_default_env_by_org(&db, &org_id)
        .await
        .unwrap()
        .env_id;
    let db = db.with_scope(DatabaseScope::Environment { org_id, env_id });
    let project =
        Project::insert_or_get_project(&db, &uuid::Uuid::now_v7(), &env_id, "app", &user_id)
            .await
            .unwrap();
    let set = async |key: &str| {
        let id = uuid::Uuid::now_v7();
        Context::insert_project(
            &db,
            &id,
            &project.project_id,
            key,
            "encrypted",
            None,
            &user_id,
        )
        .await
        .unwrap();
        id
    };
    set("stored.key").await;

    let mut client = Client::start(&root).await;
    let since = client.mark();
    client.open(&file, NEEDS_KEYS).await;
    client
        .diagnostics(&file, since, |d| missing_keys(d) == ["later.key"])
        .await;
    // A key that is set was never called missing, not even at first.
    for published in client.publishes(&file, 0) {
        let missing = missing_keys(&published);
        assert!(
            missing.is_empty() || missing == ["later.key"],
            "{missing:?}"
        );
    }

    // Setting the key clears the warning with no edit in the editor.
    let since = client.mark();
    let later = set("later.key").await;
    client.diagnostics(&file, since, |d| d.is_empty()).await;

    // Deleting it brings the warning back after the next edit.
    Context::delete(&db, &later).await.unwrap();
    let since = client.mark();
    client
        .change(&file, 2, &format!("{NEEDS_KEYS}\n// edited\n"))
        .await;
    client
        .diagnostics(&file, since, |d| missing_keys(d) == ["later.key"])
        .await;
    client.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn context_keys_are_missing_without_a_database() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let (file, _) = project_that_needs_keys(&root);
    let mut client = Client::start(&root).await;
    let since = client.mark();
    client.open(&file, NEEDS_KEYS).await;
    let diagnostics = client
        .diagnostics(&file, since, |d| !missing_keys(d).is_empty())
        .await;
    let mut missing = missing_keys(&diagnostics);
    missing.sort();
    assert_eq!(missing, ["later.key", "stored.key"]);
    assert!(!root.join("keys.db").exists());
    client.shutdown().await;
}
