//! Content-addressed blob reference system for large `Val` payloads.
//!
//! Large `Val::Bytes` / `Val::Str` leaves are spilled to file storage at async
//! persistence boundaries and replaced with compact `::hot::blob/BlobRef`
//! typed maps. Values are rehydrated transparently at execution/read edges
//! (worker event handling, task arguments and results, store reads, API
//! run-result reads).
//!
//! Security model: a BlobRef map is untrusted data. Rehydration authorizes by
//! `blob_ref_id` plus the caller's org/env context — hashes, object ids, and
//! storage paths are identifiers, not capabilities. Callers must mask secrets
//! on the `Val` BEFORE spilling so secret bytes never reach blob storage.

use crate::val::ValIndexMap;
use ahash::AHashMap;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use futures::{StreamExt, future::join_all, stream};
use serde_json::Value as JsonValue;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::db::DatabasePool;
use crate::db::blob::{
    self as blob_db, BlobDbError, BlobObjectRecord, BlobRefRecord, object_status,
};
use crate::file_storage::{FileStorage, FileStorageContext};
use crate::lang::masking::RecordMask;
use crate::val::Val;

/// Typed-map `$type` tag for blob references.
pub const BLOB_REF_TYPE: &str = "::hot::blob/BlobRef";

pub const HASH_ALG_BLAKE3: &str = "blake3";

/// Leaf encoding recorded in the BlobRef so rehydration restores the exact
/// original `Val` variant.
pub const ENCODING_BYTES: &str = "bytes";
pub const ENCODING_STRING: &str = "string";
/// A whole value, as JSON. Restored to the value it held, not to a string.
pub const ENCODING_JSON: &str = "json";

#[derive(Error, Debug)]
pub enum BlobError {
    #[error("Blob storage error: {0}")]
    Storage(String),
    #[error("Blob database error: {0}")]
    Db(#[from] BlobDbError),
    #[error("Blob ref not found or inactive: {0}")]
    RefNotFound(Uuid),
    #[error("Blob object not available: {0}")]
    ObjectNotAvailable(Uuid),
    #[error("Blob access denied")]
    Unauthorized,
    #[error("Invalid blob ref: {0}")]
    InvalidRef(String),
    #[error("Rehydration budget exceeded: {0}")]
    BudgetExceeded(String),
}

/// Where a spilled value came from; maps to `blob_ref.source_kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpillSource {
    CallArgs,
    CallReturn,
    CallFlow,
    RunResult,
    RunFailure,
    EventData,
    TaskArgs,
    TaskResult,
    StoreValue,
    StreamPayload,
    Manual,
}

impl SpillSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            SpillSource::CallArgs => "call_args",
            SpillSource::CallReturn => "call_return",
            SpillSource::CallFlow => "call_flow",
            SpillSource::RunResult => "run_result",
            SpillSource::RunFailure => "run_failure",
            SpillSource::EventData => "event_data",
            SpillSource::TaskArgs => "task_args",
            SpillSource::TaskResult => "task_result",
            SpillSource::StoreValue => "store_value",
            SpillSource::StreamPayload => "stream_payload",
            SpillSource::Manual => "manual",
        }
    }
}

/// Operating mode for the blob subsystem, mirroring `file.mode`.
///
/// - `Disabled`: no BlobStore is constructed; spill, rehydration, downloads,
///   and GC all no-op. Default outside a project.
/// - `Service`: DB-tracked content-addressed storage (`blob_object` /
///   `blob_ref` tables over `FileStorage`) with ref-authorized reads and GC.
///   Default inside a project and forced in managed runtimes.
///
/// A future `direct` (filesystem-only, no DB) mode is intentionally not
/// implemented: BlobRefs are only produced when persisting to DB-backed
/// payloads, so there is no DB-less producer today.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlobMode {
    #[default]
    Disabled,
    Service,
}

impl std::str::FromStr for BlobMode {
    type Err = String;

    /// Parse from config. Empty/missing means disabled (the CLI resolves the
    /// in-project/out-of-project default before config reaches this point).
    /// Unknown values are rejected so a typo cannot silently enable spill.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "" | "disabled" => Ok(BlobMode::Disabled),
            "service" => Ok(BlobMode::Service),
            other => Err(format!(
                "Unknown blob.mode '{}'. Available options: disabled, service",
                other
            )),
        }
    }
}

/// Default spill threshold for deployed (non-local-dev) environments.
pub const SPILL_THRESHOLD_DEFAULT_BYTES: usize = 64 * 1024;

/// Default spill threshold for local development (`HOT_ENV` unset or
/// "development"). Local dev typically runs on SQLite, where large call
/// payloads dominate database file size; spilling at 16KB keeps the DB small
/// while dedupe and compression make the spilled bytes cheap on disk.
pub const SPILL_THRESHOLD_LOCAL_DEV_BYTES: usize = 16 * 1024;

/// How much of a call's or run's value stays inline once its large leaves are
/// spilled. A value over this has no leaf to spill that would help, like a Vec
/// of many small Maps, and is stored whole as one blob.
pub const MAX_INLINE_DEFAULT_BYTES: usize = 1024 * 1024;

/// The most JSON Hot stores inline in a record, with blob storage or without.
///
/// PostgreSQL refuses a `jsonb` container over 256 MB, which fails every write
/// in the batch and with them the run. `jsonb` can take six times the space of
/// its text, as `[0,0,0,...]` does, so this is 256 MB over 8.
pub const MAX_INLINE_HARD_LIMIT_BYTES: usize = 32 * 1024 * 1024;

/// How much of a value a record may write out before it is checked against what
/// the value occupies. See [`crate::val::Val::to_record_repr`].
pub const RECORD_BUDGET_FLOOR_BYTES: usize = MAX_INLINE_HARD_LIMIT_BYTES;

/// How much a record over the floor may write out for each byte the value
/// occupies, counting storage shared within it once. Leaves room for a value
/// that repeats some of its data, and not for one that is mostly repeats.
pub const RECORD_BUDGET_PER_RESIDENT_BYTE: usize = 4;

/// The deepest value a record keeps. `serde_json` refuses to read past 127
/// levels, which would fail reading every call of the run, not only this one.
/// The margin is for what storage adds: `$type` and `$val` around Bytes, say, or
/// a `BlobRef` in place of a leaf.
pub const MAX_RECORD_DEPTH: usize = 120;

/// Typed-map `$type` tag for a value too large to record.
pub const OMITTED_TYPE: &str = "::hot::blob/Omitted";

/// What a record holds in place of a value that couldn't be kept: blob storage
/// is off or failed and the value is over [`MAX_INLINE_HARD_LIMIT_BYTES`], or it
/// is over its budget. `size` is then what the budget allowed, so at least that.
pub fn omitted_val(size: usize) -> Val {
    omitted_val_because(size, "too large to record")
}

/// What a record holds in place of a value deeper than [`MAX_RECORD_DEPTH`].
/// `size` is how much of it was reached.
pub fn omitted_too_deep_val(size: usize) -> Val {
    omitted_val_because(size, "too deeply nested to record")
}

fn omitted_val_because(size: usize, reason: &str) -> Val {
    let mut inner = ValIndexMap::default();
    inner.insert(Val::from("size"), Val::Int(size as i64));
    inner.insert(Val::from("reason"), Val::from(reason));
    let mut map = ValIndexMap::default();
    map.insert(Val::from("$type"), Val::from(OMITTED_TYPE));
    map.insert(Val::from("$val"), Val::map(inner));
    Val::map(map)
}

/// The bytes of `json` outside strings of at least `threshold` bytes: what
/// spilling its large leaves would leave inline. Reads the text rather than
/// parsing it, since the values this matters for take gigabytes to parse.
pub fn json_bytes_outside_large_strings(json: &str, threshold: usize) -> usize {
    let bytes = json.as_bytes();
    let mut large = 0;
    let mut opened = None;
    let mut position = 0;
    while position < bytes.len() {
        match bytes[position] {
            b'"' => match opened.take() {
                None => opened = Some(position + 1),
                Some(start) if position - start >= threshold => large += position - start,
                Some(_) => {}
            },
            b'\\' if opened.is_some() => position += 1,
            _ => {}
        }
        position += 1;
    }
    bytes.len() - large
}

/// As [`json_bytes_outside_large_strings`], for a value not yet serialized.
pub fn val_bytes_outside_large_leaves(val: &Val, threshold: usize) -> usize {
    match val {
        Val::Bytes(b) if b.len() >= threshold => 0,
        Val::Str(s) if s.len() >= threshold => 0,
        Val::Vec(v) => {
            8 + v
                .iter()
                .map(|item| val_bytes_outside_large_leaves(item, threshold))
                .sum::<usize>()
        }
        Val::Map(m) => {
            8 + m
                .iter()
                .map(|(k, v)| estimate_val_size(k) + val_bytes_outside_large_leaves(v, threshold))
                .sum::<usize>()
        }
        other => estimate_val_size(other),
    }
}

/// How long a write of `size` bytes inline may take: `base`, and longer the more
/// there is for the database to take in, whose work grows with the value however
/// fast the host is. A small value gets `base` exactly.
pub fn timeout_for_size(base: std::time::Duration, size: usize) -> std::time::Duration {
    const MAX: std::time::Duration = std::time::Duration::from_secs(300);
    let extra = std::time::Duration::from_secs((size / (1024 * 1024)) as u64);
    (base + extra).min(MAX).max(base)
}

/// How many leaves of `val` are large enough to spill alone.
pub fn count_large_leaves(val: &Val, threshold: usize) -> usize {
    if is_blob_ref_val(val) {
        return 0;
    }
    match val {
        Val::Bytes(b) if b.len() >= threshold => 1,
        Val::Str(s) if s.len() >= threshold => 1,
        Val::Vec(v) => v
            .iter()
            .map(|item| count_large_leaves(item, threshold))
            .sum(),
        Val::Map(m) => m
            .values()
            .map(|value| count_large_leaves(value, threshold))
            .sum(),
        _ => 0,
    }
}

/// Blob configuration, read from the `blob` section of hot config.
#[derive(Debug, Clone)]
pub struct BlobConfig {
    pub mode: BlobMode,
    pub spill_threshold_bytes: usize,
    pub max_inline_bytes: usize,
    pub preview_max_bytes: usize,
    pub storage_prefix: String,
    pub rehydrate_max_refs: usize,
    pub rehydrate_max_total_bytes: usize,
}

impl Default for BlobConfig {
    fn default() -> Self {
        Self {
            mode: BlobMode::Disabled,
            spill_threshold_bytes: SPILL_THRESHOLD_DEFAULT_BYTES,
            max_inline_bytes: MAX_INLINE_DEFAULT_BYTES,
            preview_max_bytes: 256,
            storage_prefix: "__hot/blobs".to_string(),
            rehydrate_max_refs: 1000,
            rehydrate_max_total_bytes: 512 * 1024 * 1024,
        }
    }
}

/// Default spill threshold for the current environment: 16KB in local dev,
/// 64KB otherwise. See the constants above for rationale.
pub fn default_spill_threshold_bytes(local_dev: bool) -> usize {
    if local_dev {
        SPILL_THRESHOLD_LOCAL_DEV_BYTES
    } else {
        SPILL_THRESHOLD_DEFAULT_BYTES
    }
}

impl BlobConfig {
    /// Parse from the hot config root (the same Val that `file.*` config is
    /// read from). Missing keys fall back to conservative defaults.
    ///
    /// The spill threshold default is environment-dependent (16KB in local
    /// dev, 64KB in deployed environments); an explicit
    /// `blob.spill.threshold-bytes` always wins.
    pub fn from_conf(conf: &Val) -> Self {
        let d = Self::default();
        let threshold_default = default_spill_threshold_bytes(crate::env::is_local_dev());
        let get_usize = |path: &str, default: usize| match conf.get(path) {
            Some(Val::Int(i)) if i >= 0 => i as usize,
            _ => default,
        };
        let storage_prefix = match conf.get("blob.storage.prefix") {
            Some(Val::Str(s)) if !s.is_empty() => (*s).to_string(),
            _ => d.storage_prefix.clone(),
        };
        // Unknown modes are rejected loudly and treated as disabled: a typo in
        // blob.mode must not silently enable spill, and the error makes the
        // misconfiguration visible.
        let mode_str = conf.get_str_or_default("blob.mode", "");
        let mode = match mode_str.parse::<BlobMode>() {
            Ok(mode) => mode,
            Err(e) => {
                tracing::error!("{}; blob storage disabled", e);
                BlobMode::Disabled
            }
        };
        Self {
            mode,
            spill_threshold_bytes: get_usize("blob.spill.threshold-bytes", threshold_default),
            max_inline_bytes: get_usize("blob.spill.max-inline-bytes", d.max_inline_bytes)
                .min(MAX_INLINE_HARD_LIMIT_BYTES),
            preview_max_bytes: get_usize("blob.preview.max-bytes", d.preview_max_bytes),
            storage_prefix,
            rehydrate_max_refs: get_usize("blob.rehydrate.max-refs", d.rehydrate_max_refs),
            rehydrate_max_total_bytes: get_usize(
                "blob.rehydrate.max-total-bytes",
                d.rehydrate_max_total_bytes,
            ),
        }
    }

