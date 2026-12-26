//! Keeping credentials out of what Hot records about a run.
//!
//! Records (call args, return values, errors and flows, run results and
//! failures, stream payloads, console output) pass through two independent
//! filters before they are stored or sent:
//!
//! - **Registered secrets** ([`SecretValues`]): values a run marked as secret,
//!   wherever they appear inside a string, raw or encoded. Values shorter than
//!   [`MIN_SUBSTRING_LEN`] match only a whole value.
//! - **Credential fields** ([`is_credential_field`]): fields named like
//!   credentials, whether or not anything marked their values, in maps and in
//!   JSON, form-encoded or `name: value` text inside strings.
//!
//! Both also look inside Bytes, and inside bytes rendered as decimal numbers,
//! which is how a failure's message shows them (`Bytes([83, 69, ...])`).
//!
//! The first is why registered values are held in the clear: matching a
//! substring needs the bytes. They are the values the run already holds in its
//! context, in the same process, for no longer than its records are pending.
//! [`SecretValues`] never serializes, so they don't reach a queue message, and
//! never prints them.

use crate::val::Val;
use crate::val::ValIndexMap;
use aho_corasick::AhoCorasick;
use base64::Engine as _;
use once_cell::sync::Lazy;
use regex::{Captures, Regex};
use std::borrow::Cow;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock, RwLock};

use ahash::AHashSet;

/// What a masked value reads as in a record.
pub const MASK: &str = "<secret>";

/// Shorter secrets match only a whole value: inside other text, they would
/// match by chance.
pub const MIN_SUBSTRING_LEN: usize = 8;

/// Longer secrets match only a whole value, to bound what the matcher holds.
/// No credential is this long.
const MAX_SUBSTRING_LEN: usize = 64 * 1024;

/// How many keys and results of natives a run matches inside other text. HMACs
/// can run in a loop: past this, the rest match as whole values, as themselves
/// or in a common encoding, so that what matching holds stays small.
const MAX_MINTED_SUBSTRINGS: usize = 64;

/// The hash of `value`, as recorded in `ExecutionContext::secret_value_hashes`.
pub fn value_hash(value: &Val) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

// ---------------------------------------------------------------------------
// Registered secrets
// ---------------------------------------------------------------------------

/// The secret values a run has registered.
///
/// Every clone of a run's `ExecutionContext` shares one registry, so a record
/// masked at flush time sees what was registered after its event was emitted,
/// and the values go when the last clone does.
#[derive(Clone, Default)]
pub struct SecretValues(Arc<RwLock<Registry>>);

#[derive(Default)]
struct Registry {
    values: AHashSet<Vec<u8>>,
    exact_hashes: AHashSet<u64>,
    minted_substrings: usize,
    /// Bumped by each new value that earlier records could hold, so a record
    /// can tell it was masked before it.
    generation: u64,
    matchers: Option<Arc<Matchers>>,
}

/// What matches the values registered at some moment.
#[derive(Default)]
struct Matchers {
    substrings: Option<SecretMatcher>,
    exact_hashes: AHashSet<u64>,
}

impl std::fmt::Debug for SecretValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let registry = self.0.read().unwrap_or_else(|error| error.into_inner());
        write!(f, "SecretValues({} values)", registry.values.len())
    }
}

// Contexts compare by what identifies a run; the registry isn't part of that.
impl PartialEq for SecretValues {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl SecretValues {
    /// Mask `value` and every leaf in it, as whole values and inside strings.
    pub fn register(&self, value: &Val) {
        let mut new_values = Vec::new();
        collect_values(value, &mut new_values);
        self.add(value, new_values);
    }

    /// Mask `value` and every leaf in it where it is the whole value only.
    pub fn register_exact(&self, value: &Val) {
        self.add(value, Vec::new());
    }

    /// Mask a credential a native has just made, like a signature. No earlier
    /// record can hold it, so nothing already written needs masking again.
    pub fn register_minted(&self, value: &Val) {
        // Empty Bytes are "" in every encoding.
        if !holds_credential(value) {
            return;
        }
        let mut forms = vec![value.clone()];
        if let Val::Bytes(bytes) = value {
            forms.push(Val::from(hex::encode(bytes.as_slice())));
        }
        let mut new_hashes = AHashSet::new();
        crate::lang::hot::ctx::hash_secret_value_recursive(value, &mut new_hashes);
        if let Val::Bytes(bytes) = value {
            let bytes = bytes.as_slice();
            new_hashes.insert(value_hash(&Val::from(hex::encode(bytes))));
            for encoded in [
                base64::engine::general_purpose::STANDARD.encode(bytes),
                base64::engine::general_purpose::STANDARD_NO_PAD.encode(bytes),
                base64::engine::general_purpose::URL_SAFE.encode(bytes),
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes),
            ] {
                new_hashes.insert(value_hash(&Val::from(encoded)));
            }
        }
        let mut new_values = Vec::new();
        for form in &forms {
            collect_values(form, &mut new_values);
        }
        let mut registry = self.0.write().unwrap_or_else(|error| error.into_inner());
        if registry.minted_substrings < MAX_MINTED_SUBSTRINGS {
            registry.minted_substrings += 1;
            registry.values.extend(new_values);
        }
        registry.exact_hashes.extend(new_hashes);
        registry.matchers = None;
    }

    /// Mask a key a native was given. One that a native made is known already,
    /// as chained HMACs are: only a new one could be in earlier records.
    pub fn register_key(&self, key: &Val) {
        let (known, over_limit) = {
            let registry = self.0.read().unwrap_or_else(|error| error.into_inner());
            (
                registry.exact_hashes.contains(&value_hash(key)),
                registry.minted_substrings >= MAX_MINTED_SUBSTRINGS,
            )
        };
        if known {
            return;
        }
        if over_limit {
            self.register_exact(key);
        } else {
            self.0
                .write()
                .unwrap_or_else(|error| error.into_inner())
                .minted_substrings += 1;
            self.register(key);
        }
    }

    fn add(&self, value: &Val, new_values: Vec<Vec<u8>>) {
        let mut new_hashes = AHashSet::new();
        crate::lang::hot::ctx::hash_secret_value_recursive(value, &mut new_hashes);
        let mut registry = self.0.write().unwrap_or_else(|error| error.into_inner());
        let before = registry.values.len() + registry.exact_hashes.len();
        registry.values.extend(new_values);
        registry.exact_hashes.extend(new_hashes);
        if registry.values.len() + registry.exact_hashes.len() != before {
            registry.generation += 1;
            registry.matchers = None;
        }
    }

    /// Register what in `value` has a hash in `hashes`, for values that only
    /// their hash identifies as secret when they get here.
    pub fn register_hashed(&self, value: &Val, hashes: &AHashSet<u64>) {
        if hashes.contains(&value_hash(value)) {
            self.register(value);
            return;
        }
        match value {
            Val::Map(map) => {
                for (_key, child) in map.iter() {
                    self.register_hashed(child, hashes);
                }
            }
            Val::Vec(items) => {
                for child in items.iter() {
                    self.register_hashed(child, hashes);
                }
            }
            _ => {}
        }
    }

    /// Changes when a new value is registered that earlier records could hold.
    pub fn generation(&self) -> u64 {
        self.0
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .generation
    }

    /// The matchers for the values registered so far.
    fn matchers(&self) -> Arc<Matchers> {
        {
            let registry = self.0.read().unwrap_or_else(|error| error.into_inner());
            if let Some(matchers) = &registry.matchers {
                return Arc::clone(matchers);
            }
        }
        let mut registry = self.0.write().unwrap_or_else(|error| error.into_inner());
        if registry.matchers.is_none() {
            registry.matchers = Some(Arc::new(Matchers {
                substrings: SecretMatcher::new(&registry.values),
                exact_hashes: registry.exact_hashes.clone(),
            }));
        }
        registry.matchers.clone().expect("matchers were just built")
    }
}

