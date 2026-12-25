//! Project diagnostics.
//!
//! The server runs the same check `hot check --check.format json` runs
//! (`Engine::check_sources_pipeline_diagnostics_with_overlays`), with open
//! buffers in place of their files, so editor diagnostics include every
//! validation the check runs, test files, and errors other files cause. The
//! result is grouped by file. An error without a location goes to the file
//! it names, else to `hot.hot`, else to a window message; never to whichever
//! buffer happens to be open.
//!
//! Most events that ask for a check change nothing a check reads: a file is
//! opened or closed, or an edit that was already checked is saved. So a run
//! first compares its inputs with those of the last check that finished
//! ([`LastCheck`]), and answers from it when they are the same.

use crate::text::LineIndex;
use crate::workspace::Workspace;
use ahash::{AHashMap, AHashSet};
use hot::lang::ast::Program;
use hot::lang::engine::Engine;
use hot::lang::engine::pipeline::{CheckSources, CheckedSchedule, SourceOverlays};
use hot::lang::errors::{CompilerError, CompilerErrors};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tower_lsp_server::ls_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Position, Range};

/// What one analysis runs on.
pub struct Input {
    pub workspace: Arc<Workspace>,
    /// Open `.hot` documents: canonical path and text.
    pub open: Vec<(PathBuf, String)>,
    /// Context keys the project's database sets. `None` until it was asked:
    /// then no `missing-context` warnings are reported.
    pub database_keys: Option<Arc<AHashSet<String>>>,
}

/// What one analysis found.
#[derive(Default)]
pub struct Output {
    /// Whether the project needs a context key that `hot/ctx.hot` doesn't
    /// set, so the database is worth asking.
    pub needs_database_keys: bool,
    /// Whether `missing-context` warnings are reported.
    pub reports_missing_context: bool,
    /// Diagnostics by canonical file path. Files without problems are absent.
    pub by_file: AHashMap<PathBuf, Vec<Diagnostic>>,
    /// Errors that belong to no file, for a window message.
    pub messages: Vec<String>,
    /// The definitions of the program the check parsed, when it got that
    /// far.
    pub index: Option<Arc<crate::index::Index>>,
    /// Whether the check stopped at parse errors, so it says nothing about
    /// files other than the ones in `by_file`.
    pub parse_failed: bool,
    /// The project's source files (canonical).
    pub project_files: Vec<PathBuf>,
    /// The project's source files as the check names them (the paths
    /// definitions in `index` carry).
    pub project_files_raw: Vec<String>,
}

/// Everything a finished check's output comes from, but for what
/// [`LastCheck`] looks at itself.
struct Inputs {
    /// The configuration, the project's paths and the keys `hot/ctx.hot`
    /// sets. A reload replaces the whole value, so only this one is the same.
    workspace: Arc<Workspace>,
    database_keys: Option<Arc<AHashSet<String>>>,
    /// The units found for the check, their files and every file's text
    /// ([`CheckSources::fingerprint`]).
    sources: String,
    /// `hot.hot` and the open configuration files, which no unit holds as
    /// their buffers read: canonical path and text.
    conf_files: Vec<(PathBuf, String)>,
}

impl PartialEq for Inputs {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.workspace, &other.workspace)
            && self.database_keys == other.database_keys
            && self.sources == other.sources
            && self.conf_files == other.conf_files
    }
}

/// The last check that finished, for the next one to answer from. A check
/// that stopped at parse errors isn't kept: it is quick, and leaving the one
/// before it in place answers for the text the error came and went from.
pub struct LastCheck {
    inputs: Inputs,
    /// The open files, when the output depends on which files are open.
    open: Option<Vec<PathBuf>>,
    /// Schedules the check counted the next runs of, from when it ran.
    schedules: Vec<CheckedSchedule>,
    output: Arc<Output>,
}

impl LastCheck {
    /// The output, when a check of `inputs` with `open` as the open files
    /// would find the same.
    fn answer(&self, inputs: &Inputs, open: &[PathBuf]) -> Option<Arc<Output>> {
        let same = self.inputs == *inputs
            && self.open.as_deref().is_none_or(|paths| paths == open)
            && self
                .schedules
                .iter()
                .all(|schedule| schedule.is_current(&inputs.workspace.conf));
        same.then(|| self.output.clone())
    }
}