    /// Whether the blob subsystem is active at all. When enabled, spill
    /// applies uniformly to every source kind; there are no per-source knobs.
    pub fn enabled(&self) -> bool {
        self.mode == BlobMode::Service
    }
}

/// Tenant scope for a spill or rehydrate operation.
#[derive(Debug, Clone, Copy)]
pub struct BlobScope {
    pub org_id: Uuid,
    pub env_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
}

/// Parsed `::hot::blob/BlobRef` typed map.
#[derive(Debug, Clone)]
pub struct BlobRefVal {
    pub id: Uuid,
    pub object_id: Uuid,
    pub hash_alg: String,
    pub hash: String,
    pub size: i64,
    pub content_type: Option<String>,
    pub preview: Option<String>,
    pub encoding: String,
}

impl BlobRefVal {
    /// Build the `::hot::blob/BlobRef` typed map with kebab-case keys.
    pub fn to_val(&self) -> Val {
        let mut inner = ValIndexMap::default();
        inner.insert(Val::from("id"), Val::from(self.id.to_string()));
        inner.insert(
            Val::from("object-id"),
            Val::from(self.object_id.to_string()),
        );
        inner.insert(Val::from("hash-alg"), Val::from(self.hash_alg.clone()));
        inner.insert(Val::from("hash"), Val::from(self.hash.clone()));
        inner.insert(Val::from("size"), Val::Int(self.size));
        if let Some(ct) = &self.content_type {
            inner.insert(Val::from("content-type"), Val::from(ct.clone()));
        }
        if let Some(p) = &self.preview {
            inner.insert(Val::from("preview"), Val::from(p.clone()));
        }
        inner.insert(Val::from("encoding"), Val::from(self.encoding.clone()));

        let mut map = ValIndexMap::default();
        map.insert(Val::from("$type"), Val::from(BLOB_REF_TYPE));
        map.insert(Val::from("$val"), Val::map(inner));
        Val::map(map)
    }

    /// Parse a Val that may be a BlobRef typed map. Returns None if the value
    /// is not a BlobRef at all; Err if it claims to be one but is malformed.
    pub fn from_val(val: &Val) -> Result<Option<Self>, BlobError> {
        let Val::Map(m) = val else { return Ok(None) };
        match m.get(&Val::from("$type")) {
            Some(Val::Str(t)) if &**t == BLOB_REF_TYPE => {}
            _ => return Ok(None),
        }
        let inner = match m.get(&Val::from("$val")) {
            Some(Val::Map(inner)) => inner,
            _ => return Err(BlobError::InvalidRef("missing $val map".to_string())),
        };
        let get_str = |key: &str| -> Option<String> {
            match inner.get(&Val::from(key)) {
                Some(Val::Str(s)) => Some((**s).to_string()),
                _ => None,
            }
        };
        let id = get_str("id")
            .and_then(|s| Uuid::parse_str(&s).ok())
            .ok_or_else(|| BlobError::InvalidRef("missing or invalid id".to_string()))?;
        let object_id = get_str("object-id")
            .and_then(|s| Uuid::parse_str(&s).ok())
            .ok_or_else(|| BlobError::InvalidRef("missing or invalid object-id".to_string()))?;
        let size = match inner.get(&Val::from("size")) {
            Some(Val::Int(i)) => *i,
            _ => return Err(BlobError::InvalidRef("missing size".to_string())),
        };
        let encoding = get_str("encoding")
            .ok_or_else(|| BlobError::InvalidRef("missing encoding".to_string()))?;
        Ok(Some(Self {
            id,
            object_id,
            hash_alg: get_str("hash-alg").unwrap_or_else(|| HASH_ALG_BLAKE3.to_string()),
            hash: get_str("hash").unwrap_or_default(),
            size,
            content_type: get_str("content-type"),
            preview: get_str("preview"),
            encoding,
        }))
    }
}

/// True if the value is a `::hot::blob/BlobRef` typed map.
pub fn is_blob_ref_val(val: &Val) -> bool {
    let Val::Map(m) = val else { return false };
    matches!(m.get(&Val::from("$type")), Some(Val::Str(t)) if &**t == BLOB_REF_TYPE)
}

/// True if the value contains any BlobRef anywhere in its tree.
pub fn contains_blob_ref(val: &Val) -> bool {
    match val {
        Val::Map(m) => {
            if is_blob_ref_val(val) {
                return true;
            }
            m.iter()
                .any(|(k, v)| contains_blob_ref(k) || contains_blob_ref(v))
        }
        Val::Vec(v) => v.iter().any(contains_blob_ref),
        _ => false,
    }
}

/// True if a raw JSON payload contains a BlobRef typed map anywhere. Cheap
/// pre-check for read boundaries that hold `serde_json::Value` and only pay
/// for Val conversion + rehydration when refs are actually present.
pub fn json_contains_blob_ref(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => {
            if matches!(map.get("$type"), Some(serde_json::Value::String(t)) if t == BLOB_REF_TYPE)
            {
                return true;
            }
            map.values().any(json_contains_blob_ref)
        }
        serde_json::Value::Array(items) => items.iter().any(json_contains_blob_ref),
        _ => false,
    }
}

/// Rough in-memory payload size of a Val tree; used for spill decisions and
/// metrics, not exact accounting.
pub fn estimate_val_size(val: &Val) -> usize {
    if val.check_record_shape("size estimate").is_err() {
        return usize::MAX;
    }
    let mut pending = vec![val];
    let mut size = 0usize;
    while let Some(value) = pending.pop() {
        size = size.saturating_add(match value {
            Val::Bytes(bytes) => bytes.len(),
            Val::Str(text) => text.len(),
            Val::Vec(items) => {
                pending.extend(items.iter());
                8
            }
            Val::Map(items) => {
                pending.extend(items.iter().flat_map(|(k, v)| [k, v]));
                8
            }
            _ => 8,
        });
    }
    size
}

/// Rehydration budget limits, enforced per top-level rehydrate call.
#[derive(Debug, Clone, Copy)]
pub struct RehydrateBudget {
    pub max_refs: usize,
    pub max_total_bytes: usize,
}

impl RehydrateBudget {
    pub fn from_config(config: &BlobConfig) -> Self {
        Self {
            max_refs: config.rehydrate_max_refs,
            max_total_bytes: config.rehydrate_max_total_bytes,
        }
    }
}

/// How many blobs one rehydration reads from storage at once.
const MAX_CONCURRENT_READS: usize = 16;

/// How many bytes those reads may hold between them, before they are decoded
/// into their values. A larger blob is read on its own.
const MAX_READ_BYTES: usize = 64 * 1024 * 1024;

/// What reading `object` takes of [`MAX_READ_BYTES`]. Small ones take enough
/// that no more than [`MAX_CONCURRENT_READS`] fit.
fn read_cost(object: &BlobObjectRecord) -> usize {
    usize::try_from(object.size)
        .unwrap_or(MAX_READ_BYTES)
        .clamp(MAX_READ_BYTES / MAX_CONCURRENT_READS, MAX_READ_BYTES)
}

/// References and the objects they point at, looked up together.
struct FoundRefs {
    refs: AHashMap<Uuid, BlobRefRecord>,
    objects: AHashMap<Uuid, BlobObjectRecord>,
}

impl FoundRefs {
    /// Whether a reference was recorded for the source `spilled` is of.
    fn is_from(&self, blob_ref_id: Uuid, spilled: &SpilledPayload) -> bool {
        self.refs.get(&blob_ref_id).is_some_and(|blob_ref| {
            blob_ref.source_kind == spilled.source.as_str()
                && blob_ref.source_id.as_deref() == Some(spilled.source_id.as_str())
        })
    }
}

/// The BlobRefs in `val` that are well-formed.
fn collect_valid_refs(val: &Val, refs: &mut Vec<BlobRefVal>) {
    match val {
        Val::Map(_) if is_blob_ref_val(val) => {
            refs.extend(BlobRefVal::from_val(val).ok().flatten());
        }
        Val::Map(m) => m.values().for_each(|value| collect_valid_refs(value, refs)),
        Val::Vec(items) => items.iter().for_each(|item| collect_valid_refs(item, refs)),
        _ => {}
    }
}

/// The ids of the BlobRefs in a payload's JSON.
pub fn blob_refs_in_json(json: &str) -> Vec<Uuid> {
    let mut refs = Vec::new();
    if json.contains(BLOB_REF_TYPE)
        && let Ok(payload) = serde_json::from_str(json)
    {
        collect_valid_refs(&payload, &mut refs);
    }
    refs.into_iter().map(|blob_ref| blob_ref.id).collect()
}

/// Replace the BlobRefs in `val` that `leaves` has something for, by id.
fn replace_refs_by_id(val: &mut Val, leaves: &AHashMap<Uuid, Val>) {
    if is_blob_ref_val(val) {
        let blob_ref = BlobRefVal::from_val(val).ok().flatten();
        if let Some(leaf) = blob_ref.and_then(|blob_ref| leaves.get(&blob_ref.id)) {
            *val = leaf.clone();
        }
        return;
    }
    match val {
        Val::Vec(items) => {
            for item in Arc::make_mut(items).iter_mut() {
                replace_refs_by_id(item, leaves);
            }
        }
        Val::Map(m) => {
            for (_key, value) in Arc::make_mut(m).iter_mut() {
                replace_refs_by_id(value, leaves);
            }
        }
        _ => {}
    }
}