/// Add what `value` contributes to matching: each string long enough to match
/// by chance rarely, and what that string is known to wrap.
fn collect_values(value: &Val, out: &mut Vec<Vec<u8>>) {
    match value {
        Val::Map(map) => {
            for (_key, child) in map.iter() {
                collect_values(child, out);
            }
        }
        Val::Vec(items) => {
            for child in items.iter() {
                collect_values(child, out);
            }
        }
        Val::Str(text) => collect_text(text, out),
        Val::Bytes(bytes) => push_value(bytes, out),
        Val::Int(number) => collect_text(&number.to_string(), out),
        Val::Dec(number) => collect_text(&number.to_string(), out),
        _ => {}
    }
}

fn collect_text(text: &str, out: &mut Vec<Vec<u8>>) {
    let trimmed = text.trim();
    push_value(text.as_bytes(), out);
    push_value(trimmed.as_bytes(), out);
    // A whole `Authorization` value: code that reads it uses the token alone.
    if let Some((scheme, credential)) = trimmed.split_once(char::is_whitespace)
        && ["bearer", "basic", "token"]
            .iter()
            .any(|known| scheme.eq_ignore_ascii_case(known))
    {
        push_value(credential.trim().as_bytes(), out);
    }
    // A credential file read into a string, like a service account's JSON:
    // code that parses it uses its fields alone.
    if trimmed.starts_with('{')
        && let Ok(parsed) = serde_json::from_str::<Val>(trimmed)
    {
        collect_values(&parsed, out);
    }
}

fn push_value(value: &[u8], out: &mut Vec<Vec<u8>>) {
    if (MIN_SUBSTRING_LEN..=MAX_SUBSTRING_LEN).contains(&value.len())
        && value.iter().any(|byte| !byte.is_ascii_whitespace())
    {
        out.push(value.to_vec());
    }
}

/// Finds registered values, raw and encoded, in a single pass over a string.
struct SecretMatcher {
    automaton: AhoCorasick,
    /// By pattern: whether it is a piece of a base64 run, whose whole run the
    /// mask replaces, because the rest of the run encodes what surrounds the
    /// secret in the same value (`user:` in `Basic base64(user:secret)`).
    within_base64: Vec<bool>,
}

impl SecretMatcher {
    fn new(values: &AHashSet<Vec<u8>>) -> Option<Self> {
        if values.is_empty() {
            return None;
        }
        let mut raw: AHashSet<Vec<u8>> = AHashSet::new();
        let mut encoded: AHashSet<Vec<u8>> = AHashSet::new();
        for value in values {
            raw.insert(value.clone());
            for variant in text_encodings(value) {
                raw.insert(variant.into_bytes());
            }
            for variant in base64_fragments(value) {
                encoded.insert(variant.into_bytes());
            }
        }
        let encoded: Vec<Vec<u8>> = encoded.into_iter().filter(|p| !raw.contains(p)).collect();
        let mut within_base64 = vec![false; raw.len()];
        within_base64.extend(std::iter::repeat_n(true, encoded.len()));
        let patterns: Vec<Vec<u8>> = raw.into_iter().chain(encoded).collect();
        match AhoCorasick::new(&patterns) {
            Ok(automaton) => Some(Self {
                automaton,
                within_base64,
            }),
            Err(error) => {
                // Never expected: nothing above approaches the automaton's
                // size limits. Field redaction and exact matches still apply.
                tracing::error!("secret matcher failed to build: {}", error);
                None
            }
        }
    }

    /// The byte ranges of `text` to mask, in order and not overlapping.
    fn ranges(&self, text: &[u8]) -> Vec<(usize, usize)> {
        if !self.automaton.is_match(text) {
            return Vec::new();
        }
        let mut ranges: Vec<(usize, usize)> = self
            .automaton
            .find_overlapping_iter(text)
            .map(|found| {
                let (mut start, mut end) = (found.start(), found.end());
                if self.within_base64[found.pattern().as_usize()] {
                    while start > 0 && is_base64_byte(text[start - 1]) {
                        start -= 1;
                    }
                    while end < text.len() && is_base64_byte(text[end]) {
                        end += 1;
                    }
                }
                (start, end)
            })
            .collect();
        ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
        for (start, end) in ranges {
            match merged.last_mut() {
                Some(last) if start <= last.1 => last.1 = last.1.max(end),
                _ => merged.push((start, end)),
            }
        }
        merged
    }

    fn mask<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let ranges = self.ranges(text.as_bytes());
        if ranges.is_empty() {
            return Cow::Borrowed(text);
        }
        let bytes = text.as_bytes();
        let mut masked = Vec::with_capacity(text.len());
        let mut position = 0;
        for (start, end) in ranges {
            masked.extend_from_slice(&bytes[position..start]);
            masked.extend_from_slice(MASK.as_bytes());
            position = end;
        }
        masked.extend_from_slice(&bytes[position..]);
        // A registered value that isn't UTF-8 may match inside a character.
        Cow::Owned(String::from_utf8_lossy(&masked).into_owned())
    }
}

fn is_base64_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'-' | b'_' | b'=')
}

/// How many times over JSON text in a JSON string may escape a value: a record
/// holds text that holds JSON whose strings hold JSON again, as a message
/// queued inside another's body does.
const JSON_ESCAPE_LEVELS: usize = 4;

/// `value` as URL or form encoding, a JSON string or a quoted CSV cell would
/// carry it, where that differs from `value`.
fn text_encodings(value: &[u8]) -> Vec<String> {
    let mut variants = vec![
        percent_encoding::percent_encode(value, COMPONENT).to_string(),
        form_urlencoded::byte_serialize(value).collect(),
    ];
    if let Ok(text) = std::str::from_utf8(value) {
        let mut escaped = text.to_string();
        for _ in 0..JSON_ESCAPE_LEVELS {
            let Ok(quoted) = serde_json::to_string(&escaped) else {
                break;
            };
            let again = &quoted[1..quoted.len() - 1];
            // Most values hold nothing that JSON escapes.
            if again == escaped {
                break;
            }
            escaped = again.to_string();
            variants.push(escaped.clone());
        }
        variants.push(text.replace('"', "\"\""));
        variants.push(text.replace('\'', "''"));
    }
    variants
}

const COMPONENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// What base64 of any text containing `value` must contain, for each of the
/// three alignments `value` can start at within that text, in both alphabets.
///
/// This is how `Basic base64(user:secret)` is found without knowing `user`.
fn base64_fragments(value: &[u8]) -> Vec<String> {
    let mut fragments = Vec::with_capacity(6);
    for offset in 0..3usize {
        let mut aligned = vec![0u8; offset];
        aligned.extend_from_slice(value);
        let standard = base64::engine::general_purpose::STANDARD_NO_PAD.encode(&aligned);
        // Characters that also encode bits of what precedes or follows.
        let leading = [0, 2, 3][offset];
        let trailing = usize::from(!aligned.len().is_multiple_of(3));
        let stable = &standard[leading..standard.len() - trailing];
        fragments.push(stable.to_string());
        fragments.push(stable.replace('+', "-").replace('/', "_"));
    }
    fragments
}

// ---------------------------------------------------------------------------
// Credential fields
// ---------------------------------------------------------------------------

/// The ends of field names that hold credentials, as lowercase words. A name
/// matches if its last words are one of these: `stripe_api_key`, `X-Api-Key`
/// and `apiKey` all end in `api key`, and `password` matches `db_password` but
/// not `password_hint`.
///
/// Aimed at credentials. A bare `token` is left out on purpose: it names
/// `next_page_token`-style cursors and token counts in API traces far more
/// often than a credential, and a real one is masked if it is registered. So
/// are bare `key` and `code`, for the same reason. `session_id` is left out as
/// trace data that identifies a session without granting it.
pub const CREDENTIAL_FIELDS: &[&[&str]] = &[
    // HTTP headers
    &["authorization"],
    &["cookie"],
    // Named secrets
    &["password"],
    &["passwd"],
    &["passphrase"],
    &["secret"],
    &["credential"],
    &["credentials"],
    // API keys
    &["apikey"],
    &["api", "key"],
    &["api", "secret"],
    &["api", "token"],
    &["access", "key"],
    &["secret", "key"],
    &["private", "key"],
    &["signing", "key"],
    &["encryption", "key"],
    // Tokens
    &["access", "token"],
    &["refresh", "token"],
    &["id", "token"],
    &["auth", "token"],
    &["bearer", "token"],
    &["session", "token"],
    &["security", "token"],
    &["private", "token"],
    &["vault", "token"],
    &["csrf", "token"],
    &["xsrf", "token"],
    // OAuth
    &["client", "assertion"],
    &["code", "verifier"],
];

