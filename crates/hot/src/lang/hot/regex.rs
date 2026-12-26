use crate::lang::hot::r#type::HotResult;
use crate::lang::runtime::limits;
use crate::val::Val;
use crate::val::ValIndexMap;
use crate::validate_args;
use ahash::AHashMap;
use parking_lot::{Mutex, RwLock};
use regex_automata::meta;
use regex_automata::util::captures::Captures;
use regex_automata::util::iter::Searcher;
use regex_automata::{Input, Match};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

const REGEX_CACHE_LIMIT: usize = 512;

/// A search's scratch is kept for the next search with the pattern up to this
/// size. Patterns that blow up, such as `(a|b)*a(a|b){20}`, exceed it.
const MAX_KEPT_SCRATCH_BYTES: usize = 4 * 1024 * 1024;

/// The scratch kept over all patterns and threads.
const MAX_TOTAL_SCRATCH_BYTES: usize = 64 * 1024 * 1024;

/// A text longer than this can fill the DFA to its limit. The search then
/// clears the DFA, which keeps the memory but no longer reports it, so the
/// scratch is replaced by a copy, which holds only what it reports.
const LONG_TEXT_BYTES: usize = 4 * 1024;

/// Above this a copy can cost more than building new scratch, so after a long
/// text the scratch is dropped instead.
const MAX_COPIED_SCRATCH_BYTES: usize = 256 * 1024;

/// Bytes of scratch counted by every live [`Scratch`].
static SCRATCH_BYTES: AtomicUsize = AtomicUsize::new(0);

/// What a search works in: mostly the DFA states built from the text seen so
/// far, which cost far more to build than a short text does to search.
struct Scratch {
    cache: meta::Cache,
    counted: usize,
}

impl Scratch {
    fn new(program: &meta::Regex) -> Self {
        Self {
            cache: program.create_cache(),
            counted: 0,
        }
    }

    fn bytes(&self) -> usize {
        self.cache.memory_usage() + size_of::<Self>()
    }

    fn count(&mut self, bytes: usize) {
        if bytes != self.counted {
            SCRATCH_BYTES.fetch_add(bytes, Ordering::Relaxed);
            SCRATCH_BYTES.fetch_sub(self.counted, Ordering::Relaxed);
            self.counted = bytes;
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        SCRATCH_BYTES.fetch_sub(self.counted, Ordering::Relaxed);
    }
}

/// A compiled pattern with its idle scratch, one per search that ran at once.
///
/// `regex::Regex` keeps scratch too, but without a way to tell its size, and
/// each thread can grow it to `HOT_MAX_REGEX_COMPILE_BYTES` and more.
struct CompiledRegex {
    program: meta::Regex,
    // Boxed so that a search doesn't move the 1.4 KB struct out and back.
    #[allow(clippy::vec_box)]
    idle: Mutex<Vec<Box<Scratch>>>,
    /// Looked up since eviction last passed over it.
    used: AtomicBool,
}

impl CompiledRegex {
    /// Compiles `pattern` as `regex::RegexBuilder` does, with the same errors.
    fn new(pattern: &str) -> Result<Self, String> {
        let limit = limits::max_regex_compile_bytes();
        let program = meta::Regex::builder()
            .configure(
                meta::Regex::config()
                    .nfa_size_limit(Some(limit))
                    .hybrid_cache_capacity(limit),
            )
            .build(pattern)
            .map_err(|err| match (err.size_limit(), err.syntax_error()) {
                (Some(limit), _) => regex::Error::CompiledTooBig(limit).to_string(),
                (None, Some(syntax)) => syntax.to_string(),
                (None, None) => err.to_string(),
            })?;
        Ok(Self {
            program,
            idle: Mutex::default(),
            used: AtomicBool::new(false),
        })
    }