/// An absolute, canonical form of a path the check reported, for comparing
/// with document paths.
pub fn normalize(root: &Path, path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    if let Ok(canonical) = std::fs::canonicalize(&absolute) {
        return canonical;
    }
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn is_config_like(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some("hot.hot" | "pkg.hot" | "ctx.hot")
    )
}

/// Text of files diagnostics point into: open configuration files as their
/// buffers read, then as the check read them, then disk.
struct Texts<'a> {
    conf_files: &'a [(PathBuf, String)],
    sources: Option<&'a CheckSources>,
    disk: AHashMap<PathBuf, Option<(String, LineIndex)>>,
}

impl Texts<'_> {
    fn range(&mut self, path: &Path, line: usize, column: usize, length: usize) -> Range {
        if !self.disk.contains_key(path) {
            let conf_file = self.conf_files.iter().find(|(file, _)| file == path);
            let text = conf_file
                .map(|(_, text)| text.clone())
                .or_else(|| self.sources?.text(path).map(str::to_string))
                .or_else(|| std::fs::read_to_string(path).ok());
            let entry = text.map(|text| {
                let index = LineIndex::new(&text);
                (text, index)
            });
            self.disk.insert(path.to_path_buf(), entry);
        }
        match self.disk.get(path).and_then(|e| e.as_ref()) {
            Some((text, index)) => index.hot_range(text, line, column, length),
            None => {
                let start = Position::new(
                    line.saturating_sub(1) as u32,
                    column.saturating_sub(1) as u32,
                );
                Range::new(
                    start,
                    Position::new(start.line, start.character + length.max(1) as u32),
                )
            }
        }
    }
}

fn severity(error: &CompilerError) -> DiagnosticSeverity {
    match error.severity() {
        hot::lang::errors::DiagnosticSeverity::Warning => DiagnosticSeverity::WARNING,
        hot::lang::errors::DiagnosticSeverity::Information => DiagnosticSeverity::INFORMATION,
        hot::lang::errors::DiagnosticSeverity::Hint => DiagnosticSeverity::HINT,
        hot::lang::errors::DiagnosticSeverity::Error => DiagnosticSeverity::ERROR,
    }
}

fn diagnostic(
    range: Range,
    severity: DiagnosticSeverity,
    code: &str,
    message: String,
) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(severity),
        code: Some(NumberOrString::String(code.to_string())),
        source: Some("hot".to_string()),
        message,
        ..Default::default()
    }
}

/// The start of a file, for a diagnostic about the whole file.
fn file_start() -> Range {
    Range::new(Position::new(0, 0), Position::new(0, 0))
}

/// `::ns/name` references in a message, in order.
fn qualified_names(message: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = message;
    while let Some(start) = rest.find("::") {
        let tail = &rest[start..];
        let end = tail
            .char_indices()
            .find(|(_, c)| !(c.is_alphanumeric() || matches!(c, ':' | '/' | '-' | '_' | '$')))
            .map(|(i, _)| i)
            .unwrap_or(tail.len());
        let path = &tail[..end];
        if let Some((ns, name)) = path.rsplit_once('/')
            && !ns.is_empty()
            && !name.is_empty()
        {
            out.push((ns.to_string(), name.to_string()));
        }
        rest = &tail[end.max(2)..];
    }
    out
}

/// Where in the program a qualified name is defined.
fn definition_location(
    program: &Program,
    ns: &str,
    name: &str,
) -> Option<(PathBuf, usize, usize, usize)> {
    let (_, namespace) = program
        .namespaces
        .iter()
        .find(|(path, _)| path.to_string() == ns)?;
    let (var, _) = namespace
        .scope
        .vars
        .iter()
        .find(|(var, _)| var.sym.name() == name && var.src.is_some())?;
    let src = var.src.as_ref()?;
    let file = src
        .file
        .as_ref()
        .map(PathBuf::from)
        .or_else(|| namespace.source_file.clone())?;
    Some((file, src.line, src.column, name.chars().count()))
}