/// Whether a field called `name` holds a credential, in any case or
/// separator style. See [`CREDENTIAL_FIELDS`].
pub fn is_credential_field(name: &str) -> bool {
    // Most names can't match; don't split them to find out.
    if !field_candidates().is_match(name) {
        return false;
    }
    let words = field_words(name);
    CREDENTIAL_FIELDS.iter().any(|field| {
        words.len() >= field.len()
            && words[words.len() - field.len()..]
                .iter()
                .zip(field.iter())
                .all(|(word, part)| word == part)
    })
}

/// Lowercase words of a field name: `X-Api-Key`, `x_api_key`, `x.api.key` and
/// `xApiKey` are all `x api key`.
fn field_words(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut previous_lower = false;
    for character in name.chars() {
        if !character.is_alphanumeric() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            previous_lower = false;
            continue;
        }
        if character.is_uppercase() && previous_lower {
            words.push(std::mem::take(&mut word));
        }
        previous_lower = character.is_lowercase();
        word.extend(character.to_lowercase());
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// Whether `value` can hold a credential, in a field named like one or marked
/// as secret. `null`, `true` and empty values say a credential isn't there;
/// they don't hold one.
pub(crate) fn holds_credential(value: &Val) -> bool {
    match value {
        Val::Null | Val::Bool(_) => false,
        Val::Str(text) => !text.is_empty(),
        Val::Bytes(bytes) => !bytes.is_empty(),
        Val::Vec(items) => !items.is_empty(),
        Val::Map(map) => !map.is_empty(),
        _ => true,
    }
}

/// Finds text that may name a credential field, in any separator style, to
/// keep the costlier checks off strings that can't.
fn field_candidates() -> &'static AhoCorasick {
    static CANDIDATES: Lazy<AhoCorasick> = Lazy::new(|| {
        let mut patterns: Vec<String> = Vec::new();
        for field in CREDENTIAL_FIELDS {
            patterns.push(field.concat());
            if field.len() > 1 {
                for separator in ["_", "-", "."] {
                    patterns.push(field.join(separator));
                }
            }
        }
        AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .build(patterns)
            .expect("credential field names are a valid pattern set")
    });
    &CANDIDATES
}

/// A credential field in text: JSON that didn't parse (a stream's lines, a
/// JSON body after a message), `name=value` pairs (a form body, a query
/// string) or `name: value` lines (a header dump).
static TEXT_FIELD: Lazy<Regex> = Lazy::new(|| {
    let names: Vec<String> = CREDENTIAL_FIELDS
        .iter()
        .map(|field| field.join(r"[-_.]?"))
        .collect();
    Regex::new(&format!(
        r#"(?xi)
        (?P<key> \b (?: [a-z0-9]+ [-_.] )* (?: {names} ) \b )
        (?P<close> \\? ["']? )
        (?:
            (?P<colon> \s* : \s* )
            (?:
                (?P<escaped> \\" (?: [^"\\] | \\ [^"] )* \\" )
                | (?P<quoted> " (?: [^"\\] | \\ . )* " )
                | (?P<single> ' [^']* ' )
                | (?P<bare> [^\r\n,}}\]]+ )
            )
            | (?P<equals> \s* = \s* ) (?P<form> [^&\s"'\#]+ )
        )"#,
        names = names.join("|")
    ))
    .expect("credential field pattern is valid")
});

/// A password in a URL's userinfo.
static URL_PASSWORD: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b([a-z][a-z0-9+.-]*://[^/\s:@]*:)[^/\s@]+(@)")
        .expect("URL password pattern is valid")
});

/// Mask credential fields found in JSON, form or `name: value` text.
fn redact_text_fields(text: &str) -> Cow<'_, str> {
    let mut text = Cow::Borrowed(text);
    if text.contains("://")
        && text.contains('@')
        && let Cow::Owned(masked) = URL_PASSWORD.replace_all(&text, format!("${{1}}{MASK}${{2}}"))
    {
        text = Cow::Owned(masked);
    }
    if !field_candidates().is_match(text.as_bytes()) {
        return text;
    }
    let trimmed = text.trim_start();
    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(trimmed)
    {
        return if redact_json_fields(&mut parsed) {
            match serde_json::to_string(&parsed) {
                Ok(json) => Cow::Owned(json),
                // Never expected of a value just parsed. Fail closed.
                Err(_) => Cow::Borrowed(MASK),
            }
        } else {
            text
        };
    }
    match TEXT_FIELD.replace_all(&text, redact_text_field) {
        Cow::Owned(masked) => Cow::Owned(masked),
        Cow::Borrowed(_) => text,
    }
}

fn redact_text_field(captures: &Captures<'_>) -> String {
    let key = &captures["key"];
    let close = &captures["close"];
    if let Some(equals) = captures.name("equals") {
        return format!("{key}{close}{}{MASK}", equals.as_str());
    }
    let colon = &captures["colon"];
    let masked = if captures.name("escaped").is_some() {
        format!("\\\"{MASK}\\\"")
    } else if captures.name("quoted").is_some() {
        format!("\"{MASK}\"")
    } else if captures.name("single").is_some() {
        format!("'{MASK}'")
    } else {
        let bare = captures
            .name("bare")
            .map_or("", |bare| bare.as_str().trim());
        // `...` is where a help message says to put one: `{api-key: ...}`.
        if matches!(bare, "null" | "true" | "false" | "" | "...") {
            return captures[0].to_string();
        }
        MASK.to_string()
    };
    format!("{key}{close}{colon}{masked}")
}

/// Whether `bytes`, read as text, hold a credential field or URL password.
fn bytes_name_a_credential(bytes: &[u8]) -> bool {
    (field_candidates().is_match(bytes) || bytes.windows(3).any(|window| window == b"://"))
        && matches!(
            redact_text_fields(&String::from_utf8_lossy(bytes)),
            Cow::Owned(_)
        )
}

/// Eight or more comma-separated numbers from 0 to 255: bytes rendered as text,
/// by `Val`'s `Display` or `Debug`, or as a JSON array. Fewer than eight bytes
/// can't hold a value that matches inside other text.
static BYTE_RUN: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\b(?:25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[0-9][0-9]?)(?:,\s*(?:25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[0-9][0-9]?)){7,}\b")
        .expect("byte run pattern is valid")
});

/// The shortest text [`BYTE_RUN`] matches.
const MIN_BYTE_RUN_LEN: usize = 15;

fn decode_byte_run(run: &str) -> Vec<u8> {
    run.split(',')
        .filter_map(|number| number.trim().parse::<u8>().ok())
        .collect()
}

/// Mask each run of rendered bytes that `hides` says holds something. Like
/// Bytes themselves, they aren't masked in part.
fn mask_byte_runs<'t>(text: &'t str, hides: impl Fn(&[u8]) -> bool) -> Cow<'t, str> {
    if text.len() < MIN_BYTE_RUN_LEN {
        return Cow::Borrowed(text);
    }
    BYTE_RUN.replace_all(text, |captures: &Captures<'_>| {
        let run = &captures[0];
        if hides(&decode_byte_run(run)) {
            MASK.to_string()
        } else {
            run.to_string()
        }
    })
}