    /// Runs a search of `text` on idle scratch, or on new scratch if every
    /// other is in use, and keeps the scratch for the next search.
    fn with_scratch<R>(&self, text: &str, search: impl FnOnce(&mut meta::Cache) -> R) -> R {
        let idle = self.idle.lock().pop();
        let mut scratch = idle.unwrap_or_else(|| Box::new(Scratch::new(&self.program)));
        let result = search(&mut scratch.cache);
        let bytes = scratch.bytes();
        let long_text = text.len() > LONG_TEXT_BYTES;
        let max_bytes = if long_text {
            MAX_COPIED_SCRATCH_BYTES
        } else {
            MAX_KEPT_SCRATCH_BYTES
        };
        if bytes <= max_bytes {
            if long_text {
                scratch.cache = scratch.cache.clone();
            }
            scratch.count(bytes);
            self.idle.lock().push(scratch);
            if SCRATCH_BYTES.load(Ordering::Relaxed) > MAX_TOTAL_SCRATCH_BYTES {
                REGEX_CACHE.read().drop_idle_scratch();
            }
        }
        result
    }

    fn is_match(&self, text: &str) -> bool {
        let input = Input::new(text).earliest(true);
        self.with_scratch(text, |cache| {
            self.program.search_half_with(cache, &input).is_some()
        })
    }

    fn find(&self, text: &str) -> Option<Match> {
        self.with_scratch(text, |cache| {
            self.program.search_with(cache, &Input::new(text))
        })
    }

    fn captures(&self, text: &str) -> Option<Captures> {
        let mut caps = self.program.create_captures();
        self.with_scratch(text, |cache| {
            self.program
                .search_captures_with(cache, &Input::new(text), &mut caps)
        });
        caps.is_match().then_some(caps)
    }

    /// Calls `each` with every match in turn, until it returns an error.
    fn for_each_match(
        &self,
        text: &str,
        mut each: impl FnMut(Match) -> Result<(), Val>,
    ) -> Result<(), Val> {
        let mut searcher = Searcher::new(Input::new(text));
        self.with_scratch(text, |cache| {
            while let Some(m) = searcher.advance(|input| Ok(self.program.search_with(cache, input)))
            {
                each(m)?;
            }
            Ok(())
        })
    }

    /// Calls `each` with every match's groups in turn, until it returns an
    /// error or `Ok(false)`.
    fn for_each_captures(
        &self,
        text: &str,
        mut each: impl FnMut(Match, &Captures) -> Result<bool, Val>,
    ) -> Result<(), Val> {
        let mut searcher = Searcher::new(Input::new(text));
        let mut caps = self.program.create_captures();
        self.with_scratch(text, |cache| {
            while let Some(m) = searcher.advance(|input| {
                self.program.search_captures_with(cache, input, &mut caps);
                Ok(caps.get_match())
            }) {
                if !each(m, &caps)? {
                    break;
                }
            }
            Ok(())
        })
    }
}

#[derive(Default)]
struct RegexCache {
    map: AHashMap<Arc<str>, Arc<CompiledRegex>>,
    /// The keys of `map`, in the order eviction visits them.
    order: VecDeque<Arc<str>>,
}

impl RegexCache {
    fn get(&self, pattern: &str) -> Option<Arc<CompiledRegex>> {
        let regex = self.map.get(pattern)?;
        // A store per lookup would make threads fight over the cache line.
        if !regex.used.load(Ordering::Relaxed) {
            regex.used.store(true, Ordering::Relaxed);
        }
        Some(Arc::clone(regex))
    }

    fn insert(&mut self, pattern: &str, regex: CompiledRegex) -> Arc<CompiledRegex> {
        // Another thread may have compiled it meanwhile.
        if let Some(existing) = self.get(pattern) {
            return existing;
        }
        while self.map.len() >= REGEX_CACHE_LIMIT
            && let Some(oldest) = self.order.pop_front()
        {
            let used = self
                .map
                .get(&oldest)
                .is_some_and(|regex| regex.used.swap(false, Ordering::Relaxed));
            if used {
                self.order.push_back(oldest);
            } else {
                self.map.remove(&oldest);
            }
        }
        let pattern: Arc<str> = pattern.into();
        let regex = Arc::new(regex);
        self.order.push_back(Arc::clone(&pattern));
        self.map.insert(pattern, Arc::clone(&regex));
        regex
    }