/// Every BlobRef in `val`, in the order [`replace_refs`] replaces them.
fn collect_refs(val: &Val, max_refs: usize, refs: &mut Vec<BlobRefVal>) -> Result<(), BlobError> {
    if let Some(blob_ref) = BlobRefVal::from_val(val)? {
        if refs.len() == max_refs {
            return Err(BlobError::BudgetExceeded(format!(
                "more than {max_refs} blob refs"
            )));
        }
        refs.push(blob_ref);
        return Ok(());
    }
    match val {
        Val::Vec(items) => {
            for item in items.iter() {
                collect_refs(item, max_refs, refs)?;
            }
        }
        Val::Map(m) => {
            for value in m.values() {
                collect_refs(value, max_refs, refs)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Replace every BlobRef in `val` with the next of `leaves`.
fn replace_refs(val: &mut Val, leaves: &mut impl Iterator<Item = Val>) {
    if is_blob_ref_val(val) {
        if let Some(leaf) = leaves.next() {
            *val = leaf;
        }
        return;
    }
    match val {
        Val::Vec(items) => {
            for item in Arc::make_mut(items).iter_mut() {
                replace_refs(item, leaves);
            }
        }
        Val::Map(m) => {
            for (_k, v) in Arc::make_mut(m).iter_mut() {
                replace_refs(v, leaves);
            }
        }
        _ => {}
    }
}

/// The value a blob holds, given the encoding its reference records.
fn decode_leaf(encoding: &str, bytes: Vec<u8>) -> Result<Val, BlobError> {
    match encoding {
        ENCODING_STRING => {
            let text = String::from_utf8(bytes)
                .map_err(|_| BlobError::InvalidRef("string blob is not valid UTF-8".to_string()))?;
            Ok(Val::from(text))
        }
        ENCODING_JSON => serde_json::from_slice::<Val>(&bytes)
            .map_err(|_| BlobError::InvalidRef("json blob is not a valid value".to_string())),
        _ => Ok(Val::bytes(bytes)),
    }
}

fn val_from_payload(payload: JsonValue) -> Result<Val, BlobError> {
    serde_json::from_value(payload)
        .map_err(|e| BlobError::InvalidRef(format!("payload is not a valid Val: {e}")))
}

fn payload_from_val(val: &Val) -> Result<JsonValue, BlobError> {
    serde_json::to_value(val)
        .map_err(|e| BlobError::InvalidRef(format!("rehydrated Val is not serializable: {e}")))
}

/// Shared blob store: content-addressed writes/reads over `FileStorage` plus
/// `blob_object`/`blob_ref` tracking.
pub struct BlobStore {
    db: Arc<DatabasePool>,
    storage: Arc<dyn FileStorage>,
    config: BlobConfig,
}

impl std::fmt::Debug for BlobStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlobStore")
            .field("storage", &self.storage.storage_type())
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// A stored payload that may refer to blobs, and what they were spilled for.
#[derive(Debug)]
pub struct SpilledPayload {
    pub payload: Val,
    pub source: SpillSource,
    pub source_id: String,
    /// The references masking replaced in `payload`. The caller releases them
    /// once it has stored the payload.
    pub replaced: Vec<Uuid>,
}

/// What masking blobs again made of each, by object and encoding, for one
/// pass over a run's payloads: a value passed from call to call is one object
/// with a reference from each.
#[derive(Default)]
pub struct RemaskedBlobs(AHashMap<(Uuid, String), RemaskedBlob>);

/// How large a masked leaf may be to take its reference's place in a payload,
/// which then stays about as large as it was.
const MAX_LEAF_IN_PLACE: usize = 1024;

enum RemaskedBlob {
    Unchanged,
    /// Small enough to be stored in the payload.
    Inline(Val),
    Object {
        object: Box<BlobObjectRecord>,
        encoding: &'static str,
        preview: Option<String>,
    },
}

struct SpillStats {
    spilled_leaves: usize,
    spilled_bytes: usize,
    json_paths: Vec<String>,
}

impl BlobStore {
    pub fn new(db: Arc<DatabasePool>, storage: Arc<dyn FileStorage>, config: BlobConfig) -> Self {
        Self {
            db,
            storage,
            config,
        }
    }

    pub fn config(&self) -> &BlobConfig {
        &self.config
    }

    pub fn db(&self) -> &Arc<DatabasePool> {
        &self.db
    }

    fn scoped_db(&self, scope: &BlobScope) -> DatabasePool {
        let authority = scope
            .env_id
            .map(|env_id| crate::db::DatabaseScope::Environment {
                org_id: scope.org_id,
                env_id,
            })
            .unwrap_or(crate::db::DatabaseScope::Organization {
                org_id: scope.org_id,
            });
        self.db.with_scope(authority)
    }

    /// FileStorageContext for internal blob byte IO. user_id is nil because
    /// blob bytes never create user-facing file rows.
    fn storage_ctx(&self, scope: &BlobScope) -> FileStorageContext {
        FileStorageContext {
            db: Arc::new(self.scoped_db(scope)),
            org_id: scope.org_id,
            env_id: scope.env_id,
            user_id: Uuid::nil(),
            run_id: scope.run_id,
            run_provenance: None,
            file_max_bytes_conf: None,
        }
    }

    /// Blob bytes are only read through the backend that stored them;
    /// switching backends does not migrate blob bytes. (Writes re-home an
    /// object by storing its bytes in the configured backend, and GC only
    /// collects objects the configured backend holds.)
    fn ensure_backend(&self, object: &BlobObjectRecord) -> Result<(), BlobError> {
        let configured = self.storage.storage_type();
        if object.storage_backend == configured {
            return Ok(());
        }
        Err(BlobError::Storage(format!(
            "blob object {} is stored in the '{}' backend, but this installation uses '{}'; \
             migrate blob bytes and references before switching backends",
            object.blob_object_id, object.storage_backend, configured
        )))
    }

    /// Deterministic org/env-relative storage key for a content hash.
    fn storage_key(&self, hash: &str) -> String {
        let prefix = &self.config.storage_prefix;
        let shard = &hash[..2.min(hash.len())];
        format!("{prefix}/{HASH_ALG_BLAKE3}/{shard}/{hash}")
    }

    /// Spill all large leaves in `val`, replacing them with BlobRef maps.
    /// The caller MUST have already masked secrets in `val`.
    /// Returns the (possibly modified) value.
    pub async fn spill_large_val(
        &self,
        mut val: Val,
        scope: BlobScope,
        source: SpillSource,
        source_id: Option<&str>,
    ) -> Result<Val, BlobError> {
        if !self.config.enabled() {
            return Ok(val);
        }
        let mut stats = SpillStats {
            spilled_leaves: 0,
            spilled_bytes: 0,
            json_paths: Vec::new(),
        };
        let mut path = String::from("$");
        self.spill_in_place(&mut val, &scope, source, source_id, &mut path, &mut stats)
            .await?;
        if stats.spilled_leaves > 0 {
            tracing::debug!(
                source = source.as_str(),
                leaves = stats.spilled_leaves,
                bytes = stats.spilled_bytes,
                "spilled large val leaves to blob storage"
            );
        }
        Ok(val)
    }

    /// Store a whole value, already masked and serialized, as one blob. Takes
    /// the place of spilling its leaves, which would leave nothing to gain from
    /// when the value is many small ones.
    pub async fn spill_whole_json(
        &self,
        json: &str,
        scope: BlobScope,
        source: SpillSource,
        source_id: Option<&str>,
    ) -> Result<Val, BlobError> {
        let mut stats = SpillStats {
            spilled_leaves: 0,
            spilled_bytes: 0,
            json_paths: Vec::new(),
        };
        let blob_ref = self
            .spill_leaf(
                json.as_bytes(),
                ENCODING_JSON,
                &scope,
                source,
                source_id,
                "$",
                &mut stats,
            )
            .await?;
        tracing::debug!(
            source = source.as_str(),
            bytes = stats.spilled_bytes,
            "spilled whole value to blob storage"
        );
        Ok(blob_ref)
    }

    /// Store a whole value that other code reads back, already serialized, as
    /// one blob. Refuses a value too large to read back within the rehydration
    /// budget, so the writer finds out rather than the reader, later.
    pub async fn spill_readable_json(
        &self,
        json: &str,
        scope: BlobScope,
        source: SpillSource,
        source_id: Option<&str>,
    ) -> Result<Val, BlobError> {
        self.check_readable(json.len())?;
        self.spill_whole_json(json, scope, source, source_id).await
    }

    /// Whether a value of `size` bytes fits the rehydration budget.
    pub fn check_readable(&self, size: usize) -> Result<(), BlobError> {
        let limit = self.config.rehydrate_max_total_bytes;
        if size > limit {
            return Err(BlobError::BudgetExceeded(format!(
                "value of {size} bytes is over blob.rehydrate.max-total-bytes ({limit})"
            )));
        }
        Ok(())
    }

    /// What to store for a value that's read back whole, like a task's
    /// arguments: `json` itself, or a reference to it in one blob if it's over
    /// `blob.spill.max-inline-bytes`. A value that already looks like a
    /// reference is stored in a blob too, so reading it gives back that value.
    /// The caller reads it back with [`rehydrate_whole`].
    pub async fn spill_whole_if_large(
        &self,
        json: JsonValue,
        scope: BlobScope,
        source: SpillSource,
        source_id: Option<&str>,
    ) -> Result<JsonValue, BlobError> {
        if !self.config.enabled() {
            return Ok(json);
        }
        let text = serde_json::to_string(&json)
            .map_err(|e| BlobError::InvalidRef(format!("value is not serializable: {e}")))?;
        let looks_like_ref = json.get("$type").and_then(JsonValue::as_str) == Some(BLOB_REF_TYPE);
        if text.len() <= self.config.max_inline_bytes && !looks_like_ref {
            return Ok(json);
        }
        let blob_ref = self
            .spill_readable_json(&text, scope, source, source_id)
            .await?;
        serde_json::to_value(&blob_ref)
            .map_err(|e| BlobError::InvalidRef(format!("blob ref is not serializable: {e}")))
    }

    fn spill_in_place<'a>(
        &'a self,
        val: &'a mut Val,
        scope: &'a BlobScope,
        source: SpillSource,
        source_id: Option<&'a str>,
        path: &'a mut String,
        stats: &'a mut SpillStats,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), BlobError>> + Send + 'a>>
    {
        Box::pin(async move {
            let threshold = self.config.spill_threshold_bytes;
            match val {
                Val::Bytes(bytes) if bytes.len() >= threshold => {
                    let bytes = std::mem::take(bytes);
                    let blob_ref = self
                        .spill_leaf(
                            &bytes,
                            ENCODING_BYTES,
                            scope,
                            source,
                            source_id,
                            path,
                            stats,
                        )
                        .await?;
                    *val = blob_ref;
                }
                Val::Str(s) if s.len() >= threshold => {
                    let text = std::mem::replace(s, "".into());
                    let blob_ref = self
                        .spill_leaf(
                            text.as_bytes(),
                            ENCODING_STRING,
                            scope,
                            source,
                            source_id,
                            path,
                            stats,
                        )
                        .await?;
                    *val = blob_ref;
                }
                Val::Vec(items) => {
                    for (i, item) in Arc::make_mut(items).iter_mut().enumerate() {
                        let saved_len = path.len();
                        path.push_str(&format!("[{i}]"));
                        self.spill_in_place(item, scope, source, source_id, path, stats)
                            .await?;
                        path.truncate(saved_len);
                    }
                }
                Val::Map(m) => {
                    // Never descend into an existing BlobRef.
                    let is_ref = matches!(
                        m.get(&Val::from("$type")),
                        Some(Val::Str(t)) if &**t == BLOB_REF_TYPE
                    );
                    if is_ref {
                        return Ok(());
                    }
                    // Spill values only; map keys keep their semantics.
                    for (k, v) in Arc::make_mut(m).iter_mut() {
                        let saved_len = path.len();
                        match k {
                            Val::Str(key) => path.push_str(&format!(".{key}")),
                            _ => path.push_str(".?"),
                        }
                        self.spill_in_place(v, scope, source, source_id, path, stats)
                            .await?;
                        path.truncate(saved_len);
                    }
                }
                _ => {}
            }
            Ok(())
        })
    }

    /// Content-addressed write of one leaf; returns the BlobRef typed map.
    #[allow(clippy::too_many_arguments)]
    async fn spill_leaf(
        &self,
        bytes: &[u8],
        encoding: &str,
        scope: &BlobScope,
        source: SpillSource,
        source_id: Option<&str>,
        path: &str,
        stats: &mut SpillStats,
    ) -> Result<Val, BlobError> {
        let object = self.put_leaf(bytes, encoding, scope).await?;

        // Cap diagnostics paths.
        if stats.json_paths.len() < 20 {
            stats.json_paths.push(path.to_string());
        }
        let json_paths = JsonValue::Array(
            stats
                .json_paths
                .iter()
                .map(|p| JsonValue::String(p.clone()))
                .collect(),
        );

        stats.spilled_leaves += 1;
        stats.spilled_bytes += bytes.len();

        let preview = self.make_preview(bytes, encoding);
        self.refer_to(
            &object,
            encoding,
            preview,
            scope,
            source,
            source_id,
            &json_paths,
        )
        .await
    }

    /// Store a leaf's bytes as an object.
    async fn put_leaf(
        &self,
        bytes: &[u8],
        encoding: &str,
        scope: &BlobScope,
    ) -> Result<BlobObjectRecord, BlobError> {
        let content_type = match encoding {
            ENCODING_STRING => "text/plain",
            ENCODING_JSON => "application/json",
            _ => "application/octet-stream",
        };
        self.put_object(bytes, Some(content_type), scope).await
    }

    /// Refer to a leaf's object from a source; returns the BlobRef typed map.
    #[allow(clippy::too_many_arguments)]
    async fn refer_to(
        &self,
        object: &BlobObjectRecord,
        encoding: &str,
        preview: Option<String>,
        scope: &BlobScope,
        source: SpillSource,
        source_id: Option<&str>,
        json_paths: &JsonValue,
    ) -> Result<Val, BlobError> {
        let blob_ref = blob_db::insert_ref(
            &self.scoped_db(scope),
            object.blob_object_id,
            scope.org_id,
            scope.env_id,
            source.as_str(),
            source_id,
            Some(json_paths),
            scope.run_id,
        )
        .await?;
        Ok(BlobRefVal {
            id: blob_ref.blob_ref_id,
            object_id: object.blob_object_id,
            hash_alg: object.hash_alg.clone(),
            hash: object.hash.clone(),
            size: object.size,
            content_type: object.content_type.clone(),
            preview,
            encoding: encoding.to_string(),
        }
        .to_val())
    }

    fn make_preview(&self, bytes: &[u8], encoding: &str) -> Option<String> {
        let n = self.config.preview_max_bytes;
        if n == 0 {
            return None;
        }
        match encoding {
            ENCODING_STRING | ENCODING_JSON => {
                let text = std::str::from_utf8(bytes).ok()?;
                let mut end = n.min(text.len());
                while end > 0 && !text.is_char_boundary(end) {
                    end -= 1;
                }
                Some(text[..end].to_string())
            }
            _ => Some(BASE64.encode(&bytes[..n.min(bytes.len())])),
        }
    }

    /// Content-addressed object write: dedupe by hash, write bytes through
    /// file storage, and mark the object available.
    ///
    /// Write order is crash-safe: pending row -> storage write -> available.
    /// Orphans (pending rows without bytes, or bytes without refs) are cleaned
    /// up by GC after the grace window.
    pub async fn put_object(
        &self,
        bytes: &[u8],
        content_type: Option<&str>,
        scope: &BlobScope,
    ) -> Result<BlobObjectRecord, BlobError> {
        let db = self.scoped_db(scope);
        let hash = blake3::hash(bytes).to_hex().to_string();

        let backend = self.storage.storage_type();
        let storage_key = self.storage_key(&hash);

        // A stale pending row from a crashed writer may exist; reuse it and
        // retry the storage write rather than failing on the unique index.
        // Rows another backend holds (unmigrated objects, tombstones, failed
        // writes) are reused the same way: blobs are content-addressed, so
        // writing the bytes here and pointing the row at this backend makes
        // every existing ref to it readable again.
        let pending = match blob_db::get_object_by_hash(
            &db,
            scope.org_id,
            scope.env_id,
            HASH_ALG_BLAKE3,
            &hash,
        )
        .await?
        {
            Some(existing) => existing,
            None => {
                blob_db::insert_pending_object(
                    &db,
                    scope.org_id,
                    scope.env_id,
                    HASH_ALG_BLAKE3,
                    &hash,
                    bytes.len() as i64,
                    content_type,
                    backend,
                    &storage_key,
                )
                .await?
            }
        };

        // Dedupe hit: touch last_referenced_at BEFORE the caller inserts a ref
        // so GC's grace window cannot race a concurrent delete.
        if pending.status == object_status::AVAILABLE && pending.storage_backend == backend {
            blob_db::touch_object(&db, pending.blob_object_id).await?;
            return Ok(pending);
        }

        let ctx = self.storage_ctx(scope);
        self.storage
            .write_blob_bytes(&storage_key, bytes, content_type, &ctx)
            .await
            .map_err(BlobError::Storage)?;

        if pending.storage_backend != backend {
            blob_db::set_object_backend(&db, pending.blob_object_id, backend).await?;
        }
        blob_db::set_object_status(&db, pending.blob_object_id, object_status::AVAILABLE).await?;
        blob_db::touch_object(&db, pending.blob_object_id).await?;

        Ok(BlobObjectRecord {
            status: object_status::AVAILABLE.to_string(),
            storage_backend: backend.to_string(),
            ..pending
        })
    }

    /// Read blob bytes for an authorized ref. Authorization is by ref id and
    /// tenant scope, never by hash or storage path.
    pub async fn read_ref_bytes(
        &self,
        blob_ref_id: Uuid,
        scope: &BlobScope,
    ) -> Result<(Vec<u8>, BlobObjectRecord), BlobError> {
        let found = self.find_refs(&[blob_ref_id], scope).await?;
        let object = self.readable_object(&found, blob_ref_id, scope)?;
        let bytes = self.read_object(object).await?;
        Ok((bytes, object.clone()))
    }

    async fn find_refs(&self, ids: &[Uuid], scope: &BlobScope) -> Result<FoundRefs, BlobError> {
        let db = self.scoped_db(scope);
        let refs: AHashMap<_, _> = blob_db::get_refs_by_ids(&db, ids)
            .await?
            .into_iter()
            .map(|blob_ref| (blob_ref.blob_ref_id, blob_ref))
            .collect();
        let object_ids: Vec<Uuid> = refs.values().map(|r| r.blob_object_id).collect();
        let objects = blob_db::get_objects_by_ids(&db, &object_ids)
            .await?
            .into_iter()
            .map(|object| (object.blob_object_id, object))
            .collect();
        Ok(FoundRefs { refs, objects })
    }

    /// The object behind a reference, if `scope` may read it and this backend
    /// holds it.
    fn readable_object<'a>(
        &self,
        found: &'a FoundRefs,
        blob_ref_id: Uuid,
        scope: &BlobScope,
    ) -> Result<&'a BlobObjectRecord, BlobError> {
        let blob_ref = found
            .refs
            .get(&blob_ref_id)
            .filter(|blob_ref| blob_ref.active)
            .ok_or(BlobError::RefNotFound(blob_ref_id))?;
        if blob_ref.org_id != scope.org_id {
            return Err(BlobError::Unauthorized);
        }
        // Env check: an env-scoped caller may read org-wide refs (env_id NULL)
        // and refs in its own env, never another env's refs.
        if let Some(ref_env) = blob_ref.env_id
            && scope.env_id != Some(ref_env)
        {
            return Err(BlobError::Unauthorized);
        }

        let object = found
            .objects
            .get(&blob_ref.blob_object_id)
            .filter(|object| object.status == object_status::AVAILABLE)
            .ok_or(BlobError::ObjectNotAvailable(blob_ref.blob_object_id))?;
        self.ensure_backend(object)?;
        Ok(object)
    }

    async fn read_object(&self, object: &BlobObjectRecord) -> Result<Vec<u8>, BlobError> {
        // Read using the object's own scope: the object may be org-wide while
        // the caller is env-scoped.
        let object_scope = BlobScope {
            org_id: object.org_id,
            env_id: object.env_id,
            run_id: None,
        };
        let ctx = self.storage_ctx(&object_scope);
        let key = self.storage_key(&object.hash);
        self.storage
            .read_blob_bytes(&key, &ctx)
            .await
            .map_err(BlobError::Storage)
    }

    /// Replace every BlobRef map in `val` with its original leaf value.
    /// Fails closed: unknown refs, cross-tenant refs, unavailable objects,
    /// and budget overruns are errors.
    pub async fn rehydrate_blob_refs(
        &self,
        val: Val,
        scope: BlobScope,
        budget: RehydrateBudget,
    ) -> Result<Val, BlobError> {
        let mut refs = Vec::new();
        collect_refs(&val, budget.max_refs, &mut refs)?;
        if refs.is_empty() {
            return Ok(val);
        }
        let ids: Vec<Uuid> = refs.iter().map(|blob_ref| blob_ref.id).collect();
        let found = self.find_refs(&ids, &scope).await?;
        let room = Semaphore::new(MAX_READ_BYTES);
        self.restore(val, &refs, &found, &scope, &budget, &room)
            .await
    }

    /// `val` with its `refs`, from [`collect_refs`], replaced by what they
    /// hold. Whatever the lookup shows can't be read, or is over budget, fails
    /// before anything is read. `room` spans the reads of every value being
    /// restored alongside this one.
    async fn restore(
        &self,
        mut val: Val,
        refs: &[BlobRefVal],
        found: &FoundRefs,
        scope: &BlobScope,
        budget: &RehydrateBudget,
        room: &Semaphore,
    ) -> Result<Val, BlobError> {
        let mut blobs = Vec::with_capacity(refs.len());
        let mut total = 0usize;
        for blob_ref in refs {
            let object = self.readable_object(found, blob_ref.id, scope)?;
            total = total.saturating_add(usize::try_from(object.size).unwrap_or(usize::MAX));
            if total > budget.max_total_bytes {
                return Err(BlobError::BudgetExceeded(format!(
                    "more than {} rehydrated bytes",
                    budget.max_total_bytes
                )));
            }
            blobs.push((blob_ref.encoding.as_str(), object));
        }

        let mut leaves = Vec::with_capacity(blobs.len());
        let mut remaining = blobs.as_slice();
        while !remaining.is_empty() {
            // Take as many as fit at once. One permit request covers them all:
            // waiting for more while holding some could deadlock.
            let (mut count, mut cost) = (0, 0);
            for (_, object) in remaining {
                if cost + read_cost(object) > MAX_READ_BYTES {
                    break;
                }
                count += 1;
                cost += read_cost(object);
            }
            let (batch, rest) = remaining.split_at(count);
            remaining = rest;

            let _held = room
                .acquire_many(cost as u32)
                .await
                .expect("nothing closes the semaphore");
            let reads = batch.iter().map(|(_, object)| self.read_object(object));
            for ((encoding, _), bytes) in batch.iter().zip(join_all(reads).await) {
                leaves.push(decode_leaf(encoding, bytes?)?);
            }
        }
        replace_refs(&mut val, &mut leaves.into_iter());
        Ok(val)
    }

    /// Read a reference to a value stored whole as JSON, as that JSON: unlike a
    /// round trip through `Val`, it keeps what the writer wrote exactly. `usage`
    /// spans every reference one read returns.
    pub async fn read_whole_json(
        &self,
        blob_ref: &JsonValue,
        scope: BlobScope,
        usage: &mut RehydrateUsage,
    ) -> Result<JsonValue, BlobError> {
        let val = val_from_payload(blob_ref.clone())?;
        let parsed = BlobRefVal::from_val(&val)?
            .ok_or_else(|| BlobError::InvalidRef("not a blob ref".to_string()))?;
        if parsed.encoding != ENCODING_JSON {
            return Err(BlobError::InvalidRef(format!(
                "expected a json blob, got {}",
                parsed.encoding
            )));
        }
        let budget = RehydrateBudget::from_config(&self.config);
        usage.refs += 1;
        if usage.refs > budget.max_refs {
            return Err(BlobError::BudgetExceeded(format!(
                "more than {} blob refs",
                budget.max_refs
            )));
        }
        let (bytes, _object) = self.read_ref_bytes(parsed.id, &scope).await?;
        usage.bytes += bytes.len();
        if usage.bytes > budget.max_total_bytes {
            return Err(BlobError::BudgetExceeded(format!(
                "more than {} rehydrated bytes",
                budget.max_total_bytes
            )));
        }
        serde_json::from_slice(&bytes)
            .map_err(|_| BlobError::InvalidRef("json blob is not a valid value".to_string()))
    }

    /// Mask again what `payloads` keep in blob storage, with what their run
    /// has registered since they were spilled. An object is addressed by what
    /// it holds, and others may refer to it, so one that has to change is
    /// stored masked as another, which the payload then refers to.
    ///
    /// A payload can hold a map shaped like a reference that isn't its own:
    /// only one recorded for the payload's source is read or replaced.
    ///
    /// Returns what went wrong. Whatever could be masked has been.
    pub async fn remask_payloads(
        &self,
        payloads: &mut [&mut SpilledPayload],
        scope: &BlobScope,
        mask: &RecordMask<'_>,
        done: &mut RemaskedBlobs,
    ) -> Vec<BlobError> {
        let refs: Vec<Vec<BlobRefVal>> = payloads
            .iter()
            .map(|spilled| {
                let mut refs = Vec::new();
                collect_valid_refs(&spilled.payload, &mut refs);
                refs
            })
            .collect();
        let ids: Vec<Uuid> = refs.iter().flatten().map(|blob_ref| blob_ref.id).collect();
        if ids.is_empty() {
            return Vec::new();
        }
        let found = match self.find_refs(&ids, scope).await {
            Ok(found) => found,
            Err(error) => return vec![error],
        };
        let mut errors = Vec::new();

        // The objects to read, each once.
        let mut unread: AHashMap<(Uuid, String), &BlobObjectRecord> = AHashMap::new();
        for (spilled, refs) in payloads.iter().zip(&refs) {
            for blob_ref in refs.iter().filter(|r| found.is_from(r.id, spilled)) {
                match self.readable_object(&found, blob_ref.id, scope) {
                    Ok(object) => {
                        let key = (object.blob_object_id, blob_ref.encoding.clone());
                        if !done.0.contains_key(&key) {
                            unread.insert(key, object);
                        }
                    }
                    // Nothing else can read it either.
                    Err(error) => tracing::debug!("a spilled value wasn't masked again: {error}"),
                }
            }
        }
        let room = Semaphore::new(MAX_READ_BYTES);
        let masked: Vec<_> = unread
            .into_iter()
            .map(|(key, object)| {
                let room = &room;
                async move {
                    let _held = room
                        .acquire_many(read_cost(object) as u32)
                        .await
                        .expect("nothing closes the semaphore");
                    let masked = self.remask_object(object, &key.1, scope, mask).await;
                    (key, masked)
                }
            })
            .collect();
        let mut masked = stream::iter(masked).buffer_unordered(MAX_CONCURRENT_READS);
        while let Some((key, masked)) = masked.next().await {
            match masked {
                Ok(masked) => {
                    done.0.insert(key, masked);
                }
                Err(error) => errors.push(error),
            }
        }
        drop(masked);

        for (spilled, refs) in payloads.iter_mut().zip(refs) {
            let mut leaves: AHashMap<Uuid, Val> = AHashMap::new();
            for blob_ref in refs {
                if leaves.contains_key(&blob_ref.id) || !found.is_from(blob_ref.id, spilled) {
                    continue;
                }
                let recorded = &found.refs[&blob_ref.id];
                let key = (recorded.blob_object_id, blob_ref.encoding);
                let leaf = match done.0.get(&key) {
                    None | Some(RemaskedBlob::Unchanged) => continue,
                    Some(RemaskedBlob::Inline(leaf)) => leaf.clone(),
                    Some(RemaskedBlob::Object {
                        object,
                        encoding,
                        preview,
                    }) => {
                        let paths = recorded.json_paths.clone().unwrap_or_default();
                        let leaf = self
                            .refer_to(
                                object,
                                encoding,
                                preview.clone(),
                                scope,
                                spilled.source,
                                Some(&spilled.source_id),
                                &paths,
                            )
                            .await;
                        match leaf {
                            Ok(leaf) => leaf,
                            Err(error) => {
                                errors.push(error);
                                continue;
                            }
                        }
                    }
                };
                spilled.replaced.push(blob_ref.id);
                leaves.insert(blob_ref.id, leaf);
            }
            if !leaves.is_empty() {
                replace_refs_by_id(&mut spilled.payload, &leaves);
            }
        }
        errors
    }

    /// Mask what one object holds again, and store it if that changes it.
    async fn remask_object(
        &self,
        object: &BlobObjectRecord,
        encoding: &str,
        scope: &BlobScope,
        mask: &RecordMask<'_>,
    ) -> Result<RemaskedBlob, BlobError> {
        let bytes = self.read_object(object).await?;
        let (text, encoding) = if encoding == ENCODING_JSON {
            let json = String::from_utf8(bytes)
                .map_err(|_| BlobError::InvalidRef("json blob is not valid UTF-8".to_string()))?;
            let Some(masked) = mask.remask_json(&json) else {
                return Ok(RemaskedBlob::Unchanged);
            };
            if masked.len() <= MAX_LEAF_IN_PLACE {
                return decode_leaf(ENCODING_JSON, masked.into_bytes()).map(RemaskedBlob::Inline);
            }
            (masked, ENCODING_JSON)
        } else {
            let leaf = decode_leaf(encoding, bytes)?;
            let masked = mask.mask_val(leaf.clone());
            if masked == leaf {
                return Ok(RemaskedBlob::Unchanged);
            }
            match masked {
                Val::Str(text) if text.len() > MAX_LEAF_IN_PLACE => {
                    ((*text).to_string(), ENCODING_STRING)
                }
                masked => return Ok(RemaskedBlob::Inline(masked)),
            }
        };
        let object = Box::new(self.put_leaf(text.as_bytes(), encoding, scope).await?);
        let preview = self.make_preview(text.as_bytes(), encoding);
        Ok(RemaskedBlob::Object {
            object,
            encoding,
            preview,
        })
    }

    /// Stop holding on to a blob through one reference, so GC can collect it
    /// once it has none left.
    pub async fn release_ref(&self, blob_ref_id: Uuid, scope: BlobScope) -> Result<(), BlobError> {
        let db = self.scoped_db(&scope);
        blob_db::deactivate_ref(&db, blob_ref_id).await?;
        Ok(())
    }

    /// [`Self::release_ref`] for a reference a call's payload had. A payload can
    /// hold a map shaped like another source's, which is left alone.
    pub async fn release_call_ref(
        &self,
        blob_ref_id: Uuid,
        call_id: Uuid,
        scope: BlobScope,
    ) -> Result<(), BlobError> {
        let db = self.scoped_db(&scope);
        blob_db::deactivate_call_ref(&db, blob_ref_id, call_id).await?;
        Ok(())
    }

    /// Stop holding on to the blobs written for a value that never got stored,
    /// such as when its row's insert failed: nothing will ever read them. The
    /// caller must know no row holds them.
    pub async fn release_source(
        &self,
        scope: BlobScope,
        source: SpillSource,
        source_id: &str,
    ) -> Result<(), BlobError> {
        let db = self.scoped_db(&scope);
        blob_db::deactivate_refs_by_source(
            &db,
            scope.org_id,
            scope.env_id,
            source.as_str(),
            source_id,
        )
        .await?;
        Ok(())
    }

    /// JSON-level rehydration for read boundaries that hold persisted
    /// `serde_json::Value` payloads (API responses, UI reads). Round-trips
    /// through `Val` so spilled leaves are restored with the same JSON shape
    /// they would have had inline.
    pub async fn rehydrate_json(
        &self,
        value: serde_json::Value,
        scope: BlobScope,
        budget: RehydrateBudget,
    ) -> Result<serde_json::Value, BlobError> {
        let val = val_from_payload(value)?;
        payload_from_val(&self.rehydrate_blob_refs(val, scope, budget).await?)
    }

    /// As [`Self::rehydrate_json`] for the payloads of a page, in place: one
    /// lookup covers them all, and their blobs are read side by side. Each has
    /// `budget` to itself. One that fails keeps its references and returns its
    /// error, and doesn't affect the others.
    pub async fn rehydrate_json_page(
        &self,
        payloads: Vec<&mut JsonValue>,
        scope: BlobScope,
        budget: RehydrateBudget,
    ) -> Vec<BlobError> {
        let mut errors = Vec::new();
        let mut spilled = Vec::new();
        let mut ids = Vec::new();
        for payload in payloads {
            if !json_contains_blob_ref(payload) {
                continue;
            }
            let mut refs = Vec::new();
            let parsed = val_from_payload(payload.clone()).and_then(|val| {
                collect_refs(&val, budget.max_refs, &mut refs)?;
                Ok(val)
            });
            match parsed {
                Ok(val) => {
                    ids.extend(refs.iter().map(|blob_ref| blob_ref.id));
                    spilled.push((payload, val, refs));
                }
                Err(e) => errors.push(e),
            }
        }
        if spilled.is_empty() {
            return errors;
        }
        let found = match self.find_refs(&ids, &scope).await {
            Ok(found) => found,
            Err(e) => {
                errors.push(e);
                return errors;
            }
        };

        let room = Semaphore::new(MAX_READ_BYTES);
        let (found, scope, budget, room) = (&found, &scope, &budget, &room);
        let restores: Vec<_> = spilled
            .into_iter()
            .map(|(payload, val, refs)| async move {
                let val = self.restore(val, &refs, found, scope, budget, room).await?;
                *payload = payload_from_val(&val)?;
                Ok::<_, BlobError>(())
            })
            .collect();
        let mut restores = stream::iter(restores).buffer_unordered(MAX_CONCURRENT_READS);
        while let Some(restored) = restores.next().await {
            errors.extend(restored.err());
        }
        errors
    }

    /// Physically delete GC candidate objects: no active refs, past the grace
    /// window. Deletes storage bytes first, then marks the row deleted.
    /// Returns the number of objects deleted.
    pub async fn gc_objects(
        &self,
        grace_cutoff: chrono::DateTime<chrono::Utc>,
        limit: i64,
    ) -> Result<usize, BlobError> {
        let db = self.db.with_scope(crate::db::DatabaseScope::Maintenance {
            operation: crate::db::MaintenanceOperation::BlobGc,
            org_id: None,
        });
        let candidates =
            blob_db::gc_candidate_objects(&db, self.storage.storage_type(), grace_cutoff, limit)
                .await?;
        let mut deleted = 0;
        for object in candidates {
            // Re-check active refs right before delete: a dedupe hit may have
            // touched + ref'd the object after candidate selection.
            if blob_db::count_active_refs(&db, object.blob_object_id).await? > 0 {
                continue;
            }
            let refreshed = blob_db::get_object_by_id(&db, object.blob_object_id).await?;
            if let Some(refreshed) = &refreshed
                && refreshed.last_referenced_at >= grace_cutoff
            {
                continue;
            }

            blob_db::set_object_status(&db, object.blob_object_id, object_status::DELETE_PENDING)
                .await?;

            let object_scope = BlobScope {
                org_id: object.org_id,
                env_id: object.env_id,
                run_id: None,
            };
            let ctx = self.storage_ctx(&object_scope);
            let key = self.storage_key(&object.hash);
            if let Err(e) = self.storage.delete_blob_bytes(&key, &ctx).await {
                tracing::warn!(
                    blob_object_id = %object.blob_object_id,
                    error = %e,
                    "failed to delete blob bytes; leaving object delete_pending for retry"
                );
                continue;
            }

            blob_db::set_object_status(&db, object.blob_object_id, object_status::DELETED).await?;
            deleted += 1;
        }
        Ok(deleted)
    }
}

/// Read back a value stored with [`BlobStore::spill_whole_if_large`]: the value
/// itself, unless it's a reference. Fails closed, as code reads the result: a
/// reference that can't be read is an error, not a value to hand to it.
pub async fn rehydrate_whole(
    store: Option<&BlobStore>,
    val: Val,
    scope: BlobScope,
) -> Result<Val, BlobError> {
    if !is_blob_ref_val(&val) {
        return Ok(val);
    }
    let store = store.ok_or_else(|| {
        BlobError::Storage("the value is in blob storage, which is not configured".to_string())
    })?;
    let budget = RehydrateBudget::from_config(store.config());
    store.rehydrate_blob_refs(val, scope, budget).await
}

/// What one read has rehydrated so far, against its budget.
#[derive(Default)]
pub struct RehydrateUsage {
    refs: usize,
    bytes: usize,
}

/// Build a shared BlobStore from hot config if blob storage is active.
/// Returns None when `blob.mode` is not `service` or storage cannot be built,
/// so callers can plumb `Option<Arc<BlobStore>>` and no-op when disabled.
pub async fn blob_store_from_conf(db: Arc<DatabasePool>, conf: &Val) -> Option<Arc<BlobStore>> {
    let config = BlobConfig::from_conf(conf);
    if !config.enabled() {
        return None;
    }
    match crate::file_storage::file_storage_from_config(conf).await {
        Ok(storage) => Some(Arc::new(BlobStore::new(db, Arc::from(storage), config))),
        Err(e) => {
            tracing::warn!(error = %e, "blob spill enabled but file storage init failed; disabling blob spill");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_storage::LocalFileStorage;
    use crate::val;

    fn test_config() -> BlobConfig {
        BlobConfig {
            mode: BlobMode::Service,
            spill_threshold_bytes: 1024,
            ..BlobConfig::default()
        }
    }

    async fn test_store() -> (BlobStore, BlobScope, tempfile::TempDir) {
        let db = Arc::new(crate::db::test_db().await);
        let temp_dir = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(LocalFileStorage::new(temp_dir.path().to_path_buf()));
        let store = BlobStore::new(db, storage, test_config());
        let scope = BlobScope {
            org_id: Uuid::now_v7(),
            env_id: Some(Uuid::now_v7()),
            run_id: None,
        };
        (store, scope, temp_dir)
    }

    #[test]
    fn a_write_gets_longer_the_larger_it_is_up_to_a_limit() {
        use std::time::Duration;
        let base = Duration::from_secs(5);
        assert_eq!(timeout_for_size(base, 0), base);
        assert_eq!(timeout_for_size(base, 512 * 1024), base);
        assert_eq!(
            timeout_for_size(base, 48 * 1024 * 1024),
            Duration::from_secs(53)
        );
        assert_eq!(
            timeout_for_size(base, usize::MAX / 2),
            Duration::from_secs(300)
        );
        let long = Duration::from_secs(600);
        assert_eq!(timeout_for_size(long, usize::MAX / 2), long);
    }

    #[tokio::test]
    async fn a_large_value_read_back_whole_is_the_value_it_was() {
        let (store, scope, _dir) = test_store().await;
        let row = val!({
            "price": (Val::Dec(fastnum::D256::from(19.5))),
            "body": (Val::bytes(vec![0u8, 159, 146, 150])),
            "typed": {"$type": "::demo/Thing", "$val": {"id": 1}},
            "none": (Val::Null),
        });
        let value = Val::vec(vec![row; 30_000]);
        let json = serde_json::to_value(&value).unwrap();

        let stored = store
            .spill_whole_if_large(json, scope, SpillSource::TaskArgs, Some("task"))
            .await
            .unwrap();
        let stored: Val = serde_json::from_value(stored).unwrap();
        assert!(is_blob_ref_val(&stored));

        let restored = rehydrate_whole(Some(&store), stored, scope).await.unwrap();
        assert_eq!(restored, value);
    }

    #[tokio::test]
    async fn a_small_value_read_back_whole_stays_as_it_is() {
        let (store, scope, _dir) = test_store().await;
        let json = serde_json::json!({"id": 1});
        let stored = store
            .spill_whole_if_large(json.clone(), scope, SpillSource::TaskArgs, Some("task"))
            .await
            .unwrap();
        assert_eq!(stored, json);
    }

    #[tokio::test]
    async fn a_value_that_looks_like_a_reference_reads_back_as_itself() {
        let (store, scope, _dir) = test_store().await;
        let lookalike = BlobRefVal {
            id: Uuid::now_v7(),
            object_id: Uuid::now_v7(),
            hash_alg: HASH_ALG_BLAKE3.to_string(),
            hash: "abc123".to_string(),
            size: 1,
            content_type: None,
            preview: None,
            encoding: ENCODING_JSON.to_string(),
        }
        .to_val();
        let stored = store
            .spill_whole_if_large(
                serde_json::to_value(&lookalike).unwrap(),
                scope,
                SpillSource::TaskArgs,
                Some("task"),
            )
            .await
            .unwrap();
        let stored: Val = serde_json::from_value(stored).unwrap();
        assert_ne!(stored, lookalike);
        let restored = rehydrate_whole(Some(&store), stored, scope).await.unwrap();
        assert_eq!(restored, lookalike);
    }

    #[tokio::test]
    async fn a_value_too_large_to_read_back_is_refused_when_written() {
        let (mut store, scope, _dir) = test_store().await;
        store.config.rehydrate_max_total_bytes = 2 * 1024 * 1024;
        let json = serde_json::to_value(Val::vec(vec![Val::Int(0); 2_000_000])).unwrap();
        let refused = store
            .spill_whole_if_large(json, scope, SpillSource::TaskArgs, Some("task"))
            .await;
        assert!(matches!(refused, Err(BlobError::BudgetExceeded(_))));
    }

    #[tokio::test]
    async fn a_reference_without_blob_storage_is_an_error_not_a_value() {
        let (store, scope, _dir) = test_store().await;
        let json = serde_json::to_value(Val::vec(vec![Val::Int(0); 2_000_000])).unwrap();
        let stored = store
            .spill_whole_if_large(json, scope, SpillSource::TaskArgs, Some("task"))
            .await
            .unwrap();
        let stored: Val = serde_json::from_value(stored).unwrap();
        assert!(rehydrate_whole(None, stored, scope).await.is_err());
    }

    fn large_bytes(seed: u8, len: usize) -> Vec<u8> {
        (0..len).map(|i| seed.wrapping_add(i as u8)).collect()
    }

    #[test]
    fn test_blob_ref_val_round_trip() {
        let original = BlobRefVal {
            id: Uuid::now_v7(),
            object_id: Uuid::now_v7(),
            hash_alg: HASH_ALG_BLAKE3.to_string(),
            hash: "abc123".to_string(),
            size: 5242880,
            content_type: Some("application/octet-stream".to_string()),
            preview: Some("cHJldmlldw==".to_string()),
            encoding: ENCODING_BYTES.to_string(),
        };
        let val = original.to_val();
        assert!(is_blob_ref_val(&val));
        assert!(contains_blob_ref(&val));

        let parsed = BlobRefVal::from_val(&val).unwrap().unwrap();
        assert_eq!(parsed.id, original.id);
        assert_eq!(parsed.object_id, original.object_id);
        assert_eq!(parsed.hash, original.hash);
        assert_eq!(parsed.size, original.size);
        assert_eq!(parsed.content_type, original.content_type);
        assert_eq!(parsed.preview, original.preview);
        assert_eq!(parsed.encoding, original.encoding);
    }

    #[test]
    fn test_blob_ref_json_wire_format() {
        let blob_ref = BlobRefVal {
            id: Uuid::nil(),
            object_id: Uuid::nil(),
            hash_alg: HASH_ALG_BLAKE3.to_string(),
            hash: "deadbeef".to_string(),
            size: 42,
            content_type: None,
            preview: None,
            encoding: ENCODING_BYTES.to_string(),
        };
        let json = serde_json::to_value(blob_ref.to_val()).unwrap();
        assert_eq!(json["$type"], BLOB_REF_TYPE);
        assert_eq!(json["$val"]["hash-alg"], "blake3");
        assert_eq!(json["$val"]["hash"], "deadbeef");
        assert_eq!(json["$val"]["size"], 42);
        assert_eq!(json["$val"]["encoding"], "bytes");
    }

    #[test]
    fn test_non_blob_ref_vals() {
        assert!(!is_blob_ref_val(&val!({"a": 1})));
        assert!(!is_blob_ref_val(&Val::Int(5)));
        assert!(!contains_blob_ref(&val!({"nested": {"x": [1, 2]}})));
        assert!(BlobRefVal::from_val(&val!({"a": 1})).unwrap().is_none());
    }

    #[test]
    fn test_forged_blob_ref_map_is_malformed() {
        // Claims the type but has no valid fields: must be an error, not None.
        let mut m = ValIndexMap::default();
        m.insert(Val::from("$type"), Val::from(BLOB_REF_TYPE));
        m.insert(Val::from("$val"), val!({"id": "not-a-uuid"}));
        let forged = Val::map(m);
        assert!(BlobRefVal::from_val(&forged).is_err());
    }

    #[test]
    fn test_json_contains_blob_ref() {
        let plain = serde_json::json!({"a": [1, {"b": "x"}]});
        assert!(!json_contains_blob_ref(&plain));

        let with_ref = serde_json::json!({
            "outer": [{
                "$type": BLOB_REF_TYPE,
                "$val": {"id": "x"},
            }],
        });
        assert!(json_contains_blob_ref(&with_ref));
    }

    #[tokio::test]
    async fn test_rehydrate_json_round_trip() {
        let (store, scope, _tmp) = test_store().await;
        let text = "j".repeat(4096);
        let original = val!({"body": Val::from(text.clone()), "n": 1});

        let spilled = store
            .spill_large_val(original.clone(), scope, SpillSource::RunResult, Some("r1"))
            .await
            .unwrap();
        let spilled_json = serde_json::to_value(&spilled).unwrap();
        assert!(json_contains_blob_ref(&spilled_json));

        let rehydrated_json = store
            .rehydrate_json(
                spilled_json,
                scope,
                RehydrateBudget::from_config(store.config()),
            )
            .await
            .unwrap();
        assert!(!json_contains_blob_ref(&rehydrated_json));
        assert_eq!(rehydrated_json, serde_json::to_value(&original).unwrap());
        assert_eq!(rehydrated_json["body"], serde_json::json!(text));
    }

    #[test]
    fn counts_the_json_large_strings_would_leave_behind() {
        let measure = json_bytes_outside_large_strings;
        assert_eq!(measure(r#"{"a":1}"#, 10), 7);
        let long = "x".repeat(20);
        let json = format!(r#"{{"a":"{long}","b":"short"}}"#);
        assert_eq!(measure(&json, 10), json.len() - 20);
        // An escaped quote doesn't end a string, and an escaped backslash
        // doesn't escape the quote after it.
        let json = format!(r#"["{long}\"{long}","\\",1]"#);
        assert_eq!(measure(&json, 10), json.len() - 42);
        assert_eq!(measure("", 10), 0);
        assert_eq!(measure(r#""unterminated"#, 3), 13);
    }

    #[test]
    fn counts_the_value_large_leaves_would_leave_behind() {
        let measure = val_bytes_outside_large_leaves;
        let long = Val::from("x".repeat(20));
        assert_eq!(measure(&long, 10), 0);
        assert_eq!(measure(&Val::bytes(vec![0; 20]), 10), 0);
        assert_eq!(measure(&Val::from("short"), 10), 5);
        let many = Val::vec(vec![Val::from("short"); 4]);
        assert_eq!(measure(&many, 10), 8 + 4 * 5);
        let map = crate::val!({"key": long});
        assert_eq!(measure(&map, 10), 8 + 3);
    }

    #[test]
    fn test_estimate_val_size() {
        assert_eq!(estimate_val_size(&Val::bytes(vec![0u8; 100])), 100);
        assert_eq!(estimate_val_size(&Val::from("hello")), 5);
        assert!(estimate_val_size(&val!({"k": [1, 2, 3]})) > 8);
    }

    #[tokio::test]
    async fn test_spill_below_threshold_stays_inline() {
        let (store, scope, _tmp) = test_store().await;
        let small = val!({
            "data": Val::bytes(vec![1u8; 100]),
            "text": "short",
        });
        let result = store
            .spill_large_val(small.clone(), scope, SpillSource::CallArgs, Some("c1"))
            .await
            .unwrap();
        assert_eq!(result, small);
        assert!(!contains_blob_ref(&result));
    }

    #[tokio::test]
    async fn test_blob_objects_from_another_backend_are_refused() {
        let (store, scope, _tmp) = test_store().await;
        let payload = large_bytes(3, 4096);
        let spilled = store
            .spill_large_val(
                val!({"data": Val::bytes(payload.clone())}),
                scope,
                SpillSource::CallArgs,
                Some("c1"),
            )
            .await
            .unwrap();

        // Simulate an installation that switched backends without migrating.
        let crate::db::DatabasePool::Sqlite(pool) = store.db.as_ref() else {
            panic!("test db is sqlite");
        };
        let set_foreign = async || {
            sqlx::query("UPDATE blob_object SET storage_backend = 's3'")
                .execute(pool)
                .await
                .unwrap();
        };
        set_foreign().await;
        let budget = RehydrateBudget::from_config(store.config());

        // Reads refuse the foreign object instead of routing it through the
        // configured backend.
        assert!(
            store
                .rehydrate_blob_refs(spilled.clone(), scope, budget)
                .await
                .is_err()
        );

        // Writing the same content re-homes the object (blobs are
        // content-addressed), which makes the existing ref readable again.
        let object = store.put_object(&payload, None, &scope).await.unwrap();
        assert_eq!(object.storage_backend, "local");
        assert!(
            store
                .rehydrate_blob_refs(spilled, scope, budget)
                .await
                .is_ok()
        );

        // GC never selects objects another backend holds, so they can't
        // crowd native garbage out of a batch.
        set_foreign().await;
        sqlx::query("UPDATE blob_ref SET active = 0")
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(
            store
                .gc_objects(chrono::Utc::now() + chrono::Duration::days(1), 10)
                .await
                .unwrap(),
            0
        );
        let (status, backend): (String, String) =
            sqlx::query_as("SELECT status, storage_backend FROM blob_object")
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!((status.as_str(), backend.as_str()), ("available", "s3"));
    }

    #[tokio::test]
    async fn test_spill_and_rehydrate_bytes_round_trip() {
        let (store, scope, _tmp) = test_store().await;
        let payload = large_bytes(7, 4096);
        let original = val!({
            "meta": {"name": "x"},
            "data": Val::bytes(payload.clone()),
        });

        let spilled = store
            .spill_large_val(original.clone(), scope, SpillSource::CallArgs, Some("c1"))
            .await
            .unwrap();
        assert!(contains_blob_ref(&spilled));
        // Small siblings unchanged.
        assert_eq!(spilled.get("meta.name"), Some(Val::from("x")));
        // The large leaf is now a compact ref.
        assert!(estimate_val_size(&spilled) < 2048);

        let rehydrated = store
            .rehydrate_blob_refs(spilled, scope, RehydrateBudget::from_config(store.config()))
            .await
            .unwrap();
        assert_eq!(rehydrated, original);
    }

    #[tokio::test]
    async fn test_spill_and_rehydrate_string_round_trip() {
        let (store, scope, _tmp) = test_store().await;
        let text = "héllo wörld ".repeat(500);
        let original = val!({"body": Val::from(text.clone())});

        let spilled = store
            .spill_large_val(original.clone(), scope, SpillSource::EventData, Some("e1"))
            .await
            .unwrap();
        assert!(contains_blob_ref(&spilled));

        // String previews must be valid UTF-8 prefixes.
        let ref_val = spilled.get("body").unwrap();
        let parsed = BlobRefVal::from_val(&ref_val).unwrap().unwrap();
        assert_eq!(parsed.encoding, ENCODING_STRING);
        assert!(text.starts_with(parsed.preview.as_deref().unwrap()));

        let rehydrated = store
            .rehydrate_blob_refs(spilled, scope, RehydrateBudget::from_config(store.config()))
            .await
            .unwrap();
        assert_eq!(rehydrated, original);
    }

    #[tokio::test]
    async fn test_spill_whole_json_restores_the_value() {
        let (store, scope, _tmp) = test_store().await;
        let rows: Vec<Val> = (0..50)
            .map(|i| crate::val!({"id": i, "note": "a \"quoted\" note", "zip": "02134"}))
            .collect();
        let original = Val::vec(rows);
        let json = serde_json::to_string(&original).unwrap();

        let spilled = store
            .spill_whole_json(&json, scope, SpillSource::CallReturn, Some("c1"))
            .await
            .unwrap();
        let blob_ref = BlobRefVal::from_val(&spilled).unwrap().expect("a blob ref");
        assert_eq!(blob_ref.encoding, ENCODING_JSON);
        assert_eq!(blob_ref.size as usize, json.len());
        assert_eq!(blob_ref.content_type.as_deref(), Some("application/json"));
        assert!(json.starts_with(blob_ref.preview.as_deref().unwrap()));

        let budget = RehydrateBudget::from_config(store.config());
        let restored = store
            .rehydrate_blob_refs(spilled.clone(), scope, budget)
            .await
            .unwrap();
        assert_eq!(restored, original);

        // The JSON read path gives what an inline payload would have.
        let as_json: serde_json::Value = serde_json::to_value(&spilled).unwrap();
        let restored = store.rehydrate_json(as_json, scope, budget).await.unwrap();
        assert_eq!(restored, serde_json::to_value(&original).unwrap());
    }

    #[tokio::test]
    async fn test_rehydrating_a_bad_json_blob_is_an_error() {
        let (store, scope, _tmp) = test_store().await;
        let spilled = store
            .spill_whole_json("not json", scope, SpillSource::CallReturn, Some("c1"))
            .await
            .unwrap();
        let budget = RehydrateBudget::from_config(store.config());
        assert!(matches!(
            store.rehydrate_blob_refs(spilled, scope, budget).await,
            Err(BlobError::InvalidRef(_))
        ));
    }

    #[test]
    fn test_max_inline_config_cannot_pass_the_hard_limit() {
        let conf = crate::val!({"blob": {"spill": {"max-inline-bytes": 1_000_000_000}}});
        assert_eq!(
            BlobConfig::from_conf(&conf).max_inline_bytes,
            MAX_INLINE_HARD_LIMIT_BYTES
        );
        assert_eq!(
            BlobConfig::from_conf(&Val::map_empty()).max_inline_bytes,
            MAX_INLINE_DEFAULT_BYTES
        );
    }

    #[tokio::test]
    async fn test_spill_nested_and_vec() {
        let (store, scope, _tmp) = test_store().await;
        let original = val!({
            "list": [
                {"blob": Val::bytes(large_bytes(1, 2048))},
                {"blob": Val::bytes(large_bytes(2, 2048))},
            ],
        });
        let spilled = store
            .spill_large_val(original.clone(), scope, SpillSource::RunResult, Some("r1"))
            .await
            .unwrap();
        let rehydrated = store
            .rehydrate_blob_refs(spilled, scope, RehydrateBudget::from_config(store.config()))
            .await
            .unwrap();
        assert_eq!(rehydrated, original);
    }

    #[tokio::test]
    async fn test_dedupe_same_content_one_object() {
        let (store, scope, _tmp) = test_store().await;
        let payload = large_bytes(9, 3000);
        let original = val!({
            "a": Val::bytes(payload.clone()),
            "b": Val::bytes(payload.clone()),
        });
        let spilled = store
            .spill_large_val(original, scope, SpillSource::CallArgs, Some("c2"))
            .await
            .unwrap();

        let ref_a = BlobRefVal::from_val(&spilled.get("a").unwrap())
            .unwrap()
            .unwrap();
        let ref_b = BlobRefVal::from_val(&spilled.get("b").unwrap())
            .unwrap()
            .unwrap();
        // Same content: one object, and one ref row per (source, object).
        assert_eq!(ref_a.object_id, ref_b.object_id);
        assert_eq!(ref_a.id, ref_b.id);
        assert_eq!(
            blob_db::count_active_refs(store.db(), ref_a.object_id)
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn test_rehydrate_cross_org_rejected() {
        let (store, scope, _tmp) = test_store().await;
        let original = val!({"data": Val::bytes(large_bytes(3, 2048))});
        let spilled = store
            .spill_large_val(original, scope, SpillSource::CallArgs, Some("c3"))
            .await
            .unwrap();

        let other_scope = BlobScope {
            org_id: Uuid::now_v7(),
            env_id: scope.env_id,
            run_id: None,
        };
        let err = store
            .rehydrate_blob_refs(
                spilled,
                other_scope,
                RehydrateBudget::from_config(store.config()),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, BlobError::Unauthorized));
    }

    #[tokio::test]
    async fn test_rehydrate_cross_env_rejected() {
        let (store, scope, _tmp) = test_store().await;
        let original = val!({"data": Val::bytes(large_bytes(4, 2048))});
        let spilled = store
            .spill_large_val(original, scope, SpillSource::CallArgs, Some("c4"))
            .await
            .unwrap();

        let other_scope = BlobScope {
            org_id: scope.org_id,
            env_id: Some(Uuid::now_v7()),
            run_id: None,
        };
        let err = store
            .rehydrate_blob_refs(
                spilled,
                other_scope,
                RehydrateBudget::from_config(store.config()),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, BlobError::Unauthorized));
    }

    #[tokio::test]
    async fn test_rehydrate_forged_ref_fails_closed() {
        let (store, scope, _tmp) = test_store().await;
        let forged = BlobRefVal {
            id: Uuid::now_v7(),
            object_id: Uuid::now_v7(),
            hash_alg: HASH_ALG_BLAKE3.to_string(),
            hash: "0".repeat(64),
            size: 10,
            content_type: None,
            preview: None,
            encoding: ENCODING_BYTES.to_string(),
        }
        .to_val();
        let err = store
            .rehydrate_blob_refs(forged, scope, RehydrateBudget::from_config(store.config()))
            .await
            .unwrap_err();
        assert!(matches!(err, BlobError::RefNotFound(_)));
    }

    #[tokio::test]
    async fn test_rehydrate_ref_budget_enforced() {
        let (store, scope, _tmp) = test_store().await;
        let original = val!({
            "a": Val::bytes(large_bytes(5, 2048)),
            "b": Val::bytes(large_bytes(6, 2048)),
        });
        let spilled = store
            .spill_large_val(original, scope, SpillSource::CallArgs, Some("c5"))
            .await
            .unwrap();

        let budget = RehydrateBudget {
            max_refs: 1,
            max_total_bytes: usize::MAX,
        };
        let err = store
            .rehydrate_blob_refs(spilled, scope, budget)
            .await
            .unwrap_err();
        assert!(matches!(err, BlobError::BudgetExceeded(_)));
    }

    #[tokio::test]
    async fn test_rehydrate_byte_budget_enforced() {
        let (store, scope, _tmp) = test_store().await;
        let original = val!({"a": Val::bytes(large_bytes(5, 4096))});
        let spilled = store
            .spill_large_val(original, scope, SpillSource::CallArgs, Some("c6"))
            .await
            .unwrap();

        let budget = RehydrateBudget {
            max_refs: 100,
            max_total_bytes: 1024,
        };
        let err = store
            .rehydrate_blob_refs(spilled, scope, budget)
            .await
            .unwrap_err();
        assert!(matches!(err, BlobError::BudgetExceeded(_)));
    }

    /// Everything in a list's page is restored as it would be alone, whatever
    /// else the page holds.
    #[tokio::test]
    async fn a_page_restores_what_it_can_and_leaves_the_rest() {
        let (mut store, scope, dir) = test_store().await;
        store.config.rehydrate_max_refs = 3;
        store.config.rehydrate_max_total_bytes = 10_000;
        let budget = RehydrateBudget::from_config(store.config());
        let other_env = BlobScope {
            env_id: Some(Uuid::now_v7()),
            ..scope
        };
        let other_org = BlobScope {
            org_id: Uuid::now_v7(),
            ..scope
        };
        let spill = async |val: Val, scope: BlobScope, source_id: &str| {
            let spilled = store
                .spill_large_val(val, scope, SpillSource::RunResult, Some(source_id))
                .await
                .unwrap();
            serde_json::to_value(&spilled).unwrap()
        };
        let text = |seed: &str| Val::from(seed.repeat(2000));

        // (what the row holds, what the page shows; None if that stays as it is)
        let mut rows: Vec<(JsonValue, Option<Val>)> = Vec::new();
        for (id, val) in [
            ("inline", val!({"ok": true})),
            (
                "nested",
                val!({"a": [1, {"b": (text("é"))}], "c": (Val::bytes(large_bytes(1, 3000))), "d": null}),
            ),
            ("same twice", val!([(text("x")), "small", (text("x"))])),
            // Each payload has the byte budget to itself.
            ("within budget", val!({"a": (Val::from("b".repeat(9000)))})),
        ] {
            rows.push((spill(val.clone(), scope, id).await, Some(val)));
        }
        let whole = val!({"rows": [1, 2, {"x": 3}]});
        let whole_ref = store
            .spill_whole_json(
                &serde_json::to_string(&whole).unwrap(),
                scope,
                SpillSource::RunResult,
                Some("whole"),
            )
            .await
            .unwrap();
        rows.push((serde_json::to_value(&whole_ref).unwrap(), Some(whole)));

        rows.push((spill(text("e"), other_env, "env").await, None));
        rows.push((spill(text("o"), other_org, "org").await, None));
        rows.push((
            spill(
                val!([(text("p")), (Val::from("q".repeat(8500)))]),
                scope,
                "bytes",
            )
            .await,
            None,
        ));
        let four = val!([(text("1")), (text("2")), (text("3")), (text("4"))]);
        rows.push((spill(four, scope, "refs").await, None));
        rows.push((spill(text("r"), scope, "released").await, None));
        store
            .release_source(scope, SpillSource::RunResult, "released")
            .await
            .unwrap();
        let gone = spill(text("g"), scope, "gone").await;
        let hash = gone["$val"]["hash"].as_str().unwrap();
        let path = LocalFileStorage::new(dir.path().to_path_buf())
            .write_blob_bytes(
                &store.storage_key(hash),
                b"",
                None,
                &store.storage_ctx(&scope),
            )
            .await
            .unwrap();
        std::fs::remove_file(path).unwrap();
        rows.push((gone, None));
        rows.push((
            serde_json::json!({"$type": BLOB_REF_TYPE, "$val": {"id": "not-a-uuid"}}),
            None,
        ));

        let mut page: Vec<JsonValue> = rows.iter().map(|(stored, _)| stored.clone()).collect();
        let errors = store
            .rehydrate_json_page(page.iter_mut().collect(), scope, budget)
            .await;
        assert_eq!(
            errors.len(),
            rows.iter().filter(|(_, v)| v.is_none()).count()
        );
        for (shown, (stored, restored)) in page.iter().zip(rows) {
            let expected = match &restored {
                Some(val) => serde_json::to_value(val).unwrap(),
                None => stored.clone(),
            };
            assert_eq!(*shown, expected);
            let alone = store.rehydrate_json(stored, scope, budget).await;
            assert_eq!(alone.ok(), restored.map(|_| expected));
        }

        assert!(
            store
                .rehydrate_json_page(Vec::new(), scope, budget)
                .await
                .is_empty()
        );
    }

    /// Local storage whose reads wait until `together` of them are waiting.
    struct GatedStorage {
        inner: LocalFileStorage,
        together: tokio::sync::Barrier,
        reading: std::sync::atomic::AtomicUsize,
        most: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl FileStorage for GatedStorage {
        async fn write_file(
            &self,
            _: &str,
            _: &[u8],
            _: Option<&str>,
            _: &FileStorageContext,
        ) -> Result<crate::file_storage::FileMetadata, String> {
            unimplemented!()
        }
        async fn write_file_if(
            &self,
            _: &str,
            _: &[u8],
            _: Option<&str>,
            _: Option<&str>,
            _: &FileStorageContext,
        ) -> Result<Option<crate::file_storage::FileMetadata>, String> {
            unimplemented!()
        }
        async fn read_file(&self, _: &str, _: &FileStorageContext) -> Result<Vec<u8>, String> {
            unimplemented!()
        }
        async fn delete_file(&self, _: &str, _: &FileStorageContext) -> Result<bool, String> {
            unimplemented!()
        }
        async fn file_exists(&self, _: &str, _: &FileStorageContext) -> Result<bool, String> {
            unimplemented!()
        }
        async fn get_file_metadata(
            &self,
            _: &str,
            _: &FileStorageContext,
        ) -> Result<crate::file_storage::FileMetadata, String> {
            unimplemented!()
        }
        async fn list_files(
            &self,
            _: &str,
            _: &FileStorageContext,
        ) -> Result<Vec<crate::file_storage::FileMetadata>, String> {
            unimplemented!()
        }
        fn storage_type(&self) -> &str {
            self.inner.storage_type()
        }
        async fn write_blob_bytes(
            &self,
            key: &str,
            content: &[u8],
            content_type: Option<&str>,
            ctx: &FileStorageContext,
        ) -> Result<String, String> {
            self.inner
                .write_blob_bytes(key, content, content_type, ctx)
                .await
        }
        async fn read_blob_bytes(
            &self,
            key: &str,
            ctx: &FileStorageContext,
        ) -> Result<Vec<u8>, String> {
            use std::sync::atomic::Ordering::SeqCst;
            self.most
                .fetch_max(self.reading.fetch_add(1, SeqCst) + 1, SeqCst);
            self.together.wait().await;
            let bytes = self.inner.read_blob_bytes(key, ctx).await;
            self.reading.fetch_sub(1, SeqCst);
            bytes
        }
    }

    async fn gated_store(together: usize) -> (BlobStore, Arc<GatedStorage>, tempfile::TempDir) {
        let dir = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(GatedStorage {
            inner: LocalFileStorage::new(dir.path().to_path_buf()),
            together: tokio::sync::Barrier::new(together),
            reading: Default::default(),
            most: Default::default(),
        });
        let db = Arc::new(crate::db::test_db().await);
        let store = BlobStore::new(db, storage.clone(), test_config());
        (store, storage, dir)
    }

    /// 48 blobs, in one value or one in each of a page's payloads, are read 16
    /// at a time: fewer never get past the gate, and more are counted.
    #[tokio::test]
    async fn blobs_are_read_side_by_side_up_to_the_limit() {
        let (store, storage, _dir) = gated_store(MAX_CONCURRENT_READS).await;
        let scope = BlobScope {
            org_id: Uuid::now_v7(),
            env_id: Some(Uuid::now_v7()),
            run_id: None,
        };
        let budget = RehydrateBudget::from_config(store.config());
        let original = Val::vec(
            (0..3 * MAX_CONCURRENT_READS)
                .map(|i| Val::from(format!("{i:04}").repeat(500)))
                .collect(),
        );
        let spilled = store
            .spill_large_val(original.clone(), scope, SpillSource::RunResult, Some("run"))
            .await
            .unwrap();
        let limit = std::time::Duration::from_secs(60);

        let restored = tokio::time::timeout(
            limit,
            store.rehydrate_blob_refs(spilled.clone(), scope, budget),
        )
        .await
        .expect("one value's blobs should be read side by side")
        .unwrap();
        assert_eq!(restored, original);

        let JsonValue::Array(mut page) = serde_json::to_value(&spilled).unwrap() else {
            panic!("a Vec is an array");
        };
        let errors = tokio::time::timeout(
            limit,
            store.rehydrate_json_page(page.iter_mut().collect(), scope, budget),
        )
        .await
        .expect("a page's blobs should be read side by side");
        assert!(errors.is_empty());
        assert_eq!(
            JsonValue::Array(page),
            serde_json::to_value(&original).unwrap()
        );

        assert_eq!(
            storage.most.load(std::sync::atomic::Ordering::SeqCst),
            MAX_CONCURRENT_READS
        );
    }

    /// Reads are held back by size as well as number, one that takes all the
    /// room included.
    #[tokio::test]
    async fn large_blobs_are_not_held_in_memory_together() {
        let (store, storage, _dir) = gated_store(1).await;
        let scope = BlobScope {
            org_id: Uuid::now_v7(),
            env_id: Some(Uuid::now_v7()),
            run_id: None,
        };
        let original = Val::vec(
            (0..6)
                .map(|i| Val::from(format!("{i:04}").repeat(500)))
                .collect(),
        );
        let spilled = store
            .spill_large_val(original.clone(), scope, SpillSource::RunResult, Some("run"))
            .await
            .unwrap();
        let crate::db::DatabasePool::Sqlite(pool) = store.db.as_ref() else {
            panic!("test db is sqlite");
        };
        let stored = serde_json::to_value(&spilled).unwrap();
        for size in [MAX_READ_BYTES / 2 + 1, MAX_READ_BYTES, 2 * MAX_READ_BYTES] {
            sqlx::query("UPDATE blob_object SET size = ?")
                .bind(size as i64)
                .execute(pool)
                .await
                .unwrap();
            let budget = RehydrateBudget {
                max_refs: 1000,
                max_total_bytes: usize::MAX,
            };
            let mut page = [stored.clone(), stored.clone()];
            let errors = store
                .rehydrate_json_page(page.iter_mut().collect(), scope, budget)
                .await;
            assert!(errors.is_empty());
            let expected = serde_json::to_value(&original).unwrap();
            assert_eq!(page, [expected.clone(), expected]);
            assert_eq!(storage.most.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    /// Runs that end together with the same result all look for its object
    /// before any of them has inserted it.
    #[tokio::test]
    async fn concurrent_writers_of_the_same_content_share_one_object() {
        let (store, scope, _dir) = test_store().await;
        let bytes = large_bytes(1, 4096);
        let writes = (0..8).map(|_| store.put_object(&bytes, Some("text/plain"), &scope));
        let objects = join_all(writes).await;
        let first = objects[0].as_ref().unwrap().blob_object_id;
        for object in &objects {
            let object = object.as_ref().unwrap();
            assert_eq!(object.blob_object_id, first);
            assert_eq!(object.status, object_status::AVAILABLE);
        }
        let blob_ref = blob_db::insert_ref(
            store.db(),
            first,
            scope.org_id,
            scope.env_id,
            "manual",
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let (read, _) = store
            .read_ref_bytes(blob_ref.blob_ref_id, &scope)
            .await
            .unwrap();
        assert_eq!(read, bytes);
    }

    /// More ids than SQLite takes parameters in one statement.
    #[tokio::test]
    async fn a_lookup_finds_every_ref_however_many_there_are() {
        let (store, scope, _dir) = test_store().await;
        let mut ids: Vec<Uuid> = (0..40_000).map(|_| Uuid::now_v7()).collect();
        let mut expected = Vec::new();
        for at in [0, 1_500, 39_999] {
            let object = store
                .put_object(&large_bytes(at as u8, 2000 + at), None, &scope)
                .await
                .unwrap();
            let blob_ref = blob_db::insert_ref(
                store.db(),
                object.blob_object_id,
                scope.org_id,
                scope.env_id,
                "manual",
                None,
                None,
                None,
            )
            .await
            .unwrap();
            ids[at] = blob_ref.blob_ref_id;
            expected.push(blob_ref.blob_ref_id);
        }
        let mut found: Vec<Uuid> = blob_db::get_refs_by_ids(store.db(), &ids)
            .await
            .unwrap()
            .iter()
            .map(|blob_ref| blob_ref.blob_ref_id)
            .collect();
        found.sort();
        expected.sort();
        assert_eq!(found, expected);
        assert!(
            blob_db::get_objects_by_ids(store.db(), &[])
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn test_spill_disabled_config_is_noop() {
        let db = Arc::new(crate::db::test_db().await);
        let temp_dir = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(LocalFileStorage::new(temp_dir.path().to_path_buf()));
        let config = BlobConfig {
            mode: BlobMode::Disabled,
            spill_threshold_bytes: 1024,
            ..BlobConfig::default()
        };
        let store = BlobStore::new(db, storage, config);
        let scope = BlobScope {
            org_id: Uuid::now_v7(),
            env_id: None,
            run_id: None,
        };

        let original = val!({"data": Val::bytes(large_bytes(1, 8192))});
        let result = store
            .spill_large_val(original.clone(), scope, SpillSource::CallArgs, None)
            .await
            .unwrap();
        assert_eq!(result, original);
    }

    #[tokio::test]
    async fn test_spill_applies_to_all_sources_when_enabled() {
        let (store, scope, _tmp) = test_store().await;
        let original = val!({"result": Val::bytes(large_bytes(1, 8192))});
        for (source, id) in [
            (SpillSource::RunResult, "r9"),
            (SpillSource::CallArgs, "c9"),
            (SpillSource::EventData, "e9"),
        ] {
            let spilled = store
                .spill_large_val(original.clone(), scope, source, Some(id))
                .await
                .unwrap();
            assert!(
                contains_blob_ref(&spilled),
                "{} should spill",
                source.as_str()
            );
        }
    }

    #[tokio::test]
    async fn test_gc_object_lifecycle() {
        let (store, scope, _tmp) = test_store().await;
        let original = val!({"data": Val::bytes(large_bytes(8, 2048))});
        let spilled = store
            .spill_large_val(original, scope, SpillSource::CallArgs, Some("c7"))
            .await
            .unwrap();
        let parsed = BlobRefVal::from_val(&spilled.get("data").unwrap())
            .unwrap()
            .unwrap();

        let future_cutoff = chrono::Utc::now() + chrono::Duration::hours(1);

        // Active ref: object must survive GC even past the grace window.
        assert_eq!(store.gc_objects(future_cutoff, 100).await.unwrap(), 0);

        // Deactivate the source refs (as call retention would).
        let deactivated = blob_db::deactivate_refs_by_source(
            store.db(),
            scope.org_id,
            scope.env_id,
            SpillSource::CallArgs.as_str(),
            "c7",
        )
        .await
        .unwrap();
        assert_eq!(deactivated, 1);

        // Within the grace window (cutoff in the past): still not deleted.
        let past_cutoff = chrono::Utc::now() - chrono::Duration::hours(1);
        assert_eq!(store.gc_objects(past_cutoff, 100).await.unwrap(), 0);

        // Past the grace window: deleted.
        assert_eq!(store.gc_objects(future_cutoff, 100).await.unwrap(), 1);
        let object = blob_db::get_object_by_id(store.db(), parsed.object_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(object.status, object_status::DELETED);

        // Rehydration now fails closed.
        let err = store
            .rehydrate_blob_refs(spilled, scope, RehydrateBudget::from_config(store.config()))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            BlobError::RefNotFound(_) | BlobError::ObjectNotAvailable(_)
        ));
    }

    #[tokio::test]
    async fn test_retention_deactivates_call_refs_but_not_manual() {
        let (store, scope, _tmp) = test_store().await;

        // One ref of each call kind, deactivated one per batch below, so the
        // batches have to continue until the last one comes up short.
        let mut call_objects = Vec::new();
        for (seed, source) in [
            (21, SpillSource::CallArgs),
            (23, SpillSource::CallReturn),
            (24, SpillSource::CallFlow),
        ] {
            let val = store
                .spill_large_val(
                    val!({"d": Val::bytes(large_bytes(seed, 2048))}),
                    scope,
                    source,
                    Some(&format!("c-ret-{seed}")),
                )
                .await
                .unwrap();
            let blob_ref = BlobRefVal::from_val(&val.get("d").unwrap())
                .unwrap()
                .unwrap();
            call_objects.push(blob_ref.object_id);
        }
        let manual_val = store
            .spill_large_val(
                val!({"d": Val::bytes(large_bytes(22, 2048))}),
                scope,
                SpillSource::Manual,
                Some("m-ret"),
            )
            .await
            .unwrap();
        let manual_ref = BlobRefVal::from_val(&manual_val.get("d").unwrap())
            .unwrap()
            .unwrap();

        // Other orgs' refs are untouched.
        let cutoff = chrono::Utc::now() + chrono::Duration::hours(1);
        let other_org_deactivated =
            blob_db::deactivate_call_refs_older_than(store.db(), Uuid::now_v7(), cutoff, 1)
                .await
                .unwrap();
        assert_eq!(other_org_deactivated, 0);

        // Refs newer than the cutoff stay active.
        let past = chrono::Utc::now() - chrono::Duration::hours(1);
        let too_new = blob_db::deactivate_call_refs_older_than(store.db(), scope.org_id, past, 1)
            .await
            .unwrap();
        assert_eq!(too_new, 0);

        // A cutoff in the future covers every ref, but only call kinds go.
        let deactivated =
            blob_db::deactivate_call_refs_older_than(store.db(), scope.org_id, cutoff, 1)
                .await
                .unwrap();
        assert_eq!(deactivated, 3);
        for object_id in call_objects {
            assert_eq!(
                blob_db::count_active_refs(store.db(), object_id)
                    .await
                    .unwrap(),
                0
            );
        }
        assert_eq!(
            blob_db::count_active_refs(store.db(), manual_ref.object_id)
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn test_dedupe_reactivates_after_source_deactivation() {
        let (store, scope, _tmp) = test_store().await;
        let payload = large_bytes(11, 2048);

        let first = store
            .spill_large_val(
                val!({"d": Val::bytes(payload.clone())}),
                scope,
                SpillSource::CallArgs,
                Some("c8"),
            )
            .await
            .unwrap();
        let parsed = BlobRefVal::from_val(&first.get("d").unwrap())
            .unwrap()
            .unwrap();

        blob_db::deactivate_refs_by_source(
            store.db(),
            scope.org_id,
            scope.env_id,
            SpillSource::CallArgs.as_str(),
            "c8",
        )
        .await
        .unwrap();
        assert_eq!(
            blob_db::count_active_refs(store.db(), parsed.object_id)
                .await
                .unwrap(),
            0
        );

        // Same source spills the same content again: the ref row reactivates.
        store
            .spill_large_val(
                val!({"d": Val::bytes(payload)}),
                scope,
                SpillSource::CallArgs,
                Some("c8"),
            )
            .await
            .unwrap();
        assert_eq!(
            blob_db::count_active_refs(store.db(), parsed.object_id)
                .await
                .unwrap(),
            1
        );
    }

    #[test]
    fn test_config_from_conf() {
        let conf = val!({
            "blob": {
                "mode": "service",
                "spill": {"threshold-bytes": 1000},
                "preview": {"max-bytes": 64},
            },
        });
        let config = BlobConfig::from_conf(&conf);
        assert_eq!(config.mode, BlobMode::Service);
        assert!(config.enabled());
        assert_eq!(config.spill_threshold_bytes, 1000);
        assert_eq!(config.preview_max_bytes, 64);
        // Defaults preserved.
        assert_eq!(config.storage_prefix, "__hot/blobs");
    }

    #[test]
    fn test_default_spill_threshold_by_environment() {
        assert_eq!(
            default_spill_threshold_bytes(true),
            SPILL_THRESHOLD_LOCAL_DEV_BYTES
        );
        assert_eq!(
            default_spill_threshold_bytes(false),
            SPILL_THRESHOLD_DEFAULT_BYTES
        );
        // An explicit threshold always wins over the environment default.
        let conf = val!({"blob": {"spill": {"threshold-bytes": 2048}}});
        assert_eq!(BlobConfig::from_conf(&conf).spill_threshold_bytes, 2048);
    }

    #[test]
    fn test_config_mode_parsing() {
        // Missing/empty and "disabled" resolve to Disabled.
        assert_eq!(BlobConfig::from_conf(&val!({})).mode, BlobMode::Disabled);
        assert_eq!(
            BlobConfig::from_conf(&val!({"blob": {"mode": "disabled"}})).mode,
            BlobMode::Disabled
        );
        // Unknown values fail closed to Disabled.
        assert_eq!(
            BlobConfig::from_conf(&val!({"blob": {"mode": "direct"}})).mode,
            BlobMode::Disabled
        );
        assert!("direct".parse::<BlobMode>().is_err());
    }
}