/// The bytes a Vec holds, when every item is a byte and there are enough of
/// them to hold a value that matches inside other text.
fn vec_as_bytes(items: &[Val]) -> Option<Vec<u8>> {
    if items.len() < MIN_SUBSTRING_LEN {
        return None;
    }
    items
        .iter()
        .map(|item| match item {
            Val::Int(number) => u8::try_from(*number).ok(),
            Val::Byte(byte) => Some(*byte),
            _ => None,
        })
        .collect()
}

/// Mask credential fields in parsed JSON, and in strings within it. Whether
/// anything changed.
fn redact_json_fields(value: &mut serde_json::Value) -> bool {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            let mut changed = false;
            for (key, child) in map.iter_mut() {
                let empty = match child {
                    Value::Null | Value::Bool(_) => true,
                    Value::String(text) => text.is_empty(),
                    Value::Array(items) => items.is_empty(),
                    Value::Object(fields) => fields.is_empty(),
                    Value::Number(_) => false,
                };
                if !empty && is_credential_field(key) {
                    *child = Value::String(MASK.to_string());
                    changed = true;
                } else {
                    changed |= redact_json_fields(child);
                }
            }
            changed
        }
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= redact_json_fields(item);
            }
            changed
        }
        Value::String(text) => {
            if let Cow::Owned(masked) = redact_text_fields(text) {
                *text = masked;
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Masking a record
// ---------------------------------------------------------------------------

/// Apply a further mask to text that may already have been masked.
fn then_mask<'t>(
    text: Cow<'t, str>,
    mask: impl for<'a> FnOnce(&'a str) -> Cow<'a, str>,
) -> Cow<'t, str> {
    match text {
        Cow::Borrowed(text) => mask(text),
        Cow::Owned(text) => match mask(&text) {
            Cow::Borrowed(_) => Cow::Owned(text),
            Cow::Owned(masked) => Cow::Owned(masked),
        },
    }
}

/// What in a record's JSON tells that masking may change it, when the run has
/// registered no secret. Each hint is within one value or beside others in a
/// Vec, so looking at the parts of a record finds what looking at all of it does.
#[derive(Clone, Copy)]
pub(crate) struct MaskHints {
    credential: bool,
    scheme: bool,
    at: bool,
}

impl MaskHints {
    pub(crate) fn of(json: &str) -> Self {
        Self {
            credential: field_candidates().is_match(json)
                // Bytes are in JSON as numbers, so nothing else sees inside them.
                || json.contains(crate::val::HOT_BYTES_TYPE)
                || BYTE_RUN
                    .find_iter(json)
                    .any(|run| bytes_name_a_credential(&decode_byte_run(run.as_str()))),
            scheme: json.contains("://"),
            at: json.contains('@'),
        }
    }

    pub(crate) fn or(self, other: Self) -> Self {
        Self {
            credential: self.credential || other.credential,
            scheme: self.scheme || other.scheme,
            at: self.at || other.at,
        }
    }

    fn any(self) -> bool {
        self.credential || (self.scheme && self.at)
    }
}

/// Tells whether two [`RecordMask`]s mask alike: whether they were taken with
/// nothing registered in between, a key or signature of a native included.
pub(crate) struct MaskId {
    matchers: Arc<Matchers>,
    extra_hashes: AHashSet<u64>,
}

/// What masks one record. Taken fresh for each, so it sees what was registered
/// up to that moment.
pub struct RecordMask<'a> {
    matchers: Arc<Matchers>,
    /// Hashes that came from elsewhere, like an API handler.
    extra_hashes: &'a AHashSet<u64>,
    id: OnceLock<Arc<MaskId>>,
}

impl<'a> RecordMask<'a> {
    pub fn new(secret_values: &SecretValues, extra_hashes: &'a AHashSet<u64>) -> Self {
        Self {
            matchers: secret_values.matchers(),
            extra_hashes,
            id: OnceLock::new(),
        }
    }

    fn substrings(&self) -> Option<&SecretMatcher> {
        self.matchers.substrings.as_ref()
    }

    fn has_exact(&self) -> bool {
        !self.matchers.exact_hashes.is_empty() || !self.extra_hashes.is_empty()
    }

    /// The whole value matching a registered value's hash.
    fn is_exact(&self, value: &Val) -> bool {
        self.has_exact() && {
            let hash = value_hash(value);
            self.matchers.exact_hashes.contains(&hash) || self.extra_hashes.contains(&hash)
        }
    }

    fn bytes_hold_secret(&self, bytes: &[u8]) -> bool {
        self.substrings()
            .is_some_and(|matcher| matcher.automaton.is_match(bytes))
    }

    fn bytes_hide_something(&self, bytes: &[u8]) -> bool {
        self.bytes_hold_secret(bytes) || bytes_name_a_credential(bytes)
    }

    /// Mask a recorded value: registered secrets and credential fields.
    pub fn mask_val(&self, value: Val) -> Val {
        if self.is_exact(&value) {
            return Val::from(MASK);
        }
        match value {
            Val::Map(map) => {
                let masked: ValIndexMap = Arc::unwrap_or_clone(map)
                    .into_iter()
                    .map(|(key, child)| {
                        let credential = matches!(&key, Val::Str(name) if is_credential_field(name))
                            && holds_credential(&child);
                        let key = self.mask_val(key);
                        if credential {
                            (key, Val::from(MASK))
                        } else {
                            (key, self.mask_val(child))
                        }
                    })
                    .collect();
                Val::map(masked)
            }
            Val::Vec(items) => {
                if vec_as_bytes(&items).is_some_and(|bytes| self.bytes_hide_something(&bytes)) {
                    return Val::from(MASK);
                }
                Val::vec(
                    Arc::unwrap_or_clone(items)
                        .into_iter()
                        .map(|v| self.mask_val(v))
                        .collect(),
                )
            }
            Val::Str(text) => match self.mask_text(&text) {
                Cow::Borrowed(_) => Val::Str(text),
                Cow::Owned(masked) => Val::from(masked),
            },
            Val::Bytes(bytes) => {
                // A response's bytes repeat its body. They aren't masked in
                // part: nothing could read what was left.
                if self.bytes_hide_something(&bytes) {
                    Val::from(MASK)
                } else {
                    Val::Bytes(bytes)
                }
            }
            other => other,
        }
    }