    fn drop_idle_scratch(&self) {
        for regex in self.map.values() {
            regex.idle.lock().clear();
        }
    }
}

// parking_lot locks so a panic in a regex consumer can't poison the global
// cache and force every subsequent call to fail.
static REGEX_CACHE: LazyLock<RwLock<RegexCache>> = LazyLock::new(RwLock::default);

/// Compile (or fetch from cache) a regex with the configured pattern-length
/// and per-regex compile-memory budgets enforced. Returns a Hot-friendly
/// `Val` error so callers can wrap it directly into `HotResult::Err`.
fn compile_user_regex(op: &str, pattern: &str) -> Result<Arc<CompiledRegex>, Val> {
    limits::check_regex_pattern(op, pattern.len())?;

    if let Some(regex) = REGEX_CACHE.read().get(pattern) {
        return Ok(regex);
    }

    let compiled = CompiledRegex::new(pattern)
        .map_err(|e| Val::from(format!("{}: invalid regex pattern: {}", op, e)))?;
    Ok(REGEX_CACHE.write().insert(pattern, compiled))
}

/// `start`/`end` byte offsets fit in `i64` for any string we'll actually see
/// (input is gated to `HOT_MAX_REGEX_INPUT_BYTES` ≪ `i64::MAX`), but we use
/// `try_from` rather than `as i64` so this can't silently wrap if a future
/// caller skips the input gate.
fn pos(n: usize) -> Val {
    Val::Int(i64::try_from(n).unwrap_or(i64::MAX))
}

/// A match's `start` and `end` as character positions, the unit `slice` and
/// `length` use: `slice(s, m.start, m.end)` is the match. `regex` reports byte
/// offsets. `from` continues a count from an earlier (byte, char) position,
/// so a scan over many matches stays linear.
fn char_span(val: &str, m: &Match, from: (usize, usize)) -> (usize, usize) {
    let (byte, chars) = from;
    let start = chars + val[byte..m.start()].chars().count();
    (start, start + val[m.range()].chars().count())
}

/// Test if a pattern matches a string (returns boolean)
pub fn is_match(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::regex/is-match", args, 2);

    match (&args[0], &args[1]) {
        (Val::Str(val), Val::Str(pat)) => {
            if let Err(e) = limits::check_regex_input("is-match", val.len()) {
                return HotResult::Err(e);
            }
            let re = match compile_user_regex("is-match", pat) {
                Ok(re) => re,
                Err(e) => return HotResult::Err(e),
            };
            HotResult::Ok(Val::Bool(re.is_match(val)))
        }
        (Val::Str(_), _) => HotResult::Err(Val::from("is-match pattern must be a string")),
        _ => HotResult::Err(Val::from("is-match value must be a string")),
    }
}

/// Find the first match of a pattern in a string (returns the match text or null)
/// Note: Rust function is regex_match since `match` is a reserved keyword
pub fn regex_match(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::regex/match", args, 2);

    match (&args[0], &args[1]) {
        (Val::Str(val), Val::Str(pat)) => {
            if let Err(e) = limits::check_regex_input("match", val.len()) {
                return HotResult::Err(e);
            }
            let re = match compile_user_regex("match", pat) {
                Ok(re) => re,
                Err(e) => return HotResult::Err(e),
            };
            match re.find(val) {
                Some(m) => HotResult::Ok(Val::from(&val[m.range()])),
                None => HotResult::Ok(Val::Null),
            }
        }
        (Val::Str(_), _) => HotResult::Err(Val::from("match pattern must be a string")),
        _ => HotResult::Err(Val::from("match value must be a string")),
    }
}

/// Find the first match with position information
pub fn find(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::regex/find", args, 2);

    match (&args[0], &args[1]) {
        (Val::Str(val), Val::Str(pat)) => {
            if let Err(e) = limits::check_regex_input("find", val.len()) {
                return HotResult::Err(e);
            }
            let re = match compile_user_regex("find", pat) {
                Ok(re) => re,
                Err(e) => return HotResult::Err(e),
            };
            match re.find(val) {
                Some(m) => {
                    let mut map = ValIndexMap::default();
                    map.insert(Val::from("match"), Val::from(&val[m.range()]));
                    let (start, end) = char_span(val, &m, (0, 0));
                    map.insert(Val::from("start"), pos(start));
                    map.insert(Val::from("end"), pos(end));
                    HotResult::Ok(Val::map(map))
                }
                None => HotResult::Ok(Val::Null),
            }
        }
        (Val::Str(_), _) => HotResult::Err(Val::from("find pattern must be a string")),
        _ => HotResult::Err(Val::from("find value must be a string")),
    }
}

/// Find all matches with position information
pub fn find_all(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::regex/find-all", args, 2);

    match (&args[0], &args[1]) {
        (Val::Str(val), Val::Str(pat)) => {
            if let Err(e) = limits::check_regex_input("find-all", val.len()) {
                return HotResult::Err(e);
            }
            let re = match compile_user_regex("find-all", pat) {
                Ok(re) => re,
                Err(e) => return HotResult::Err(e),
            };
            // Collect with a soft cap so a tiny pattern over a huge haystack
            // can't produce a result Vec larger than the configured collection
            // size. We fail fast as soon as we'd exceed it.
            let max_matches = limits::max_collection_size();
            let mut matches: Vec<Val> = Vec::new();
            let mut scanned = (0, 0);
            let searched = re.for_each_match(val, |m| {
                if matches.len() >= max_matches {
                    return Err(Val::from(format!(
                        "find-all: too many matches (limit {}). Raise HOT_MAX_COLLECTION_SIZE.",
                        max_matches
                    )));
                }
                let mut map = ValIndexMap::default();
                map.insert(Val::from("match"), Val::from(&val[m.range()]));
                let (start, end) = char_span(val, &m, scanned);
                scanned = (m.end(), end);
                map.insert(Val::from("start"), pos(start));
                map.insert(Val::from("end"), pos(end));
                matches.push(Val::map(map));
                Ok(())
            });
            match searched {
                Ok(()) => HotResult::Ok(Val::vec(matches)),
                Err(e) => HotResult::Err(e),
            }
        }
        (Val::Str(_), _) => HotResult::Err(Val::from("find-all pattern must be a string")),
        _ => HotResult::Err(Val::from("find-all value must be a string")),
    }
}

/// Replace the first match of a pattern in a string
pub fn replace(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::regex/replace", args, 3);

    match (&args[0], &args[1], &args[2]) {
        (Val::Str(val), Val::Str(pat), Val::Str(rep)) => {
            if let Err(e) = limits::check_regex_input("replace", val.len()) {
                return HotResult::Err(e);
            }
            let re = match compile_user_regex("replace", pat) {
                Ok(re) => re,
                Err(e) => return HotResult::Err(e),
            };
            let out = match bounded_regex_replace("replace", &re, val, rep, Some(1)) {
                Ok(out) => out,
                Err(e) => return HotResult::Err(e),
            };
            HotResult::Ok(Val::from(out))
        }
        (Val::Str(_), Val::Str(_), _) => {
            HotResult::Err(Val::from("replace replacement must be a string"))
        }
        (Val::Str(_), _, _) => HotResult::Err(Val::from("replace pattern must be a string")),
        _ => HotResult::Err(Val::from("replace value must be a string")),
    }
}

/// Replace matches of `re` in `haystack` incrementally, checking
/// `limits::check_string_bytes` as each match expands so pathological
/// replacements cannot allocate unbounded memory before the limit fires.
fn bounded_regex_replace(
    op: &str,
    re: &CompiledRegex,
    haystack: &str,
    replacement: &str,
    limit: Option<usize>,
) -> Result<String, Val> {
    let mut out = String::new();
    let mut last_end = 0usize;
    let mut expanded = String::new();
    let mut count = 0;
    re.for_each_captures(haystack, |m, caps| {
        if limit.is_some_and(|max| count >= max) {
            return Ok(false);
        }
        count += 1;
        let literal_len = m.start() - last_end;
        expanded.clear();
        caps.interpolate_string_into(haystack, replacement, &mut expanded);
        let next_len = out
            .len()
            .saturating_add(literal_len)
            .saturating_add(expanded.len());
        limits::check_string_bytes(op, next_len)?;
        out.push_str(&haystack[last_end..m.start()]);
        out.push_str(&expanded);
        last_end = m.end();
        Ok(true)
    })?;
    let tail_len = haystack.len() - last_end;
    limits::check_string_bytes(op, out.len().saturating_add(tail_len))?;
    out.push_str(&haystack[last_end..]);
    Ok(out)
}

/// Replace all matches of a pattern in a string
pub fn replace_all(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::regex/replace-all", args, 3);

    match (&args[0], &args[1], &args[2]) {
        (Val::Str(val), Val::Str(pat), Val::Str(rep)) => {
            if let Err(e) = limits::check_regex_input("replace-all", val.len()) {
                return HotResult::Err(e);
            }
            let re = match compile_user_regex("replace-all", pat) {
                Ok(re) => re,
                Err(e) => return HotResult::Err(e),
            };
            // Bound output incrementally so a large replacement over many matches
            // fails before allocating unbounded heap memory.
            match bounded_regex_replace("replace-all", &re, val, rep, None) {
                Ok(out) => HotResult::Ok(Val::from(out)),
                Err(e) => HotResult::Err(e),
            }
        }
        (Val::Str(_), Val::Str(_), _) => HotResult::Err(Val::from(
            "replace-all replacement must be a string".to_string(),
        )),
        (Val::Str(_), _, _) => HotResult::Err(Val::from("replace-all pattern must be a string")),
        _ => HotResult::Err(Val::from("replace-all value must be a string")),
    }
}

/// Split a string by a regex pattern
pub fn split(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::regex/split", args, 2);

    match (&args[0], &args[1]) {
        (Val::Str(val), Val::Str(pat)) => {
            if let Err(e) = limits::check_regex_input("split", val.len()) {
                return HotResult::Err(e);
            }
            let re = match compile_user_regex("split", pat) {
                Ok(re) => re,
                Err(e) => return HotResult::Err(e),
            };
            let max_parts = limits::max_collection_size();
            let mut parts: Vec<Val> = Vec::new();
            let mut add = |part: &str| {
                if parts.len() >= max_parts {
                    return Err(Val::from(format!(
                        "split: too many parts (limit {}). Raise HOT_MAX_COLLECTION_SIZE.",
                        max_parts
                    )));
                }
                parts.push(Val::from(part));
                Ok(())
            };
            let mut last_end = 0;
            let searched = re
                .for_each_match(val, |m| {
                    add(&val[last_end..m.start()])?;
                    last_end = m.end();
                    Ok(())
                })
                .and_then(|()| add(&val[last_end..]));
            match searched {
                Ok(()) => HotResult::Ok(Val::vec(parts)),
                Err(e) => HotResult::Err(e),
            }
        }
        (Val::Str(_), _) => HotResult::Err(Val::from("split pattern must be a string")),
        _ => HotResult::Err(Val::from("split value must be a string")),
    }
}

/// A match as `{match, groups}`; a group that took no part is null.
fn captures_val(val: &str, caps: &Captures) -> Val {
    let group = |span: Option<regex_automata::Span>| match span {
        Some(span) => Val::from(&val[span.range()]),
        None => Val::Null,
    };
    let mut map = ValIndexMap::default();
    map.insert(Val::from("match"), group(caps.get_group(0)));
    let groups = caps.iter().skip(1).map(group).collect();
    map.insert(Val::from("groups"), Val::vec(groups));
    Val::map(map)
}

/// Capture the first match with capture groups
pub fn capture(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::regex/capture", args, 2);

    match (&args[0], &args[1]) {
        (Val::Str(val), Val::Str(pat)) => {
            if let Err(e) = limits::check_regex_input("capture", val.len()) {
                return HotResult::Err(e);
            }
            let re = match compile_user_regex("capture", pat) {
                Ok(re) => re,
                Err(e) => return HotResult::Err(e),
            };
            match re.captures(val) {
                Some(caps) => HotResult::Ok(captures_val(val, &caps)),
                None => HotResult::Ok(Val::Null),
            }
        }
        (Val::Str(_), _) => HotResult::Err(Val::from("capture pattern must be a string")),
        _ => HotResult::Err(Val::from("capture value must be a string")),
    }
}

/// Capture all matches with capture groups
pub fn capture_all(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::regex/capture-all", args, 2);

    match (&args[0], &args[1]) {
        (Val::Str(val), Val::Str(pat)) => {
            if let Err(e) = limits::check_regex_input("capture-all", val.len()) {
                return HotResult::Err(e);
            }
            let re = match compile_user_regex("capture-all", pat) {
                Ok(re) => re,
                Err(e) => return HotResult::Err(e),
            };
            let max_matches = limits::max_collection_size();
            let mut matches: Vec<Val> = Vec::new();
            let searched = re.for_each_captures(val, |_, caps| {
                if matches.len() >= max_matches {
                    return Err(Val::from(format!(
                        "capture-all: too many matches (limit {}). Raise HOT_MAX_COLLECTION_SIZE.",
                        max_matches
                    )));
                }
                matches.push(captures_val(val, caps));
                Ok(true)
            });
            match searched {
                Ok(()) => HotResult::Ok(Val::vec(matches)),
                Err(e) => HotResult::Err(e),
            }
        }
        (Val::Str(_), _) => HotResult::Err(Val::from("capture-all pattern must be a string")),
        _ => HotResult::Err(Val::from("capture-all value must be a string")),
    }
}

/// Escape special regex characters in a string
pub fn escape(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::regex/escape", args, 1);

    match &args[0] {
        Val::Str(s) => HotResult::Ok(Val::from(regex::escape(s))),
        _ => HotResult::Err(Val::from("escape requires a string input")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::val;

    #[test]
    fn replace_and_replace_all_preserve_capture_expansion() {
        let out = replace(&[
            Val::from("foo-123 foo-456"),
            Val::from(r"foo-(\d+)"),
            Val::from("bar-$1"),
        ])
        .ok()
        .unwrap();
        assert_eq!(out, Val::from("bar-123 foo-456"));

        let all = replace_all(&[
            Val::from("foo-123 foo-456"),
            Val::from(r"foo-(\d+)"),
            Val::from("bar-$1"),
        ])
        .ok()
        .unwrap();
        assert_eq!(all, Val::from("bar-123 bar-456"));
    }

    #[test]
    fn replace_all_enforces_string_limit_incrementally() {
        let chunk = 1024 * 1024;
        let count = (limits::max_string_bytes() / chunk) + 2;
        let rep = "x".repeat(chunk);
        let input = "a".repeat(count);
        let result = replace_all(&[Val::from(input), Val::from("a"), Val::from(rep)]);
        assert!(matches!(result, HotResult::Err(_)));
    }

    /// Every operation gives what the `regex` crate gives, on fresh scratch and
    /// on scratch other texts have used.
    #[test]
    fn operations_match_the_regex_crate() {
        let patterns = [
            "",
            "a",
            "a*",
            "Foo",
            "^$",
            r"\b",
            r"\w+-\d+",
            r"(\w+)-(\d+)",
            r"(?P<key>\w+)=(?P<value>\w*)?",
            r"(a)|(b)|(é)",
            r"[^a-z0-9]+",
            r"\s+",
            r"(?i)foo|BAR",
            r"(?m)^.*$",
            r"^[^@\s]+@[^@\s]+\.[^@\s]+$",
            r"\p{Han}",
            r"(a|b)*a(a|b){4}",
            r"a\z",
        ];
        let texts = [
            "",
            "a",
            "aaa",
            "key-42 other-7",
            "Hello  World\tFoo bar",
            "é中文é a-1 中",
            "line one\nline two\n",
            "k=v&empty=&x=é",
            "me@example.com",
            "abbabaabbbab",
            "\u{1F600}a\u{1F600}",
        ];
        let some = |m: Option<&str>| m.map_or(Val::Null, Val::from);
        for pattern in patterns {
            let re = regex::Regex::new(pattern).unwrap();
            let groups = |caps: &regex::Captures| {
                val!({
                    "match": &caps[0],
                    "groups": Val::vec(
                        caps.iter().skip(1).map(|g| some(g.map(|g| g.as_str()))).collect()
                    ),
                })
            };
            let position = |text: &str, m: regex::Match| {
                let chars = |end: usize| text[..end].chars().count() as i64;
                val!({
                    "match": m.as_str(),
                    "start": chars(m.start()),
                    "end": chars(m.end()),
                })
            };
            for text in texts.iter().chain(&texts) {
                let args = [Val::from(*text), Val::from(pattern)];
                let context = format!("{pattern:?} on {text:?}");
                assert_eq!(
                    is_match(&args).ok().unwrap(),
                    Val::Bool(re.is_match(text)),
                    "is-match {context}"
                );
                assert_eq!(
                    regex_match(&args).ok().unwrap(),
                    some(re.find(text).map(|m| m.as_str())),
                    "match {context}"
                );
                assert_eq!(
                    find(&args).ok().unwrap(),
                    re.find(text).map_or(Val::Null, |m| position(text, m)),
                    "find {context}"
                );
                assert_eq!(
                    find_all(&args).ok().unwrap(),
                    Val::vec(re.find_iter(text).map(|m| position(text, m)).collect()),
                    "find-all {context}"
                );
                assert_eq!(
                    split(&args).ok().unwrap(),
                    Val::vec(re.split(text).map(Val::from).collect()),
                    "split {context}"
                );
                assert_eq!(
                    capture(&args).ok().unwrap(),
                    re.captures(text).map_or(Val::Null, |caps| groups(&caps)),
                    "capture {context}"
                );
                assert_eq!(
                    capture_all(&args).ok().unwrap(),
                    Val::vec(re.captures_iter(text).map(|caps| groups(&caps)).collect()),
                    "capture-all {context}"
                );
                for replacement in ["", "-", "<$0>", "[$1|${key}]$$"] {
                    let args = [args[0].clone(), args[1].clone(), Val::from(replacement)];
                    assert_eq!(
                        replace(&args).ok().unwrap(),
                        Val::from(re.replace(text, replacement).into_owned()),
                        "replace {replacement:?} {context}"
                    );
                    assert_eq!(
                        replace_all(&args).ok().unwrap(),
                        Val::from(re.replace_all(text, replacement).into_owned()),
                        "replace-all {replacement:?} {context}"
                    );
                }
            }
        }
    }

    #[test]
    fn compile_errors_match_the_regex_crate() {
        for pattern in ["(", "a{2,1}", r"\p{Nope}", r"(?<n>a)(?<n>b)", r"\w{4000}"] {
            let limit = limits::max_regex_compile_bytes();
            let expected = regex::RegexBuilder::new(pattern)
                .size_limit(limit)
                .dfa_size_limit(limit)
                .build()
                .expect_err(pattern)
                .to_string();
            assert_eq!(
                is_match(&[Val::from("a"), Val::from(pattern)])
                    .err()
                    .unwrap(),
                Val::from(format!("is-match: invalid regex pattern: {expected}"))
            );
        }
    }

    #[test]
    fn searches_reuse_one_scratch() {
        let regex = CompiledRegex::new(r"(\w+)-(\d+)").unwrap();
        let idle = || -> Vec<*const Scratch> {
            let idle = regex.idle.lock();
            idle.iter().map(|scratch| &raw const **scratch).collect()
        };
        assert!(regex.is_match("key-1"));
        let first = idle();
        assert_eq!(first.len(), 1);
        for i in 0..100 {
            // Long texts too: those copy the scratch in place.
            let text = format!("{}key-{i}", " ".repeat(i * 100));
            assert!(regex.is_match(&text));
            assert!(regex.find(&text).is_some());
            assert!(regex.captures(&text).is_some());
            let mut matches = 0;
            let searched = regex.for_each_match(&text, |_| {
                matches += 1;
                Ok(())
            });
            assert_eq!((searched, matches), (Ok(()), 1));
            assert_eq!(idle(), first);
        }
    }

    #[test]
    fn scratch_that_outgrew_the_limit_is_dropped() {
        let regex = CompiledRegex::new(r"(a|b)*a(a|b){20}").unwrap();
        assert!(!regex.is_match("bbbb"));
        assert_eq!(regex.idle.lock().len(), 1);

        // Nearly every window of 21 letters is a DFA state of its own.
        let mut seed = 1u32;
        let text: String = (0..60_000)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                if seed >> 31 == 0 { 'a' } else { 'b' }
            })
            .collect();
        assert!(regex.find(&text).is_some());
        assert!(regex.idle.lock().is_empty());
        assert!(!regex.is_match("bbbb"));
    }

    #[test]
    fn large_scratch_is_not_copied_after_a_long_text() {
        let regex = CompiledRegex::new(r"^[\w.]{1,64}@[\w.]{1,64}").unwrap();
        let short = "me@example.com ";
        let long = short.repeat(LONG_TEXT_BYTES / short.len() + 1);
        for _ in 0..2 {
            assert!(regex.is_match(short));
            assert_eq!(regex.idle.lock().len(), 1);
            assert!(regex.is_match(&long));
            assert!(regex.idle.lock().is_empty());
        }
    }

    #[test]
    fn eviction_keeps_the_patterns_in_use() {
        let mut cache = RegexCache::default();
        let insert = |cache: &mut RegexCache, pattern: &str| {
            cache.insert(pattern, CompiledRegex::new(pattern).unwrap());
        };
        for i in 0..REGEX_CACHE_LIMIT {
            insert(&mut cache, &format!("p{i}"));
        }
        for i in 0..(2 * REGEX_CACHE_LIMIT) {
            assert!(cache.get("p0").is_some(), "after {i} more patterns");
            insert(&mut cache, &format!("q{i}"));
            assert_eq!(cache.map.len(), REGEX_CACHE_LIMIT);
            assert_eq!(cache.order.len(), REGEX_CACHE_LIMIT);
        }
        assert!(cache.get("p1").is_none());

        let last = format!("q{}", 2 * REGEX_CACHE_LIMIT - 1);
        let cached = cache.get(&last).unwrap();
        let again = cache.insert(&last, CompiledRegex::new(&last).unwrap());
        assert!(Arc::ptr_eq(&cached, &again));
        assert_eq!(cache.order.len(), REGEX_CACHE_LIMIT);
    }

    #[test]
    fn threads_share_patterns() {
        std::thread::scope(|scope| {
            for thread in 0..8 {
                scope.spawn(move || {
                    for i in 0..300 {
                        // More patterns than fit, so threads evict each other's.
                        let number = (i + thread * 75) % 600;
                        let pattern = format!(r"^(\w+)-{number}$");
                        let text = format!("é{thread}-{number}");
                        let found = capture(&[Val::from(text.as_str()), Val::from(pattern)]);
                        assert_eq!(
                            found.ok().unwrap(),
                            val!({"match": text, "groups": [format!("é{thread}")]})
                        );
                    }
                });
            }
        });
        let cache = REGEX_CACHE.read();
        assert!(cache.map.len() <= REGEX_CACHE_LIMIT);
        assert_eq!(cache.map.len(), cache.order.len());
    }

    #[test]
    fn kept_scratch_stays_within_the_budget() {
        // More than 1.2 MB of scratch each: over the budget if all were kept.
        for i in 0..70 {
            let pattern = format!(r"^\w{{3,50}}-budget-{i}$");
            let matched = is_match(&[Val::from(format!("key-budget-{i}")), Val::from(pattern)]);
            assert_eq!(matched.ok().unwrap(), Val::Bool(true));
        }
        let cache = REGEX_CACHE.read();
        let kept: usize = (cache.map.values())
            .map(|regex| regex.idle.lock().iter().map(|s| s.bytes()).sum::<usize>())
            .sum();
        // Slack for what tests on other threads were just putting back.
        assert!(kept <= MAX_TOTAL_SCRATCH_BYTES + 2 * MAX_KEPT_SCRATCH_BYTES);
    }
}