/// Check the project, or answer from `last` when nothing a check reads
/// changed since. A check that finishes replaces `last`.
pub fn run(mut input: Input, last: &mut Option<LastCheck>) -> Arc<Output> {
    // The files outside the project join the check in this order.
    input.open.sort();
    let workspace = &input.workspace;
    let root = workspace.root.as_path();
    // Nothing to check: no project, and no file open.
    if !workspace.has_conf && input.open.is_empty() {
        return Arc::default();
    }
    let open: Vec<PathBuf> = input.open.iter().map(|(path, _)| path.clone()).collect();

    // Buffers that differ from disk replace their files; every open file
    // the project doesn't include joins the check.
    let mut overlays = SourceOverlays::default();
    for (path, text) in &input.open {
        if is_config_like(path) {
            continue;
        }
        let on_disk = std::fs::read_to_string(path).ok();
        if on_disk.as_deref() != Some(text.as_str()) {
            overlays.files.insert(path.clone(), text.clone());
        }
        overlays.extra_files.push(path.clone());
    }

    // A configuration that failed to load names no project to check; check
    // the open files on their own instead of reporting a missing project.
    let use_project = workspace.has_conf && workspace.conf_error.is_none();
    let (src_paths, test_paths, project) = if use_project {
        (
            workspace.src_paths.clone(),
            workspace.test_paths.clone(),
            workspace.project_name.clone(),
        )
    } else {
        (Vec::new(), Vec::new(), None)
    };
    let sources = Engine::read_check_sources(
        &src_paths,
        &test_paths,
        Some(&workspace.conf),
        project.as_deref(),
        &overlays,
    );

    // The configuration file, then the other open ones.
    let conf_path = normalize(root, &workspace.conf_path());
    let mut conf_files: Vec<(PathBuf, String)> = Vec::new();
    if workspace.has_conf {
        let buffer = input.open.iter().find(|(path, _)| *path == conf_path);
        let text = buffer
            .map(|(_, text)| text.clone())
            .or_else(|| std::fs::read_to_string(&conf_path).ok())
            .unwrap_or_default();
        conf_files.push((conf_path.clone(), text));
    }
    let others = input.open.iter().filter(|(path, _)| is_config_like(path));
    conf_files.extend(others.filter(|(path, _)| *path != conf_path).cloned());

    let inputs = sources
        .as_ref()
        .ok()
        .and_then(CheckSources::fingerprint)
        .map(|sources| Inputs {
            workspace: workspace.clone(),
            database_keys: input.database_keys.clone(),
            sources,
            conf_files: conf_files.clone(),
        });
    if let (Some(inputs), Some(last)) = (&inputs, last.as_ref())
        && let Some(output) = last.answer(inputs, &open)
    {
        return output;
    }

    let (sources, mut check) = match sources {
        Ok(sources) => {
            let check = Engine::check_read_sources(
                &sources,
                Some(&workspace.conf),
                workspace.ctx_keys.as_ref(),
            );
            (Some(sources), check)
        }
        Err(check) => (None, check),
    };
    let needs_database_keys = check.diagnostics.has_missing_context();
    // A key counts as set until the database was asked about it.
    check.diagnostics.drop_missing_context(|key| {
        input
            .database_keys
            .as_ref()
            .is_none_or(|keys| keys.contains(key))
    });
    let reports_missing_context = check.diagnostics.has_missing_context();

    let mut texts = Texts {
        conf_files: &conf_files,
        sources: sources.as_ref(),
        disk: AHashMap::new(),
    };
    let mut by_file: AHashMap<PathBuf, Vec<Diagnostic>> = AHashMap::new();
    let mut messages = Vec::new();
    let project_files = sources
        .as_ref()
        .map(|sources| sources.canonical_files().to_vec())
        .unwrap_or_default();
    let known_files: AHashSet<&PathBuf> = project_files.iter().chain(&open).collect();

    let by_known_files = route_errors(
        &check.diagnostics,
        check.program.as_ref(),
        workspace,
        &known_files,
        &mut texts,
        &mut by_file,
        &mut messages,
    );

    // The configuration files: their syntax, and why the project's failed to
    // load.
    for (path, text) in &conf_files {
        let parse_error = syntax_diagnostic(path, text);
        if parse_error.is_none()
            && *path == conf_path
            && let Some(error) = &workspace.conf_error
        {
            by_file.entry(path.clone()).or_default().push(diagnostic(
                file_start(),
                DiagnosticSeverity::ERROR,
                "configuration-error",
                format!("Configuration error: {error}"),
            ));
        }
        if let Some(d) = parse_error {
            by_file.entry(path.clone()).or_default().push(d);
        }
    }

    let output = Arc::new(Output {
        needs_database_keys,
        reports_missing_context,
        by_file,
        messages,
        index: check.program.map(|p| Arc::new(crate::index::Index::new(p))),
        parse_failed: check.parse_failed,
        project_files,
        project_files_raw: check.project_files,
    });
    if let Some(inputs) = inputs.filter(|_| !output.parse_failed) {
        *last = Some(LastCheck {
            inputs,
            open: by_known_files.then_some(open),
            schedules: check.schedules,
            output: output.clone(),
        });
    }
    output
}