    /// Mask a recorded string: registered secrets and credential fields.
    pub fn mask_text<'t>(&self, text: &'t str) -> Cow<'t, str> {
        // Registered secrets first: a field's value ends at characters that a
        // secret may hold, which would leave the rest of the secret behind.
        let masked = match self.substrings() {
            Some(matcher) => matcher.mask(text),
            None => Cow::Borrowed(text),
        };
        let masked = then_mask(masked, |text| {
            mask_byte_runs(text, |bytes| self.bytes_hide_something(bytes))
        });
        then_mask(masked, redact_text_fields)
    }

    pub(crate) fn id(&self) -> Arc<MaskId> {
        let id = self.id.get_or_init(|| {
            Arc::new(MaskId {
                matchers: Arc::clone(&self.matchers),
                extra_hashes: self.extra_hashes.clone(),
            })
        });
        Arc::clone(id)
    }

    pub(crate) fn is(&self, id: &MaskId) -> bool {
        Arc::ptr_eq(&self.matchers, &id.matchers) && *self.extra_hashes == id.extra_hashes
    }

    /// Whether a record with these hints must be read to mask it. Most name no
    /// credential, in a run that has no secrets.
    pub(crate) fn applies_to(&self, hints: impl FnOnce() -> MaskHints) -> bool {
        self.substrings().is_some() || self.has_exact() || hints().any()
    }

    /// Mask a recorded value serialized as JSON, unless there is no need to.
    pub fn mask_json(&self, json: &str) -> Option<String> {
        if !self.applies_to(|| MaskHints::of(json)) {
            return None;
        }
        // Deeper than the parser goes, say. It can't be checked, so it isn't kept.
        let masked = self.mask_read_json(json);
        Some(masked.unwrap_or_else(|| format!("\"{MASK}\"")))
    }

    /// Mask a recorded value by reading its JSON and writing it again. `None`
    /// when it can't be read.
    pub(crate) fn mask_read_json(&self, json: &str) -> Option<String> {
        let value = serde_json::from_str::<Val>(json).ok()?;
        serde_json::to_string(&self.mask_val(value)).ok()
    }

    /// [`Self::mask_read_json`] for a collection apart from what holds it, or,
    /// if `is_items`, for some of a Vec's items. `None` too when what it says
    /// can decide whether all that holds it is masked: a collection may have
    /// been registered with this in it, and a Vec of bytes is masked as one.
    pub(crate) fn mask_part_json(&self, json: &str, is_items: bool) -> Option<String> {
        let value = serde_json::from_str::<Val>(json).ok()?;
        if is_items
            && let Val::Vec(items) = &value
            && (vec_as_bytes(items).is_some()
                || items
                    .iter()
                    // An empty item isn't registered with the collection it's in.
                    .all(|item| self.is_exact(item) || !holds_credential(item)))
        {
            return None;
        }
        let masked = self.mask_val(value);
        // It's masked itself, or is read back as a Byte or Bytes.
        if !matches!(masked, Val::Vec(_) | Val::Map(_)) {
            return None;
        }
        serde_json::to_string(&masked).ok()
    }

    /// Mask a stored JSON payload again: what it should now hold, if that
    /// differs from what it does.
    pub fn remask_json(&self, json: &str) -> Option<String> {
        let masked = self.mask_json(json)?;
        // Only JSON that a database has written its own way needs reading.
        if masked == json {
            return None;
        }
        let same = matches!(
            (
                serde_json::from_str::<serde_json::Value>(json),
                serde_json::from_str::<serde_json::Value>(&masked),
            ),
            (Ok(stored), Ok(now)) if stored == now
        );
        (!same).then_some(masked)
    }

    /// Mask a registered secret in a payload delivered to a live consumer,
    /// leaving credential fields, which may be what it asked for.
    pub fn mask_delivered(&self, value: Val) -> Val {
        let Some(matcher) = self.substrings() else {
            return value;
        };
        match value {
            Val::Map(map) => Val::map(
                Arc::unwrap_or_clone(map)
                    .into_iter()
                    .map(|(key, child)| (self.mask_delivered(key), self.mask_delivered(child)))
                    .collect(),
            ),
            Val::Vec(items) => {
                if vec_as_bytes(&items).is_some_and(|bytes| self.bytes_hold_secret(&bytes)) {
                    return Val::from(MASK);
                }
                Val::vec(
                    Arc::unwrap_or_clone(items)
                        .into_iter()
                        .map(|v| self.mask_delivered(v))
                        .collect(),
                )
            }
            Val::Str(text) => {
                let masked = then_mask(matcher.mask(&text), |text| {
                    mask_byte_runs(text, |bytes| self.bytes_hold_secret(bytes))
                });
                match masked {
                    Cow::Borrowed(_) => Val::Str(text),
                    Cow::Owned(masked) => Val::from(masked),
                }
            }
            Val::Bytes(bytes) if self.bytes_hold_secret(&bytes) => Val::from(MASK),
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::val;

    const SECRET: &str = "s3cr3t+Value/With=Stuff";
    const PLAIN: &str = "sentinelsecretvalue123";

    fn is_empty(registry: &SecretValues) -> bool {
        let matchers = registry.matchers();
        matchers.substrings.is_none() && matchers.exact_hashes.is_empty()
    }

    fn mask_for(values: &[&str]) -> (SecretValues, AHashSet<u64>) {
        let registry = SecretValues::default();
        for value in values {
            registry.register(&Val::from(*value));
        }
        (registry, AHashSet::new())
    }

    fn masked_text(values: &[&str], text: &str) -> String {
        let (registry, hashes) = mask_for(values);
        RecordMask::new(&registry, &hashes)
            .mask_text(text)
            .into_owned()
    }

    fn std_b64(text: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(text)
    }

    fn url_b64_bytes(bytes: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    fn url_b64(text: &str) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text)
    }

    #[test]
    fn masks_a_secret_inside_text() {
        assert_eq!(
            masked_text(&[PLAIN], &format!("Bearer {PLAIN}")),
            "Bearer <secret>"
        );
        assert_eq!(masked_text(&[PLAIN], PLAIN), MASK);
        assert_eq!(
            masked_text(&[PLAIN], &format!("{PLAIN} and {PLAIN}!")),
            "<secret> and <secret>!"
        );
    }

    #[test]
    fn leaves_text_without_a_secret_alone() {
        let text = "Bearer something-else";
        assert_eq!(masked_text(&[PLAIN], text), text);
    }

    #[test]
    fn masks_url_and_form_encodings() {
        let encoded = percent_encoding::percent_encode(SECRET.as_bytes(), COMPONENT).to_string();
        assert_ne!(encoded, SECRET);
        assert_eq!(
            masked_text(&[SECRET], &format!("code=x&k={encoded}")),
            "code=x&k=<secret>"
        );
        let spaced = "two words and more";
        let form: String = form_urlencoded::byte_serialize(spaced.as_bytes()).collect();
        assert_eq!(masked_text(&[spaced], &format!("k={form}")), "k=<secret>");
    }

    #[test]
    fn masks_a_value_as_a_quoted_csv_cell_holds_it() {
        let quoted = "pa\"ss'word,1";
        assert_eq!(
            masked_text(&[quoted], "id,key\n1,\"pa\"\"ss'word,1\"\n"),
            "id,key\n1,\"<secret>\"\n"
        );
        assert_eq!(
            masked_text(&[quoted], "id;key\n1;'pa\"ss''word,1'\n"),
            "id;key\n1;'<secret>'\n"
        );
    }

    #[test]
    fn masks_json_escaped_values() {
        let quoted = r#"has "quotes" inside"#;
        let body = serde_json::json!({"note": quoted}).to_string();
        let masked = masked_text(&[quoted], &body);
        assert!(!masked.contains("quotes"), "{masked}");
    }

    #[test]
    fn masks_values_json_text_escapes_more_than_once() {
        for secret in [
            r#"has "quotes" inside"#,
            r"back\slashes\inside",
            "-----BEGIN KEY-----\nabcdefgh\n-----END KEY-----",
        ] {
            let mut text = secret.to_string();
            for level in 1..=JSON_ESCAPE_LEVELS {
                text = serde_json::json!({"note": text}).to_string();
                let masked = masked_text(&[secret], &text);
                assert_ne!(masked, text, "level {level}");
                assert!(masked.contains(MASK), "level {level}: {masked}");
                for part in ["quotes", "slashes", "abcdefgh"] {
                    assert!(!masked.contains(part), "level {level}: {masked}");
                }
                // The rest still reads as the JSON it was.
                assert!(serde_json::from_str::<serde_json::Value>(&masked).is_ok());
            }
        }
    }

    #[test]
    fn a_value_json_does_not_escape_adds_no_patterns() {
        let plain = text_encodings(PLAIN.as_bytes());
        let quoted = text_encodings(br#"has "quotes" inside"#);
        assert_eq!(plain.len() + JSON_ESCAPE_LEVELS, quoted.len());
    }

    #[test]
    fn masks_base64_at_every_alignment_and_the_whole_run() {
        for prefix in ["", "a", "ab", "abc", "user:", "somebody:"] {
            let composed = format!("{prefix}{PLAIN}:suffix");
            for encoded in [std_b64(&composed), url_b64(&composed)] {
                assert_eq!(
                    masked_text(&[PLAIN], &format!("Basic {encoded}")),
                    "Basic <secret>",
                    "prefix {prefix:?}, encoded {encoded}"
                );
            }
        }
        assert_eq!(masked_text(&[PLAIN], &std_b64(PLAIN)), MASK);
    }

    #[test]
    fn values_too_short_match_only_whole() {
        let registry = SecretValues::default();
        let short = Val::from("abc");
        registry.register(&short);
        let hashes = AHashSet::new();
        let mask = RecordMask::new(&registry, &hashes);
        assert_eq!(mask.mask_val(short), Val::from(MASK));
        assert_eq!(mask.mask_val(Val::from("abcdef")), Val::from("abcdef"));
    }

    #[test]
    fn empty_and_boolean_values_register_nothing() {
        let registry = SecretValues::default();
        registry.register(&Val::Bool(true));
        registry.register(&Val::Null);
        registry.register(&Val::from(""));
        assert!(is_empty(&registry));
        let registry = SecretValues::default();
        registry.register(&val!({"a": true, "b": Val::Null, "c": ""}));
        let hashes = AHashSet::new();
        let mask = RecordMask::new(&registry, &hashes);
        assert_eq!(mask.mask_val(Val::Bool(true)), Val::Bool(true));
        assert_eq!(mask.mask_val(Val::Null), Val::Null);
        assert_eq!(mask.mask_val(Val::from("")), Val::from(""));
    }

    /// A call without arguments records `[]`, so masking it would hide the args
    /// of every such call in the run.
    #[test]
    fn empty_containers_register_nothing() {
        let empties = || [val!([]), val!({}), Val::bytes(Vec::new())];
        let registry = SecretValues::default();
        for empty in empties() {
            registry.register(&empty);
            registry.register_exact(&empty);
            registry.register_minted(&empty);
            registry.register_key(&empty);
        }
        assert!(is_empty(&registry));

        // Nor from inside a value that does hold a secret.
        let secret =
            val!({"cookies": [], "headers": {}, "body": (Val::bytes(Vec::new())), "key": PLAIN});
        let registry = SecretValues::default();
        registry.register(&secret);
        let hashes = AHashSet::new();
        let mask = RecordMask::new(&registry, &hashes);
        for empty in empties() {
            assert_eq!(mask.mask_val(empty.clone()), empty);
        }
        assert_eq!(
            mask.mask_val(val!({"unread": [], "none": {}, "zero": 0})),
            val!({"unread": [], "none": {}, "zero": 0})
        );
        assert_eq!(mask.mask_val(secret), Val::from(MASK));
        assert_eq!(mask.mask_val(val!([PLAIN])), val!([MASK]));
    }

    /// The hashes of a webhook's credentials reach the worker without the
    /// values, and are matched the same way.
    #[test]
    fn empty_containers_have_no_secret_hash() {
        let mut hashes = AHashSet::new();
        crate::lang::hot::ctx::hash_secret_value_recursive(
            &val!({"scopes": [], "claims": {}, "short": ["abc"]}),
            &mut hashes,
        );
        let registry = SecretValues::default();
        let mask = RecordMask::new(&registry, &hashes);
        assert_eq!(mask.mask_val(val!([])), val!([]));
        assert_eq!(mask.mask_val(val!({})), val!({}));
        assert_eq!(mask.mask_val(val!(["abc"])), Val::from(MASK));
        assert_eq!(mask.mask_val(Val::from("abc")), Val::from(MASK));
    }

    #[test]
    fn exact_registration_matches_only_the_whole_value() {
        let registry = SecretValues::default();
        registry.register_exact(&Val::from("us-east-1"));
        let hashes = AHashSet::new();
        let mask = RecordMask::new(&registry, &hashes);
        assert_eq!(
            mask.mask_text("s3.us-east-1.example.com"),
            "s3.us-east-1.example.com"
        );
        assert_eq!(mask.mask_val(Val::from("us-east-1")), Val::from(MASK));
    }

    #[test]
    fn registers_what_only_a_hash_identifies() {
        let leaf = Val::from(PLAIN);
        let hashes = AHashSet::from_iter([value_hash(&leaf)]);
        let registry = SecretValues::default();
        registry.register_hashed(
            &val!({"headers": {"x-sig": PLAIN, "accept": "text/plain"}}),
            &hashes,
        );
        let none = AHashSet::new();
        let mask = RecordMask::new(&registry, &none);
        assert_eq!(mask.mask_text(&format!("v1={PLAIN}")), "v1=<secret>");
        assert_eq!(mask.mask_text("text/plain"), "text/plain");
    }

    #[test]
    fn registers_leaves_and_what_a_value_wraps() {
        let registry = SecretValues::default();
        registry.register(&val!({"nested": [{"key": PLAIN}]}));
        registry.register(&Val::from("Bearer wrapped-credential"));
        registry.register(&Val::from(r#"{"private_key": "pem-body-of-a-key"}"#));
        let hashes = AHashSet::new();
        let mask = RecordMask::new(&registry, &hashes);
        assert_eq!(mask.mask_text(&format!("x{PLAIN}x")), "x<secret>x");
        assert_eq!(mask.mask_text("wrapped-credential"), MASK);
        assert_eq!(mask.mask_text("pem-body-of-a-key"), MASK);
    }

    #[test]
    fn numbers_long_enough_register_as_text() {
        let registry = SecretValues::default();
        registry.register(&Val::Int(1234567890));
        registry.register(&Val::Int(42));
        let hashes = AHashSet::new();
        let mask = RecordMask::new(&registry, &hashes);
        assert_eq!(mask.mask_text("pin=1234567890;"), "pin=<secret>;");
        assert_eq!(mask.mask_text("count=42"), "count=42");
    }

    #[test]
    fn overlapping_secrets_mask_their_union() {
        let masked = masked_text(&["abcdefghij", "ghijklmnop"], "xabcdefghijklmnopx");
        assert_eq!(masked, "x<secret>x");
    }

    #[test]
    fn registering_is_idempotent_and_generations_only_count_new_values() {
        let registry = SecretValues::default();
        registry.register(&Val::from(PLAIN));
        let generation = registry.generation();
        registry.register(&Val::from(PLAIN));
        assert_eq!(registry.generation(), generation);
        registry.register(&Val::from("another-secret-value"));
        assert_ne!(registry.generation(), generation);
    }

    #[test]
    fn clones_share_what_is_registered_but_debug_and_serde_do_not_show_it() {
        let registry = SecretValues::default();
        let clone = registry.clone();
        clone.register(&Val::from(PLAIN));
        assert!(!is_empty(&registry));
        let printed = format!("{registry:?}");
        assert!(!printed.contains(PLAIN), "{printed}");
    }

    #[test]
    fn recognizes_credential_fields() {
        for name in [
            "Authorization",
            "authorization",
            "PROXY-AUTHORIZATION",
            "Cookie",
            "set-cookie",
            "Set-Cookie",
            "X-Api-Key",
            "x-api-key",
            "api_key",
            "apiKey",
            "ApiKey",
            "APIKEY",
            "stripe.api.key",
            "x-goog-api-key",
            "X-Auth-Token",
            "X-Amz-Security-Token",
            "access_token",
            "accessToken",
            "refresh-token",
            "id_token",
            "client_secret",
            "clientSecret",
            "webhook_secret",
            "secret",
            "password",
            "db_password",
            "aws_secret_access_key",
            "private_key",
            "code_verifier",
            "credentials",
        ] {
            assert!(is_credential_field(name), "{name}");
        }
        for name in [
            "token",
            "next_page_token",
            "max_tokens",
            "input_tokens",
            "tokens",
            "valid_token",
            "paidToken",
            "key",
            "code",
            "session_id",
            "password_hint",
            "password_changed_at",
            "cookies_accepted",
            "secret_name",
            "api_version",
            "access_key_id",
            "aws_access_key_id",
            "authorized",
            "message",
        ] {
            assert!(!is_credential_field(name), "{name}");
        }
    }

    fn mask_plain(value: Val) -> Val {
        let registry = SecretValues::default();
        let hashes = AHashSet::new();
        RecordMask::new(&registry, &hashes).mask_val(value)
    }

    #[test]
    fn redacts_fields_without_anything_registered() {
        let masked = mask_plain(val!({
            "headers": {
                "Authorization": "Bearer unregistered",
                "X-Api-Key": "unregistered",
                "Set-Cookie": ["a=1", "b=2"],
                "Accept": "application/json",
            },
            "access_token": "unregistered",
            "token": "kept",
            "max_tokens": 100,
            "password": Val::Null,
            "secret": false,
            "api_key": "",
            "credentials": {"user": "unregistered"},
        }));
        assert_eq!(
            masked,
            val!({
                "headers": {
                    "Authorization": MASK,
                    "X-Api-Key": MASK,
                    "Set-Cookie": MASK,
                    "Accept": "application/json",
                },
                "access_token": MASK,
                "token": "kept",
                "max_tokens": 100,
                "password": Val::Null,
                "secret": false,
                "api_key": "",
                "credentials": MASK,
            })
        );
    }

    #[test]
    fn redacts_fields_in_json_bodies() {
        let body = r#"{"access_token":"unregistered","expires_in":3600,"nested":{"refresh_token":"unregistered"},"token_type":"bearer"}"#;
        let masked = mask_plain(Val::from(body));
        let Val::Str(masked) = masked else {
            panic!("expected a string");
        };
        assert!(!masked.contains("unregistered"), "{masked}");
        assert!(masked.contains("expires_in"), "{masked}");
        assert!(masked.contains("\"token_type\":\"bearer\""), "{masked}");
    }

    #[test]
    fn redacts_fields_in_text_that_is_not_json() {
        for (text, expected) in [
            (
                "client_secret=abc&grant_type=client_credentials",
                "client_secret=<secret>&grant_type=client_credentials",
            ),
            (
                "https://host/path?api_key=abc&page=2",
                "https://host/path?api_key=<secret>&page=2",
            ),
            (
                "grant_type=refresh_token&refresh_token=abc",
                "grant_type=refresh_token&refresh_token=<secret>",
            ),
            (
                r#"HTTP 400: {"access_token":"abc","x":1"#,
                r#"HTTP 400: {"access_token":"<secret>","x":1"#,
            ),
            (
                r#"data: {\"password\":\"abc\"}"#,
                r#"data: {\"password\":\"<secret>\"}"#,
            ),
            (
                "Authorization: Bearer abc\r\nAccept: */*",
                "Authorization: <secret>\r\nAccept: */*",
            ),
            ("Cookie: a=1; b=2", "Cookie: <secret>"),
            // Only `...` alone stands for a value.
            ("pass {api-key: ...abc}", "pass {api-key: <secret>}"),
            (
                "postgres://user:pa55@db.example.com/x",
                "postgres://user:<secret>@db.example.com/x",
            ),
        ] {
            assert_eq!(masked_text(&[], text), expected, "input {text}");
        }
    }

    #[test]
    fn leaves_ordinary_text_alone() {
        for text in [
            "grant_type=refresh_token",
            "the password is required",
            "token=kept&page=2",
            "password: null",
            "Set api.key, or pass {api-key: ...} in the call's opts.",
            "pass {domain: ..., api-key: ...}",
            "https://example.com/users/bob@example.com",
            "see the cookie policy",
            "input_tokens: 512",
        ] {
            assert_eq!(masked_text(&[], text), text);
        }
    }

    #[test]
    fn a_secret_with_field_delimiters_goes_whole() {
        let secret = "has space&and=more";
        assert_eq!(
            masked_text(&[secret], &format!("client_secret={secret}&page=2")),
            "client_secret=<secret>&page=2"
        );
    }

    // A constructed value (`{$type, $val}`), as a real HTTP response is, masks
    // like the plain Map it wraps, and keeps its type.
    #[test]
    fn masks_fields_inside_a_constructed_value() {
        let fields = || {
            let Val::Map(fields) = crate::val!({
                "status": 200,
                "headers": {"authorization": "Bearer abc123"},
                "body": {"password": "hunter2", "note": "kept"},
            }) else {
                panic!("a map");
            };
            Arc::unwrap_or_clone(fields).into_inner()
        };
        let masked = mask_plain(Val::constructed("::hot::http/HttpResponse", fields()));
        assert!(masked.is_type("::hot::http/HttpResponse"));
        assert_eq!(
            crate::val::as_fields(&masked),
            &mask_plain(Val::map(fields())),
            "a tagged response masks as its plain fields do"
        );
        let text = masked.to_string();
        assert!(!text.contains("abc123"), "{text}");
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("kept"), "{text}");
    }

    #[test]
    fn masks_map_keys_that_hold_secrets() {
        let (registry, hashes) = mask_for(&[PLAIN]);
        let masked = RecordMask::new(&registry, &hashes).mask_val(val!({PLAIN: "x"}));
        assert_eq!(masked, val!({MASK: "x"}));
    }

    #[test]
    fn masks_bytes_holding_a_secret() {
        let (registry, hashes) = mask_for(&[PLAIN]);
        let mask = RecordMask::new(&registry, &hashes);
        let mut body = b"\xff\xfeprefix".to_vec();
        body.extend_from_slice(PLAIN.as_bytes());
        assert_eq!(mask.mask_val(Val::bytes(body)), Val::from(MASK));
        assert_eq!(
            mask.mask_val(Val::bytes(b"other".to_vec())),
            Val::bytes(b"other".to_vec())
        );
    }

    #[test]
    fn masks_bytes_holding_a_credential_field() {
        assert_eq!(
            mask_plain(Val::bytes(br#"{"access_token":"unregistered"}"#.to_vec())),
            Val::from(MASK)
        );
        assert_eq!(
            mask_plain(Val::bytes(b"plain body".to_vec())),
            Val::bytes(b"plain body".to_vec())
        );
    }

    fn decimals(text: &str, separator: &str) -> String {
        text.bytes()
            .map(|byte| byte.to_string())
            .collect::<Vec<_>>()
            .join(separator)
    }

    #[test]
    fn masks_every_rendering_of_bytes_holding_a_secret() {
        let (registry, hashes) = mask_for(&[PLAIN]);
        let mask = RecordMask::new(&registry, &hashes);
        let body = Val::bytes(format!("x {PLAIN} y").into_bytes());
        // How a failure's message renders an Err that has no `msg` of its own.
        let map = val!({"status": 400, "body-bytes": body.clone()});
        for rendered in [
            body.to_string(),
            map.to_string(),
            format!("{body:?}"),
            format!("{body:#?}"),
            format!("[{}]", decimals(&format!("x {PLAIN} y"), ",")),
        ] {
            let masked = mask.mask_text(&rendered);
            assert!(masked.contains(MASK), "{rendered} -> {masked}");
            assert!(
                !masked.contains(&decimals(PLAIN, ", ")) && !masked.contains(&decimals(PLAIN, ",")),
                "{rendered} -> {masked}"
            );
        }
        assert_eq!(mask.mask_text("Bytes([1, 2])"), "Bytes([1, 2])");
        let other = Val::bytes(b"nothing to see here".to_vec()).to_string();
        assert_eq!(mask.mask_text(&other), other);
    }

    #[test]
    fn masks_rendered_bytes_in_a_failure_recorded_as_json() {
        let (registry, hashes) = mask_for(&[PLAIN]);
        let mask = RecordMask::new(&registry, &hashes);
        let body = Val::bytes(format!("x {PLAIN} y").into_bytes());
        let json = serde_json::to_string(&val!({"msg": body.to_string()})).unwrap();
        let masked = mask.mask_json(&json).unwrap();
        assert_eq!(masked, format!(r#"{{"msg":"Bytes([{MASK}])"}}"#));
    }

    #[test]
    fn masks_encoded_secrets_and_credential_fields_in_rendered_bytes() {
        let (registry, hashes) = mask_for(&[SECRET]);
        let mask = RecordMask::new(&registry, &hashes);
        let encoded = Val::bytes(format!("token {}", url_b64(SECRET)).into_bytes()).to_string();
        assert_eq!(mask.mask_text(&encoded), format!("Bytes([{MASK}])"));

        let field = Val::bytes(br#"{"access_token":"unregistered"}"#.to_vec()).to_string();
        let empty = SecretValues::default();
        let no_hashes = AHashSet::new();
        let unregistered = RecordMask::new(&empty, &no_hashes);
        assert_eq!(unregistered.mask_text(&field), format!("Bytes([{MASK}])"));
        let json = serde_json::to_string(&val!({"msg": field.clone()})).unwrap();
        assert_eq!(
            unregistered.mask_json(&json).unwrap(),
            format!(r#"{{"msg":"Bytes([{MASK}])"}}"#)
        );
    }

    #[test]
    fn masks_vecs_of_bytes_holding_a_secret() {
        let (registry, hashes) = mask_for(&[PLAIN]);
        let mask = RecordMask::new(&registry, &hashes);
        let ints = Val::vec(
            PLAIN
                .bytes()
                .map(|byte| Val::Int(i64::from(byte)))
                .collect(),
        );
        let bytes = Val::vec(PLAIN.bytes().map(Val::Byte).collect());
        assert_eq!(mask.mask_val(ints.clone()), Val::from(MASK));
        assert_eq!(mask.mask_val(bytes), Val::from(MASK));
        assert_eq!(mask.mask_delivered(ints), Val::from(MASK));
        let numbers = Val::vec((1..=20).map(Val::Int).collect());
        assert_eq!(mask.mask_val(numbers.clone()), numbers);
    }

    #[test]
    fn leaves_numbers_that_are_not_bytes_or_hold_nothing() {
        let (registry, hashes) = mask_for(&[PLAIN]);
        let mask = RecordMask::new(&registry, &hashes);
        for text in [
            "1, 2, 3, 4, 5, 6, 7, 8, 9, 10",
            "1000, 2000, 3000, 4000, 5000, 6000, 7000, 8000",
            "0.5, 1.5, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5, 8.5",
        ] {
            assert_eq!(mask.mask_text(text), text);
        }
        // A number too large to be a byte ends a run, and what follows is
        // still checked.
        let split = format!("1000, {}", decimals(PLAIN, ", "));
        assert_eq!(mask.mask_text(&split), format!("1000, {MASK}"));
    }

    #[test]
    fn minted_values_mask_without_marking_records_stale() {
        let registry = SecretValues::default();
        let signature: Vec<u8> = (0u8..32).map(|byte| byte.wrapping_mul(7) ^ 0xa5).collect();
        registry.register_minted(&Val::bytes(signature.clone()));
        assert_eq!(registry.generation(), 0);

        let hashes = AHashSet::new();
        let mask = RecordMask::new(&registry, &hashes);
        assert_eq!(
            mask.mask_val(Val::bytes(signature.clone())),
            Val::from(MASK)
        );
        let url = url_b64_bytes(&signature);
        assert_eq!(mask.mask_text(&format!("a.b.{url}")), format!("a.b.{MASK}"));
        assert_eq!(
            mask.mask_text(&format!("sig={}", hex::encode(&signature))),
            format!("sig={MASK}")
        );
    }

    #[test]
    fn a_key_a_native_made_marks_no_record_stale() {
        let registry = SecretValues::default();
        let minted = Val::bytes(vec![0xa5; 32]);
        registry.register_minted(&minted);
        registry.register_key(&minted);
        assert_eq!(registry.generation(), 0);
        registry.register_key(&Val::from("a-key-given-by-the-program"));
        assert_eq!(registry.generation(), 1);
    }

    #[test]
    fn minted_values_past_the_limit_match_only_whole() {
        let registry = SecretValues::default();
        let minted = |n: u32| -> Vec<u8> {
            (0u8..32)
                .map(|byte| (n.to_le_bytes()[usize::from(byte) % 4]) ^ byte.wrapping_mul(13))
                .collect()
        };
        for n in 0..=MAX_MINTED_SUBSTRINGS as u32 {
            registry.register_minted(&Val::bytes(minted(n)));
        }
        let hashes = AHashSet::new();
        let mask = RecordMask::new(&registry, &hashes);
        let last = minted(MAX_MINTED_SUBSTRINGS as u32);
        assert_eq!(mask.mask_val(Val::bytes(last.clone())), Val::from(MASK));
        let url = url_b64_bytes(&last);
        assert_eq!(mask.mask_val(Val::from(url.clone())), Val::from(MASK));
        let hex_form = hex::encode(&last);
        assert_eq!(mask.mask_val(Val::from(hex_form)), Val::from(MASK));
        let joined = format!("a.b.{url}");
        assert_eq!(mask.mask_text(&joined), joined);
    }

    #[test]
    fn remasking_reports_only_a_payload_that_changes() {
        let (registry, hashes) = mask_for(&[PLAIN]);
        let mask = RecordMask::new(&registry, &hashes);
        let holds = serde_json::to_string(&val!({"note": format!("x {PLAIN}"), "n": 1})).unwrap();
        let masked = mask.remask_json(&holds).unwrap();
        assert!(!masked.contains(PLAIN), "{masked}");
        assert_eq!(mask.remask_json(&masked), None);
        assert_eq!(mask.remask_json(r#"{"note": "nothing",   "n": 1}"#), None);
    }

    #[test]
    fn delivered_payloads_mask_bytes_holding_a_secret() {
        let (registry, hashes) = mask_for(&[PLAIN]);
        let mask = RecordMask::new(&registry, &hashes);
        let body = Val::bytes(format!("x {PLAIN} y").into_bytes());
        assert_eq!(
            mask.mask_delivered(Val::from(body.to_string())),
            Val::from(format!("Bytes([{MASK}])"))
        );
        assert_eq!(mask.mask_delivered(body), Val::from(MASK));
        // Credential fields are what a consumer may have asked for.
        let field = Val::bytes(br#"{"access_token":"unregistered"}"#.to_vec());
        assert_eq!(mask.mask_delivered(field.clone()), field);
    }

    #[test]
    fn delivered_payloads_lose_secrets_but_keep_fields() {
        let (registry, hashes) = mask_for(&[PLAIN]);
        let mask = RecordMask::new(&registry, &hashes);
        assert_eq!(
            mask.mask_delivered(val!({"access_token": "issued", "note": format!("k {PLAIN}")})),
            val!({"access_token": "issued", "note": "k <secret>"})
        );
    }

    #[test]
    fn json_payloads_without_credentials_are_not_rewritten() {
        let registry = SecretValues::default();
        let hashes = AHashSet::new();
        let mask = RecordMask::new(&registry, &hashes);
        assert_eq!(mask.mask_json(r#"{"a": 1, "max_tokens": 5}"#), None);
        let bytes = serde_json::to_string(&Val::bytes(b"password=abc".to_vec())).unwrap();
        assert_eq!(mask.mask_json(&bytes).unwrap(), format!("\"{MASK}\""));
        assert!(
            mask.mask_json(r#"{"password": "x"}"#)
                .unwrap()
                .contains(MASK)
        );
        let too_deep = format!("{}\"password\"{}", "[".repeat(1000), "]".repeat(1000));
        assert_eq!(mask.mask_json(&too_deep).unwrap(), format!("\"{MASK}\""));
    }

    #[test]
    fn matches_a_large_payload_quickly() {
        let (registry, hashes) = mask_for(&[PLAIN, SECRET, "another-secret-value"]);
        let mask = RecordMask::new(&registry, &hashes);
        let mut payload = "lorem ipsum dolor sit amet ".repeat(400_000);
        payload.push_str(PLAIN);
        let started = std::time::Instant::now();
        let masked = mask.mask_text(&payload);
        assert!(masked.ends_with(MASK));
        let rendered = Val::bytes(vec![b'x'; 2_000_000]).to_string();
        assert!(!mask.mask_text(&rendered).contains(MASK));
        // Far above what it takes in practice, even in a debug build: this
        // catches a matcher that went quadratic, not a slow machine.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }
}