/// A parse error in a single file, as a diagnostic.
fn syntax_diagnostic(path: &Path, text: &str) -> Option<Diagnostic> {
    let error = hot::lang::parser::parse_hot_file(text, &path.to_string_lossy()).err()?;
    let index = LineIndex::new(text);
    let loc = &error.location;
    let range = index.hot_range(text, loc.line, loc.column, loc.length);
    let message = error
        .format_error(text, false)
        .unwrap_or_else(|| error.to_string());
    Some(diagnostic(
        range,
        DiagnosticSeverity::ERROR,
        error.code(),
        message,
    ))
}

/// Convert the check's errors and warnings to LSP diagnostics by file.
/// Returns whether `known_files`, which the open files are part of, decided
/// where one goes.
fn route_errors(
    errors: &CompilerErrors,
    program: Option<&Program>,
    workspace: &Workspace,
    known_files: &AHashSet<&PathBuf>,
    texts: &mut Texts<'_>,
    by_file: &mut AHashMap<PathBuf, Vec<Diagnostic>>,
    messages: &mut Vec<String>,
) -> bool {
    let mut by_known_files = false;
    let root = workspace.root.as_path();
    let rendered = errors.to_diagnostics();
    let all = errors.errors.iter().chain(errors.warnings.iter());
    let mut seen = AHashSet::new();
    for (error, rendered) in all.zip(rendered) {
        let code = error.code();
        let severity = severity(error);
        let message = rendered.message;
        if !seen.insert((
            error.location().map(|l| (l.file.clone(), l.line, l.column)),
            message.clone(),
        )) {
            continue;
        }

        if let Some(loc) = error.location()
            && let Some(file) = &loc.file
        {
            let path = normalize(root, file);
            let range = texts.range(&path, loc.line, loc.column, loc.length);
            by_file
                .entry(path)
                .or_default()
                .push(diagnostic(range, severity, code, message));
            continue;
        }

        // No file: the definition the error names, a file it names, the
        // configuration, or a window message.
        let plain = error.to_string();
        let named = program.and_then(|program| {
            qualified_names(&plain)
                .into_iter()
                .find_map(|(ns, name)| definition_location(program, &ns, &name))
        });
        if let Some((file, line, column, length)) = named {
            let path = normalize(root, &file);
            let range = texts.range(&path, line, column, length);
            by_file
                .entry(path)
                .or_default()
                .push(diagnostic(range, severity, code, message));
            continue;
        }
        by_known_files = true;
        let mentioned: Vec<PathBuf> = known_files
            .iter()
            .filter(|path| {
                let absolute = path.display().to_string();
                let relative = path
                    .strip_prefix(root)
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                plain.contains(&absolute) || (!relative.is_empty() && plain.contains(&relative))
            })
            .map(|path| (*path).clone())
            .collect();
        if !mentioned.is_empty() {
            for path in mentioned {
                by_file.entry(path).or_default().push(diagnostic(
                    file_start(),
                    severity,
                    code,
                    message.clone(),
                ));
            }
            continue;
        }
        if workspace.has_conf {
            by_file
                .entry(normalize(root, &workspace.conf_path()))
                .or_default()
                .push(diagnostic(file_start(), severity, code, message));
        } else {
            messages.push(plain);
        }
    }
    by_known_files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_qualified_names_in_messages() {
        assert_eq!(
            qualified_names(
                "Non-exhaustive match in '::app::main/color-name': missing ::app::model/Color.Blue"
            ),
            [
                ("::app::main".to_string(), "color-name".to_string()),
                ("::app::model".to_string(), "Color".to_string())
            ]
        );
        assert!(qualified_names("Project 'x' is not defined").is_empty());
    }

    const MAIN: &str = "::app::main ns\n\nmain fn (x: Int): Int { ::app::util/twice(x) }\n";
    const UTIL: &str = "::app::util ns\n\ntwice fn (x: Int): Int { add(x, x) }\n";

    /// A project on disk, the state the server keeps for it, and its open
    /// files.
    struct Session {
        root: PathBuf,
        workspace: Arc<Workspace>,
        database_keys: Option<Arc<AHashSet<String>>>,
        open: Vec<(PathBuf, String)>,
        last: Option<LastCheck>,
        _dir: tempfile::TempDir,
    }

    impl Session {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(dir.path()).unwrap();
            let mut session = Self {
                workspace: Arc::new(Workspace::empty(&root)),
                root,
                database_keys: None,
                open: Vec::new(),
                last: None,
                _dir: dir,
            };
            session.write(
                "hot.hot",
                "::hot::conf ns\n\nhot.set.project \"app\"\nhot.project.app.src.paths [\"./hot/src\"]\n",
            );
            session.write("hot/src/main.hot", MAIN);
            session.write("hot/src/util.hot", UTIL);
            session.reload();
            session
        }

        fn write(&self, file: &str, text: &str) {
            let path = self.root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn reload(&mut self) {
            self.workspace = Arc::new(Workspace::load(&self.root));
        }

        /// Open `file` as `text`, or change the text it is open as.
        fn open(&mut self, file: &str, text: &str) {
            self.close(file);
            self.open.push((self.root.join(file), text.to_string()));
        }

        fn close(&mut self, file: &str) {
            let path = self.root.join(file);
            self.open.retain(|(open, _)| *open != path);
        }

        fn run(&self, last: &mut Option<LastCheck>) -> Arc<Output> {
            let input = Input {
                workspace: self.workspace.clone(),
                open: self.open.clone(),
                database_keys: self.database_keys.clone(),
            };
            run(input, last)
        }

        /// Run a check. Returns what it found, and whether it answered from
        /// the last one. Either way it is what a server with no last check
        /// finds.
        fn check(&mut self) -> (Arc<Output>, bool) {
            let mut last = self.last.take();
            let before = last.as_ref().map(|last| last.output.clone());
            let output = self.run(&mut last);
            self.last = last;
            let fresh = self.run(&mut None);
            assert_eq!(output.by_file, fresh.by_file);
            assert_eq!(output.messages, fresh.messages);
            assert_eq!(output.parse_failed, fresh.parse_failed);
            assert_eq!(output.project_files, fresh.project_files);
            let canonical = |f: &String| normalize(&self.root, Path::new(f));
            let files: Vec<PathBuf> = output.project_files_raw.iter().map(canonical).collect();
            assert_eq!(output.project_files, files);
            assert_eq!(output.project_files_raw, fresh.project_files_raw);
            assert_eq!(output.needs_database_keys, fresh.needs_database_keys);
            assert_eq!(
                output.reports_missing_context,
                fresh.reports_missing_context
            );
            assert_eq!(output.index.is_some(), fresh.index.is_some());
            let answered = before.is_some_and(|before| Arc::ptr_eq(&before, &output));
            (output, answered)
        }

        fn problems(output: &Output) -> usize {
            output.by_file.values().map(Vec::len).sum()
        }
    }

    /// Opening, closing and saving files changes nothing a check reads.
    #[test]
    fn a_check_of_the_same_inputs_answers_from_the_last() {
        let mut session = Session::new();
        let (output, answered) = session.check();
        assert!(!answered);
        assert_eq!(Session::problems(&output), 0, "{:?}", output.by_file);
        assert!(session.check().1);

        // Browsing.
        session.open("hot/src/main.hot", MAIN);
        assert!(session.check().1);
        session.open("hot/src/util.hot", UTIL);
        session.close("hot/src/main.hot");
        assert!(session.check().1);

        // An edit, then its save, then closing the file.
        let edited = UTIL.replace("add(x, x)", "nope(x)");
        session.open("hot/src/util.hot", &edited);
        let (output, answered) = session.check();
        assert!(!answered);
        assert_eq!(Session::problems(&output), 1, "{:?}", output.by_file);
        session.write("hot/src/util.hot", &edited);
        assert!(session.check().1);
        session.close("hot/src/util.hot");
        assert!(session.check().1);

        // A syntax error that comes and goes.
        session.open("hot/src/main.hot", "::app::main ns\n\nmain fn (\n");
        let (output, answered) = session.check();
        assert!(!answered && output.parse_failed && output.index.is_none());
        session.open("hot/src/main.hot", MAIN);
        let (output, answered) = session.check();
        assert!(answered && !output.parse_failed && output.index.is_some());
    }

    /// Every input of a check: changing it gets a check of its own.
    /// (`Session::check` compares each with a server that kept nothing.)
    #[test]
    fn a_change_to_any_input_is_checked() {
        let mut session = Session::new();
        session.check();
        let mut step = 0;
        let mut changed = |session: &mut Session, what: &str, problems: usize| {
            let (output, answered) = session.check();
            assert!(!answered, "{what}");
            assert_eq!(
                Session::problems(&output),
                problems,
                "{what}: {:?} {:?}",
                output.by_file,
                output.messages
            );
            step += 1;
            assert!(session.check().1, "{what}, again");
        };

        // A file no editor has open: its text, whether it is there.
        session.write("hot/src/util.hot", &UTIL.replace("twice", "thrce"));
        changed(&mut session, "text on disk", 1);
        std::fs::remove_file(session.root.join("hot/src/util.hot")).unwrap();
        changed(&mut session, "a file removed", 1);
        session.write("hot/src/other.hot", UTIL);
        changed(&mut session, "a file added", 0);
        session.write("hot/src/.hotignore", "other.hot\n");
        changed(&mut session, "a file ignored", 1);
        std::fs::remove_file(session.root.join("hot/src/.hotignore")).unwrap();
        changed(&mut session, "a file no longer ignored", 0);

        // Closing a buffer that wasn't saved goes back to the file.
        session.open("hot/src/main.hot", &MAIN.replace("(x)", "(y)"));
        changed(&mut session, "a buffer", 1);
        session.close("hot/src/main.hot");
        changed(&mut session, "a buffer discarded", 0);

        // A file outside the project joins the check while it is open.
        session.write("notes/a.hot", "::notes ns\n\na nope()\n");
        session.open("notes/a.hot", "::notes ns\n\na nope()\n");
        changed(&mut session, "a file outside the project", 1);
        session.close("notes/a.hot");
        changed(&mut session, "it closed", 0);

        // Configuration files are read from their buffers as they are typed.
        session.open("hot.hot", "::hot::conf ns\n\nhot.set.project (\n");
        changed(&mut session, "the text of hot.hot", 1);
        session.close("hot.hot");
        changed(&mut session, "hot.hot closed", 0);
        session.open("lib/pkg.hot", "hot.pkg.lib {\n");
        changed(&mut session, "the text of another pkg.hot", 1);
        session.close("lib/pkg.hot");
        changed(&mut session, "it closed", 0);

        // What a reload reads again, and the keys the database sets.
        session.write(
            "hot/src/other.hot",
            "::app::util ns\n\ntwice meta {ctx: {\"some.key\": {required: true}}} fn (x: Int): Int { x }\n",
        );
        changed(&mut session, "a context key", 0);
        session.database_keys = Some(Arc::default());
        changed(&mut session, "the database asked", 1);
        session.database_keys = Some(Arc::new(["some.key".to_string()].into_iter().collect()));
        changed(&mut session, "the key set in the database", 0);
        session.database_keys = Some(Arc::default());
        changed(&mut session, "the key removed", 1);
        session.write("hot/ctx.hot", "::hot::ctx/set({\"some.key\": \"x\"})\n");
        session.reload();
        changed(&mut session, "the key set in ctx.hot", 0);
        assert!(step > 15);
    }

    /// A dependency's files are part of a check, and so is its `pkg.hot`,
    /// which says where they are.
    #[test]
    fn a_change_to_a_dependency_is_checked() {
        let mut session = Session::new();
        let pkg = |src: &str| {
            format!(
                "::hot::pkg ns\n\nhot.pkg.lib {{\n  name: \"example.com/lib\",\n  version: \"1.0.0\",\n  deps: {{}},\n  src-paths: [\"{src}\"],\n}}\n"
            )
        };
        // Without the `\\?\` a canonical Windows path starts with.
        let lib = session.root.join("lib").display().to_string();
        let lib = lib.strip_prefix(r"\\?\").unwrap_or(&lib).replace('\\', "/");
        session.write("lib/pkg.hot", &pkg("one/"));
        session.write("lib/one/lib.hot", &UTIL.replace("app::util", "lib"));
        session.write("lib/two/lib.hot", "::lib ns\n\nother 1\n");
        session.write(
            "hot.hot",
            &format!(
                "::hot::conf ns\n\nhot.set.project \"app\"\nhot.project.app.src.paths [\"./hot/src\"]\nhot.project.app.deps {{\"example.com/lib\": {{local: \"{}\"}}}}\n",
                lib
            ),
        );
        session.write("hot/src/main.hot", &MAIN.replace("app::util", "lib"));
        session.reload();
        let (output, _) = session.check();
        assert_eq!(Session::problems(&output), 0, "{:?}", output.by_file);
        assert!(session.check().1);

        session.write("lib/pkg.hot", &pkg("two/"));
        let (output, answered) = session.check();
        assert!(!answered);
        assert_eq!(Session::problems(&output), 1, "{:?}", output.by_file);
        session.write("lib/two/lib.hot", &UTIL.replace("app::util", "lib"));
        let (output, answered) = session.check();
        assert!(!answered);
        assert_eq!(Session::problems(&output), 0, "{:?}", output.by_file);

        // A package that can't be loaded is not a check to answer from.
        std::fs::remove_dir_all(session.root.join("lib/two")).unwrap();
        let (output, answered) = session.check();
        assert!(!answered && output.index.is_none());
        assert_eq!(Session::problems(&output), 1, "{:?}", output.by_file);
        session.write("lib/two/lib.hot", &UTIL.replace("app::util", "lib"));
        let (output, _) = session.check();
        assert_eq!(Session::problems(&output), 0, "{:?}", output.by_file);
    }

    /// An answer that depended on which files are open, or on when its
    /// schedules run next, is not given when that is different.
    #[test]
    fn an_answer_holds_for_its_open_files_and_schedules() {
        let mut session = Session::new();
        session.write(
            "hot/src/util.hot",
            &format!("{UTIL}\njob meta {{schedule: \"0 * * * *\"}} fn (e: Map): Int {{ 1 }}\n"),
        );
        session.check();
        assert!(session.check().1);
        let last = session.last.as_mut().unwrap();
        assert_eq!(last.schedules.len(), 1);
        assert_eq!(last.open, None);

        last.open = Some(Vec::new());
        assert!(session.check().1);
        session.open("hot/src/main.hot", MAIN);
        assert!(!session.check().1);

        // As if the check had been made with another minimum interval.
        let mut other = Session::new();
        other.write(
            "hot.hot",
            "::hot::conf ns\n\nhot.set.project \"app\"\nhot.project.app.src.paths [\"./hot/src\"]\nhot.schedule.min-interval-seconds 7200\n",
        );
        other.write(
            "hot/src/util.hot",
            &format!("{UTIL}\njob meta {{schedule: \"0 * * * *\"}} fn (e: Map): Int {{ 1 }}\n"),
        );
        other.reload();
        let (output, _) = other.check();
        assert_eq!(Session::problems(&output), 1, "{:?}", output.by_file);
        let schedules = other.last.take().unwrap().schedules;
        session.last.as_mut().unwrap().schedules = schedules;
        assert!(!session.check().1);
    }
}
