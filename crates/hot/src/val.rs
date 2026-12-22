use fastnum::D256;
use indexmap::IndexMap;
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::any::Any;
use std::cmp::{Ord, Ordering, PartialOrd};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};

use crate::lang::runtime::limits;

pub(crate) const HOT_BYTE_TYPE: &str = "::hot::type/Byte";
pub(crate) const HOT_BYTES_TYPE: &str = "::hot::type/Bytes";

/// Validate external JSON before writing it to a row read by fleet services.
pub fn check_json_shape(value: &JsonValue, operation: &str) -> Result<(), String> {
    let mut pending = vec![(value, 0usize)];
    let mut nodes = limits::max_expanded_value_nodes();
    let mut bytes = limits::max_expanded_value_bytes();
    while let Some((value, depth)) = pending.pop() {
        if depth > crate::blob::MAX_RECORD_DEPTH {
            return Err(format!("{operation}: JSON exceeds maximum depth"));
        }
        nodes = nodes.checked_sub(1).ok_or_else(|| {
            format!("{operation}: JSON exceeds node limit; raise HOT_MAX_EXPANDED_VALUE_NODES")
        })?;
        match value {
            JsonValue::Array(items) => {
                if items.len() > nodes.saturating_sub(pending.len()) {
                    return Err(format!(
                        "{operation}: JSON exceeds node limit; raise HOT_MAX_EXPANDED_VALUE_NODES"
                    ));
                }
                pending.extend(items.iter().map(|value| (value, depth + 1)));
            }
            JsonValue::Object(items) => {
                if items.len() > nodes.saturating_sub(pending.len()) {
                    return Err(format!(
                        "{operation}: JSON exceeds node limit; raise HOT_MAX_EXPANDED_VALUE_NODES"
                    ));
                }
                for (key, value) in items {
                    bytes = bytes
                        .checked_sub(key.len())
                        .ok_or_else(|| format!("{operation}: JSON exceeds byte limit; raise HOT_MAX_EXPANDED_VALUE_BYTES"))?;
                    pending.push((value, depth + 1));
                }
            }
            JsonValue::String(text) => {
                bytes = bytes.checked_sub(text.len()).ok_or_else(|| {
                    format!(
                        "{operation}: JSON exceeds byte limit; raise HOT_MAX_EXPANDED_VALUE_BYTES"
                    )
                })?
            }
            _ => {}
        }
    }
    Ok(())
}

/// Return the nominal type carried by Hot's internal tagged-value representation.
///
/// This is an implementation-level lookup. User code should construct types and
/// inspect them with the language's type operations rather than reading or
/// writing representation keys directly.
pub(crate) fn tagged_type_name(map: &ValIndexMap) -> Option<&str> {
    match str_entry(map, "$type") {
        Some(Val::Str(name)) => Some(name),
        _ => None,
    }
}

/// The value at the `Str` key `key` of `map`, read without building a `Val`
/// for the key. A small map (a tagged value, a record, a spec node) is
/// scanned, which costs less than hashing the key; a larger one is hashed.
#[inline]
pub(crate) fn str_entry<'a>(map: &'a ValIndexMap, key: &str) -> Option<&'a Val> {
    if map.len() <= 8 {
        return map.iter().find_map(|(entry, value)| match entry {
            Val::Str(text) if &**text == key => Some(value),
            _ => None,
        });
    }
    map.get(&StrKey(key))
}

/// The value at `key` of `map`, as [`str_entry`] reads a `Str` key.
#[inline]
pub(crate) fn map_entry<'a>(map: &'a ValIndexMap, key: &Val) -> Option<&'a Val> {
    match key {
        Val::Str(text) => str_entry(map, text),
        _ => map.get(key),
    }
}

/// What the hash of a `Val::Str` starts with (see `Hash for Val`).
const HASH_KIND_STR: u8 = 4;

/// A `Str` key looked up without building a `Val` for it: it hashes and
/// compares as `Val::Str` of the same text does.
pub(crate) struct StrKey<'a>(pub(crate) &'a str);

impl std::hash::Hash for StrKey<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u8(HASH_KIND_STR);
        self.0.hash(state);
    }
}

impl indexmap::Equivalent<Val> for StrKey<'_> {
    fn equivalent(&self, key: &Val) -> bool {
        matches!(key, Val::Str(text) if &**text == self.0)
    }
}

fn tagged_payload_key() -> &'static Val {
    static VAL_KEY: OnceLock<Val> = OnceLock::new();
    VAL_KEY.get_or_init(|| Val::from("$val"))
}

/// The type name and the `$val` payload (when it has one) of a map in
/// Hot's tagged wrapper representation (see [`is_tagged_wrapper`]), read
/// in one pass over its at most three keys. `None` for any other map.
#[inline]
pub(crate) fn tagged_wrapper_parts(map: &ValIndexMap) -> Option<(&str, Option<&Val>)> {
    if map.is_empty() || map.len() > 3 {
        return None;
    }
    let mut type_name = None;
    let mut payload = None;
    for (key, value) in map.iter() {
        let Val::Str(key) = key else {
            return None;
        };
        match &**key {
            "$type" => match value {
                Val::Str(name) => type_name = Some(&**name),
                _ => return None,
            },
            "$val" => payload = Some(value),
            "$origin" => {}
            _ => return None,
        }
    }
    let type_name = type_name.filter(|name| name.starts_with("::"))?;
    match payload {
        Some(_) => Some((type_name, payload)),
        None if map.len() == 1 && names_variant(type_name) => Some((type_name, None)),
        None => None,
    }
}

/// Return true when a map uses Hot's tagged JSON wrapper representation.
///
/// A data-bearing wrapper consists of `$type`, `$val`, and the one defined
/// wrapper-metadata member, `$origin`. A unit enum wrapper consists only of
/// `$type`, whose local name has the `Enum.Variant` form. Rejecting every
/// other sibling field keeps foreign maps stable instead of guessing that
/// arbitrary `$...` application data is Hot metadata.
pub(crate) fn is_tagged_wrapper(map: &ValIndexMap) -> bool {
    tagged_wrapper_parts(map).is_some()
}

/// The tag of a value in one of Hot's tagged representations: a wrapper
/// (see [`is_tagged_wrapper`]), or a qualified type's fields beside its tag,
/// as a native record (`::hot::time/Instant`) or a function alias
/// (`{$type, $target}`) is held. A variant, an `Ok` or an `Err` is only
/// ever a wrapper. `None` for an untagged map, including data that merely
/// holds a `$type` key, such as parsed JSON (`{"$type": "customer"}`,
/// `{"$type": "::hot::type/Result.Ok", "extra": 1}`).
#[inline]
pub(crate) fn hot_tag(map: &ValIndexMap) -> Option<&str> {
    if map.len() > 3 {
        // Too many keys for a wrapper: only a record's fields beside its tag.
        return tagged_type_name(map).filter(|name| name.starts_with("::") && !names_variant(name));
    }
    // A tagged value is small: read its tag and whether it has the wrapper
    // shape in one pass over its keys.
    let mut name = None;
    let mut payload = false;
    let mut wrapper = true;
    for (key, value) in map.iter() {
        match key {
            Val::Str(key) if &**key == "$type" => match value {
                Val::Str(tag) => name = Some(&**tag),
                _ => return None,
            },
            Val::Str(key) if &**key == "$val" => payload = true,
            Val::Str(key) if &**key == "$origin" => {}
            _ => wrapper = false,
        }
    }
    let name = name.filter(|name| name.starts_with("::"))?;
    if !names_variant(name) {
        return Some(name);
    }
    // A variant, an `Ok` or an `Err` is a wrapper: with its payload, or
    // its tag alone (a unit variant).
    (wrapper && (payload || map.len() == 1)).then_some(name)
}

/// Whether `map` is the `Ok` or `Err` wrapper `tag` names. The tag is read
/// first, so another map costs no more than reading its tag; a map that
/// holds the tag among other data (parsed JSON) is data, not a Result.
#[inline]
pub(crate) fn is_result_wrapper(map: &ValIndexMap, tag: &str) -> bool {
    tagged_type_name(map) == Some(tag) && is_tagged_wrapper(map)
}

/// Whether a type name has the `Enum.Variant` form.
pub(crate) fn names_variant(type_name: &str) -> bool {
    // A `.` after the last `/`, read back from the end in one pass.
    for &byte in type_name.as_bytes().iter().rev() {
        match byte {
            b'.' => return true,
            b'/' => return false,
            _ => {}
        }
    }
    false
}

/// The entries a map spread (`{...source}`) contributes, or `None` when
/// `source` has no entries to spread.
///
/// Constructed values (structs and enum variants with a payload) live in the
/// tagged wrapper, which is transparent to field access, so spreading one
/// contributes its fields rather than the internal `$type`/`$val` keys. The
/// literal's result is a plain map: wrap it in the constructor
/// (`Server({...base, port: 2})`) to get a typed value back. An `Err` wrapper
/// is left intact so the error keeps propagating instead of having its
/// payload merged as data.
pub(crate) fn map_spread_entries(source: &Val) -> Option<&ValIndexMap> {
    let Val::Map(map) = source else {
        return None;
    };
    if !is_tagged_wrapper(map) || source.is_err() {
        return Some(map);
    }
    match typed_fields(source) {
        Some(Val::Map(fields)) => Some(fields),
        _ => None,
    }
}

/// The fields of a constructed value: the `$val` payload of a tagged wrapper
/// when that payload is a map. `None` for every other value, including `Err`
/// wrappers, so an error is never read as data.
fn typed_fields(val: &Val) -> Option<&Val> {
    let Val::Map(map) = val else {
        return None;
    };
    match tagged_wrapper_parts(map)? {
        ("::hot::type/Result.Err", _) => None,
        (_, Some(fields @ Val::Map(_))) => Some(fields),
        _ => None,
    }
}

/// How collection functions see a value: a constructed value (a struct, or
/// an enum variant with a map payload) is its fields, and anything else is
/// itself. The tagged wrapper is transparent to field access, and `get`,
/// `keys`, `length`, `reduce` and the rest follow suit.
pub(crate) fn as_fields(val: &Val) -> &Val {
    typed_fields(val).unwrap_or(val)
}

/// How the collection fast paths (`length`, `get`, `is-empty`) see a value,
/// as the parameter check of the full call reads it: an untagged value is
/// itself, a record is its fields, and a value of a type over a built-in
/// one (`Tags type Vec`, `Box type Any`, through any number of such types)
/// is what it holds, so `length(Tags([1, 2]))` counts the two items, not
/// the wrapper's keys. `None` for what no collection function takes as a
/// collection: an enum variant, an `Err`, a function alias, or a type over
/// a scalar (`Meters(5)`); the full call answers for those.
pub(crate) fn as_collection(val: &Val) -> Option<&Val> {
    let Val::Map(map) = val else {
        return Some(val);
    };
    let Some((type_name, payload)) = tagged_wrapper_parts(map) else {
        return match tagged_type_name(map) {
            Some("::hot::type/FunctionAlias") => None,
            _ => Some(val),
        };
    };
    if names_variant(type_name) {
        return None;
    }
    match payload? {
        held @ Val::Map(_) => as_collection(held),
        held @ (Val::Vec(_) | Val::Str(_) | Val::Bytes(_)) => Some(held),
        _ => None,
    }
}

/// Where the collection writes of this thread landed, for the tests that
/// hold the VM to writing a collection in place when nothing else holds it.
#[cfg(test)]
pub(crate) mod write_stats {
    use std::cell::Cell;

    thread_local! {
        static COUNTS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    }

    /// The writes since the thread started: how many were in place, and
    /// how many items the others copied. A write that copies a collection
    /// each time it grows copies a number of items that grows with its
    /// square; one that copies a fresh literal copies next to none.
    pub(crate) fn counts() -> (usize, usize) {
        COUNTS.with(Cell::get)
    }

    pub(super) fn note(in_place: bool, items: usize) {
        COUNTS.with(|counts| {
            let (kept, copied) = counts.get();
            counts.set(if in_place {
                (kept + 1, copied)
            } else {
                (kept, copied + items)
            });
        });
    }
}

/// Collection storage whose writes `write_stats` counts.
pub(crate) trait Stored {
    /// How many items a copy of the storage copies.
    #[cfg_attr(not(test), allow(dead_code))]
    fn stored_items(&self) -> usize;
}

impl Stored for ValVec {
    fn stored_items(&self) -> usize {
        self.0.len()
    }
}

impl Stored for ValMap {
    fn stored_items(&self) -> usize {
        self.0.len()
    }
}

impl Stored for Vec<u8> {
    fn stored_items(&self) -> usize {
        self.len()
    }
}

/// Count a write to `storage` that is about to happen (see `write_stats`):
/// in place when this is its only holder. Nothing outside tests.
#[inline(always)]
pub(crate) fn note_write<T: Stored>(storage: &Arc<T>) {
    #[cfg(test)]
    write_stats::note(Arc::strong_count(storage) == 1, storage.stored_items());
    #[cfg(not(test))]
    let _ = storage;
}

/// `Arc::make_mut` for a collection's storage: the write is in place when
/// nothing else holds it, and on a copy otherwise.
#[inline(always)]
pub(crate) fn make_mut<T: Clone + Stored>(storage: &mut Arc<T>) -> &mut T {
    note_write(storage);
    Arc::make_mut(storage)
}

/// The fields of `val` by value: a constructed value's `$val` map, and
/// anything else as it is. When nothing else holds the constructed value,
/// nothing else holds the fields returned either.
pub(crate) fn into_fields(val: Val) -> Val {
    match typed_fields(&val).cloned() {
        Some(fields) => fields,
        None => val,
    }
}

/// Run `write` on the fields of the map `val`: the map itself, or the `$val`
/// map of a constructed value, which keeps its type. The fields are written
/// in place when nothing else holds them and on a copy otherwise
/// (`Arc::make_mut`), so any other holder of the value keeps its contents.
/// `None`, with `write` not run, when `val` isn't a map.
pub(crate) fn with_fields_mut<R>(val: &mut Val, write: impl FnOnce(&mut ValMap) -> R) -> Option<R> {
    let constructed = typed_fields(val).is_some();
    let Val::Map(map) = val else {
        return None;
    };
    if !constructed {
        return Some(write(make_mut(map)));
    }
    match Arc::make_mut(map).get_mut(tagged_payload_key()) {
        Some(Val::Map(fields)) => Some(write(make_mut(fields))),
        _ => None,
    }
}

/// How comparisons see a value: a value of a declared type over a scalar
/// (`Money(80.0)` from `Money type Dec`) is the scalar it holds, and anything
/// else is itself. The checker reads such a type as its scalar and it passes a
/// parameter of that scalar, so `gt`, `lt` and `sort` go by what it holds. An
/// enum variant is a case of its enum rather than the value it carries.
pub(crate) fn as_scalar(val: &Val) -> &Val {
    let Val::Map(map) = val else {
        return val;
    };
    match tagged_wrapper_parts(map) {
        Some((
            type_name,
            Some(scalar @ (Val::Int(_) | Val::Dec(_) | Val::Str(_) | Val::Bool(_))),
        )) if !names_variant(type_name) => scalar,
        _ => val,
    }
}

/// Give `fields` the type of `original` when `original` is a constructed
/// value; otherwise return `fields` as-is. Updating functions (`assoc`,
/// `update`, `merge`, ...) use this so `assoc(server, "port", 2)` stays a
/// `Server`, matching deep-path assignment. Custom constructors are not
/// re-run.
pub(crate) fn with_type_of(original: &Val, fields: Val) -> Val {
    let Val::Map(map) = original else {
        return fields;
    };
    if typed_fields(original).is_none() {
        return fields;
    }
    let mut fields = Some(fields);
    let wrapper = map
        .iter()
        .map(|(key, value)| {
            let value = if key == tagged_payload_key() {
                fields.take().unwrap_or(Val::Null)
            } else {
                value.clone()
            };
            (key.clone(), value)
        })
        .collect();
    Val::map(wrapper)
}

pub use crate::val;
// Re-export indexmap for use by macros
pub use indexmap;

// Define a trait for types that can be boxed in a Val
pub trait ValBox: Any + Send + Sync + std::fmt::Debug {
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
    fn into_any(self: Box<Self>) -> Box<dyn Any>;
    fn clone_box(&self) -> Box<dyn ValBox>;
    fn equals(&self, other: &dyn ValBox) -> bool;
    fn hash(&self, state: &mut dyn Hasher);
    fn to_string(&self) -> String;
    fn compare(&self, other: &dyn ValBox) -> Option<Ordering>;
    fn serialize_json(&self) -> Result<serde_json::Value, String>;
    fn type_name(&self) -> &'static str;
}

impl Clone for Box<dyn ValBox> {
    fn clone(&self) -> Self {
        self.clone_box()
    }
}

impl PartialEq for Box<dyn ValBox> {
    fn eq(&self, other: &Self) -> bool {
        self.equals(other.as_ref())
    }
}

impl Eq for Box<dyn ValBox> {}

#[derive(Clone)]
pub enum Val {
    Int(i64),
    Dec(D256),
    /// Str variant uses Arc<str> for cheap cloning of strings
    Str(Arc<str>),
    Bool(bool),
    /// Vec and Map share their storage, so a clone costs the same at any size.
    /// A write goes through `Arc::make_mut`, which copies only while another
    /// value still holds the storage, so every value keeps its contents.
    Vec(Arc<ValVec>),
    Map(Arc<ValMap>),
    Box(Box<dyn ValBox>),
    Byte(u8),
    /// Shares its storage the way Vec and Map do.
    Bytes(Arc<Vec<u8>>),
    Null,
}

// Weak identities keep cached checks valid without retaining large values.
// Arc::make_mut dissociates weak references before a collection can change.
pub(crate) enum ShapeIdentity {
    Vec(std::sync::Weak<ValVec>),
    Map(std::sync::Weak<ValMap>),
}
impl ShapeIdentity {
    pub(crate) fn of(value: &Val) -> Option<Self> {
        match value {
            Val::Vec(items) => Some(Self::Vec(Arc::downgrade(items))),
            Val::Map(items) => Some(Self::Map(Arc::downgrade(items))),
            _ => None,
        }
    }
    pub(crate) fn matches(&self, value: &Val) -> bool {
        match (self, value) {
            (Self::Vec(a), Val::Vec(b)) => a.as_ptr() == Arc::as_ptr(b),
            (Self::Map(a), Val::Map(b)) => a.as_ptr() == Arc::as_ptr(b),
            _ => false,
        }
    }
}

/// A terminal value prepared on a blocking VM thread for async delivery.
pub struct CheckedOutput {
    pub json: serde_json::Value,
    pub failure_text: Option<String>,
    pub cancellation_reason: Option<String>,
    pub stream_inline: bool,
    error: bool,
    cancelled: bool,
}
impl CheckedOutput {
    pub fn new(value: Val) -> Result<Self, String> {
        let json = value.to_checked_json("run result")?;
        fn short_text(mut text: String) -> String {
            let mut end = text.len().min(4096);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            text
        }
        let failure_text = value
            .unwrap_err()
            .map(|error| short_text(ToString::to_string(error)));
        let cancellation_reason = value
            .unwrap_cancelled()
            .and_then(|value| value.get("msg"))
            .and_then(|value| {
                if let Val::Str(text) = value {
                    Some(short_text(ToString::to_string(&text)))
                } else {
                    None
                }
            });
        let stream_inline =
            serde_json::to_vec(&json).map_err(|e| e.to_string())?.len() <= 64 * 1024;
        Ok(Self {
            json,
            stream_inline,
            failure_text,
            cancellation_reason,
            error: value.is_err(),
            cancelled: value.is_cancelled(),
        })
    }
    pub fn is_err(&self) -> bool {
        self.error
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }
}

/// Shared collection storage drains through a per-thread worklist. Dropping
/// the last reference to a deeply nested value never recurses through children.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
#[repr(transparent)]
pub struct ValVec(Vec<Val>);

/// Storage is transparent to formatting: `{:?}` reads as the plain Vec.
impl fmt::Debug for ValVec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

/// The hasher of a Hot Map's keys: aHash, seeded at random per process.
/// A Map's keys often come from outside (JSON bodies, webhook payloads), so
/// the hasher must resist collision flooding, as std's SipHash does; aHash
/// does that at a fraction of SipHash's cost for the short keys Maps hold.
/// Iteration follows insertion order whatever the hasher.
pub type ValHasher = ahash::RandomState;

/// A Hot Map's entries, in insertion order.
pub type ValIndexMap = IndexMap<Val, Val, ValHasher>;

/// [`indexmap::indexmap!`] for a [`ValIndexMap`], for tests.
#[cfg(test)]
macro_rules! val_index_map {
    ($($key:expr => $value:expr),* $(,)?) => {{
        #[allow(unused_mut)]
        let mut map = $crate::val::ValIndexMap::default();
        $(map.insert($key, $value);)*
        map
    }};
}
#[cfg(test)]
pub(crate) use val_index_map;

#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ValMap(
    ValIndexMap,
    // Deserialized or mutably borrowed maps conservatively use iterative drop.
    #[serde(skip, default = "may_have_children")] bool,
);
/// Storage is transparent to formatting: `{:?}` reads as the plain map.
impl fmt::Debug for ValMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}
fn may_have_children() -> bool {
    true
}
fn recursive_value(value: &Val) -> bool {
    matches!(value, Val::Vec(_) | Val::Map(_) | Val::Box(_))
}
impl PartialEq for ValMap {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl Eq for ValMap {}
impl std::ops::Deref for ValMap {
    type Target = ValIndexMap;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl std::ops::DerefMut for ValMap {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.1 = true;
        &mut self.0
    }
}
impl From<ValIndexMap> for ValMap {
    fn from(entries: ValIndexMap) -> Self {
        let recursive = entries
            .iter()
            .any(|(key, value)| recursive_value(key) || recursive_value(value));
        Self(entries, recursive)
    }
}
impl ValMap {
    pub fn into_inner(mut self) -> ValIndexMap {
        std::mem::take(&mut self.0)
    }
    pub fn insert(&mut self, key: Val, value: Val) -> Option<Val> {
        self.1 |= recursive_value(&key) || recursive_value(&value);
        self.0.insert(key, value)
    }
}
impl IntoIterator for ValMap {
    type Item = (Val, Val);
    type IntoIter = indexmap::map::IntoIter<Val, Val>;
    fn into_iter(self) -> Self::IntoIter {
        self.into_inner().into_iter()
    }
}

macro_rules! val_storage {
    ($name:ident, $inner:ty, $item:ty, $iter:ty) => {
        impl std::ops::Deref for $name {
            type Target = $inner;
            fn deref(&self) -> &Self::Target {
                &self.0
            }
        }
        impl std::ops::DerefMut for $name {
            fn deref_mut(&mut self) -> &mut Self::Target {
                &mut self.0
            }
        }
        impl $name {
            pub fn into_inner(mut self) -> $inner {
                std::mem::take(&mut self.0)
            }
        }
        impl From<$inner> for $name {
            fn from(value: $inner) -> Self {
                Self(value)
            }
        }
        impl IntoIterator for $name {
            type Item = $item;
            type IntoIter = $iter;
            fn into_iter(self) -> Self::IntoIter {
                self.into_inner().into_iter()
            }
        }
    };
}
val_storage!(ValVec, Vec<Val>, Val, std::vec::IntoIter<Val>);

thread_local! {
    static VALUE_DROP_QUEUE: std::cell::RefCell<Option<Vec<Val>>> = const { std::cell::RefCell::new(None) };
}

fn drop_value_children(children: impl Iterator<Item = Val>) {
    // Leaves cannot recurse, and neither can a collection something else
    // still holds: dropping it only gives up one hold. Drop those directly
    // instead of allocating a worklist and borrowing TLS once per element.
    // Boxes stay on the worklist because their captures can own collections.
    let mut children = children
        .filter(|value| match value {
            Val::Vec(items) => Arc::strong_count(items) == 1,
            Val::Map(entries) => Arc::strong_count(entries) == 1,
            Val::Box(_) => true,
            _ => false,
        })
        .peekable();
    if children.peek().is_none() {
        return;
    }
    let mut children = Some(children);
    let handled = VALUE_DROP_QUEUE.try_with(|queue| {
        let mut state = queue.borrow_mut();
        if let Some(pending) = state.as_mut() {
            pending.extend(children.take().unwrap());
            return;
        }
        *state = Some(children.take().unwrap().collect());
        drop(state);
        loop {
            let value = queue.borrow_mut().as_mut().unwrap().pop();
            match value {
                Some(value) => drop(value),
                None => break,
            }
        }
        *queue.borrow_mut() = None;
    });
    // During TLS teardown the worklist itself is unavailable. Unwrap unique
    // collections explicitly so that their (now empty) destructors do no work.
    if handled.is_err() {
        let mut pending: Vec<_> = children.take().unwrap().collect();
        while let Some(value) = pending.pop() {
            match value {
                Val::Vec(items) => {
                    if let Some(items) = Arc::into_inner(items) {
                        pending.extend(items);
                    }
                }
                Val::Map(items) => {
                    if let Some(items) = Arc::into_inner(items) {
                        pending.extend(items.into_iter().flat_map(|(k, v)| [k, v]));
                    }
                }
                _ => {}
            }
        }
    }
}

impl Drop for ValVec {
    fn drop(&mut self) {
        if !self
            .0
            .iter()
            .any(|value| matches!(value, Val::Vec(_) | Val::Map(_) | Val::Box(_)))
        {
            return; // Rust drops flat storage in place, without a worklist.
        }
        drop_value_children(self.0.drain(..));
    }
}
impl Drop for ValMap {
    fn drop(&mut self) {
        if !self.1
            || !self.0.iter().any(|(key, value)| {
                matches!(key, Val::Vec(_) | Val::Map(_) | Val::Box(_))
                    || matches!(value, Val::Vec(_) | Val::Map(_) | Val::Box(_))
            })
        {
            return;
        }
        drop_value_children(self.0.drain(..).flat_map(|(k, v)| [k, v]));
    }
}

// Custom PartialEq implementation that allows cross-type comparisons
impl PartialEq for Val {
    fn eq(&self, other: &Self) -> bool {
        if !matches!(
            (self, other),
            (Val::Vec(_), Val::Vec(_)) | (Val::Map(_), Val::Map(_)) | (Val::Box(_), Val::Box(_))
        ) {
            return self.leaf_eq(other);
        }
        all_equal(vec![(self, other)])
    }
}

/// The lambda a value holds, if it is one.
fn as_lambda(value: &dyn ValBox) -> Option<&crate::lang::bytecode::LambdaInfo> {
    value.as_any().downcast_ref()
}

/// Whether the values of each pair are equal. A worklist rather than
/// recursion: collections nest, and closures capture closures, to any depth.
pub(crate) fn all_equal(mut pending: Vec<(&Val, &Val)>) -> bool {
    let mut compared = std::collections::HashSet::new();
    while let Some((a, b)) = pending.pop() {
        match (a, b) {
            (Val::Box(left), Val::Box(right)) => {
                match (as_lambda(left.as_ref()), as_lambda(right.as_ref())) {
                    (Some(left), Some(right)) => {
                        if !left.same_function(right) {
                            return false;
                        }
                        if left.closure_env.shared_with(&right.closure_env)
                            || !compared.insert((left.closure_env.id(), right.closure_env.id()))
                        {
                            continue;
                        }
                        if left.closure_env.len() != right.closure_env.len() {
                            return false;
                        }
                        for (name, value) in &left.closure_env {
                            let Some(other) = right.closure_env.get(name) else {
                                return false;
                            };
                            pending.push((value, other));
                        }
                    }
                    _ if !left.equals(right.as_ref()) => return false,
                    _ => {}
                }
            }
            (Val::Vec(left), Val::Vec(right)) => {
                if Arc::ptr_eq(left, right) {
                    continue;
                }
                if left.len() != right.len() {
                    return false;
                }
                if !compared.insert((
                    Arc::as_ptr(left).cast::<()>(),
                    Arc::as_ptr(right).cast::<()>(),
                )) {
                    continue;
                }
                pending.extend(left.iter().zip(right.iter()));
            }
            (Val::Map(left), Val::Map(right)) => {
                if Arc::ptr_eq(left, right) {
                    continue;
                }
                if left.len() != right.len() {
                    return false;
                }
                if !compared.insert((
                    Arc::as_ptr(left).cast::<()>(),
                    Arc::as_ptr(right).cast::<()>(),
                )) {
                    continue;
                }
                for (key, value) in left.iter() {
                    let Some(other) = right.get(key) else {
                        return false;
                    };
                    pending.push((value, other));
                }
            }
            _ if !a.leaf_eq(b) => return false,
            _ => {}
        }
    }
    true
}

impl Val {
    fn leaf_eq(&self, other: &Self) -> bool {
        match (self, other) {
            // Exact variant matches
            (Val::Int(a), Val::Int(b)) => a == b,
            (Val::Dec(a), Val::Dec(b)) => a == b,
            (Val::Str(a), Val::Str(b)) => a == b,
            (Val::Bool(a), Val::Bool(b)) => a == b,
            (Val::Byte(a), Val::Byte(b)) => a == b,
            (Val::Bytes(a), Val::Bytes(b)) => a == b,
            (Val::Vec(_), Val::Vec(_)) => unreachable!("containers compare iteratively"),
            (Val::Map(_), Val::Map(_)) => unreachable!("containers compare iteratively"),
            (Val::Box(_), Val::Box(_)) => unreachable!("closures compare iteratively"),

            (Val::Null, Val::Null) => true,

            // Cross-type comparisons. `leaf_cmp` and `Hash` follow them.
            // Byte <-> Int: Allow comparison if int is in byte range
            (Val::Byte(a), Val::Int(b)) => *b >= 0 && *b <= 255 && *a as i64 == *b,
            (Val::Int(a), Val::Byte(b)) => *a >= 0 && *a <= 255 && *a == *b as i64,

            // Bytes <-> Vec: Allow comparison if Vec contains only integers in byte range
            (Val::Bytes(bytes), Val::Vec(vec)) => {
                if bytes.len() != vec.len() {
                    return false;
                }
                for (byte, val) in bytes.iter().zip(vec.iter()) {
                    match val {
                        Val::Int(i) => {
                            if *i < 0 || *i > 255 || *byte as i64 != *i {
                                return false;
                            }
                        }
                        Val::Byte(b) => {
                            if *byte != *b {
                                return false;
                            }
                        }
                        _ => return false,
                    }
                }
                true
            }
            (Val::Vec(vec), Val::Bytes(bytes)) => {
                if vec.len() != bytes.len() {
                    return false;
                }
                for (val, byte) in vec.iter().zip(bytes.iter()) {
                    match val {
                        Val::Int(i) => {
                            if *i < 0 || *i > 255 || *i != *byte as i64 {
                                return false;
                            }
                        }
                        Val::Byte(b) => {
                            if *b != *byte {
                                return false;
                            }
                        }
                        _ => return false,
                    }
                }
                true
            }

            // All other combinations are not equal
            _ => false,
        }
    }
}

impl Eq for Val {}

/// `number`, or its unsigned zero when it is a negative one. `-0.0` equals
/// `0.0` but orders below it and prints differently, so `gte(-0.0, 0)` was
/// false. No Dec holds one.
pub(crate) fn unsigned_zero(number: D256) -> D256 {
    if number.is_zero() && number.is_sign_negative() {
        number.abs()
    } else {
        number
    }
}

impl Val {
    /// The Dec of `number`. Everything that produces a Dec from arithmetic,
    /// text or a float goes through here, or through [`unsigned_zero`].
    pub fn dec(number: D256) -> Self {
        Val::Dec(unsigned_zero(number))
    }
}

// Implement ValBox for common types that might be boxed
impl<T> ValBox for T
where
    T: 'static + Clone + PartialEq + Eq + std::fmt::Debug + Hash + Send + Sync,
    T: std::fmt::Display + PartialOrd + Ord + Serialize,
{
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }

    fn clone_box(&self) -> Box<dyn ValBox> {
        Box::new(self.clone())
    }

    fn equals(&self, other: &dyn ValBox) -> bool {
        if let Some(other) = other.as_any().downcast_ref::<T>() {
            self == other
        } else {
            false
        }
    }

    fn hash(&self, mut state: &mut dyn Hasher) {
        T::hash(self, &mut state);
    }

    fn to_string(&self) -> String {
        // Use a string formatter instead of calling Display directly
        format!("{}", self)
    }

    fn compare(&self, other: &dyn ValBox) -> Option<Ordering> {
        other
            .as_any()
            .downcast_ref::<T>()
            .map(|other| self.cmp(other))
    }

    fn serialize_json(&self) -> Result<serde_json::Value, String> {
        serde_json::to_value(self).map_err(|e| e.to_string())
    }

    fn type_name(&self) -> &'static str {
        std::any::type_name_of_val(self)
    }
}

// Manual implementation of PartialOrd
impl PartialOrd for Val {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

// Manual implementation of Ord
impl Ord for Val {
    fn cmp(&self, other: &Self) -> Ordering {
        if !matches!(
            (self, other),
            (Val::Vec(_), Val::Vec(_)) | (Val::Map(_), Val::Map(_)) | (Val::Box(_), Val::Box(_))
        ) {
            return self.leaf_cmp(other);
        }
        first_difference(vec![Compare::Pair(self, other)])
    }
}

/// A step of ordering two values: a pair to compare, or an order already
/// known, which counts once everything before it is equal.
pub(crate) enum Compare<'a> {
    Pair(&'a Val, &'a Val),
    Known(Ordering),
}

/// The order of the first step, from the last pushed, that isn't equal. A
/// worklist for the reason [`all_equal`] is one.
pub(crate) fn first_difference(mut pending: Vec<Compare<'_>>) -> Ordering {
    let mut compared = std::collections::HashSet::new();
    while let Some(next) = pending.pop() {
        let order = match next {
            Compare::Known(order) => order,
            Compare::Pair(a, b) => match (a, b) {
                (Val::Box(left), Val::Box(right)) => {
                    match (as_lambda(left.as_ref()), as_lambda(right.as_ref())) {
                        (Some(left), Some(right)) => {
                            let order = left.function_order(right);
                            if order != Ordering::Equal {
                                return order;
                            }
                            if !left.closure_env.shared_with(&right.closure_env)
                                && compared.insert((left.closure_env.id(), right.closure_env.id()))
                            {
                                left.closure_env
                                    .compare_with(&right.closure_env, &mut pending);
                            }
                            continue;
                        }
                        _ => left.compare(right.as_ref()).unwrap_or(Ordering::Equal),
                    }
                }
                (Val::Vec(left), Val::Vec(right)) => {
                    if Arc::ptr_eq(left, right)
                        || !compared.insert((
                            Arc::as_ptr(left).cast::<()>(),
                            Arc::as_ptr(right).cast::<()>(),
                        ))
                    {
                        continue;
                    }
                    pending.push(Compare::Known(left.len().cmp(&right.len())));
                    pending.extend(
                        left.iter()
                            .zip(right.iter())
                            .rev()
                            .map(|(a, b)| Compare::Pair(a, b)),
                    );
                    continue;
                }
                (Val::Map(left), Val::Map(right)) => {
                    if Arc::ptr_eq(left, right) {
                        continue;
                    }
                    let length = left.len().cmp(&right.len());
                    if length != Ordering::Equal {
                        return length;
                    }
                    if !compared.insert((
                        Arc::as_ptr(left).cast::<()>(),
                        Arc::as_ptr(right).cast::<()>(),
                    )) {
                        continue;
                    }
                    let mut l: Vec<_> = left.iter().collect();
                    let mut r: Vec<_> = right.iter().collect();
                    l.sort_by(|a, b| a.0.cmp(b.0));
                    r.sort_by(|a, b| a.0.cmp(b.0));
                    for ((ak, av), (bk, bv)) in l.into_iter().zip(r).rev() {
                        pending.push(Compare::Pair(av, bv));
                        pending.push(Compare::Pair(ak, bk));
                    }
                    continue;
                }
                _ => a.leaf_cmp(b),
            },
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    Ordering::Equal
}

impl Val {
    fn leaf_cmp(&self, other: &Self) -> Ordering {
        // First, compare by variant
        match (self, other) {
            // A Byte equals the Int of its value, and Bytes the Vec of theirs,
            // so they order as those do.
            (Val::Byte(a), Val::Byte(b)) => a.cmp(b),
            (Val::Byte(a), _) => Val::Int(i64::from(*a)).leaf_cmp(other),
            (_, Val::Byte(b)) => self.leaf_cmp(&Val::Int(i64::from(*b))),
            (Val::Bytes(a), Val::Bytes(b)) => a.cmp(b),
            (Val::Bytes(a), Val::Vec(b)) => bytes_order(a, b),
            (Val::Vec(a), Val::Bytes(b)) => bytes_order(b, a).reverse(),

            (Val::Null, Val::Null) => Ordering::Equal,
            (Val::Null, _) => Ordering::Less,
            (_, Val::Null) => Ordering::Greater,

            (Val::Bool(a), Val::Bool(b)) => a.cmp(b),
            (Val::Bool(_), _) => Ordering::Less,
            (_, Val::Bool(_)) => Ordering::Greater,

            // Numbers go by value, whichever variant holds them. An Int and a
            // Dec of equal value aren't equal, so the Int comes first.
            (Val::Int(a), Val::Int(b)) => a.cmp(b),
            (Val::Dec(a), Val::Dec(b)) => a.cmp(b),
            (Val::Int(a), Val::Dec(b)) => D256::from(*a).cmp(b).then(Ordering::Less),
            (Val::Dec(a), Val::Int(b)) => a.cmp(&D256::from(*b)).then(Ordering::Greater),
            (Val::Int(_) | Val::Dec(_), _) => Ordering::Less,
            (_, Val::Int(_) | Val::Dec(_)) => Ordering::Greater,

            (Val::Str(a), Val::Str(b)) => a.cmp(b),
            (Val::Str(_), _) => Ordering::Less,
            (_, Val::Str(_)) => Ordering::Greater,

            (Val::Vec(_), Val::Vec(_)) => unreachable!("containers compare iteratively"),
            (Val::Vec(_) | Val::Bytes(_), _) => Ordering::Less,
            (_, Val::Vec(_) | Val::Bytes(_)) => Ordering::Greater,

            (Val::Map(_), Val::Map(_)) => unreachable!("containers compare iteratively"),
            (Val::Box(_), Val::Box(_)) => unreachable!("closures compare iteratively"),
            (Val::Box(_), _) => Ordering::Less,
            (_, Val::Box(_)) => Ordering::Greater,
        }
    }
}

/// How Bytes order with a Vec: as the Vec of their Ints would.
fn bytes_order(bytes: &[u8], items: &[Val]) -> Ordering {
    bytes
        .iter()
        .zip(items)
        .map(|(byte, item)| Val::Byte(*byte).leaf_cmp(item))
        .find(|order| *order != Ordering::Equal)
        .unwrap_or_else(|| bytes.len().cmp(&items.len()))
}

thread_local! {
    static SHAPE_CHECKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// Formatters and `Hash` recurse through themselves. The shape check at the
/// outermost call covers every value inside it, so nested calls skip theirs
/// rather than walking the same subtree again at every level.
struct ShapeChecked(bool);
impl Drop for ShapeChecked {
    fn drop(&mut self) {
        if self.0 {
            SHAPE_CHECKED.with(|checked| checked.set(false));
        }
    }
}
/// `None` when `check` fails; otherwise a guard to hold while recursing.
fn shape_checked_once(check: impl FnOnce() -> Result<(), String>) -> Option<ShapeChecked> {
    if SHAPE_CHECKED.with(|checked| checked.get()) {
        return Some(ShapeChecked(false));
    }
    check().ok()?;
    SHAPE_CHECKED.with(|checked| checked.set(true));
    Some(ShapeChecked(true))
}

// Implement Hash for Val
impl Hash for Val {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let _checked = if matches!(self, Val::Vec(_) | Val::Map(_)) {
            match shape_checked_once(|| self.check_shape("hash")) {
                Some(checked) => Some(checked),
                None => {
                    state.write_u64(0x686f745f6c696d69);
                    return;
                }
            }
        } else {
            None
        };
        // The variant first, to tell them apart. Equal values must hash alike,
        // so a Byte hashes as its Int, and Bytes as the Vec of theirs.
        state.write_u8(match self {
            Val::Null => 0,
            Val::Bool(_) => 1,
            Val::Int(_) | Val::Byte(_) => 2,
            Val::Dec(_) => 3,
            Val::Str(_) => HASH_KIND_STR,
            Val::Vec(_) | Val::Bytes(_) => 5,
            Val::Map(_) => 6,
            Val::Box(_) => 7,
        });

        // Now hash the variant-specific content
        match self {
            Val::Byte(byte) => Hash::hash(&i64::from(*byte), state),
            Val::Bytes(bytes) => {
                state.write_usize(bytes.len());
                for byte in bytes.iter() {
                    Hash::hash(&Val::Byte(*byte), state);
                }
            }
            Val::Int(i) => Hash::hash(i, state),
            Val::Dec(d) => {
                // D256 implements Hash directly, unlike BigDecimal
                Hash::hash(d, state);
            }
            Val::Str(s) => Hash::hash(s, state),
            Val::Bool(b) => Hash::hash(b, state),
            Val::Vec(items) => {
                state.write_usize(items.len());
                for item in items.iter() {
                    Hash::hash(item, state);
                }
            }
            Val::Map(m) => {
                // Check if this is a typed map (has $type field)
                if let Some(Val::Str(type_str)) = str_entry(m, "$type") {
                    // Hash the type first (from $type field)
                    Hash::hash(type_str, state);
                    // Then hash the other entries (sorted for consistency)
                    let mut sorted_entries: Vec<_> = m
                        .iter()
                        .filter(|(k, _)| !matches!(k, Val::Str(s) if &**s == "$type"))
                        .collect();
                    sorted_entries.sort_by(|a, b| a.0.cmp(b.0));
                    for (k, v) in sorted_entries {
                        Hash::hash(k, state);
                        Hash::hash(v, state);
                    }
                } else {
                    // Regular map - hash all entries
                    let mut sorted_entries: Vec<_> = m.iter().collect();
                    sorted_entries.sort_by(|a, b| a.0.cmp(b.0));
                    for (k, v) in sorted_entries {
                        Hash::hash(k, state);
                        Hash::hash(v, state);
                    }
                }
            }
            // Coarser than equality, which is allowed: what a closure captured
            // can nest to any depth, and hashing would recurse through it.
            Val::Box(b) => b.type_name().hash(state),

            Val::Null => {
                // Hash some constant for null
                Hash::hash(&0u8, state);
            }
        }
    }
}

pub trait ValType {
    fn val(&self) -> Val;
}

impl ValType for i64 {
    fn val(&self) -> Val {
        Val::Int(*self)
    }
}

impl ValType for f64 {
    fn val(&self) -> Val {
        // D256::from_f64 returns a D256 directly, not an Option like BigDecimal
        Val::dec(D256::from_f64(*self))
    }
}

impl ValType for D256 {
    fn val(&self) -> Val {
        Val::dec(*self)
    }
}

impl ValType for String {
    fn val(&self) -> Val {
        Val::from(self.as_str())
    }
}

impl ValType for &str {
    fn val(&self) -> Val {
        Val::from(*self)
    }
}

impl ValType for bool {
    fn val(&self) -> Val {
        Val::Bool(*self)
    }
}

impl<T: ValType> ValType for Vec<T> {
    fn val(&self) -> Val {
        Val::vec(self.iter().map(|x| x.val()).collect())
    }
}

impl<K: ValType, V: ValType> ValType for IndexMap<K, V> {
    fn val(&self) -> Val {
        let mut map = ValIndexMap::default();
        for (k, v) in self.iter() {
            map.insert(k.val(), v.val());
        }
        Val::map(map)
    }
}

impl<T: ValType> ValType for Option<T> {
    fn val(&self) -> Val {
        match self {
            Some(v) => v.val(),
            None => Val::Null,
        }
    }
}

impl fmt::Debug for Val {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(_checked) = shape_checked_once(|| self.check_escaped_text_shape("debug")) else {
            return f.write_str("<value exceeds size or depth limit>");
        };
        match self {
            Self::Int(v) => f.debug_tuple("Int").field(v).finish(),
            Self::Dec(v) => f.debug_tuple("Dec").field(v).finish(),
            Self::Str(v) => f.debug_tuple("Str").field(v).finish(),
            Self::Bool(v) => f.debug_tuple("Bool").field(v).finish(),
            Self::Byte(v) => f.debug_tuple("Byte").field(v).finish(),
            Self::Bytes(v) => f.debug_tuple("Bytes").field(v).finish(),
            Self::Vec(v) => f.debug_tuple("Vec").field(&v.0).finish(),
            Self::Map(v) => f.debug_tuple("Map").field(&v.0).finish(),
            Self::Box(v) => f.debug_tuple("Box").field(v).finish(),
            Self::Null => f.write_str("Null"),
        }
    }
}

impl fmt::Display for Val {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let _checked = if matches!(self, Val::Vec(_) | Val::Map(_) | Val::Box(_)) {
            match shape_checked_once(|| self.check_text_shape("format")) {
                Some(checked) => Some(checked),
                None => return f.write_str("<value exceeds size or depth limit>"),
            }
        } else {
            None
        };
        match self {
            Val::Int(i) => write!(f, "{}", i),
            Val::Dec(d) => write!(f, "{}", d),
            Val::Str(s) => write!(f, "\"{}\"", s),
            Val::Bool(b) => write!(f, "{}", b),
            Val::Byte(b) => write!(f, "Byte({})", b),
            Val::Bytes(bytes) => {
                write!(f, "Bytes([")?;
                for (i, byte) in bytes.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?
                    }
                    write!(f, "{}", byte)?;
                }
                write!(f, "])")
            }
            Val::Vec(v) => {
                write!(f, "[")?;
                for (i, item) in v.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?
                    }
                    write!(f, "{}", item)?;
                }
                write!(f, "]")
            }
            Val::Map(m) => {
                // Check if this is a typed map with unified pattern
                if let Some(Val::Str(type_str)) = str_entry(m, "$type") {
                    // Extract the type name from the full path (e.g., "::hot::type/Result" -> "Result")
                    let type_name = if let Some(last_part) = type_str.split('/').next_back() {
                        last_part
                    } else if let Some(last_part) = type_str.split("::").last() {
                        last_part
                    } else {
                        type_str
                    };

                    // Display as TypeName($val) format
                    if let Some(val) = str_entry(m, "$val") {
                        // Clean up Debug format of TypeExpr if present (e.g., Named("TypeName") -> TypeName)
                        let val_str = ToString::to_string(&val);
                        let cleaned_val = Self::clean_type_debug_format(&val_str);
                        write!(f, "{}({})", type_name, cleaned_val)
                    } else {
                        // Fallback to raw representation if no $val field
                        write!(f, "{{")?;
                        for (i, (k, v)) in m.iter().enumerate() {
                            if i > 0 {
                                write!(f, ", ")?
                            }
                            write!(f, "{}: {}", k, v)?;
                        }
                        write!(f, "}}")
                    }
                } else {
                    // Regular map
                    write!(f, "{{")?;
                    for (i, (k, v)) in m.iter().enumerate() {
                        if i > 0 {
                            write!(f, ", ")?
                        }
                        write!(f, "{}: {}", k, v)?;
                    }
                    write!(f, "}}")
                }
            }

            Val::Box(b) => {
                write!(f, "{}", Self::format_box_display(b.as_ref()))
            }
            Val::Null => write!(f, "null"),
        }
    }
}

/// What each value costs a [`ReprBudget`], on top of the bytes of a Str or Bytes.
/// About what a small value takes as JSON.
const REPR_NODE_BYTES: usize = 8;

/// Which limit stopped `spend_repr`.
enum ReprLimit {
    Size,
    Depth,
}

/// What a record has left to write out of a value, spent by `spend_repr`.
struct ReprBudget {
    bytes_left: usize,
    depth_left: usize,
}

impl ReprBudget {
    fn for_record(bytes: usize) -> Self {
        Self {
            bytes_left: bytes,
            depth_left: crate::blob::MAX_RECORD_DEPTH,
        }
    }

    fn spend(&mut self, bytes: usize) -> Result<(), ReprLimit> {
        self.bytes_left = self.bytes_left.checked_sub(bytes).ok_or(ReprLimit::Size)?;
        Ok(())
    }

    /// Go `levels` deeper, returning the depth to restore on the way back up.
    fn descend(&mut self, levels: usize) -> Result<usize, ReprLimit> {
        let depth = self.depth_left;
        self.depth_left = depth.checked_sub(levels).ok_or(ReprLimit::Depth)?;
        Ok(depth)
    }
}

/// Value format for display
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ValFormat {
    /// Hot language syntax (unquoted map keys, typed values with ::ns/Type({...}))
    #[default]
    Hot,
    /// JSON syntax (quoted keys, $type/$val fields visible)
    Json,
}

impl ValFormat {
    /// Parse from string (for user preference)
    pub fn parse(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "json" => ValFormat::Json,
            _ => ValFormat::Hot,
        }
    }
}

impl Val {
    /// Format value as a string using the specified format
    /// This is for display purposes (CLI, UI) and includes human-readable typed value syntax
    pub fn format(&self, format: ValFormat) -> String {
        match format {
            ValFormat::Hot => self.format_hot_display(0),
            ValFormat::Json => self.format_json(0),
        }
    }

    /// Format as Hot language syntax with proper indentation (roundtrip-safe)
    /// This format can be parsed back by the Hot parser without changing semantics.
    /// Used for code generation (e.g., event handler calls).
    pub fn format_hot(&self, indent: usize) -> String {
        let Some(_checked) = shape_checked_once(|| self.check_escaped_text_shape("format")) else {
            return "<value exceeds size or depth limit>".into();
        };
        self.format_hot_internal(indent, false)
    }

    /// Format as Hot language syntax for display (human-readable)
    /// Shows typed values as ::ns/Type({...}) for better readability.
    /// NOT suitable for parsing back - use format_hot() for roundtrip-safe formatting.
    pub fn format_hot_display(&self, indent: usize) -> String {
        let Some(_checked) = shape_checked_once(|| self.check_escaped_text_shape("format")) else {
            return "<value exceeds size or depth limit>".into();
        };
        self.format_hot_display_internal(indent, false)
    }

    /// Internal Hot display formatting with typed value syntax
    fn format_hot_display_internal(&self, indent: usize, in_compact: bool) -> String {
        let indent_str = "  ".repeat(indent);
        let next_indent_str = "  ".repeat(indent + 1);

        match self {
            Val::Int(i) => ToString::to_string(i),
            Val::Dec(d) => ToString::to_string(d),
            Val::Str(s) => {
                let escaped = s
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('\n', "\\n")
                    .replace('\r', "\\r")
                    .replace('\t', "\\t");
                format!("\"{}\"", escaped)
            }
            Val::Bool(b) => ToString::to_string(b),
            Val::Byte(b) => format!("Byte({})", b),
            Val::Bytes(bytes) => {
                let items: Vec<String> = bytes.iter().map(ToString::to_string).collect();
                format!("Bytes([{}])", items.join(", "))
            }
            Val::Vec(v) => {
                if v.is_empty() {
                    return "[]".to_string();
                }
                if in_compact && v.len() <= 3 && self.is_simple_value() {
                    let items: Vec<String> = v
                        .iter()
                        .map(|item| item.format_hot_display_internal(0, true))
                        .collect();
                    return format!("[{}]", items.join(", "));
                }
                let items: Vec<String> = v
                    .iter()
                    .map(|item| {
                        format!(
                            "{}{}",
                            next_indent_str,
                            item.format_hot_display_internal(indent + 1, false)
                        )
                    })
                    .collect();
                format!("[\n{}\n{}]", items.join(",\n"), indent_str)
            }
            Val::Map(m) => {
                // Check if this is a typed value with $type and $val - format as ::ns/Type({...})
                if let Some(Val::Str(type_str)) = str_entry(m, "$type")
                    && let Some(val) = str_entry(m, "$val")
                {
                    let val_str = val.format_hot_display_internal(indent, true);
                    return format!("{}({})", type_str, val_str);
                }

                if m.is_empty() {
                    return "{}".to_string();
                }

                if in_compact && m.len() <= 3 && self.is_simple_map() {
                    let entries: Vec<String> = m
                        .iter()
                        .map(|(k, v)| {
                            let key_str = self.format_map_key(k);
                            let val_str = v.format_hot_display_internal(0, true);
                            format!("{}: {}", key_str, val_str)
                        })
                        .collect();
                    return format!("{{{}}}", entries.join(", "));
                }

                let entries: Vec<String> = m
                    .iter()
                    .map(|(k, v)| {
                        let key_str = self.format_map_key(k);
                        let val_str = v.format_hot_display_internal(indent + 1, false);
                        format!("{}{}: {}", next_indent_str, key_str, val_str)
                    })
                    .collect();
                format!("{{\n{}\n{}}}", entries.join(",\n"), indent_str)
            }
            Val::Box(b) => Self::format_box_display(b.as_ref()),
            Val::Null => "null".to_string(),
        }
    }

    /// Internal Hot formatting with indentation tracking (roundtrip-safe)
    fn format_hot_internal(&self, indent: usize, in_compact: bool) -> String {
        let indent_str = "  ".repeat(indent);
        let next_indent_str = "  ".repeat(indent + 1);

        match self {
            Val::Int(i) => ToString::to_string(i),
            Val::Dec(d) => ToString::to_string(d),
            Val::Str(s) => {
                // Escape special characters in strings
                let escaped = s
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('\n', "\\n")
                    .replace('\r', "\\r")
                    .replace('\t', "\\t");
                format!("\"{}\"", escaped)
            }
            Val::Bool(b) => ToString::to_string(b),
            Val::Byte(b) => format!("Byte({})", b),
            Val::Bytes(bytes) => {
                let items: Vec<String> = bytes.iter().map(ToString::to_string).collect();
                format!("Bytes([{}])", items.join(", "))
            }
            Val::Vec(v) => {
                if v.is_empty() {
                    return "[]".to_string();
                }
                // For compact display in type values, stay on one line if small
                if in_compact && v.len() <= 3 && self.is_simple_value() {
                    let items: Vec<String> = v
                        .iter()
                        .map(|item| item.format_hot_internal(0, true))
                        .collect();
                    return format!("[{}]", items.join(", "));
                }
                let items: Vec<String> = v
                    .iter()
                    .map(|item| {
                        format!(
                            "{}{}",
                            next_indent_str,
                            item.format_hot_internal(indent + 1, false)
                        )
                    })
                    .collect();
                format!("[\n{}\n{}]", items.join(",\n"), indent_str)
            }
            Val::Map(m) => {
                // NOTE: We intentionally do NOT format typed values as ::ns/Type({...}) here
                // because that syntax, when parsed back, is interpreted as a function call
                // rather than a data literal. For roundtrip-safe formatting (used in code
                // generation like event handler calls), we keep the $type/$val structure.
                //
                // The ::ns/Type({...}) display format is handled separately in the UI layer
                // (templates) where it's for human display only, not for parsing back.

                // Regular map
                if m.is_empty() {
                    return "{}".to_string();
                }

                // For compact display, stay on one line if small
                if in_compact && m.len() <= 3 && self.is_simple_map() {
                    let entries: Vec<String> = m
                        .iter()
                        .map(|(k, v)| {
                            let key_str = self.format_map_key(k);
                            let val_str = v.format_hot_internal(0, true);
                            format!("{}: {}", key_str, val_str)
                        })
                        .collect();
                    return format!("{{{}}}", entries.join(", "));
                }

                let entries: Vec<String> = m
                    .iter()
                    .map(|(k, v)| {
                        let key_str = self.format_map_key(k);
                        let val_str = v.format_hot_internal(indent + 1, false);
                        format!("{}{}: {}", next_indent_str, key_str, val_str)
                    })
                    .collect();
                format!("{{\n{}\n{}}}", entries.join(",\n"), indent_str)
            }
            Val::Box(b) => Self::format_box_display(b.as_ref()),
            Val::Null => "null".to_string(),
        }
    }

    /// Format a map key for Hot syntax (unquoted if valid identifier, quoted otherwise)
    /// Hot parser only accepts strings or identifiers as map keys, so non-string
    /// keys must be converted to their string representation and quoted.
    fn format_map_key(&self, key: &Val) -> String {
        match key {
            Val::Str(s) => {
                // Check if it's a valid Hot identifier (can be unquoted)
                if Self::is_valid_identifier(s) {
                    (**s).to_owned()
                } else {
                    // Needs quoting
                    let escaped = s
                        .replace('\\', "\\\\")
                        .replace('"', "\\\"")
                        .replace('\n', "\\n")
                        .replace('\r', "\\r")
                        .replace('\t', "\\t");
                    format!("\"{}\"", escaped)
                }
            }
            // Non-string keys must be quoted as strings for Hot parser compatibility
            // (e.g., integer key 42 becomes "42")
            Val::Int(i) => format!("\"{}\"", i),
            Val::Dec(d) => format!("\"{}\"", d),
            Val::Bool(b) => format!("\"{}\"", b),
            Val::Null => "\"null\"".to_string(),
            // For complex types, use their string representation quoted
            _ => {
                let s = key.format_hot_internal(0, true);
                let escaped = s
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('\n', "\\n");
                format!("\"{}\"", escaped)
            }
        }
    }

    /// Check if a string is a valid Hot identifier (can be used as unquoted map key)
    /// Hot identifiers follow the same rules as the fmt.rs formatter:
    /// - First character: letter, underscore, or $
    /// - Rest: alphanumeric, underscore, $, or hyphen (-)
    ///
    /// Note: Keywords like `type`, `fn`, `ns` are now allowed as unquoted map keys
    /// because the parser handles them contextually.
    fn is_valid_identifier(s: &str) -> bool {
        if s.is_empty() {
            return false;
        }

        let mut chars = s.chars();
        // First character must be letter, underscore, or $
        match chars.next() {
            Some(c) if c.is_alphabetic() || c == '_' || c == '$' => {}
            _ => return false,
        }
        // Rest can be alphanumeric, underscore, $, or hyphen
        // (matches fmt.rs identifier boundary checks)
        chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$' || c == '-')
    }

    /// Check if value is simple (for compact formatting)
    fn is_simple_value(&self) -> bool {
        match self {
            Val::Int(_) | Val::Dec(_) | Val::Str(_) | Val::Bool(_) | Val::Null => true,
            Val::Vec(v) => v.len() <= 3 && v.iter().all(|item| item.is_simple_value()),
            Val::Map(m) => m.len() <= 2 && m.iter().all(|(_, v)| v.is_simple_value()),
            _ => false,
        }
    }

    /// Check if map is simple (for compact formatting)
    fn is_simple_map(&self) -> bool {
        match self {
            Val::Map(m) => m.iter().all(|(_, v)| v.is_simple_value()),
            _ => false,
        }
    }

    /// Format as JSON syntax with proper indentation
    pub fn format_json(&self, indent: usize) -> String {
        let Some(_checked) = shape_checked_once(|| self.check_escaped_text_shape("format")) else {
            return "<value exceeds size or depth limit>".into();
        };
        let indent_str = "  ".repeat(indent);
        let next_indent_str = "  ".repeat(indent + 1);

        match self {
            Val::Int(i) => ToString::to_string(i),
            Val::Dec(d) => ToString::to_string(d),
            Val::Str(s) => {
                let escaped = s
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('\n', "\\n")
                    .replace('\r', "\\r")
                    .replace('\t', "\\t");
                format!("\"{}\"", escaped)
            }
            Val::Bool(b) => ToString::to_string(b),
            Val::Byte(b) => {
                format!(
                    "{{\n{}\"$type\": \"{}\",\n{}\"$val\": {}\n{}}}",
                    next_indent_str, HOT_BYTE_TYPE, next_indent_str, b, indent_str
                )
            }
            Val::Bytes(bytes) => {
                let items: Vec<String> = bytes.iter().map(ToString::to_string).collect();
                format!(
                    "{{\n{}\"$type\": \"{}\",\n{}\"$val\": [{}]\n{}}}",
                    next_indent_str,
                    HOT_BYTES_TYPE,
                    next_indent_str,
                    items.join(", "),
                    indent_str
                )
            }
            Val::Vec(v) => {
                if v.is_empty() {
                    return "[]".to_string();
                }
                let items: Vec<String> = v
                    .iter()
                    .map(|item| format!("{}{}", next_indent_str, item.format_json(indent + 1)))
                    .collect();
                format!("[\n{}\n{}]", items.join(",\n"), indent_str)
            }
            Val::Map(m) => {
                if m.is_empty() {
                    return "{}".to_string();
                }
                let entries: Vec<String> = m
                    .iter()
                    .map(|(k, v)| {
                        let key_str = match k {
                            Val::Str(s) => {
                                let escaped = s
                                    .replace('\\', "\\\\")
                                    .replace('"', "\\\"")
                                    .replace('\n', "\\n")
                                    .replace('\r', "\\r")
                                    .replace('\t', "\\t");
                                format!("\"{}\"", escaped)
                            }
                            _ => format!("\"{}\"", k.format_json(0)),
                        };
                        let val_str = v.format_json(indent + 1);
                        format!("{}{}: {}", next_indent_str, key_str, val_str)
                    })
                    .collect();
                format!("{{\n{}\n{}}}", entries.join(",\n"), indent_str)
            }
            Val::Box(b) => match b.serialize_json() {
                Ok(json) => {
                    format!(
                        "{{\n{}\"$box\": {}\n{}}}",
                        next_indent_str,
                        serde_json::to_string_pretty(&json).unwrap_or_else(|_| "null".to_string()),
                        indent_str
                    )
                }
                Err(_) => format!("\"<Box: {}>\"", b.to_string()),
            },
            Val::Null => "null".to_string(),
        }
    }
}

// Implementation of From<&str> for Val
impl From<&str> for Val {
    fn from(s: &str) -> Self {
        Val::Str(Arc::from(s))
    }
}

// Implementation of From<String> for Val
impl From<String> for Val {
    fn from(s: String) -> Self {
        Val::Str(Arc::from(s))
    }
}

// Implementation of From<Arc<str>> for Val
impl From<Arc<str>> for Val {
    fn from(s: Arc<str>) -> Self {
        Val::Str(s)
    }
}

// Implementation of From<i64> for Val
impl From<i64> for Val {
    fn from(i: i64) -> Self {
        Val::Int(i)
    }
}

impl From<i32> for Val {
    fn from(i: i32) -> Self {
        Val::Int(i as i64)
    }
}

// Implementation of From<bool> for Val
impl From<bool> for Val {
    fn from(b: bool) -> Self {
        Val::Bool(b)
    }
}

// Implementation of From<D256> for Val
impl From<D256> for Val {
    fn from(d: D256) -> Self {
        Val::dec(d)
    }
}

// Implementation of From<f64> for Val (converts to D256)
impl From<f64> for Val {
    fn from(f: f64) -> Self {
        // For better precision preservation, try to use string representation when possible
        // This helps preserve values like 12.34 exactly instead of getting floating point errors
        let s = format!("{}", f);
        if let Ok(decimal) = s.parse::<D256>() {
            Val::dec(decimal)
        } else {
            // Fallback to from_f64 if string parsing fails
            Val::dec(D256::from_f64(f))
        }
    }
}

// Implementation of From<u8> for Val
impl From<u8> for Val {
    fn from(b: u8) -> Self {
        Val::Byte(b)
    }
}

// Implementation of From<Vec<u8>> for Val
impl From<Vec<u8>> for Val {
    fn from(bytes: Vec<u8>) -> Self {
        Val::bytes(bytes)
    }
}

// Implementation of From<ValIndexMap> for Val
impl From<ValIndexMap> for Val {
    fn from(m: ValIndexMap) -> Self {
        Val::map(m)
    }
}

// Implementation of Option<T> where T: Into<Val>
impl<T: Into<Val>> From<Option<T>> for Val {
    fn from(opt: Option<T>) -> Self {
        match opt {
            Some(v) => v.into(),
            None => Val::Null,
        }
    }
}

// A type for a single map entry (key-val pair)
pub struct MapEntry(pub Val, pub Val);

// Allow creating MapEntry from any types that can convert to Val
impl<K: Into<Val>, V: Into<Val>> From<(K, V)> for MapEntry {
    fn from((k, v): (K, V)) -> Self {
        MapEntry(k.into(), v.into())
    }
}

// A collection type for constructing maps from entries
pub struct MapEntries(pub Vec<MapEntry>);

// Convert MapEntries to a Val::Map
impl From<MapEntries> for Val {
    fn from(entries: MapEntries) -> Self {
        let mut map = ValIndexMap::default();
        for MapEntry(k, v) in entries.0 {
            map.insert(k, v);
        }
        Val::map(map)
    }
}

// Create MapEntries from a vector of MapEntry
impl From<Vec<MapEntry>> for MapEntries {
    fn from(entries: Vec<MapEntry>) -> Self {
        MapEntries(entries)
    }
}

// Create MapEntries from a vector of tuples for convenience
impl<K: Into<Val>, V: Into<Val>> From<Vec<(K, V)>> for MapEntries {
    fn from(pairs: Vec<(K, V)>) -> Self {
        MapEntries(
            pairs
                .into_iter()
                .map(|(k, v)| MapEntry(k.into(), v.into()))
                .collect(),
        )
    }
}

// Implementation of From<Vec<&str>> for Val
impl From<Vec<&str>> for Val {
    fn from(v: Vec<&str>) -> Self {
        Val::vec(v.into_iter().map(Val::from).collect())
    }
}

// Implementation of From<Vec<i64>> for Val
impl From<Vec<i64>> for Val {
    fn from(v: Vec<i64>) -> Self {
        Val::vec(v.into_iter().map(Val::from).collect())
    }
}

// Keep the specific implementation for Vec<Val> to avoid unnecessary conversions
impl From<Vec<Val>> for Val {
    fn from(v: Vec<Val>) -> Self {
        Val::vec(v)
    }
}

impl From<Vec<(Val, Val)>> for Val {
    fn from(pairs: Vec<(Val, Val)>) -> Self {
        let mut map = ValIndexMap::default();
        for (k, v) in pairs {
            map.insert(k, v);
        }
        Val::map(map)
    }
}

impl Serialize for Val {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Val::Int(i) => serializer.serialize_i64(*i),
            Val::Dec(d) => {
                // Serialize D256 as JSON numbers with full precision preservation
                // Uses serde_json's arbitrary_precision feature to maintain exact decimal digits
                let s = format!("{}", d);

                // Parse into serde_json::Number which preserves arbitrary precision
                match serde_json::from_str::<serde_json::Value>(&s) {
                    Ok(serde_json::Value::Number(n)) => {
                        // Check if it's an integer first (most efficient)
                        if let Some(i) = n.as_i64() {
                            serializer.serialize_i64(i)
                        } else if let Some(u) = n.as_u64() {
                            serializer.serialize_u64(u)
                        } else {
                            // For decimals, serialize the Number directly to preserve arbitrary precision
                            // This produces JSON numbers (not strings) while maintaining exact precision
                            n.serialize(serializer)
                        }
                    }
                    _ => {
                        // Fallback for edge cases where parsing fails
                        serializer.serialize_str(&s)
                    }
                }
            }
            Val::Str(s) => serializer.serialize_str(s),
            Val::Bool(b) => serializer.serialize_bool(*b),
            Val::Byte(b) => {
                // JSON has no byte primitive, so preserve Hot type metadata around the numeric value.
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("$type", HOT_BYTE_TYPE)?;
                map.serialize_entry("$val", b)?;
                map.end()
            }
            Val::Bytes(bytes) => {
                // Preserve Hot's Bytes-as-Vec<Int> semantics in JSON for easy JS interop.
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("$type", HOT_BYTES_TYPE)?;
                map.serialize_entry("$val", bytes)?;
                map.end()
            }
            Val::Vec(v) => {
                let mut seq = serializer.serialize_seq(Some(v.len()))?;
                for item in v.iter() {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            Val::Map(m) => {
                let mut map = serializer.serialize_map(Some(m.len()))?;
                for (k, v) in m.iter() {
                    let key: &str = match k {
                        Val::Str(s) => s,
                        _ => {
                            let formatted = format!("{}", k);
                            // Serialize with owned string
                            map.serialize_entry(&formatted, v)?;
                            continue;
                        }
                    };
                    map.serialize_entry(key, v)?;
                }
                map.end()
            }

            Val::Box(b) => {
                // Serialize as a map with $box key containing the content
                use serde::ser::SerializeMap;
                let mut map = serializer.serialize_map(Some(1))?;

                // Serialize the boxed content directly
                match b.serialize_json() {
                    Ok(json) => {
                        map.serialize_entry("$box", &json)?;
                    }
                    Err(e) => {
                        return Err(serde::ser::Error::custom(format!(
                            "Box serialization failed: {}",
                            e
                        )));
                    }
                }
                map.end()
            }
            Val::Null => serializer.serialize_unit(),
        }
    }
}

// Helper to convert Val to JsonValue. A Dec becomes a JSON number only when
// an f64 prints it with the same text, and a JSON string otherwise; see
// [`Val::to_exact_json`] for an encoding that keeps every Dec a number.
impl From<&Val> for JsonValue {
    fn from(val: &Val) -> JsonValue {
        json_value_with(val, f64_json_dec)
    }
}

impl Val {
    /// This value as JSON that reads back as the same value: a Dec is a JSON
    /// number with exactly its digits, and an integral Dec carries a `.0`
    /// so it reads back as a Dec rather than an Int. Unlike
    /// `JsonValue::from`, `2.0`, `19.90` and Decs beyond f64's precision stay
    /// numbers. Non-finite Decs, which JSON has no number for, are strings.
    pub fn to_exact_json(&self) -> JsonValue {
        json_value_with(self, exact_json_dec)
    }
}

/// A Dec as a JSON number when an f64 prints it with the same text, else as
/// a string.
fn f64_json_dec(d: &D256) -> JsonValue {
    let s = format!("{}", d);
    if let Ok(f) = s.parse::<f64>() {
        if f.is_finite() && format!("{}", f) == s {
            // Can represent exactly as f64
            JsonValue::Number(serde_json::Number::from_f64(f).unwrap())
        } else {
            // Use string to preserve exact precision
            JsonValue::String(s)
        }
    } else {
        // For very large numbers that can't fit in f64, use string
        JsonValue::String(s)
    }
}

/// A Dec as a JSON number with exactly its digits. An integral Dec is written
/// with one fractional digit in plain notation (`100.0`, not `100` or
/// `1e+20`): a JSON integer reads back as an Int, and PostgreSQL's jsonb
/// prints a positive exponent as an integer.
fn exact_json_dec(d: &D256) -> JsonValue {
    // Rescaling is exact while the digits fit; D256 holds 76 digits safely.
    const MAX_EXACT_DIGITS: i32 = 76;
    let integral_digits = d.digits_count() as i32 - i32::from(d.fractional_digits_count());
    let text = if d.is_finite()
        && d.fractional_digits_count() <= 0
        && integral_digits < MAX_EXACT_DIGITS
    {
        format!("{}", d.rescale(1))
    } else {
        format!("{}", d)
    };
    match serde_json::from_str::<JsonValue>(&text) {
        Ok(number @ JsonValue::Number(_)) => number,
        _ => JsonValue::String(text),
    }
}

/// `val` as JSON, with `dec` encoding each Dec.
fn json_value_with(val: &Val, dec: fn(&D256) -> JsonValue) -> JsonValue {
    match val {
        Val::Int(i) => JsonValue::Number((*i).into()),
        Val::Dec(d) => dec(d),
        Val::Str(s) => JsonValue::String((**s).to_owned()),
        Val::Bool(b) => JsonValue::Bool(*b),
        Val::Byte(b) => {
            // Convert single byte to typed JSON with its numeric value.
            let mut map = serde_json::Map::new();
            map.insert(
                "$type".to_string(),
                JsonValue::String(HOT_BYTE_TYPE.to_string()),
            );
            map.insert("$val".to_string(), JsonValue::Number((*b).into()));
            JsonValue::Object(map)
        }
        Val::Bytes(bytes) => {
            // Convert bytes to a typed JSON array of byte values.
            let mut map = serde_json::Map::new();
            map.insert(
                "$type".to_string(),
                JsonValue::String(HOT_BYTES_TYPE.to_string()),
            );
            map.insert(
                "$val".to_string(),
                JsonValue::Array(
                    bytes
                        .iter()
                        .map(|byte| JsonValue::Number((*byte).into()))
                        .collect(),
                ),
            );
            JsonValue::Object(map)
        }
        Val::Vec(v) => JsonValue::Array(v.iter().map(|x| json_value_with(x, dec)).collect()),
        Val::Map(m) => {
            let mut map = serde_json::Map::new();
            for (k, v) in m.iter() {
                let key = match k {
                    Val::Str(s) => (**s).to_owned(),
                    _ => format!("{}", k),
                };
                map.insert(key, json_value_with(v, dec));
            }
            JsonValue::Object(map)
        }

        Val::Box(b) => {
            // Use the same typed format as serialization
            let mut map = serde_json::Map::new();

            match b.serialize_json() {
                Ok(json) => {
                    map.insert("$box".to_string(), json);
                }
                Err(_) => {
                    map.insert(
                        "$box".to_string(),
                        JsonValue::String(format!("<Box: {}>", b.to_string())),
                    );
                }
            }
            JsonValue::Object(map)
        }
        Val::Null => JsonValue::Null,
    }
}

impl<'de> Deserialize<'de> for Val {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer
            .deserialize_any(JsonNodeVisitor)
            .map(JsonNode::into_val)
    }
}

/// The key `serde_json` hands an exact number under. Its `arbitrary_precision`
/// feature keeps a number as text, so nothing goes through `f64`.
const JSON_NUMBER_KEY: &str = "$serde_json::private::Number";

/// A JSON value on its way to a `Val`. Reading through `serde_json::Value`
/// costs about 100 bytes for each element of an array, and Bytes are arrays of
/// numbers in JSON: a recorded 31 MB response took 13 GB to read back. An array
/// of byte-sized integers stays packed until it's known to be Bytes or not.
enum JsonNode {
    Val(Val),
    ByteSized(Vec<u8>),
}

impl JsonNode {
    fn into_val(self) -> Val {
        match self {
            JsonNode::Val(value) => value,
            JsonNode::ByteSized(items) => Val::vec(byte_sized_vals(&items)),
        }
    }
}

fn byte_sized_vals(items: &[u8]) -> Vec<Val> {
    items
        .iter()
        .map(|item| Val::Int(i64::from(*item)))
        .collect()
}

impl<'de> Deserialize<'de> for JsonNode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(JsonNodeVisitor)
    }
}

struct JsonNodeVisitor;

impl<'de> Visitor<'de> for JsonNodeVisitor {
    type Value = JsonNode;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<JsonNode, E> {
        Ok(JsonNode::Val(Val::Bool(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<JsonNode, E> {
        Ok(JsonNode::Val(Val::Int(value)))
    }

    fn visit_u64<E>(self, value: u64) -> Result<JsonNode, E> {
        Ok(JsonNode::Val(match i64::try_from(value) {
            Ok(number) => Val::Int(number),
            Err(_) => json_number_to_val(&value.into()),
        }))
    }

    fn visit_i128<E: serde::de::Error>(self, value: i128) -> Result<JsonNode, E> {
        json_number_text_to_val(&ToString::to_string(&value)).map(JsonNode::Val)
    }

    fn visit_u128<E: serde::de::Error>(self, value: u128) -> Result<JsonNode, E> {
        json_number_text_to_val(&ToString::to_string(&value)).map(JsonNode::Val)
    }

    fn visit_f64<E>(self, value: f64) -> Result<JsonNode, E> {
        Ok(JsonNode::Val(
            serde_json::Number::from_f64(value)
                .map_or(Val::Null, |number| json_number_to_val(&number)),
        ))
    }

    fn visit_str<E>(self, value: &str) -> Result<JsonNode, E> {
        Ok(JsonNode::Val(Val::from(value)))
    }

    fn visit_string<E>(self, value: String) -> Result<JsonNode, E> {
        Ok(JsonNode::Val(Val::from(value)))
    }

    fn visit_none<E>(self) -> Result<JsonNode, E> {
        Ok(JsonNode::Val(Val::Null))
    }

    fn visit_some<D>(self, deserializer: D) -> Result<JsonNode, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        JsonNode::deserialize(deserializer)
    }

    fn visit_unit<E>(self) -> Result<JsonNode, E> {
        Ok(JsonNode::Val(Val::Null))
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<JsonNode, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut packed = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(4096));
        while let Some(item) = seq.next_element::<JsonNode>()? {
            match item {
                JsonNode::Val(Val::Int(number)) if u8::try_from(number).is_ok() => {
                    packed.push(number as u8);
                }
                other => {
                    let mut items = byte_sized_vals(&packed);
                    items.push(other.into_val());
                    while let Some(item) = seq.next_element::<JsonNode>()? {
                        items.push(item.into_val());
                    }
                    return Ok(JsonNode::Val(Val::vec(items)));
                }
            }
        }
        Ok(JsonNode::ByteSized(packed))
    }

    fn visit_map<A>(self, mut map: A) -> Result<JsonNode, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut entries: IndexMap<String, JsonNode> = IndexMap::new();
        let mut boxed: Option<JsonValue> = None;
        let mut is_first = true;
        while let Some(key) = map.next_key::<String>()? {
            if is_first && key == JSON_NUMBER_KEY {
                let text: String = map.next_value()?;
                return json_number_text_to_val(&text).map(JsonNode::Val);
            }
            is_first = false;
            if key == "$box" {
                boxed = Some(map.next_value()?);
            } else {
                entries.insert(key, map.next_value()?);
            }
        }
        // `$box` wins over anything beside it. A box's contents aren't Bytes on
        // their own, and its readers take `serde_json::Value`.
        Ok(JsonNode::Val(match boxed {
            Some(content) => boxed_json_to_val(content),
            None => json_entries_to_val(entries),
        }))
    }
}

/// A map's entries as a `Val`, as [`serde_json_to_val`] reads a JSON object.
fn json_entries_to_val(mut entries: IndexMap<String, JsonNode>) -> Val {
    let tag = match entries.get("$type") {
        Some(JsonNode::Val(Val::Str(tag))) => Some(Arc::clone(tag)),
        _ => None,
    };
    match tag.as_deref() {
        Some(HOT_BYTE_TYPE) => {
            if let Some(JsonNode::Val(Val::Int(byte))) = entries.get("$val")
                && let Ok(byte) = u8::try_from(*byte)
            {
                return Val::Byte(byte);
            }
        }
        Some(HOT_BYTES_TYPE) => {
            if matches!(entries.get("$val"), Some(JsonNode::ByteSized(_)))
                && let Some(JsonNode::ByteSized(bytes)) = entries.swap_remove("$val")
            {
                return Val::bytes(bytes);
            }
        }
        Some(tag) => {
            // A typed map keeps `$type` first, wherever it came in.
            let mut map = ValIndexMap::with_capacity_and_hasher(entries.len(), Default::default());
            map.insert(Val::from("$type"), Val::from(tag));
            for (key, value) in entries {
                if key != "$type" {
                    map.insert(Val::from(key), value.into_val());
                }
            }
            return Val::map(map);
        }
        None => {}
    }
    Val::map(
        entries
            .into_iter()
            .map(|(key, value)| (Val::from(key), value.into_val()))
            .collect(),
    )
}

fn json_number_text_to_val<E: serde::de::Error>(text: &str) -> Result<Val, E> {
    // Nearly every number is a plain integer, and Bytes hold millions of them.
    if let Ok(number) = text.parse::<i64>() {
        return Ok(Val::Int(number));
    }
    text.parse::<serde_json::Number>()
        .map(|number| json_number_to_val(&number))
        .map_err(E::custom)
}

/// The number a JSON object key spells, in JSON's own number syntax. `"01"` and
/// `"+1"` spell none. The text is parsed once more for a `Dec`, since
/// `serde_json::Number` holds it as an `f64`.
pub(crate) fn json_number_key(text: &str) -> Option<Val> {
    let number = text.parse::<serde_json::Number>().ok()?;
    match number.as_i64() {
        Some(n) => Some(Val::Int(n)),
        None => D256::from_str(text, fastnum::decimal::Context::default())
            .ok()
            .map(Val::dec),
    }
}

fn json_number_to_val(n: &serde_json::Number) -> Val {
    if let Some(i) = n.as_i64() {
        Val::Int(i)
    } else if let Some(f) = n.as_f64() {
        // For JSON numbers, we need to preserve precision when possible
        // Try to parse as D256 from string representation first
        if let Ok(decimal) = D256::from_str(&n.to_string(), fastnum::decimal::Context::default()) {
            Val::dec(decimal)
        } else {
            // Fallback to f64 conversion if string parsing fails
            Val::dec(D256::from_f64(f))
        }
    } else {
        Val::Null
    }
}

/// What a `$box` tag holds: a reference if it reads as one, else its data.
fn boxed_json_to_val(content: JsonValue) -> Val {
    // Try to reconstruct FunctionRef first
    if let Ok(func_ref) =
        serde_json::from_value::<crate::lang::runtime::function_ref::FunctionRef>(content.clone())
    {
        return Val::Box(Box::new(func_ref));
    }

    // Try to reconstruct TypeRef (for variant union types)
    if let Ok(type_ref) = serde_json::from_value::<crate::lang::refs::TypeRef>(content.clone()) {
        return Val::Box(Box::new(type_ref));
    }

    // Try to reconstruct LambdaInfo (for lazy thunks)
    if let Ok(lambda_info) =
        serde_json::from_value::<crate::lang::bytecode::LambdaInfo>(content.clone())
    {
        return Val::Box(Box::new(lambda_info));
    }

    // Try to reconstruct NamespaceRef
    if let Ok(ns_ref) = serde_json::from_value::<crate::lang::refs::NamespaceRef>(content.clone()) {
        return Val::Box(Box::new(ns_ref));
    }

    // Fallback: return as map (lose Box wrapper, but at least preserve data)
    serde_json_to_val(content)
}

// Helper function to convert serde_json::Value to Val
fn json_array_to_bytes(items: &[serde_json::Value]) -> Option<Vec<u8>> {
    items
        .iter()
        .map(|item| {
            let byte = item.as_u64()?;
            u8::try_from(byte).ok()
        })
        .collect()
}

fn serde_json_to_val(value: serde_json::Value) -> Val {
    match value {
        serde_json::Value::Null => Val::Null,
        serde_json::Value::Bool(b) => Val::Bool(b),
        serde_json::Value::Number(n) => json_number_to_val(&n),
        serde_json::Value::String(s) => Val::from(s),
        serde_json::Value::Array(arr) => Val::vec(arr.into_iter().map(serde_json_to_val).collect()),
        serde_json::Value::Object(obj) => {
            // Check for $box tag
            if let Some(content) = obj.get("$box") {
                return boxed_json_to_val(content.clone());
            }

            // Check for Byte/Bytes typed maps
            let tag_str = obj.get("$type").and_then(|v| v.as_str());

            if let Some(tag_str) = tag_str {
                match tag_str {
                    HOT_BYTE_TYPE => {
                        if let Some(byte) = obj.get("$val").and_then(|value| value.as_u64())
                            && byte <= u8::MAX as u64
                        {
                            return Val::Byte(byte as u8);
                        }
                    }
                    HOT_BYTES_TYPE => {
                        if let Some(serde_json::Value::Array(items)) = obj.get("$val")
                            && let Some(bytes) = json_array_to_bytes(items)
                        {
                            return Val::bytes(bytes);
                        }
                    }
                    _ => {
                        // Regular typed map - convert to Map with $type field
                        let mut map = ValIndexMap::default();
                        // Add the $type field
                        map.insert(Val::from("$type"), Val::from(tag_str.to_string()));
                        // Add other fields (excluding $type field)
                        for (k, v) in obj.iter() {
                            if k != "$type" {
                                map.insert(Val::from(k.clone()), serde_json_to_val(v.clone()));
                            }
                        }
                        return Val::map(map);
                    }
                }
            }

            // Regular map handling
            let mut map = ValIndexMap::default();
            for (k, v) in obj {
                map.insert(Val::from(k), serde_json_to_val(v));
            }
            Val::map(map)
        }
    }
}

// A macro for creating Val values of any type
#[macro_export]
macro_rules! val {
    // Null
    (null) => {
        $crate::val::Val::Null
    };

    // Boolean literals
    (true) => {
        $crate::val::Val::Bool(true)
    };
    (false) => {
        $crate::val::Val::Bool(false)
    };

    // Empty vector
    ([]) => {
        $crate::val::Val::vec(vec![])
    };

    // Vector with elements - use vector muncher
    ([ $($tt:tt)+ ]) => {
        $crate::val::Val::vec($crate::val_internal!(@vector [] $($tt)+))
    };

    // Empty map
    ({}) => {
        $crate::val::Val::map_empty()
    };

    // Map with JSON-like syntax
    ({ $($tt:tt)+ }) => {
        {
            let mut map = $crate::val::ValIndexMap::default();
            $crate::val_internal!(@map map () ($($tt)+) ($($tt)+));
            $crate::val::Val::map(map)
        }
    };

    // For any other expressions, use From<T>
    ($v:expr) => {
        $crate::val::Val::from($v)
    };
}

/// Internal implementation macro for token tree munching in maps
/// This allows the val! macro to handle complex expressions with the
/// JSON-like syntax using : as separators.
/// Supports numeric keys directly without requiring parentheses.
#[macro_export]
#[doc(hidden)]
macro_rules! val_internal {
    //////////////////////////////////////////////////////////////////////////
    // TT muncher for parsing the inside of an vector [...]. Produces a Vec<Val>
    // of the elements.
    //
    // Must be invoked as: val_internal!(@vector [] $($tt)*)
    //////////////////////////////////////////////////////////////////////////

    // Done with trailing comma.
    (@vector [$($elems:expr,)*]) => {
        vec![$($elems,)*]
    };

    // Done without trailing comma.
    (@vector [$($elems:expr),*]) => {
        vec![$($elems),*]
    };

    // Next element is `null`.
    (@vector [$($elems:expr,)*] null $($rest:tt)*) => {
        $crate::val_internal!(@vector [$($elems,)* $crate::val!(null)] $($rest)*)
    };

    // Next element is `true`.
    (@vector [$($elems:expr,)*] true $($rest:tt)*) => {
        $crate::val_internal!(@vector [$($elems,)* $crate::val!(true)] $($rest)*)
    };

    // Next element is `false`.
    (@vector [$($elems:expr,)*] false $($rest:tt)*) => {
        $crate::val_internal!(@vector [$($elems,)* $crate::val!(false)] $($rest)*)
    };

    // Next element is an vector.
    (@vector [$($elems:expr,)*] [$($vector:tt)*] $($rest:tt)*) => {
        $crate::val_internal!(@vector [$($elems,)* $crate::val!([$($vector)*])] $($rest)*)
    };

    // Next element is a map.
    (@vector [$($elems:expr,)*] {$($map:tt)*} $($rest:tt)*) => {
        $crate::val_internal!(@vector [$($elems,)* $crate::val!({$($map)*})] $($rest)*)
    };

    // Next element is an expression followed by comma.
    (@vector [$($elems:expr,)*] $next:expr, $($rest:tt)*) => {
        $crate::val_internal!(@vector [$($elems,)* $crate::val!($next),] $($rest)*)
    };

    // Last element is an expression with no trailing comma.
    (@vector [$($elems:expr,)*] $last:expr) => {
        $crate::val_internal!(@vector [$($elems,)* $crate::val!($last)])
    };

    // Comma after the most recent element.
    (@vector [$($elems:expr),*] , $($rest:tt)*) => {
        $crate::val_internal!(@vector [$($elems,)*] $($rest)*)
    };

    //////////////////////////////////////////////////////////////////////////
    // Object-related rules (existing implementation)
    //////////////////////////////////////////////////////////////////////////

    // Done with parsing
    (@map $map:ident () () ()) => {};

    // Insert the current entry followed by trailing comma
    (@map $map:ident [$($key:tt)+] ($value:expr) , $($rest:tt)*) => {
        let k = $crate::val!($($key)+);
        let v = $crate::val!($value);
        $map.insert(k, v);
        $crate::val_internal!(@map $map () ($($rest)*) ($($rest)*));
    };

    // Insert the last entry without trailing comma
    (@map $map:ident [$($key:tt)+] ($value:expr)) => {
        let k = $crate::val!($($key)+);
        let v = $crate::val!($value);
        $map.insert(k, v);
    };

    // Next value is `null`
    (@map $map:ident ($($key:tt)+) (: null $($rest:tt)*) $copy:tt) => {
        $crate::val_internal!(@map $map [$($key)+] ($crate::val!(null)) $($rest)*);
    };

    // Next value is `true`
    (@map $map:ident ($($key:tt)+) (: true $($rest:tt)*) $copy:tt) => {
        $crate::val_internal!(@map $map [$($key)+] ($crate::val!(true)) $($rest)*);
    };

    // Next value is `false`
    (@map $map:ident ($($key:tt)+) (: false $($rest:tt)*) $copy:tt) => {
        $crate::val_internal!(@map $map [$($key)+] ($crate::val!(false)) $($rest)*);
    };

    // Next value is an vector
    (@map $map:ident ($($key:tt)+) (: [$($vector:tt)*] $($rest:tt)*) $copy:tt) => {
        $crate::val_internal!(@map $map [$($key)+] ($crate::val!([$($vector)*])) $($rest)*);
    };

    // Next value is a map
    (@map $map:ident ($($key:tt)+) (: {$($obj:tt)*} $($rest:tt)*) $copy:tt) => {
        $crate::val_internal!(@map $map [$($key)+] ($crate::val!({$($obj)*})) $($rest)*);
    };

    // Next value is an expression followed by comma
    (@map $map:ident ($($key:tt)+) (: $value:expr , $($rest:tt)*) $copy:tt) => {
        $crate::val_internal!(@map $map [$($key)+] ($value) , $($rest)*);
    };

    // Last value is an expression with no trailing comma
    (@map $map:ident ($($key:tt)+) (: $value:expr) $copy:tt) => {
        $crate::val_internal!(@map $map [$($key)+] ($value));
    };

    // Key is fully parenthesized (for complex expressions)
    (@map $map:ident () (($key:expr) : $($rest:tt)*) $copy:tt) => {
        $crate::val_internal!(@map $map [$key] (: $($rest)*) (: $($rest)*));
    };

    // Munch a token into the current key
    (@map $map:ident ($($key:tt)*) ($tt:tt $($rest:tt)*) $copy:tt) => {
        $crate::val_internal!(@map $map ($($key)* $tt) ($($rest)*) ($($rest)*));
    };
}

// Implement From for vector literals of key-value pairs
impl<const N: usize> From<[(Val, Val); N]> for Val {
    fn from(pairs: [(Val, Val); N]) -> Self {
        let mut map = ValIndexMap::default();
        for (k, v) in pairs {
            map.insert(k, v);
        }
        Val::map(map)
    }
}

impl Val {
    /// Cleans up Debug format of TypeExpr in strings (e.g., Named("TypeName") -> TypeName)
    /// This is used when displaying typed values to avoid showing internal representation
    fn clean_type_debug_format(s: &str) -> String {
        use regex::Regex;

        // Pattern to match Named("...") - this matches the Debug format of TypeExpr::Named
        let named_pattern = Regex::new(r#"Named\("([^"]+)"\)"#).unwrap();

        // Pattern to match Builtin(...) - this matches the Debug format of TypeExpr::Builtin
        let builtin_pattern = Regex::new(r#"Builtin\(([^)]+)\)"#).unwrap();

        // Replace all Named("TypeName") with just TypeName
        let result = named_pattern.replace_all(s, "$1");

        // Replace all Builtin(TypeName) with just TypeName
        let result = builtin_pattern.replace_all(&result, "$1");

        ToString::to_string(&result)
    }

    /// A Vec value holding `items`.
    pub fn vec(items: Vec<Val>) -> Self {
        Val::Vec(Arc::new(ValVec(items)))
    }

    /// A Map value holding `entries`.
    pub fn map(entries: ValIndexMap) -> Self {
        Val::Map(Arc::new(ValMap::from(entries)))
    }

    /// A Bytes value holding `bytes`.
    pub fn bytes(bytes: Vec<u8>) -> Self {
        Val::Bytes(Arc::new(bytes))
    }

    /// Creates a new empty map value
    pub fn map_empty() -> Self {
        Val::map(ValIndexMap::default())
    }

    pub fn vec_empty() -> Self {
        Val::vec(vec![])
    }

    /// Creates a map with a single key-value pair
    pub fn map_with_kv(key: impl Into<Val>, value: impl Into<Val>) -> Self {
        let mut map = ValIndexMap::default();
        map.insert(key.into(), value.into());
        Val::map(map)
    }

    /// Creates a map from an iterator of key-value pairs
    pub fn map_from_iter<I>(entries: I) -> Self
    where
        I: IntoIterator<Item = (Val, Val)>,
    {
        let mut map = ValIndexMap::default();
        for (k, v) in entries {
            map.insert(k, v);
        }
        Val::map(map)
    }

    /// Creates a Val::Map from an IndexMap (boxes the map internally)
    #[inline]
    pub fn new_map(map: ValIndexMap) -> Self {
        Val::map(map)
    }

    /// Get a new IndexMap for internal use
    #[doc(hidden)]
    pub fn new_indexmap() -> ValIndexMap {
        ValIndexMap::default()
    }

    /// Recursively resolve `Val::Box` wrappers (AstNode, TypeRef, FunctionRef,
    /// NamespaceRef) into plain `Val` values — typically `Val::Str` names.
    ///
    /// This is a static, no-scope resolution: it extracts symbol names from
    /// uncompiled AST references without evaluating them. Use this to sanitize
    /// `Val` trees (e.g. meta) before serialization, so that boxed AST nodes
    /// never leak into output formats like manifest.hot or JSON.
    pub fn resolve_boxes(&self) -> Val {
        match self {
            Val::Map(m) => {
                let resolved: ValIndexMap = m
                    .iter()
                    .map(|(k, v)| (k.resolve_boxes(), v.resolve_boxes()))
                    .collect();
                Val::map(resolved)
            }
            Val::Vec(v) => Val::vec(v.iter().map(|item| item.resolve_boxes()).collect()),
            Val::Box(b) => {
                if let Some(func_ref) = b
                    .as_any()
                    .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>()
                {
                    Val::Str(std::sync::Arc::from(func_ref.name.as_str()))
                } else if let Some(type_ref) =
                    b.as_any().downcast_ref::<crate::lang::refs::TypeRef>()
                {
                    Val::Str(std::sync::Arc::from(type_ref.name.as_str()))
                } else if let Some(ns_ref) =
                    b.as_any().downcast_ref::<crate::lang::refs::NamespaceRef>()
                {
                    Val::Str(std::sync::Arc::from(ns_ref.path.as_str()))
                } else if let Some(ast_node) =
                    b.as_any().downcast_ref::<crate::lang::ast::AstNode>()
                {
                    Self::resolve_ast_value(&ast_node.0)
                } else {
                    self.clone()
                }
            }
            _ => self.clone(),
        }
    }

    /// Convert runtime-only boxed values into Hot-level data.
    ///
    /// `Val::Box` can hold VM implementation details such as bytecode lambdas and
    /// runtime refs. This method keeps ordinary Hot data intact while replacing
    /// those boxed implementation values with stable, user-facing values suitable
    /// for observability and other external JSON payloads.
    pub fn to_hot_data_repr(&self) -> Val {
        match self {
            Val::Map(m) => {
                let mapped: ValIndexMap = m
                    .iter()
                    .map(|(key, value)| (key.to_hot_data_repr(), value.to_hot_data_repr()))
                    .collect();
                Val::map(mapped)
            }
            Val::Vec(v) => Val::vec(v.iter().map(|item| item.to_hot_data_repr()).collect()),
            Val::Box(b) => Self::box_to_hot_data_repr(b.as_ref()),
            _ => self.clone(),
        }
    }

    fn typed_hot_data_value(type_name: &str, value: Val) -> Val {
        let mut map = ValIndexMap::default();
        map.insert(Val::from("$type"), Val::from(type_name.to_string()));
        map.insert(Val::from("$val"), value);
        Val::map(map)
    }

    fn lambda_info_data(lambda: &crate::lang::bytecode::LambdaInfo) -> Val {
        let mut meta = ValIndexMap::default();
        meta.insert(
            Val::from("parameters"),
            Val::vec(lambda.parameters.iter().cloned().map(Val::from).collect()),
        );
        meta.insert(Val::from("lazy"), Val::Bool(lambda.is_lazy_param));

        if !lambda.defining_namespace.is_empty() {
            meta.insert(
                Val::from("namespace"),
                Val::from(lambda.defining_namespace.clone()),
            );
        }

        let mut capture_names = lambda.capture_vars.clone();
        let mut extra_capture_names: Vec<String> = lambda
            .closure_env
            .keys()
            .filter(|name| !capture_names.iter().any(|known| known == *name))
            .cloned()
            .collect();
        extra_capture_names.sort();
        capture_names.extend(extra_capture_names);

        let captures: ValIndexMap = capture_names
            .into_iter()
            .filter_map(|name| {
                lambda
                    .closure_env
                    .get(&name)
                    .map(|value| (Val::from(name), value.to_hot_data_repr()))
            })
            .collect();

        if !captures.is_empty() {
            meta.insert(Val::from("captures"), Val::map(captures));
        }

        Val::map(meta)
    }

    fn simple_lazy_capture_value(lambda: &crate::lang::bytecode::LambdaInfo) -> Option<Val> {
        use crate::lang::bytecode::Instruction;

        if !lambda.is_lazy_param || !lambda.parameters.is_empty() || lambda.capture_vars.len() != 1
        {
            return None;
        }

        let [
            Instruction::LoadVar { dest, .. },
            Instruction::Return { value },
        ] = lambda.instructions.as_slice()
        else {
            return None;
        };

        if dest != value {
            return None;
        }

        lambda
            .closure_env
            .get(&lambda.capture_vars[0])
            .map(|value| value.to_hot_data_repr())
    }

    fn box_to_hot_data_repr(boxed: &dyn ValBox) -> Val {
        if let Some(func_ref) = boxed
            .as_any()
            .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>()
        {
            return Self::typed_hot_data_value("::hot::type/Fn", Val::from(func_ref.name.clone()));
        }

        if let Some(lambda) = boxed
            .as_any()
            .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
        {
            if let Some(value) = Self::simple_lazy_capture_value(lambda) {
                return value;
            }

            return Self::typed_hot_data_value("::hot::type/Fn", Self::lambda_info_data(lambda));
        }

        if let Some(ns_ref) = boxed
            .as_any()
            .downcast_ref::<crate::lang::refs::NamespaceRef>()
        {
            return Self::typed_hot_data_value(
                "::hot::type/Namespace",
                Val::from(ns_ref.path.clone()),
            );
        }

        if let Some(type_ref) = boxed.as_any().downcast_ref::<crate::lang::refs::TypeRef>() {
            return Val::from(type_ref.name.clone());
        }

        Val::from(boxed.to_string())
    }

    /// [`Val::to_hot_data_repr`] for a run or call record, which writes out
    /// every value in full. A Vec or Map shares its storage, so a small value
    /// can hold a large one thousands of times over, and a record of that would
    /// take far more memory than the run does. It can also nest deeper than a
    /// record can be read back. Either way the record holds an `Omitted` instead,
    /// and nothing is copied to find that out.
    pub fn to_record_repr(&self) -> Val {
        if let Err(error) = self.check_record_shape("record") {
            return if error.contains("depth") {
                crate::blob::omitted_too_deep_val(0)
            } else {
                crate::blob::omitted_val(crate::blob::MAX_INLINE_HARD_LIMIT_BYTES)
            };
        }
        self.record_repr_within(crate::blob::RECORD_BUDGET_FLOOR_BYTES)
    }

    /// Bound work where shared storage is expanded, never at ordinary native dispatch.
    /// Count occurrences, rather than unique nodes, to reject exponential DAG expansion.
    /// For an in-memory operation; see [`Val::check_record_shape`] for one
    /// that persists the value.
    pub fn check_shape(&self, operation: &str) -> Result<(), String> {
        self.check_shape_within(operation, limits::MAX_VALUE_DEPTH)
    }

    /// [`Val::check_shape`] for a value about to be persisted (a record, an
    /// event, a task or schedule payload, a store value), which must nest no
    /// deeper than a record can be read back.
    pub fn check_record_shape(&self, operation: &str) -> Result<(), String> {
        self.check_shape_within(operation, crate::blob::MAX_RECORD_DEPTH)
    }

    pub(crate) fn check_shape_within(
        &self,
        operation: &str,
        max_depth: usize,
    ) -> Result<(), String> {
        let max_nodes = limits::max_expanded_value_nodes();
        let max_bytes = limits::max_expanded_value_bytes();
        match self {
            Val::Vec(_) | Val::Map(_) | Val::Box(_) => {}
            Val::Str(s) if s.len() > max_bytes => {
                return Err(format!(
                    "{operation}: value exceeds expanded byte limit; raise HOT_MAX_EXPANDED_VALUE_BYTES"
                ));
            }
            Val::Bytes(b) if b.len() > max_bytes => {
                return Err(format!(
                    "{operation}: value exceeds expanded byte limit; raise HOT_MAX_EXPANDED_VALUE_BYTES"
                ));
            }
            _ => return Ok(()),
        }
        let mut nodes = max_nodes;
        let mut bytes = max_bytes;
        let mut pending = vec![(self, 0usize)];
        while let Some((value, depth)) = pending.pop() {
            if depth > max_depth {
                return Err(format!(
                    "{operation}: value exceeds maximum nesting depth ({max_depth})"
                ));
            }
            nodes = nodes.checked_sub(1).ok_or_else(|| {
                format!("{operation}: value exceeds expanded node limit ({max_nodes}; raise HOT_MAX_EXPANDED_VALUE_NODES)")
            })?;
            // The payload of a Str or Bytes, else about what a small value
            // takes written out. The node limit bounds how many there are.
            let leaf_bytes = match value {
                Val::Str(s) => s.len(),
                Val::Bytes(b) => b.len(),
                _ => REPR_NODE_BYTES,
            };
            bytes = bytes
                .checked_sub(leaf_bytes)
                .ok_or_else(|| format!("{operation}: value exceeds expanded byte limit; raise HOT_MAX_EXPANDED_VALUE_BYTES"))?;
            match value {
                Val::Vec(items) => {
                    if items.len() > nodes.saturating_sub(pending.len()) {
                        return Err(format!("{operation}: value exceeds expanded node limit"));
                    }
                    pending.extend(items.iter().map(|v| (v, depth + 1)));
                }
                Val::Map(items) => {
                    if items.len() > nodes.saturating_sub(pending.len()) / 2 {
                        return Err(format!("{operation}: value exceeds expanded node limit"));
                    }
                    pending.extend(
                        items
                            .iter()
                            .flat_map(|(k, v)| [(k, depth + 1), (v, depth + 1)]),
                    );
                }
                Val::Box(boxed) => {
                    if let Some(lambda) = boxed
                        .as_any()
                        .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                    {
                        if lambda.closure_env.len() > nodes.saturating_sub(pending.len()) {
                            return Err(format!("{operation}: value exceeds expanded node limit"));
                        }
                        pending.extend(lambda.closure_env.values().map(|v| (v, depth + 3)));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Reserve an upper bound for the text of a formatter that doesn't escape
    /// strings (`Str`, templates, `print`, `Display`) before it allocates.
    pub fn check_text_shape(&self, operation: &str) -> Result<(), String> {
        self.check_text_shape_as(operation, false)
    }

    /// [`Val::check_text_shape`] for a formatter that escapes strings and
    /// indents (`Debug`, Hot and JSON formatting).
    pub fn check_escaped_text_shape(&self, operation: &str) -> Result<(), String> {
        self.check_text_shape_as(operation, true)
    }

    fn check_text_shape_as(&self, operation: &str, escaped: bool) -> Result<(), String> {
        self.check_shape(operation)?;
        let mut left = limits::max_string_bytes();
        let mut pending = vec![(self, 0usize)];
        while let Some((value, depth)) = pending.pop() {
            // A separator, indentation where the formatter indents, and the
            // value's own text. An escape takes at most 6 bytes a byte; a byte
            // of Bytes reads as up to `255, `.
            let text = match value {
                Val::Str(s) => s.len().saturating_mul(if escaped { 6 } else { 1 }) + 2,
                Val::Bytes(b) => b.len().saturating_mul(6) + 9,
                Val::Int(i) => {
                    i.unsigned_abs()
                        .checked_ilog10()
                        .map_or(1, |d| d as usize + 1)
                        + 1
                }
                Val::Dec(d) => {
                    d.digits_count() + d.fractional_digits_count().unsigned_abs() as usize + 3
                }
                Val::Vec(_) => 2,
                Val::Map(items) => items.len().saturating_mul(2) + 2,
                Val::Box(_) => 64,
                Val::Bool(_) | Val::Null | Val::Byte(_) => 9,
            };
            let indent = if escaped { depth.saturating_mul(2) } else { 0 };
            left = left
                .checked_sub(2usize.saturating_add(indent).saturating_add(text))
                .ok_or_else(|| format!("{operation}: formatted value exceeds byte limit"))?;
            match value {
                Val::Vec(items) => pending.extend(items.iter().map(|value| (value, depth + 1))),
                Val::Map(items) => pending.extend(
                    items
                        .iter()
                        .flat_map(|(key, value)| [(key, depth + 1), (value, depth + 1)]),
                ),
                _ => {}
            }
        }
        Ok(())
    }

    /// Checked terminal conversion. Call this while still on the VM's blocking
    /// thread, before any async completion or notification path sees the value.
    pub fn to_checked_json(&self, operation: &str) -> Result<serde_json::Value, String> {
        self.check_shape(operation)?;
        self.to_checked_json_with_limit(operation, limits::max_string_bytes())
    }

    /// [`Val::to_checked_json`] for a payload that is persisted (a task,
    /// schedule, alert or checkpoint payload), held to the record depth.
    pub fn to_checked_record_json(&self, operation: &str) -> Result<serde_json::Value, String> {
        self.check_record_shape(operation)?;
        self.to_checked_json_with_limit(operation, limits::max_string_bytes())
    }

    fn to_checked_json_with_limit(
        &self,
        operation: &str,
        max_bytes: usize,
    ) -> Result<serde_json::Value, String> {
        /// Counts the serialized bytes, failing past the limit, and keeps none.
        struct LimitedJson(usize, usize);
        impl std::io::Write for LimitedJson {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if bytes.len() > self.1.saturating_sub(self.0) {
                    return Err(std::io::Error::other("value exceeds serialized byte limit"));
                }
                self.0 += bytes.len();
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let repr = self.to_hot_data_repr();
        serde_json::to_writer(&mut LimitedJson(0, max_bytes), &repr)
            .map_err(|e| format!("{operation}: {e}"))?;
        // Built directly, not parsed back: parsing stops at 128 levels, and
        // a value may nest deeper than that.
        serde_json::to_value(&repr).map_err(|e| format!("{operation}: {e}"))
    }

    fn record_repr_within(&self, floor: usize) -> Val {
        // Nearly every value is under the floor, and pays for nothing more.
        let mut budget = ReprBudget::for_record(floor);
        match self.spend_repr(&mut budget) {
            Ok(()) => return self.to_hot_data_repr(),
            Err(ReprLimit::Depth) => {
                return crate::blob::omitted_too_deep_val(floor - budget.bytes_left);
            }
            Err(ReprLimit::Size) => {}
        }

        // A value that really is this large is recorded: blob storage takes it,
        // and the run already holds it, so recording it costs a small multiple.
        let allowed = self
            .resident_bytes()
            .saturating_mul(crate::blob::RECORD_BUDGET_PER_RESIDENT_BYTE)
            .max(floor);
        let mut budget = ReprBudget::for_record(allowed);
        match self.spend_repr(&mut budget) {
            Ok(()) => self.to_hot_data_repr(),
            Err(ReprLimit::Size) => crate::blob::omitted_val(allowed),
            Err(ReprLimit::Depth) => crate::blob::omitted_too_deep_val(allowed - budget.bytes_left),
        }
    }

    /// Walk what [`Val::to_hot_data_repr`] would copy, without copying it,
    /// stopping as soon as `budget` runs out.
    fn spend_repr(&self, budget: &mut ReprBudget) -> Result<(), ReprLimit> {
        budget.spend(REPR_NODE_BYTES)?;
        match self {
            Val::Map(m) => {
                let depth = budget.descend(1)?;
                for (key, value) in m.iter() {
                    key.spend_repr(budget)?;
                    value.spend_repr(budget)?;
                }
                budget.depth_left = depth;
            }
            Val::Vec(v) => {
                let depth = budget.descend(1)?;
                for item in v.iter() {
                    item.spend_repr(budget)?;
                }
                budget.depth_left = depth;
            }
            Val::Str(s) => budget.spend(s.len())?,
            Val::Bytes(b) => budget.spend(b.len())?,
            Val::Box(b) => {
                if let Some(lambda) = b
                    .as_any()
                    .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                {
                    // Its Map, `$val`'s Map and `captures` hold what it captured.
                    let depth = budget.descend(3)?;
                    for value in lambda.closure_env.values() {
                        value.spend_repr(budget)?;
                    }
                    budget.depth_left = depth;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Bytes this value occupies, counting storage shared within it once, in
    /// the units [`ReprBudget`] spends. Takes time for what is stored, however
    /// many times the value repeats it.
    fn resident_bytes(&self) -> usize {
        let mut seen = std::collections::HashSet::new();
        let mut total = 0usize;
        let mut stack = vec![self];
        while let Some(val) = stack.pop() {
            total = total.saturating_add(REPR_NODE_BYTES);
            match val {
                Val::Str(s) if seen.insert(s.as_ptr().cast::<()>()) => {
                    total = total.saturating_add(s.len());
                }
                Val::Bytes(b) if seen.insert(Arc::as_ptr(b).cast::<()>()) => {
                    total = total.saturating_add(b.len());
                }
                Val::Vec(v) if seen.insert(Arc::as_ptr(v).cast::<()>()) => {
                    stack.extend(v.iter());
                }
                Val::Map(m) if seen.insert(Arc::as_ptr(m).cast::<()>()) => {
                    stack.extend(m.iter().flat_map(|(key, value)| [key, value]));
                }
                Val::Box(b) => {
                    if let Some(lambda) = b
                        .as_any()
                        .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
                    {
                        stack.extend(lambda.closure_env.values());
                    }
                }
                _ => {}
            }
        }
        total
    }

    fn format_box_display(boxed: &dyn ValBox) -> String {
        if let Some(func_ref) = boxed
            .as_any()
            .downcast_ref::<crate::lang::runtime::function_ref::FunctionRef>()
        {
            return func_ref.name.clone();
        }

        if let Some(type_ref) = boxed.as_any().downcast_ref::<crate::lang::refs::TypeRef>() {
            return type_ref.name.clone();
        }

        if let Some(ns_ref) = boxed
            .as_any()
            .downcast_ref::<crate::lang::refs::NamespaceRef>()
        {
            return ns_ref.path.clone();
        }

        if let Some(lambda) = boxed
            .as_any()
            .downcast_ref::<crate::lang::bytecode::LambdaInfo>()
        {
            if let Some(value) = Self::simple_lazy_capture_value(lambda) {
                return value.format_hot_display(0);
            }

            let mut meta = ValIndexMap::default();
            meta.insert(
                Val::from("parameters"),
                Val::vec(lambda.parameters.iter().cloned().map(Val::from).collect()),
            );
            meta.insert(Val::from("lazy"), Val::Bool(lambda.is_lazy_param));

            if !lambda.defining_namespace.is_empty() {
                meta.insert(
                    Val::from("namespace"),
                    Val::from(lambda.defining_namespace.clone()),
                );
            }

            return Self::typed_hot_data_value("::hot::type/Fn", Val::map(meta))
                .format_hot_display(0);
        }

        boxed.to_string()
    }

    /// Extract a plain Val from an AST Value node without evaluating it.
    /// Literals remain values; references and expressions become Hot-like source
    /// strings so boxed AST never disappears into `null` in serialized metadata.
    fn resolve_ast_value(value: &crate::lang::ast::Value) -> Val {
        use crate::lang::ast::{Ref, Value};
        match value {
            Value::Ref(Ref::Var(var_ref)) => {
                Val::Str(std::sync::Arc::from(ToString::to_string(&var_ref.var)))
            }
            Value::Ref(Ref::Ns(ns_ref)) => {
                let base = ToString::to_string(&ns_ref.ns);
                let full = match &ns_ref.function_name {
                    Some(fn_name) => format!("{}/{}", base, fn_name),
                    None => base,
                };
                Val::Str(std::sync::Arc::from(full))
            }
            Value::Val(v, _) => v.resolve_boxes(),
            _ => Val::from(ToString::to_string(value)),
        }
    }

    /// Returns a pretty-printed Hot syntax representation of the value
    /// This is the default display format and produces valid Hot code
    pub fn pretty_print(&self) -> String {
        self.format_hot(0)
    }

    /// Returns a pretty-printed JSON representation of the value
    /// Use this when you specifically need JSON output (e.g., for APIs)
    pub fn pretty_print_json(&self) -> String {
        self.format_json(0)
    }

    /// Returns a formatted string based on the value format preference in conf
    /// Reads `value.format` from conf — the conf root is already the `hot`
    /// map, so this corresponds to `hot.value.format` in hot.hot (defaults to "hot")
    /// Format value for display based on configuration
    /// Uses `value.format` setting: "hot" (default) or "json"
    /// For Hot format, uses the human-readable display format with typed value syntax
    pub fn format_with_conf(&self, conf: Option<&Val>) -> String {
        let format = conf
            .map(|c| c.get_str_or_default("value.format", "hot"))
            .unwrap_or_else(|| "hot".to_string());

        match ValFormat::parse(&format) {
            ValFormat::Hot => self.format_hot_display(0),
            ValFormat::Json => self.format_json(0),
        }
    }

    /// Converts a Val::Map to dot-separated key-value pairs with a configurable prefix and section breaks
    ///
    /// This method recursively traverses a map structure and creates dot-separated key-value pairs.
    /// All depths are fully traversed. A blank line is added between sections when the second
    /// segment of the key changes.
    ///
    /// # Arguments
    /// * `prefix` - The prefix to add to each key (e.g., "hot.")
    ///
    /// # Returns
    /// A string with each key-value pair on a separate line, with section breaks
    ///
    /// # Example
    /// ```
    /// use hot::val::Val;
    /// use hot::val;
    ///
    /// let val = val!({
    ///     "app": {
    ///         "port": 4680,
    ///         "name": "myapp"
    ///     },
    ///     "database": {
    ///         "host": "localhost"
    ///     }
    /// });
    ///
    /// let output = val.to_dot_separated_with_section_breaks("hot.");
    /// // Output:
    /// // hot.app.port = 4680
    /// // hot.app.name = "myapp"
    /// //
    /// // hot.database.host = "localhost"
    /// ```
    pub fn to_dot_separated_with_section_breaks(&self, prefix: &str) -> String {
        let mut result = Vec::new();
        self.collect_dot_separated(&mut result, prefix, 0, 0);

        // Add section breaks when the second segment changes
        let mut output = Vec::new();
        let mut last_second_segment = String::new();

        for line in result {
            // Extract the second segment from the line (now without equals sign)
            if let Some(space_pos) = line.find(' ') {
                let key_part = &line[..space_pos];
                let segments: Vec<&str> = key_part.split('.').collect();

                if segments.len() >= 2 {
                    let second_segment = segments[1].to_string();

                    // Add a blank line if the second segment changed and we have previous content
                    if !last_second_segment.is_empty() && last_second_segment != second_segment {
                        output.push(String::new()); // Add blank line
                    }

                    last_second_segment = second_segment;
                }
            }

            output.push(line);
        }

        output.join("\n")
    }

    /// Converts a Val::Map to dot-separated key-value pairs with a configurable prefix
    ///
    /// This method recursively traverses a map structure and creates dot-separated key-value pairs.
    /// All depths are fully traversed.
    ///
    /// # Arguments
    /// * `prefix` - The prefix to add to each key (e.g., "hot.")
    ///
    /// # Returns
    /// A string with each key-value pair on a separate line
    ///
    /// # Example
    /// ```
    /// use hot::val::Val;
    /// use hot::val;
    ///
    /// let val = val!({
    ///     "app": {
    ///         "port": 4680,
    ///         "name": "myapp"
    ///     },
    ///     "database": {
    ///         "host": "localhost"
    ///     }
    /// });
    ///
    /// let output = val.to_dot_separated("hot.");
    /// // Output:
    /// // hot.app.port = 4680
    /// // hot.app.name = "myapp"
    /// // hot.database.host = "localhost"
    /// ```
    pub fn to_dot_separated(&self, prefix: &str) -> String {
        self.to_dot_separated_with_depth(prefix, 0)
    }

    /// Converts a Val::Map to dot-separated key-value pairs with a configurable prefix and depth limit
    ///
    /// This method recursively traverses a map structure and creates dot-separated key-value pairs.
    ///
    /// # Arguments
    /// * `prefix` - The prefix to add to each key (e.g., "hot.")
    /// * `max_depth` - Maximum depth to traverse (0 = no limit)
    ///
    /// # Returns
    /// A string with each key-value pair on a separate line
    ///
    /// # Example
    /// ```
    /// use hot::val::Val;
    /// use hot::val;
    ///
    /// let val = val!({
    ///     "app": {
    ///         "port": 4680,
    ///         "name": "myapp"
    ///     },
    ///     "database": {
    ///         "host": "localhost"
    ///     }
    /// });
    ///
    /// let output = val.to_dot_separated_with_depth("hot.", 0);
    /// // Output:
    /// // hot.app.port = 4680
    /// // hot.app.name = "myapp"
    /// // hot.database.host = "localhost"
    /// ```
    pub fn to_dot_separated_with_depth(&self, prefix: &str, max_depth: usize) -> String {
        let mut result = Vec::new();
        self.collect_dot_separated(&mut result, prefix, max_depth, 0);
        result.join("\n")
    }

    /// Check if a key needs bracket notation due to special characters
    fn needs_bracket_notation(key: &str) -> bool {
        // A key needs bracket notation if it's not a valid identifier according to the Hot lexer.
        // Based on the lexer implementation in lang/lexer.rs:
        // - Must start with alphabetic, '_', or '$'
        // - Can contain alphanumeric, '_', '$', or '-'
        if key.is_empty() {
            return true;
        }

        let mut chars = key.chars();
        let first_char = chars.next().unwrap();

        // Check first character
        if !(first_char.is_alphabetic() || first_char == '_' || first_char == '$') {
            return true;
        }

        // Check remaining characters
        !chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$' || c == '-')
    }

    /// Helper method to recursively collect dot-separated key-value pairs
    fn collect_dot_separated(
        &self,
        result: &mut Vec<String>,
        current_path: &str,
        max_depth: usize,
        current_depth: usize,
    ) {
        // Check depth limit (0 means no limit)
        if max_depth > 0 && current_depth >= max_depth {
            // At max depth, output the current value as-is
            result.push(format!(
                "{} {}",
                current_path.trim_end_matches('.'),
                self.format_value_for_dot_separated()
            ));
            return;
        }

        match self {
            Val::Map(map) => {
                // Handle empty maps explicitly
                if map.is_empty() {
                    result.push(format!(
                        "{} {}",
                        current_path.trim_end_matches('.'),
                        self.format_value_for_dot_separated()
                    ));
                    return;
                }

                // Check if any keys in this map need bracket notation
                let has_special_keys = map.keys().any(|key| {
                    if let Val::Str(key_str) = key {
                        Self::needs_bracket_notation(key_str)
                    } else {
                        false
                    }
                });

                // If we have special keys:
                // - With no depth limit (max_depth = 0): use bracket notation for individual assignments
                // - With depth limit and at/beyond that limit: use map literal
                if has_special_keys && max_depth > 0 && current_depth + 1 >= max_depth {
                    // At or beyond depth limit, output the entire map as a literal
                    result.push(format!(
                        "{} {}",
                        current_path.trim_end_matches('.'),
                        self.format_value_for_dot_separated()
                    ));
                    return;
                }

                // Process each key-value pair
                for (key, value) in map.iter() {
                    if let Val::Str(key_str) = key {
                        // Choose the appropriate path format based on key and depth settings
                        let new_path = if Self::needs_bracket_notation(key_str) && max_depth == 0 {
                            // Use bracket notation for special keys when no depth limit is specified
                            format!("{}[{:?}]", current_path.trim_end_matches('.'), key_str)
                        } else {
                            // Use dot notation for simple keys or when depth limit is specified
                            format!("{}{}", current_path, key_str)
                        };

                        // If the value is a simple type or we're at max depth, output it directly
                        if !value.is_container()
                            || (max_depth > 0 && current_depth + 1 >= max_depth)
                        {
                            result.push(format!(
                                "{} {}",
                                new_path,
                                value.format_value_for_dot_separated()
                            ));
                        } else {
                            // Recursively process container types
                            value.collect_dot_separated(
                                result,
                                &format!("{}.", new_path),
                                max_depth,
                                current_depth + 1,
                            );
                        }
                    }
                }
            }
            _ => {
                // For non-map types, just output the value
                result.push(format!(
                    "{} {}",
                    current_path.trim_end_matches('.'),
                    self.format_value_for_dot_separated()
                ));
            }
        }
    }

    /// Helper method to check if a value is a container type (Map, Vec)
    fn is_container(&self) -> bool {
        matches!(self, Val::Map(_) | Val::Vec(_))
    }

    /// Helper method to format a value for dot-separated output
    fn format_value_for_dot_separated(&self) -> String {
        match self {
            Val::Str(s) => format!("\"{}\"", s),
            Val::Int(i) => ToString::to_string(i),
            Val::Dec(d) => format!("{}", d),
            Val::Bool(b) => ToString::to_string(b),
            Val::Null => "null".to_string(),
            Val::Byte(b) => ToString::to_string(b),
            Val::Bytes(bytes) => format!("{:?}", bytes),
            Val::Vec(vec) => {
                let items: Vec<String> = vec
                    .iter()
                    .map(|v| v.format_value_for_dot_separated())
                    .collect();
                format!("[{}]", items.join(", "))
            }
            Val::Map(_) => {
                // For nested maps, use pretty_print as fallback
                self.pretty_print()
            }
            Val::Box(boxed) => format!("Box({})", ValBox::to_string(boxed.as_ref())),
        }
    }

    /// Gets an integer value at the specified path, with a default if not found or wrong type
    pub fn get_int_or_default(&self, path: &str, default: i64) -> i64 {
        if let Some(val) = self.get(path) {
            match val {
                Val::Int(i) => i,
                Val::Dec(d) => d.to_i64().unwrap_or(default),
                Val::Str(s) => s.parse::<i64>().unwrap_or(default),
                _ => default,
            }
        } else {
            default
        }
    }

    /// Gets an integer value at the specified path, expecting it to exist
    pub fn get_int(&self, path: &str) -> i64 {
        self.get(path)
            .and_then(|val| match val {
                Val::Int(i) => Some(i),
                Val::Dec(d) => d.to_i64().ok(),
                Val::Str(s) => s.parse::<i64>().ok(),
                _ => None,
            })
            .unwrap_or_else(|| panic!("Expected integer value at path '{}'", path))
    }

    /// Gets a string value at the specified path, with a default if not found
    pub fn get_str_or_default(&self, path: &str, default: &str) -> String {
        if let Some(val) = self.get(path) {
            match val {
                Val::Str(s) => ToString::to_string(&*s),
                _ => ToString::to_string(&val).trim_matches('"').to_string(),
            }
        } else {
            // Use ToString explicitly to avoid ambiguity
            ToString::to_string(default)
        }
    }

    /// Gets a string value at the specified path, expecting it to exist
    pub fn get_str(&self, path: &str) -> String {
        self.get(path)
            .map(|val| match val {
                Val::Str(s) => ToString::to_string(&*s),
                _ => ToString::to_string(&val).trim_matches('"').to_string(),
            })
            .unwrap_or_else(|| panic!("Expected string value at path '{}'", path))
    }

    /// Gets a boolean value at the specified path, with a default if not found or wrong type
    pub fn get_bool_or_default(&self, path: &str, default: bool) -> bool {
        if let Some(val) = self.get(path) {
            match val {
                Val::Bool(b) => b,
                Val::Int(i) => i != 0,
                Val::Str(s) => s.parse::<bool>().unwrap_or(default),
                _ => default,
            }
        } else {
            default
        }
    }

    /// Gets a boolean value at the specified path, expecting it to exist
    pub fn get_bool(&self, path: &str) -> bool {
        self.get(path)
            .and_then(|val| match val {
                Val::Bool(b) => Some(b),
                Val::Int(i) => Some(i != 0),
                Val::Str(s) => s.parse::<bool>().ok(),
                _ => None,
            })
            .unwrap_or_else(|| panic!("Expected boolean value at path '{}'", path))
    }

    /// Gets a float value at the specified path, with a default if not found or wrong type
    pub fn get_float_or_default(&self, path: &str, default: f64) -> f64 {
        if let Some(val) = self.get(path) {
            match val {
                Val::Int(i) => i as f64,
                Val::Dec(d) => d.to_f64(),
                Val::Str(s) => s.parse::<f64>().unwrap_or(default),
                _ => default,
            }
        } else {
            default
        }
    }

    /// Gets a float value at the specified path, expecting it to exist
    pub fn get_float(&self, path: &str) -> f64 {
        self.get(path)
            .and_then(|val| match val {
                Val::Int(i) => Some(i as f64),
                Val::Dec(d) => Some(d.to_f64()),
                Val::Str(s) => s.parse::<f64>().ok(),
                _ => None,
            })
            .unwrap_or_else(|| panic!("Expected float value at path '{}'", path))
    }

    /// Gets a decimal value at the specified path, with a default if not found or wrong type
    pub fn get_decimal_or_default(&self, path: &str, default: D256) -> D256 {
        match self.get(path) {
            Some(Val::Dec(d)) => d,
            Some(Val::Int(i)) => D256::from(i),
            Some(Val::Str(s)) => {
                D256::from_str(&s, fastnum::decimal::Context::default()).unwrap_or(default)
            }
            _ => default,
        }
    }

    /// Gets a decimal value at the specified path, expecting it to exist
    pub fn get_decimal(&self, path: &str) -> D256 {
        self.get(path)
            .and_then(|val| match val {
                Val::Dec(d) => Some(d),
                Val::Int(i) => Some(D256::from(i)),
                Val::Str(s) => D256::from_str(&s, fastnum::decimal::Context::default()).ok(),
                _ => None,
            })
            .unwrap_or_else(|| panic!("Expected decimal value at path '{}'", path))
    }

    /// Gets a vector of strings at the specified path, with a default if not found or wrong type
    pub fn get_vec_str_or_default(&self, path: &str, default: Vec<String>) -> Vec<String> {
        if let Some(val) = self.get(path) {
            match val {
                Val::Vec(vec) => {
                    let mut result = Vec::new();
                    for item in vec.iter() {
                        if let Val::Str(s) = item {
                            result.push(ToString::to_string(&**s));
                        }
                    }
                    result
                }
                _ => default,
            }
        } else {
            default
        }
    }

    /// Gets a vector of strings at the specified path, expecting it to exist
    pub fn get_vec_str(&self, path: &str) -> Vec<String> {
        self.get(path)
            .and_then(|val| match val {
                Val::Vec(vec) => {
                    let mut result = Vec::new();
                    for item in vec.iter() {
                        if let Val::Str(s) = item {
                            result.push(ToString::to_string(&**s));
                        }
                    }
                    Some(result)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("Expected vector of strings at path '{}'", path))
    }

    /// Gets a value at the specified dot-delimited path
    ///
    /// Example:
    /// ```
    /// use hot::val::Val;
    ///
    /// // Create test structure using From implementation
    /// let profile = Val::from([
    ///     (Val::from("name"), Val::from("John"))
    /// ]);
    ///
    /// let user = Val::from([
    ///     (Val::from("profile"), profile)
    /// ]);
    ///
    /// let value = Val::from([
    ///     (Val::from("user"), user)
    /// ]);
    ///
    /// // Access nested value by path
    /// assert_eq!(value.get("user.profile.name"), Some(Val::from("John")));
    ///
    /// // These are equivalent:
    /// assert_eq!(
    ///     value.get("user.profile.name"),
    ///     value.get("user.profile").and_then(|v| v.get("name"))
    /// );
    /// ```
    pub fn get(&self, path: &str) -> Option<Val> {
        if path.is_empty() {
            return Some(self.clone());
        }

        let deep_path_parts: Vec<&str> = path.split('.').collect();
        self.get_by_deep_path_parts(&deep_path_parts)
    }

    /// Gets a value using parts of a path
    fn get_by_deep_path_parts(&self, deep_path_parts: &[&str]) -> Option<Val> {
        if deep_path_parts.is_empty() {
            return Some(self.clone());
        }

        match self {
            Val::Map(map) => {
                let key = Val::from(deep_path_parts[0]);
                if let Some(value) = map.get(&key) {
                    if deep_path_parts.len() == 1 {
                        Some(value.clone())
                    } else {
                        value.get_by_deep_path_parts(&deep_path_parts[1..])
                    }
                } else {
                    // If direct access fails, check if this is a struct-like type with $val
                    if self.is_struct_like_type() {
                        if let Some(Val::Map(val_map)) = str_entry(map, "$val") {
                            // Try to access the field from the $val map
                            if let Some(value) = val_map.get(&key) {
                                if deep_path_parts.len() == 1 {
                                    Some(value.clone())
                                } else {
                                    value.get_by_deep_path_parts(&deep_path_parts[1..])
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
            }
            Val::Vec(vec) => {
                if let Ok(index) = deep_path_parts[0].parse::<usize>() {
                    if index < vec.len() {
                        if deep_path_parts.len() == 1 {
                            Some(vec[index].clone())
                        } else {
                            vec[index].get_by_deep_path_parts(&deep_path_parts[1..])
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            _ => {
                if deep_path_parts.len() == 1 {
                    Some(self.clone())
                } else {
                    None // Cannot navigate deeper into primitive values
                }
            }
        }
    }

    /// Sets a value at the specified dot-delimited path
    ///
    /// Returns a new Val with the value at the specified path updated.
    /// Creates intermediate maps as needed if they don't exist.
    ///
    /// Example:
    /// ```
    /// use hot::val::Val;
    ///
    /// // Create test structure using From implementation
    /// let profile = Val::from([
    ///     (Val::from("name"), Val::from("John"))
    /// ]);
    ///
    /// let user = Val::from([
    ///     (Val::from("profile"), profile)
    /// ]);
    ///
    /// let mut value = Val::from([
    ///     (Val::from("user"), user)
    /// ]);
    ///
    /// // Update existing value
    /// value = value.set("user.profile.name", Val::from("Jane"));
    /// assert_eq!(value.get("user.profile.name"), Some(Val::from("Jane")));
    ///
    /// // Creates intermediate maps as needed
    /// value = value.set("user.settings.theme", Val::from("dark"));
    /// assert_eq!(value.get("user.settings.theme"), Some(Val::from("dark")));
    /// ```
    pub fn set(&self, path: &str, value: Val) -> Val {
        if path.is_empty() {
            return value;
        }

        let deep_path_parts: Vec<&str> = path.split('.').collect();
        self.set_by_deep_path_parts(&deep_path_parts, value)
    }

    /// Sets a value using parts of a path
    fn set_by_deep_path_parts(&self, deep_path_parts: &[&str], value: Val) -> Val {
        if deep_path_parts.is_empty() {
            return value;
        }

        let current_part = deep_path_parts[0];
        let remaining_parts = &deep_path_parts[1..];

        match self {
            Val::Map(map) => {
                let mut new_indexmap = (**map).clone(); // Clone inner IndexMap
                let key = Val::from(current_part.to_string());

                if remaining_parts.is_empty() {
                    // We've reached the end of the path, set the value

                    // Check if this is a struct-like type - always redirect field access to $val
                    if self.is_struct_like_type()
                        && key != Val::from("$type")
                        && key != Val::from("$val")
                    {
                        // Try to set the field in the $val map
                        if let Some(Val::Map(val_map)) = str_entry(map, "$val") {
                            let mut new_val_map = (**val_map).clone(); // Clone inner IndexMap
                            new_val_map.insert(key, value);
                            new_indexmap
                                .insert(Val::from("$val"), Val::map(new_val_map.into_inner()));
                        } else {
                            // $val doesn't exist or isn't a map, create it
                            let mut new_val_map = ValIndexMap::default();
                            new_val_map.insert(key, value);
                            new_indexmap.insert(Val::from("$val"), Val::map(new_val_map));
                        }
                    } else {
                        // Normal behavior: set the key directly
                        new_indexmap.insert(key, value);
                    }
                } else {
                    // We need to go deeper
                    let next_val = if let Some(existing) = map.get(&key) {
                        existing.set_by_deep_path_parts(remaining_parts, value)
                    } else {
                        // Check if this is a struct-like type and we should look in $val
                        if self.is_struct_like_type()
                            && let Some(Val::Map(val_map)) = str_entry(map, "$val")
                        {
                            if let Some(existing) = val_map.get(&key) {
                                // Found the field in $val, update it
                                let updated_field =
                                    existing.set_by_deep_path_parts(remaining_parts, value);
                                let mut new_val_map = (**val_map).clone();
                                new_val_map.insert(key, updated_field);
                                new_indexmap
                                    .insert(Val::from("$val"), Val::map(new_val_map.into_inner()));
                                return Val::map(new_indexmap.into_inner());
                            } else {
                                // Field doesn't exist in $val, create it
                                let new_field =
                                    Val::map_empty().set_by_deep_path_parts(remaining_parts, value);
                                let mut new_val_map = (**val_map).clone();
                                new_val_map.insert(key, new_field);
                                new_indexmap
                                    .insert(Val::from("$val"), Val::map(new_val_map.into_inner()));
                                return Val::map(new_indexmap.into_inner());
                            }
                        }

                        // Create a new map or vec for the intermediate path
                        // If next part is numeric, create a Vec; otherwise a Map
                        if !remaining_parts.is_empty()
                            && remaining_parts[0].parse::<usize>().is_ok()
                        {
                            Val::vec_empty().set_by_deep_path_parts(remaining_parts, value)
                        } else {
                            Val::map_empty().set_by_deep_path_parts(remaining_parts, value)
                        }
                    };
                    new_indexmap.insert(key, next_val);
                }

                Val::map(new_indexmap.into_inner())
            }
            Val::Vec(vec) => {
                if let Ok(index) = current_part.parse::<usize>() {
                    let mut new_vec = vec.to_vec();

                    // Ensure the vector is big enough
                    if index >= new_vec.len() {
                        // If we're extending the vector, fill with null values
                        new_vec.resize(index + 1, Val::Null);
                    }

                    if remaining_parts.is_empty() {
                        // Set the value directly
                        new_vec[index] = value;
                    } else {
                        // Navigate deeper
                        new_vec[index] =
                            new_vec[index].set_by_deep_path_parts(remaining_parts, value);
                    }

                    Val::vec(new_vec)
                } else {
                    // If we can't parse the index, create a map instead
                    let mut new_indexmap = ValIndexMap::default();
                    let key = Val::from(current_part.to_string());

                    if remaining_parts.is_empty() {
                        new_indexmap.insert(key, value);
                    } else {
                        new_indexmap.insert(
                            key,
                            Val::map_empty().set_by_deep_path_parts(remaining_parts, value),
                        );
                    }

                    Val::map(new_indexmap)
                }
            }
            _ => {
                // For primitive values, check if current_part is numeric (create Vec) or string (create Map)
                if let Ok(index) = current_part.parse::<usize>() {
                    // Create a new vector
                    let mut new_vec = vec![Val::Null; index + 1];
                    if remaining_parts.is_empty() {
                        new_vec[index] = value;
                    } else {
                        // If next part is numeric, create Vec; otherwise Map
                        new_vec[index] = if !remaining_parts.is_empty()
                            && remaining_parts[0].parse::<usize>().is_ok()
                        {
                            Val::vec_empty().set_by_deep_path_parts(remaining_parts, value)
                        } else {
                            Val::map_empty().set_by_deep_path_parts(remaining_parts, value)
                        };
                    }
                    Val::vec(new_vec)
                } else {
                    // Create a new map
                    let mut new_indexmap = ValIndexMap::default();
                    let key = Val::from(current_part.to_string());

                    if remaining_parts.is_empty() {
                        new_indexmap.insert(key, value);
                    } else {
                        // If next part is numeric, create Vec; otherwise Map
                        let next_val = if !remaining_parts.is_empty()
                            && remaining_parts[0].parse::<usize>().is_ok()
                        {
                            Val::vec_empty().set_by_deep_path_parts(remaining_parts, value)
                        } else {
                            Val::map_empty().set_by_deep_path_parts(remaining_parts, value)
                        };
                        new_indexmap.insert(key, next_val);
                    }

                    Val::map(new_indexmap)
                }
            }
        }
    }

    /// Merges two values, performing a deep merge for maps
    ///
    /// When merging maps:
    /// - Keys that exist in both maps are merged:
    ///   - If both values are maps, they're recursively merged
    ///   - Otherwise, the value from the second map is used
    /// - Keys that exist in only one map are included in the result
    ///
    /// For non-map values, the right-side value always wins
    ///
    /// Example:
    /// ```
    /// use hot::val;
    ///
    /// let map1 = val!({
    ///     "settings": {
    ///         "theme": "light"
    ///     }
    /// });
    ///
    /// let map2 = val!({
    ///     "settings": {
    ///         "language": "en"
    ///     }
    /// });
    ///
    /// let merged = map1.merge(&map2);
    /// // Result has both settings merged: {"settings": {"theme": "light", "language": "en"}}
    /// ```
    pub fn merge(&self, other: &Val) -> Val {
        use std::time::Instant;
        let start = Instant::now();

        let result = match (self, other) {
            // If both are maps, perform a deep merge
            (Val::Map(map1), Val::Map(map2)) => {
                let analysis_start = Instant::now();

                // Fast path: if one map is empty, return the other
                if map1.is_empty() {
                    return Val::Map(map2.clone());
                }
                if map2.is_empty() {
                    return Val::Map(map1.clone());
                }

                // Check for overlapping keys to optimize the common case
                let mut has_overlaps = false;
                let mut _overlap_count = 0;
                for key in map2.keys() {
                    if map1.contains_key(key) {
                        has_overlaps = true;
                        _overlap_count += 1;
                    }
                }
                let _analysis_duration = analysis_start.elapsed();

                let build_start = Instant::now();
                let mut result = ValIndexMap::with_capacity_and_hasher(
                    map1.len() + map2.len(),
                    Default::default(),
                );

                if !has_overlaps {
                    // No overlapping keys - just combine both maps (fast path)
                    result.extend(map1.iter().map(|(k, v)| (k.clone(), v.clone())));
                    result.extend(map2.iter().map(|(k, v)| (k.clone(), v.clone())));
                } else {
                    // There are overlapping keys - need to merge.
                    // Preserve the first map's key order (matching the fast
                    // path above), then append keys only in the second map.
                    for (key, value1) in map1.iter() {
                        if let Some(value2) = map2.get(key) {
                            // Key exists in both maps, merge the values
                            let merged_value = value1.merge(value2);
                            result.insert(key.clone(), merged_value);
                        } else {
                            result.insert(key.clone(), value1.clone());
                        }
                    }

                    for (key, value2) in map2.iter() {
                        if !map1.contains_key(key) {
                            result.insert(key.clone(), value2.clone());
                        }
                    }
                }
                let _build_duration = build_start.elapsed();

                // if _analysis_duration.as_micros() > 100 || _build_duration.as_micros() > 200 {
                //     eprintln!(
                //         "[PERF] Val::merge map: analysis={:.2}ms, build={:.2}ms, overlaps={}, total={:.2}ms",
                //         _analysis_duration.as_secs_f64() * 1000.0,
                //         _build_duration.as_secs_f64() * 1000.0,
                //         _overlap_count,
                //         start.elapsed().as_secs_f64() * 1000.0
                //     );
                // }

                Val::map(result)
            }
            // For any other combination, the second value overwrites the first
            (_, other_val) => other_val.clone(),
        };

        let _total_duration = start.elapsed();
        // if _total_duration.as_micros() > 200 {
        //     eprintln!(
        //         "[PERF] Val::merge total: {:.2}ms",
        //         _total_duration.as_secs_f64() * 1000.0
        //     );
        // }

        result
    }

    /// Sets an integer value at the specified path
    ///
    /// If the value is None, uses the default value.
    /// Returns a new Val with the value set at the specified path.
    pub fn set_int(&self, path: &str, value: Option<i64>, default: i64) -> Val {
        let val_to_set = match value {
            Some(v) => Val::Int(v),
            None => Val::Int(default),
        };
        self.set(path, val_to_set)
    }

    /// Sets a string value at the specified path
    ///
    /// If the value is None, uses the default value.
    /// Returns a new Val with the value set at the specified path.
    pub fn set_str(&self, path: &str, value: Option<String>, default: &str) -> Val {
        let val_to_set = match value {
            Some(v) => Val::from(v),
            None => Val::from(default.to_string()),
        };
        self.set(path, val_to_set)
    }

    /// Sets a boolean value at the specified path
    ///
    /// If the value is None, uses the default value.
    /// Returns a new Val with the value set at the specified path.
    pub fn set_bool(&self, path: &str, value: Option<bool>, default: bool) -> Val {
        let val_to_set = match value {
            Some(v) => Val::Bool(v),
            None => Val::Bool(default),
        };
        self.set(path, val_to_set)
    }

    /// Sets a float value at the specified path
    ///
    /// If the value is None, uses the default value.
    /// Returns a new Val with the value set at the specified path.
    pub fn set_float(&self, path: &str, value: Option<f64>, default: f64) -> Val {
        let val_to_set = match value {
            Some(v) => Val::Dec(D256::from_f64(v)),
            None => Val::Dec(D256::from_f64(default)),
        };
        self.set(path, val_to_set)
    }

    /// Sets a decimal value at the specified path
    ///
    /// If the value is None, uses the default value.
    /// Returns a new Val with the value set at the specified path.
    pub fn set_decimal(&self, path: &str, value: Option<D256>, default: D256) -> Val {
        let val_to_set = match value {
            Some(v) => Val::Dec(v),
            None => Val::Dec(default),
        };
        self.set(path, val_to_set)
    }

    pub fn boxed<T>(value: T) -> Self
    where
        T: 'static + Clone + PartialEq + Eq + std::fmt::Debug + Hash + Send + Sync,
        T: std::fmt::Display + PartialOrd + Ord + Serialize,
    {
        Val::Box(Box::new(value))
    }

    // Add a method to downcast a boxed Val
    pub fn downcast<T>(&self) -> Option<&T>
    where
        T: 'static,
    {
        match self {
            Val::Box(b) => b.as_any().downcast_ref::<T>(),
            _ => None,
        }
    }

    pub fn downcast_mut<T>(&mut self) -> Option<&mut T>
    where
        T: 'static,
    {
        match self {
            Val::Box(b) => b.as_any_mut().downcast_mut::<T>(),
            _ => None,
        }
    }

    /// Create a typed map with given type and content (unified type system)
    /// The value `Type({...})` builds: `fields` wrapped as `{$type, $val}`.
    /// A native whose declared return type is a struct returns this, so the
    /// result has that type's identity for arrows, `match` and `is-type`.
    pub fn constructed(type_name: &str, fields: ValIndexMap) -> Self {
        let mut map = ValIndexMap::with_capacity_and_hasher(2, Default::default());
        map.insert(Val::from("$type"), Val::from(type_name.to_string()));
        map.insert(Val::from("$val"), Val::map(fields));
        Val::map(map)
    }

    pub fn typed_map(type_name: &str, content: ValIndexMap) -> Self {
        let mut map = content;
        map.insert(Val::from("$type"), Val::from(type_name.to_string()));
        Val::map(map)
    }

    /// Check if a value has a specific type
    /// Checks Map with $type field for type information
    pub fn is_type(&self, type_name: &str) -> bool {
        match self {
            Val::Map(map) => {
                if let Some(Val::Str(type_str)) = str_entry(map, "$type") {
                    &**type_str == type_name
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    /// Create a Result.Ok variant from value
    /// Format: {$type: "::hot::type/Result.Ok", $val: value}
    pub fn ok(value: Val) -> Self {
        static OK: std::sync::OnceLock<Val> = std::sync::OnceLock::new();
        Self::result_variant(OK.get_or_init(|| Val::from("::hot::type/Result.Ok")), value)
    }

    /// `value` in the Result variant `tag`. Programs make many of these, so
    /// the keys and the tag are shared rather than made each time.
    fn result_variant(tag: &Val, value: Val) -> Self {
        static KEYS: std::sync::OnceLock<[Val; 2]> = std::sync::OnceLock::new();
        let [type_key, val_key] = KEYS.get_or_init(|| [Val::from("$type"), Val::from("$val")]);
        let mut map = ValIndexMap::with_capacity_and_hasher(2, Default::default());
        map.insert(type_key.clone(), tag.clone());
        map.insert(val_key.clone(), value);
        Val::map(map)
    }

    /// Create a Result.Err variant from error value
    /// Format: {$type: "::hot::type/Result.Err", $val: error}
    pub fn err(value: Val) -> Self {
        static ERR: std::sync::OnceLock<Val> = std::sync::OnceLock::new();
        Self::result_variant(
            ERR.get_or_init(|| Val::from("::hot::type/Result.Err")),
            value,
        )
    }

    /// Check if this is a Result.Ok variant
    /// Format: {$type: "::hot::type/Result.Ok", $val: ...}
    pub fn is_ok(&self) -> bool {
        matches!(self, Val::Map(map) if is_result_wrapper(map, "::hot::type/Result.Ok"))
    }

    /// Check if this is a Result.Err variant
    /// Format: {$type: "::hot::type/Result.Err", $val: ...}
    pub fn is_err(&self) -> bool {
        matches!(self, Val::Map(map) if is_result_wrapper(map, "::hot::type/Result.Err"))
    }

    /// Extract ok value if this is a Result.Ok variant
    /// Returns the $val field from {$type: "::hot::type/Result.Ok", $val: ...}
    pub fn unwrap_ok(&self) -> Option<&Val> {
        match self {
            Val::Map(map) if is_result_wrapper(map, "::hot::type/Result.Ok") => {
                str_entry(map, "$val")
            }
            _ => None,
        }
    }

    /// Extract err value if this is a Result.Err variant
    /// Returns the $val field from {$type: "::hot::type/Result.Err", $val: ...}
    pub fn unwrap_err(&self) -> Option<&Val> {
        match self {
            Val::Map(map) if is_result_wrapper(map, "::hot::type/Result.Err") => {
                str_entry(map, "$val")
            }
            _ => None,
        }
    }

    /// Check if this is a Cancellation type (run or task)
    pub fn is_cancelled(&self) -> bool {
        if let Val::Map(map) = self
            && matches!(
                tagged_type_name(map),
                Some("::hot::run/Cancellation" | "::hot::task/Cancellation")
            )
        {
            return true;
        }
        false
    }

    /// Extract cancellation value if this is a Cancellation type (run or task)
    pub fn unwrap_cancelled(&self) -> Option<&Val> {
        if let Val::Map(map) = self
            && matches!(
                tagged_type_name(map),
                Some("::hot::run/Cancellation" | "::hot::task/Cancellation")
            )
        {
            return str_entry(map, "$val");
        }
        None
    }

    /// Check if the value is truthy according to Hot language semantics
    /// - Bool(false) and Null are falsy
    /// - Err results are falsy
    /// - All other values are truthy (including strings, integers, boxes, decimals, vectors, maps, etc.)
    pub fn is_truthy(&self) -> bool {
        match self {
            Val::Bool(b) => *b,
            Val::Null => false,
            val if val.is_ok() => {
                // If it's an Ok result, check if the ok value is truthy
                if let Some(ok_val) = val.unwrap_ok() {
                    ok_val.is_truthy()
                } else {
                    false
                }
            }
            val if val.is_err() => false, // Err results are falsy
            _ => true, // All other values (integers, decimals, strings, vectors, maps, boxes, typed maps) are truthy
        }
    }

    /// Check if this Val represents a struct-like type that has a $val field
    fn is_struct_like_type(&self) -> bool {
        match self {
            Val::Map(map) => {
                // Check if it has both a $type field and a $val field
                map.contains_key(&Val::from("$type")) && map.contains_key(&Val::from("$val"))
            }
            _ => false,
        }
    }
}

// Add some tests for the new trait implementations
#[cfg(test)]
mod tests {
    use super::*;
    use fastnum::decimal::Context;

    /// The one-pass read of a tagged wrapper takes exactly the maps
    /// `is_tagged_wrapper` describes, and the scanned key lookup finds what
    /// the hashed one does, in a small map and a large one.
    #[test]
    fn tagged_wrapper_parts_read_only_the_wrapper_shape() {
        let map = |entries: Vec<(Val, Val)>| entries.into_iter().collect::<ValIndexMap>();
        let ty = || Val::from("$type");
        let payload = || Val::from("$val");

        let record = map(vec![(ty(), Val::from("::a/B")), (payload(), Val::Int(1))]);
        assert_eq!(
            tagged_wrapper_parts(&record),
            Some(("::a/B", Some(&Val::Int(1))))
        );
        let with_origin = map(vec![
            (Val::from("$origin"), Val::from("x")),
            (payload(), Val::Int(1)),
            (ty(), Val::from("::a/B")),
        ]);
        assert_eq!(
            tagged_wrapper_parts(&with_origin),
            Some(("::a/B", Some(&Val::Int(1))))
        );
        let unit = map(vec![(ty(), Val::from("::a/E.V"))]);
        assert_eq!(tagged_wrapper_parts(&unit), Some(("::a/E.V", None)));

        for not_wrapper in [
            map(vec![(ty(), Val::from("::a/B"))]),
            map(vec![(ty(), Val::from("a/B")), (payload(), Val::Int(1))]),
            map(vec![(ty(), Val::Int(5)), (payload(), Val::Int(1))]),
            map(vec![(payload(), Val::Int(1))]),
            map(vec![
                (ty(), Val::from("::a/B")),
                (payload(), Val::Int(1)),
                (Val::from("extra"), Val::Int(2)),
            ]),
            map(vec![
                (ty(), Val::from("::a/E.V")),
                (Val::from("$origin"), Val::from("x")),
            ]),
            map(vec![]),
        ] {
            assert_eq!(tagged_wrapper_parts(&not_wrapper), None, "{not_wrapper:?}");
            assert!(!is_tagged_wrapper(&not_wrapper));
        }

        for size in [3, 8, 9, 20] {
            let entries: ValIndexMap = (0..size)
                .map(|i| (Val::from(format!("k{i}")), Val::Int(i)))
                .chain([(Val::Int(7), Val::from("seven"))])
                .collect();
            for i in 0..size {
                assert_eq!(
                    str_entry(&entries, &format!("k{i}")),
                    entries.get(&Val::from(format!("k{i}")))
                );
            }
            assert_eq!(str_entry(&entries, "7"), None);
            assert_eq!(map_entry(&entries, &Val::Int(7)), Some(&Val::from("seven")));
            assert_eq!(str_entry(&entries, "missing"), None);
        }
    }

    #[test]
    fn map_drop_hint_survives_mutation_and_serialization() {
        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(|| {
                let mut map = ValMap::from(ValIndexMap::default());
                map.insert(Val::from("x"), Val::Int(1));
                assert!(!map.1);
                let restored: ValMap =
                    serde_json::from_str(&serde_json::to_string(&map).unwrap()).unwrap();
                assert!(restored.1);
                assert_eq!(map, restored); // The hint is not part of value equality.
                let deep = || (0..30_000).fold(Val::Null, |value, _| Val::vec(vec![value]));
                *map.get_mut(&Val::from("x")).unwrap() = deep();
                assert!(map.1);
                drop(map);
                let mut map = ValMap::from(ValIndexMap::default());
                map.insert(Val::from("nested"), deep());
                assert!(map.1);
                drop(map);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn shape_checks_follow_copy_on_write_changes() {
        let mut value = Val::vec(vec![Val::Int(1)]);
        value.check_shape("first").unwrap();
        let deep = (0..130).fold(Val::Null, |v, _| Val::vec(vec![v]));
        let Val::Vec(items) = &mut value else {
            unreachable!()
        };
        Arc::make_mut(items).push(deep);
        assert!(value.check_record_shape("changed").is_err());
        let Val::Vec(items) = &mut value else {
            unreachable!()
        };
        Arc::make_mut(items).pop();
        value.check_record_shape("restored").unwrap();
        assert!(
            CheckedOutput::new(Val::from("small"))
                .unwrap()
                .stream_inline
        );
        assert!(
            !CheckedOutput::new(Val::from("x".repeat(70_000)))
                .unwrap()
                .stream_inline
        );
    }

    #[test]
    fn deep_collections_drop_and_compare_on_a_small_stack() {
        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(|| {
                let mut a = Val::Null;
                let mut b = Val::Null;
                for _ in 0..30_000 {
                    a = Val::vec(vec![a]);
                    b = Val::vec(vec![b]);
                }
                assert!(a == b);
                assert!(a.cmp(&b) == Ordering::Equal);
                assert!(a.check_shape("test").is_err());
                drop((a, b));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn shared_expansion_is_rejected_before_copying_or_formatting() {
        let mut value = Val::Int(1);
        for _ in 0..64 {
            value = Val::vec(vec![value.clone(), value]);
        }
        assert!(value.to_checked_json("test").is_err());
        assert_eq!(
            ToString::to_string(&value),
            "<value exceeds size or depth limit>"
        );
        let clone = value.clone();
        assert!(value == clone);
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        Hash::hash(&value, &mut hash);
    }

    /// Only what's persisted is held to the record depth. Printing, `Str`,
    /// JSON and a run's result take a value nested deeper, as 3.0.4 did,
    /// and the record of it holds an `Omitted`.
    #[test]
    fn values_deeper_than_a_record_format_and_return() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let list =
                    (0..130).fold(Val::Null, |next, n| crate::val!({"value": n, "next": next}));
                let text = ToString::to_string(&list);
                assert!(
                    text.starts_with(r#"{"value": 129, "next": {"value": 128"#),
                    "{text}"
                );
                assert!(!format!("{list:?}").contains("exceeds"));
                assert!(!list.format_hot_display(0).contains("exceeds"));
                assert!(!list.format_json(0).contains("exceeds"));
                list.check_text_shape("Str").unwrap();
                assert!(list.to_checked_json("run result").is_ok());
                assert!(CheckedOutput::new(list.clone()).is_ok());
                assert!(list.check_record_shape("record").is_err());
                assert!(list.to_checked_record_json("checkpoint").is_err());
                let record = list.to_record_repr();
                assert!(ToString::to_string(&record).contains("Omitted"), "{record}");

                let deepest = (0..crate::lang::runtime::limits::MAX_VALUE_DEPTH)
                    .fold(Val::Null, |v, _| Val::vec(vec![v]));
                assert!(!ToString::to_string(&deepest).contains("exceeds"));
                assert!(!format!("{deepest:?}").contains("exceeds"));
                assert!(deepest.to_checked_json("test").is_ok());
                let mut hash = std::collections::hash_map::DefaultHasher::new();
                Hash::hash(&deepest, &mut hash);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// A flat Vec is bounded by the node limit, not by a per-node size.
    #[test]
    fn a_vec_of_millions_of_ints_formats_and_converts() {
        let ints = Val::vec((0..7_500_000).map(Val::Int).collect());
        ints.check_shape("test").unwrap();
        ints.check_text_shape("print").unwrap();
        ints.check_escaped_text_shape("format").unwrap();
    }

    /// `Str` and templates copy a Str as it is; only escaping formatters
    /// reserve room for escapes.
    #[test]
    fn plain_text_shape_charges_a_string_its_length() {
        let limit = crate::lang::runtime::limits::max_string_bytes();
        let text = Val::vec(vec![Val::from("x".repeat(limit / 4))]);
        text.check_text_shape("Str").unwrap();
        assert!(text.check_escaped_text_shape("debug").is_err());
    }

    /// Storage doesn't show in `{:?}`: a Vec or Map reads as it did in 3.0.4.
    #[test]
    fn storage_debug_reads_as_the_plain_collection() {
        let Val::Vec(items) = Val::vec(vec![Val::Int(1), Val::from("a")]) else {
            unreachable!()
        };
        assert_eq!(format!("{items:?}"), r#"[Int(1), Str("a")]"#);
        let Val::Map(map) = crate::val!({"a": 1}) else {
            unreachable!()
        };
        assert_eq!(format!("{map:?}"), r#"{Str("a"): Int(1)}"#);
    }

    #[test]
    fn checked_json_preserves_normal_values_and_bounds_escaping() {
        let value = crate::val!({"items": [1, "x", true]});
        assert_eq!(
            value.to_checked_json("test").unwrap(),
            serde_json::to_value(value.to_hot_data_repr()).unwrap()
        );
        let escaped = Val::from("\0".repeat(100));
        assert!(escaped.to_checked_json_with_limit("test", 599).is_err());
        assert!(escaped.to_checked_json_with_limit("test", 602).is_ok());
    }

    /// Numbers order by value whichever variant holds them, and an Int and a
    /// Dec of equal value stay distinct, since they aren't equal.
    #[test]
    fn val_order_is_numeric_across_int_and_dec() {
        let dec = |text: &str| Val::Dec(text.parse().expect("a decimal"));
        assert!(Val::Int(200) > dec("80.5"));
        assert!(dec("80.5") < Val::Int(200));
        assert!(Val::Int(80) < dec("80.5"));
        assert!(dec("80.5") > Val::Int(80));
        assert_ne!(Val::Int(1), dec("1.0"));
        assert_eq!(Val::Int(1).cmp(&dec("1.0")), Ordering::Less);
        assert_eq!(dec("1.0").cmp(&Val::Int(1)), Ordering::Greater);

        // The order stays total, with numbers in the place they had.
        let mut values = vec![
            Val::from("a"),
            dec("2.5"),
            Val::Int(3),
            Val::Null,
            Val::Int(2),
            Val::Bool(true),
            dec("2.0"),
        ];
        values.sort();
        let expected = vec![
            Val::Null,
            Val::Bool(true),
            Val::Int(2),
            dec("2.0"),
            dec("2.5"),
            Val::Int(3),
            Val::from("a"),
        ];
        assert_eq!(values, expected);

        // Inside other values too, which is where `sort` meets a typed value.
        assert!(val!([200]) > Val::vec(vec![dec("80.5")]));
        let money = |amount: Val| val!({"$type": "::test/Money", "$val": (amount)});
        assert!(money(Val::Int(200)) > money(dec("80.5")));
    }

    /// Only a declared type over a scalar stands for what it holds: a struct
    /// keeps its fields to itself, and a variant is a case, not a value.
    #[test]
    fn as_scalar_reads_declared_types_over_scalars() {
        let money = val!({"$type": "::test/Money", "$val": 80});
        assert_eq!(as_scalar(&money), &Val::Int(80));
        let with_origin = val!({"$type": "::test/Code", "$val": "a", "$origin": "::test"});
        assert_eq!(as_scalar(&with_origin), &Val::from("a"));

        for unchanged in [
            val!({"$type": "::test/Point", "$val": {"x": 1}}),
            val!({"$type": "::test/Tags", "$val": ["a"]}),
            val!({"$type": "::test/Temp.Celsius", "$val": 30}),
            val!({"$type": "::test/Color.Red"}),
            val!({"$val": 80}),
            Val::err(Val::Int(1)),
            Val::Int(80),
            Val::Null,
        ] {
            assert_eq!(as_scalar(&unchanged), &unchanged);
        }
    }

    #[test]
    fn as_fields_and_with_type_of_round_trip_constructed_values() {
        let server = val!({
            "$type": "::test/Server",
            "$val": {"host": "a.example", "port": 1},
            "$origin": "::test"
        });
        assert_eq!(as_fields(&server), &val!({"host": "a.example", "port": 1}));

        // The type (and wrapper metadata) is re-attached to the new fields.
        let moved = with_type_of(&server, val!({"host": "a.example", "port": 2}));
        assert_eq!(
            moved,
            val!({
                "$type": "::test/Server",
                "$val": {"host": "a.example", "port": 2},
                "$origin": "::test"
            })
        );

        // Plain maps, non-map payloads and errors are left alone.
        let plain = val!({"host": "a.example"});
        assert_eq!(as_fields(&plain), &plain);
        assert_eq!(with_type_of(&plain, val!({"x": 1})), val!({"x": 1}));
        let email = val!({"$type": "::test/Email", "$val": "x"});
        assert_eq!(as_fields(&email), &email);
        let error = Val::err(val!({"message": "boom"}));
        assert_eq!(as_fields(&error), &error);
        assert_eq!(with_type_of(&error, val!({"x": 1})), val!({"x": 1}));
    }

    #[test]
    fn map_spread_entries_unwraps_constructed_values() {
        let fields = val!({"host": "a.example", "port": 1});
        let server = val!({"$type": "::test/Server", "$val": {"host": "a.example", "port": 1}});
        let Val::Map(expected) = &fields else {
            unreachable!()
        };
        assert_eq!(map_spread_entries(&server), Some(&***expected));

        // Plain maps, including foreign maps that only look tagged, spread as-is.
        let plain = val!({"$type": "::test/Server", "$val": {}, "extra": 1});
        let Val::Map(plain_map) = &plain else {
            unreachable!()
        };
        assert_eq!(map_spread_entries(&plain), Some(&***plain_map));

        // An Err keeps its wrapper so it still propagates as an error.
        let error = Val::err(val!({"message": "boom"}));
        let Val::Map(error_map) = &error else {
            unreachable!()
        };
        assert_eq!(map_spread_entries(&error), Some(&***error_map));

        // Wrappers without map fields, and non-maps, have nothing to spread.
        assert_eq!(
            map_spread_entries(&val!({"$type": "::test/Email", "$val": "x"})),
            None
        );
        assert_eq!(map_spread_entries(&val!({"$type": "::test/Dir.Up"})), None);
        assert_eq!(map_spread_entries(&Val::from("text")), None);
    }

    #[test]
    fn test_byte_equality() {
        // Test Byte <-> Int equality
        let byte_val = Val::Byte(10);
        let int_val = Val::Int(10);
        assert_eq!(byte_val, int_val);
        assert_eq!(int_val, byte_val);

        // Test edge cases
        let byte_255 = Val::Byte(255);
        let int_255 = Val::Int(255);
        assert_eq!(byte_255, int_255);

        // Test out of range - should not be equal
        let int_256 = Val::Int(256);
        assert_ne!(byte_val, int_256);

        let int_negative = Val::Int(-1);
        assert_ne!(byte_val, int_negative);

        // Test Bytes <-> Vec equality
        let bytes_val = Val::bytes(vec![10, 20, 30]);
        let vec_val = Val::vec(vec![Val::Int(10), Val::Int(20), Val::Int(30)]);
        assert_eq!(bytes_val, vec_val);
        assert_eq!(vec_val, bytes_val);

        // Test with mixed byte/int vec
        let mixed_vec = Val::vec(vec![Val::Byte(10), Val::Int(20), Val::Byte(30)]);
        assert_eq!(bytes_val, mixed_vec);

        // Test with out of range int in vec - should not be equal
        let invalid_vec = Val::vec(vec![Val::Int(10), Val::Int(256), Val::Int(30)]);
        assert_ne!(bytes_val, invalid_vec);
    }

    #[test]
    fn test_val_type_primitives() {
        assert!(matches!(42i64.val(), Val::Int(42)));
        // For float to decimal conversion, we need to handle the Option return
        if let Val::Dec(d) = 12.34f64.val() {
            assert_eq!(d, D256::from_f64(12.34));
        } else {
            panic!("Expected Dec variant");
        }
        assert!(matches!(true.val(), Val::Bool(true)));
        assert!(matches!("hello".val(), Val::Str(s) if &*s == "hello"));
        assert!(matches!(Val::Null, Val::Null));
    }

    #[test]
    fn test_val_type_collections() {
        let vec = vec![1i64, 2, 3];
        if let Val::Vec(v) = vec.val() {
            assert_eq!(v.len(), 3);
            assert!(matches!(&v[0], Val::Int(1)));
        } else {
            panic!("Expected Vec");
        }

        let mut map = IndexMap::new();
        map.insert("key".to_string(), 42i64);
        if let Val::Map(m) = map.val() {
            assert_eq!(m.len(), 1);
            if let Some(Val::Int(val)) = m.get(&Val::from("key")) {
                assert_eq!(*val, 42);
            } else {
                panic!("Expected Int(42)");
            }
        } else {
            panic!("Expected Map");
        }
    }

    #[test]
    fn test_null_val() {
        let none: Option<i64> = None;
        assert!(matches!(none.val(), Val::Null));

        let some = Some(42i64);
        assert!(matches!(some.val(), Val::Int(42)));
    }

    #[test]
    fn test_vector_to_map_conversion() {
        // Empty map
        let empty_map = crate::val!({});
        assert!(matches!(empty_map, Val::Map(m) if m.is_empty()));

        // Map with index keys - use MapEntries since val! macro doesn't support numeric keys
        let map = Val::from(MapEntries(vec![
            MapEntry(Val::from(0), Val::from(10)),
            MapEntry(Val::from(1), Val::from("hello")),
        ]));

        if let Val::Map(m) = map {
            assert_eq!(m.len(), 2);
            assert_eq!(m.get(&Val::from(0)), Some(&Val::from(10)));
            assert_eq!(m.get(&Val::from(1)), Some(&Val::from("hello")));
        } else {
            panic!("Expected map");
        }

        // Map with string keys (using traditional : syntax)
        let map = crate::val!({
            "name": "John",
            "age": 30
        });

        if let Val::Map(m) = map {
            assert_eq!(m.len(), 2);
            assert_eq!(m.get(&Val::from("name")), Some(&Val::from("John")));
            assert_eq!(m.get(&Val::from("age")), Some(&Val::from(30)));
        } else {
            panic!("Expected map");
        }
    }

    #[test]
    fn test_string_conversions() {
        // Using From directly
        let val1 = Val::from("hello");
        assert_eq!(val1, Val::from("hello"));

        // Using Into trait (automatically available from From)
        let val2: Val = "world".into();
        assert_eq!(val2, Val::from("world"));

        // Using From with String
        let s = "rust".to_string();
        let val3 = Val::from(s);
        assert_eq!(val3, Val::from("rust"));
    }

    #[test]
    fn test_val_from_traits() {
        // Integer
        let int_val = Val::from(42i64);
        assert_eq!(int_val, Val::Int(42));

        // Boolean
        let bool_val = Val::from(true);
        assert_eq!(bool_val, Val::Bool(true));

        // Decimal from D256
        let decimal = D256::from_f64(12.34);
        let decimal_val = Val::from(decimal);
        assert_eq!(decimal_val, Val::Dec(D256::from_f64(12.34)));

        // Decimal from f64 - now preserves precision via string conversion
        let float_val = Val::from(12.34);
        assert_eq!(float_val, Val::Dec("12.34".parse().unwrap()));

        // Map
        let mut map = ValIndexMap::default();
        map.insert(Val::from("key"), Val::from(123));
        let map_val = Val::from(map.clone());
        assert_eq!(map_val, Val::map(map));

        // Option - Some
        let some_val = Val::from(Some(42i64));
        assert_eq!(some_val, Val::Int(42));

        // Option - None
        let none_val = Val::from(Option::<i64>::None);
        assert_eq!(none_val, Val::Null);
    }

    #[test]
    fn test_map_from_entries() {
        // Using val! macro with map syntax
        let map1 = crate::val!({
            "name": "Alice",
            "age": 30
        });

        // Using val! macro with map syntax
        let map2 = crate::val!({
            "name": "Bob",
            "age": 25
        });

        // Using val! macro with map syntax and heterogeneous types
        let map3 = crate::val!({
            "name": "Charlie",
            "age": 35,
            "hobbies": ["reading", "coding"]
        });

        // Verify the maps
        if let Val::Map(m) = &map1 {
            assert_eq!(m.get(&Val::from("name")), Some(&Val::from("Alice")));
            assert_eq!(m.get(&Val::from("age")), Some(&Val::from(30)));
        } else {
            panic!("Expected map");
        }

        if let Val::Map(m) = &map2 {
            assert_eq!(m.get(&Val::from("name")), Some(&Val::from("Bob")));
            assert_eq!(m.get(&Val::from("age")), Some(&Val::from(25)));
        } else {
            panic!("Expected map");
        }

        if let Val::Map(m) = &map3 {
            assert_eq!(m.get(&Val::from("name")), Some(&Val::from("Charlie")));
            assert_eq!(m.get(&Val::from("age")), Some(&Val::from(35)));
        } else {
            panic!("Expected map");
        }
    }

    #[test]
    fn test_val_macro() {
        // Null
        assert_eq!(crate::val!(null), Val::Null);

        // Booleans
        assert_eq!(crate::val!(true), Val::Bool(true));
        assert_eq!(crate::val!(false), Val::Bool(false));

        // Integers and floats
        assert_eq!(crate::val!(42), Val::Int(42));
        assert_eq!(crate::val!(12.34), Val::Dec("12.34".parse().unwrap()));

        // Strings
        assert_eq!(crate::val!("hello"), Val::from("hello"));

        // Vectors
        let vec_val = crate::val!([1, 2, 3]);
        if let Val::Vec(v) = vec_val {
            assert_eq!(v.len(), 3);
            assert_eq!(v[0], Val::Int(1));
            assert_eq!(v[1], Val::Int(2));
            assert_eq!(v[2], Val::Int(3));
        } else {
            panic!("Expected vector");
        }

        // Maps with : syntax
        let map_val = crate::val!({
            "name": "Bob",
            "age": 25
        });

        if let Val::Map(m) = map_val {
            assert_eq!(m.get(&Val::from("name")), Some(&Val::from("Bob")));
            assert_eq!(m.get(&Val::from("age")), Some(&Val::from(25)));
        } else {
            panic!("Expected map");
        }

        // Nested structures
        let complex_val = crate::val!({
            "user": {
                "name": "Charlie",
                "hobbies": ["reading", "coding"],
                "deeper": {
                    "nested": true,
                    "nested_int": 42,
                    "nested_float": 12.34,
                    "nested_string": "hello",
                    "nested_bool": false,
                    "nested_null": null,
                    "nested_vector": [1, 2, 3],
                    "nested_map": {
                        "nested_key": "nested_value"
                    }
                }
            },
            "active": true,
            "score": 12.34
        });

        if let Val::Map(m) = complex_val {
            assert_eq!(m.get(&Val::from("active")), Some(&Val::from(true)));

            if let Some(Val::Map(user)) = m.get(&Val::from("user")) {
                assert_eq!(user.get(&Val::from("name")), Some(&Val::from("Charlie")));

                if let Some(Val::Vec(hobbies)) = user.get(&Val::from("hobbies")) {
                    assert_eq!(hobbies.len(), 2);
                    assert_eq!(hobbies[0], Val::from("reading"));
                    assert_eq!(hobbies[1], Val::from("coding"));
                } else {
                    panic!("Expected hobbies vector");
                }

                // Testing the deeper nested structure
                if let Some(Val::Map(deeper)) = user.get(&Val::from("deeper")) {
                    assert_eq!(deeper.get(&Val::from("nested")), Some(&Val::from(true)));
                    assert_eq!(deeper.get(&Val::from("nested_int")), Some(&Val::from(42)));
                    assert_eq!(
                        deeper.get(&Val::from("nested_float")),
                        Some(&Val::from(12.34))
                    );
                    assert_eq!(
                        deeper.get(&Val::from("nested_string")),
                        Some(&Val::from("hello"))
                    );
                    assert_eq!(
                        deeper.get(&Val::from("nested_bool")),
                        Some(&Val::from(false))
                    );
                    assert_eq!(deeper.get(&Val::from("nested_null")), Some(&Val::Null));

                    if let Some(Val::Vec(nested_vec)) = deeper.get(&Val::from("nested_vector")) {
                        assert_eq!(nested_vec.len(), 3);
                        assert_eq!(nested_vec[0], Val::from(1));
                        assert_eq!(nested_vec[1], Val::from(2));
                        assert_eq!(nested_vec[2], Val::from(3));
                    } else {
                        panic!("Expected nested vector");
                    }

                    if let Some(Val::Map(nested_map)) = deeper.get(&Val::from("nested_map")) {
                        assert_eq!(
                            nested_map.get(&Val::from("nested_key")),
                            Some(&Val::from("nested_value"))
                        );
                    } else {
                        panic!("Expected nested map");
                    }
                } else {
                    panic!("Expected deeper map");
                }
            } else {
                panic!("Expected user map");
            }
        } else {
            panic!("Expected map");
        }
    }

    // Implementation of From<Vec<&str>> for Val
    #[test]
    fn test_vec_str_to_val() {
        let vec_str = vec!["hello", "world"];
        let val = Val::from(vec_str);
        if let Val::Vec(v) = val {
            assert_eq!(v.len(), 2);
            assert_eq!(v[0], Val::from("hello"));
            assert_eq!(v[1], Val::from("world"));
        } else {
            panic!("Expected vector");
        }
    }

    #[test]
    fn test_serde_serialization() {
        let val = crate::val!({
            "name": "John",
            "age": 30,
            "active": true,
            "score": 12.34,
            "tags": ["rust", "serde"],
            "nested": {
                "field": "value"
            },
            "null_field": null
        });

        let json = serde_json::to_string(&val).unwrap();

        // Parse the JSON into a Value for comparison
        let json_value: serde_json::Value = serde_json::from_str(&json).unwrap();

        // Check that all the expected fields exist and have the right values
        assert_eq!(json_value["name"], "John");
        assert_eq!(json_value["age"], 30);
        assert_eq!(json_value["active"], true);

        // D256 is now serialized as a standard JSON number
        assert_eq!(json_value["score"], 12.34);

        assert_eq!(json_value["tags"][0], "rust");
        assert_eq!(json_value["tags"][1], "serde");
        assert_eq!(json_value["nested"]["field"], "value");
        assert_eq!(json_value["null_field"], serde_json::Value::Null);

        // Test deserialization
        let deserialized: Val = serde_json::from_str(&json).unwrap();

        // Compare the values field by field instead of directly comparing json strings
        if let Val::Map(deser_map) = &deserialized {
            assert_eq!(deser_map.get(&Val::from("name")), Some(&Val::from("John")));
            assert_eq!(deser_map.get(&Val::from("age")), Some(&Val::Int(30)));
            assert_eq!(deser_map.get(&Val::from("active")), Some(&Val::Bool(true)));

            if let Some(Val::Vec(tags)) = deser_map.get(&Val::from("tags")) {
                assert_eq!(tags.len(), 2);
                assert_eq!(tags[0], Val::from("rust"));
                assert_eq!(tags[1], Val::from("serde"));
            } else {
                panic!("Expected tags vector");
            }

            if let Some(Val::Map(nested)) = deser_map.get(&Val::from("nested")) {
                assert_eq!(nested.get(&Val::from("field")), Some(&Val::from("value")));
            } else {
                panic!("Expected nested map");
            }

            assert_eq!(deser_map.get(&Val::from("null_field")), Some(&Val::Null));
        } else {
            panic!("Expected a map");
        }
    }

    #[test]
    fn test_serde_edge_cases() {
        // Test empty collections
        let empty_vec = crate::val!([]);
        let empty_map = crate::val!({});

        assert_eq!(serde_json::to_string(&empty_vec).unwrap(), "[]");
        assert_eq!(serde_json::to_string(&empty_map).unwrap(), "{}");

        // Test null
        let null_val = crate::val!(null);
        assert_eq!(serde_json::to_string(&null_val).unwrap(), "null");

        // Test numbers
        let int_val = crate::val!(42);
        let float_val = crate::val!(12.34);

        assert_eq!(serde_json::to_string(&int_val).unwrap(), "42");
        // D256 is now serialized as a standard JSON number
        assert_eq!(serde_json::to_string(&float_val).unwrap(), "12.34");

        // Test deserialization of edge cases
        assert_eq!(serde_json::from_str::<Val>("[]").unwrap(), empty_vec);
        assert_eq!(serde_json::from_str::<Val>("{}").unwrap(), empty_map);
        assert_eq!(serde_json::from_str::<Val>("null").unwrap(), null_val);
        assert_eq!(serde_json::from_str::<Val>("42").unwrap(), int_val);
        // Note: Direct JSON parsing may have precision differences due to f64 intermediate conversion
        // But serialization round-trip should maintain precision when possible
        let serialized = serde_json::to_string(&float_val).unwrap();
        assert_eq!(serialized, "12.34"); // Should serialize as clean JSON number

        // Test that for cache purposes, our serde_json_to_val preserves precision
        let json_value: serde_json::Value = serde_json::from_str("12.34").unwrap();
        let converted_val = serde_json_to_val(json_value);
        assert_eq!(converted_val, float_val); // This should preserve precision
    }

    #[test]
    fn test_get_by_path() {
        // Create nested test structure
        let mut profile_map = ValIndexMap::default();
        profile_map.insert(Val::from("name"), Val::from("John"));
        profile_map.insert(Val::from("age"), Val::Int(30));

        let mut settings_map = ValIndexMap::default();
        settings_map.insert(Val::from("theme"), Val::from("light"));

        let mut user_map = ValIndexMap::default();
        user_map.insert(Val::from("profile"), Val::map(profile_map));
        user_map.insert(Val::from("settings"), Val::map(settings_map));

        // Create post 1
        let mut post1_map = ValIndexMap::default();
        post1_map.insert(Val::from("id"), Val::Int(1));
        post1_map.insert(Val::from("title"), Val::from("Hello"));

        // Create post 2
        let mut post2_map = ValIndexMap::default();
        post2_map.insert(Val::from("id"), Val::Int(2));
        post2_map.insert(Val::from("title"), Val::from("World"));

        let posts_vec = vec![Val::map(post1_map), Val::map(post2_map)];

        let mut root_map = ValIndexMap::default();
        root_map.insert(Val::from("user"), Val::map(user_map));
        root_map.insert(Val::from("posts"), Val::vec(posts_vec));

        let val = Val::map(root_map);

        // Basic path access
        assert_eq!(val.get("user.profile.name"), Some(Val::from("John")));
        assert_eq!(val.get("user.profile.age"), Some(Val::Int(30)));
        assert_eq!(val.get("user.settings.theme"), Some(Val::from("light")));

        // Vector access
        assert_eq!(val.get("posts.0.id"), Some(Val::Int(1)));
        assert_eq!(val.get("posts.1.title"), Some(Val::from("World")));

        // Non-existent paths
        assert_eq!(val.get("user.profile.email"), None);
        assert_eq!(val.get("posts.2"), None);
        assert_eq!(val.get("nonexistent"), None);

        // Empty path returns the original value
        assert_eq!(val.get(""), Some(val.clone()));
    }

    #[test]
    fn test_set_by_path() {
        // Create nested test structure
        let mut profile_map = ValIndexMap::default();
        profile_map.insert(Val::from("name"), Val::from("John"));
        profile_map.insert(Val::from("age"), Val::Int(30));

        let mut user_map = ValIndexMap::default();
        user_map.insert(Val::from("profile"), Val::map(profile_map));

        // Create post 1
        let mut post1_map = ValIndexMap::default();
        post1_map.insert(Val::from("id"), Val::Int(1));
        post1_map.insert(Val::from("title"), Val::from("Hello"));

        let posts_vec = vec![Val::map(post1_map)];

        let mut root_map = ValIndexMap::default();
        root_map.insert(Val::from("user"), Val::map(user_map));
        root_map.insert(Val::from("posts"), Val::vec(posts_vec));

        let val = Val::map(root_map);

        // Update existing value
        let updated = val.set("user.profile.name", Val::from("Jane"));
        assert_eq!(updated.get("user.profile.name"), Some(Val::from("Jane")));
        // Original value is unchanged (immutable update)
        assert_eq!(val.get("user.profile.name"), Some(Val::from("John")));

        // Create new nested path
        let updated = updated.set("user.settings.theme", Val::from("dark"));
        assert_eq!(updated.get("user.settings.theme"), Some(Val::from("dark")));

        // Update vector element
        let updated = updated.set("posts.0.title", Val::from("Updated"));
        assert_eq!(updated.get("posts.0.title"), Some(Val::from("Updated")));

        // Add new vector element
        let mut post2_map = ValIndexMap::default();
        post2_map.insert(Val::from("id"), Val::Int(2));
        post2_map.insert(Val::from("title"), Val::from("New Post"));

        let updated = updated.set("posts.1", Val::map(post2_map));
        assert_eq!(updated.get("posts.1.id"), Some(Val::Int(2)));
        assert_eq!(updated.get("posts.1.title"), Some(Val::from("New Post")));

        // Convert primitive to map
        let val = Val::from("hello");
        let updated = val.set("nested.value", Val::Int(42));
        assert_eq!(updated.get("nested.value"), Some(Val::Int(42)));
    }

    #[test]
    fn test_val_macro_numeric_keys() {
        // Test with numeric keys - no parentheses needed
        let obj = crate::val!({
            "string_key": "string_value",
            123: 456,
            42: "numeric key"
        });

        if let Val::Map(m) = obj {
            assert_eq!(m.len(), 3);
            assert_eq!(
                m.get(&Val::from("string_key")),
                Some(&Val::from("string_value"))
            );
            assert_eq!(m.get(&Val::from(123)), Some(&Val::from(456)));
            assert_eq!(m.get(&Val::from(42)), Some(&Val::from("numeric key")));
        } else {
            panic!("Expected map");
        }

        // Test numeric keys in nested structures
        let nested = crate::val!({
            "vector": [1, 2, 3],
            "map": {
                "nested": true,
                10: "number key"
            }
        });

        if let Val::Map(m) = nested {
            // Check the vector
            if let Some(Val::Vec(arr)) = m.get(&Val::from("vector")) {
                assert_eq!(arr.len(), 3);
                assert_eq!(arr[0], Val::Int(1));
                assert_eq!(arr[1], Val::Int(2));
                assert_eq!(arr[2], Val::Int(3));
            } else {
                panic!("Expected vector");
            }

            // Check the nested map
            if let Some(Val::Map(obj)) = m.get(&Val::from("map")) {
                assert_eq!(obj.get(&Val::from("nested")), Some(&Val::Bool(true)));
                assert_eq!(obj.get(&Val::from(10)), Some(&Val::from("number key")));
            } else {
                panic!("Expected map");
            }
        } else {
            panic!("Expected map");
        }
    }

    #[test]
    fn test_val_macro_deep_nesting() {
        // Test deeply nested structures (3+ levels deep)
        let deeply_nested = val!({
            "level1": {
                "level2": {
                    "level3": {
                        "level4": {
                            "key": "value"
                        }
                    },
                    "vector": [
                        {
                            "nested1": {
                                "nested2": {
                                    "nested3": "deep vector value"
                                }
                            }
                        }
                    ]
                }
            }
        });

        // Verify deep nesting
        if let Val::Map(level1) = &deeply_nested {
            if let Some(Val::Map(level2)) = level1.get(&Val::from("level1")) {
                if let Some(Val::Map(level3)) = level2.get(&Val::from("level2")) {
                    if let Some(Val::Map(level4)) = level3.get(&Val::from("level3")) {
                        if let Some(Val::Map(level5)) = level4.get(&Val::from("level4")) {
                            assert_eq!(level5.get(&Val::from("key")), Some(&Val::from("value")));
                        } else {
                            panic!("Expected level4 map");
                        }
                    } else {
                        panic!("Expected level3 map");
                    }

                    // Verify deeply nested vector
                    if let Some(Val::Vec(vector)) = level3.get(&Val::from("vector")) {
                        if let Val::Map(item) = &vector[0] {
                            if let Some(Val::Map(nested1)) = item.get(&Val::from("nested1")) {
                                if let Some(Val::Map(nested2)) = nested1.get(&Val::from("nested2"))
                                {
                                    assert_eq!(
                                        nested2.get(&Val::from("nested3")),
                                        Some(&Val::from("deep vector value"))
                                    );
                                } else {
                                    panic!("Expected nested2 map");
                                }
                            } else {
                                panic!("Expected nested1 map");
                            }
                        } else {
                            panic!("Expected vector item to be a map");
                        }
                    } else {
                        panic!("Expected vector");
                    }
                } else {
                    panic!("Expected level2 map");
                }
            } else {
                panic!("Expected level1 map");
            }
        } else {
            panic!("Expected map");
        }
    }

    #[test]
    fn test_val_macro_nested_vectors() {
        // Test vectors of vectors with maps
        let nested_vectors = val!({
            "users": [
                {
                    "name": "Alice",
                    "posts": [
                        {
                            "title": "First post",
                            "comments": [
                                {
                                    "author": "Bob",
                                    "text": "Great post!"
                                }
                            ]
                        }
                    ]
                },
                {
                    "name": "Charlie",
                    "posts": [
                        {
                            "title": "Hello world",
                            "comments": [
                                {
                                    "author": "Diana",
                                    "text": "Nice!"
                                },
                                {
                                    "author": "Eve",
                                    "text": "Interesting"
                                }
                            ]
                        }
                    ]
                }
            ]
        });

        // Verify the nested structure
        if let Val::Map(root) = &nested_vectors {
            if let Some(Val::Vec(users)) = root.get(&Val::from("users")) {
                // Check first user
                if let Val::Map(user1) = &users[0] {
                    assert_eq!(user1.get(&Val::from("name")), Some(&Val::from("Alice")));

                    if let Some(Val::Vec(posts)) = user1.get(&Val::from("posts")) {
                        if let Val::Map(post) = &posts[0] {
                            assert_eq!(
                                post.get(&Val::from("title")),
                                Some(&Val::from("First post"))
                            );

                            if let Some(Val::Vec(comments)) = post.get(&Val::from("comments")) {
                                if let Val::Map(comment) = &comments[0] {
                                    assert_eq!(
                                        comment.get(&Val::from("author")),
                                        Some(&Val::from("Bob"))
                                    );
                                    assert_eq!(
                                        comment.get(&Val::from("text")),
                                        Some(&Val::from("Great post!"))
                                    );
                                } else {
                                    panic!("Expected comment to be a map");
                                }
                            } else {
                                panic!("Expected comments vector");
                            }
                        } else {
                            panic!("Expected post to be a map");
                        }
                    } else {
                        panic!("Expected posts vector");
                    }
                } else {
                    panic!("Expected user1 to be a map");
                }

                // Check second user
                if let Val::Map(user2) = &users[1] {
                    assert_eq!(user2.get(&Val::from("name")), Some(&Val::from("Charlie")));

                    if let Some(Val::Vec(posts)) = user2.get(&Val::from("posts")) {
                        if let Val::Map(post) = &posts[0] {
                            assert_eq!(
                                post.get(&Val::from("title")),
                                Some(&Val::from("Hello world"))
                            );

                            if let Some(Val::Vec(comments)) = post.get(&Val::from("comments")) {
                                // Check first comment
                                if let Val::Map(comment1) = &comments[0] {
                                    assert_eq!(
                                        comment1.get(&Val::from("author")),
                                        Some(&Val::from("Diana"))
                                    );
                                    assert_eq!(
                                        comment1.get(&Val::from("text")),
                                        Some(&Val::from("Nice!"))
                                    );
                                } else {
                                    panic!("Expected comment1 to be a map");
                                }

                                // Check second comment
                                if let Val::Map(comment2) = &comments[1] {
                                    assert_eq!(
                                        comment2.get(&Val::from("author")),
                                        Some(&Val::from("Eve"))
                                    );
                                    assert_eq!(
                                        comment2.get(&Val::from("text")),
                                        Some(&Val::from("Interesting"))
                                    );
                                } else {
                                    panic!("Expected comment2 to be a map");
                                }
                            } else {
                                panic!("Expected comments vector");
                            }
                        } else {
                            panic!("Expected post to be a map");
                        }
                    } else {
                        panic!("Expected posts vector");
                    }
                } else {
                    panic!("Expected user2 to be a map");
                }
            } else {
                panic!("Expected users vector");
            }
        } else {
            panic!("Expected root to be a map");
        }
    }

    #[test]
    fn test_val_macro_mixed_vectors() {
        // Test vectors with mixed content types
        let mixed_vector = val!([
            null,                 // Null literal
            true,                 // Boolean literal
            false,                // Boolean literal
            42,                   // Integer expression
            12.34,                // Decimal expression
            "string",             // String literal
            ["nested", "vector"],  // Nested vector
            {                     // Map literal
                "key": "value",
                "nested": {
                    "deeper": true
                }
            },
            (40 + 2)              // Complex expression
        ]);

        if let Val::Vec(vector) = mixed_vector {
            assert_eq!(vector.len(), 9);
            assert_eq!(vector[0], Val::Null);
            assert_eq!(vector[1], Val::Bool(true));
            assert_eq!(vector[2], Val::Bool(false));
            assert_eq!(vector[3], Val::Int(42));
            assert_eq!(vector[4], Val::Dec("12.34".parse().unwrap()));
            assert_eq!(vector[5], Val::from("string"));

            // Check nested vector
            if let Val::Vec(nested) = &vector[6] {
                assert_eq!(nested.len(), 2);
                assert_eq!(nested[0], Val::from("nested"));
                assert_eq!(nested[1], Val::from("vector"));
            } else {
                panic!("Expected nested vector");
            }

            // Check map
            if let Val::Map(obj) = &vector[7] {
                assert_eq!(obj.get(&Val::from("key")), Some(&Val::from("value")));

                if let Some(Val::Map(nested)) = obj.get(&Val::from("nested")) {
                    assert_eq!(nested.get(&Val::from("deeper")), Some(&Val::Bool(true)));
                } else {
                    panic!("Expected nested map");
                }
            } else {
                panic!("Expected map");
            }

            // Check expression
            assert_eq!(vector[8], Val::Int(42));
        } else {
            panic!("Expected vector");
        }
    }

    #[test]
    fn test_merge() {
        // Create two maps to merge
        let map1 = crate::val!({
            "name": "John",
            "age": 30,
            "settings": {
                "theme": "light",
                "notifications": true
            },
            "tags": ["rust", "programming"]
        });

        let map2 = crate::val!({
            "name": "Jane", // This should override
            "settings": {
                "theme": "dark", // This should override
                "language": "en" // This should be added
            },
            "email": "jane@example.com", // This should be added
            "tags": ["rust", "coding"] // This should replace the original vector
        });

        // Merge the maps
        let merged = map1.merge(&map2);

        // Verify the merged result
        if let Val::Map(m) = &merged {
            // Check overwritten primitive
            assert_eq!(m.get(&Val::from("name")), Some(&Val::from("Jane")));

            // Check preserved value
            assert_eq!(m.get(&Val::from("age")), Some(&Val::from(30)));

            // Check added value
            assert_eq!(
                m.get(&Val::from("email")),
                Some(&Val::from("jane@example.com"))
            );

            // Check merged nested map
            if let Some(Val::Map(settings)) = m.get(&Val::from("settings")) {
                assert_eq!(settings.get(&Val::from("theme")), Some(&Val::from("dark"))); // Overwritten
                assert_eq!(
                    settings.get(&Val::from("notifications")),
                    Some(&Val::from(true))
                ); // Preserved
                assert_eq!(settings.get(&Val::from("language")), Some(&Val::from("en"))); // Added
            } else {
                panic!("Expected settings to be a map");
            }

            // Check replaced vector
            if let Some(Val::Vec(tags)) = m.get(&Val::from("tags")) {
                assert_eq!(tags.len(), 2);
                assert_eq!(tags[0], Val::from("rust"));
                assert_eq!(tags[1], Val::from("coding")); // "programming" was replaced with "coding"
            } else {
                panic!("Expected tags to be an vector");
            }
        } else {
            panic!("Expected merged result to be a map");
        }

        // Test merging with a non-map value
        let non_map = Val::from("not a map");
        let result = map1.merge(&non_map);
        assert_eq!(result, non_map); // If right side is not a map, it should replace the left side

        // Test merging into a non-map value
        let result = non_map.merge(&map1);
        assert_eq!(result, map1); // If left side is not a map, right side should replace it
    }

    #[test]
    fn test_get_typed() {
        // Create test structure
        let val = val!({
            "int_val": 42,
            "str_val": "hello",
            "bool_val": true,
            "float_val": 12.34,
            "decimal_val": D256::from_f64(42.5),
            "nested": {
                "int": 100,
                "str": "world",
                "bool": false
            }
        });

        // Test get_int_or_default
        assert_eq!(val.get_int_or_default("int_val", 0), 42);
        assert_eq!(val.get_int_or_default("nonexistent", 99), 99); // default
        assert_eq!(val.get_int_or_default("float_val", 0), 12); // converts float to int
        assert_eq!(val.get_int_or_default("str_val", 0), 0); // can't convert "hello" to int
        assert_eq!(val.get_int_or_default("nested.int", 0), 100); // nested path

        // Test get_str_or_default
        assert_eq!(val.get_str_or_default("str_val", "default"), "hello");
        assert_eq!(val.get_str_or_default("nonexistent", "default"), "default");
        assert_eq!(val.get_str_or_default("int_val", "default"), "42"); // converts int to string
        assert_eq!(val.get_str_or_default("nested.str", "default"), "world"); // nested path

        // Test get_bool_or_default
        assert!(val.get_bool_or_default("bool_val", false));
        assert!(val.get_bool_or_default("nonexistent", true)); // default
        assert!(val.get_bool_or_default("int_val", false)); // non-zero int converts to true
        assert!(!val.get_bool_or_default("nested.bool", true)); // nested path

        // Test get_float_or_default
        assert_eq!(val.get_float_or_default("float_val", 0.0), 12.34);
        assert_eq!(val.get_float_or_default("nonexistent", 99.9), 99.9); // default
        assert_eq!(val.get_float_or_default("int_val", 0.0), 42.0); // converts int to float
        assert_eq!(val.get_float_or_default("nested.int", 0.0), 100.0); // nested path

        // Test get_decimal_or_default
        let default_decimal = D256::from_f64(99.9);
        let expected_decimal = D256::from_f64(42.5);
        assert_eq!(
            val.get_decimal_or_default("decimal_val", default_decimal),
            expected_decimal
        );
        assert_eq!(
            val.get_decimal_or_default("nonexistent", default_decimal),
            default_decimal
        ); // default

        // Int to decimal conversion
        let int_as_decimal = D256::from(42);
        assert_eq!(
            val.get_decimal_or_default("int_val", default_decimal),
            int_as_decimal
        );
    }

    #[test]
    fn test_set_typed() {
        // Create initial test structure
        let initial = val!({
            "existing": {
                "int": 10,
                "str": "original",
                "bool": false
            }
        });

        // Test set_int with Some value
        let with_int = initial.set_int("int_val", Some(42), 0);
        assert_eq!(with_int.get_int_or_default("int_val", 0), 42);

        // Test set_int with None (should use default)
        let with_default_int = initial.set_int("default_int", None, 99);
        assert_eq!(with_default_int.get_int_or_default("default_int", 0), 99);

        // Test set_str with Some value
        let with_str = initial.set_str("str_val", Some("hello".to_string()), "default");
        assert_eq!(with_str.get_str_or_default("str_val", "default"), "hello");

        // Test set_str with None
        let with_default_str = initial.set_str("default_str", None, "default string");
        assert_eq!(
            with_default_str.get_str_or_default("default_str", ""),
            "default string"
        );

        // Test set_bool with Some value
        let with_bool = initial.set_bool("bool_val", Some(true), false);
        assert!(with_bool.get_bool_or_default("bool_val", false));

        // Test set_bool with None
        let with_default_bool = initial.set_bool("default_bool", None, true);
        assert!(with_default_bool.get_bool_or_default("default_bool", false));

        // Test set_float with Some value
        let with_float = initial.set_float("float_val", Some(12.34), 0.0);
        assert_eq!(with_float.get_float_or_default("float_val", 0.0), 12.34);

        // Test set_float with None
        let with_default_float = initial.set_float("default_float", None, 99.9);
        assert_eq!(
            with_default_float.get_float_or_default("default_float", 0.0),
            99.9
        );

        // Test set_decimal with Some value
        let decimal = D256::from_f64(42.5);
        let default_decimal = D256::from_f64(99.9);
        let with_decimal = initial.set_decimal("decimal_val", Some(decimal), default_decimal);
        assert_eq!(
            with_decimal.get_decimal_or_default("decimal_val", default_decimal),
            decimal
        );

        // Test set_decimal with None
        let with_default_decimal = initial.set_decimal("default_decimal", None, default_decimal);
        assert_eq!(
            with_default_decimal.get_decimal_or_default("default_decimal", D256::from(0)),
            default_decimal
        );

        // Test setting nested values
        let with_nested_int = initial.set_int("nested.int_val", Some(50), 0);
        assert_eq!(with_nested_int.get_int_or_default("nested.int_val", 0), 50);

        // Test updating existing values
        let updated = initial.set_int("existing.int", Some(20), 0);
        assert_eq!(updated.get_int_or_default("existing.int", 0), 20);

        // Verify original is unchanged (immutability)
        assert_eq!(initial.get_int_or_default("existing.int", 0), 10);
    }

    #[test]
    fn test_val_box() {
        // Create a custom type to box
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        struct CustomType {
            id: i32,
            name: String,
        }

        impl std::fmt::Display for CustomType {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "CustomType(id: {}, name: {})", self.id, self.name)
            }
        }

        impl Serialize for CustomType {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("id", &self.id)?;
                map.serialize_entry("name", &self.name)?;
                map.end()
            }
        }

        // Create a custom map
        let custom = CustomType {
            id: 42,
            name: "Test".to_string(),
        };

        // Box it into a Val
        let boxed_val = Val::boxed(custom.clone());

        // Test that we can downcast to the original type
        if let Some(extracted) = boxed_val.downcast::<CustomType>() {
            assert_eq!(extracted.id, 42);
            assert_eq!(extracted.name, "Test");
        } else {
            panic!("Failed to downcast");
        }

        // Test serialization
        let json = serde_json::to_string(&boxed_val).unwrap();
        assert!(json.contains("id"));
        assert!(json.contains("42"));
        assert!(json.contains("name"));
        assert!(json.contains("Test"));

        // Verify the new format is {"$box": content} not {"$box": true, "content": content}
        let pretty_json = serde_json::to_string_pretty(&boxed_val).unwrap();
        println!("New $box format:");
        println!("{}", pretty_json);
        assert!(pretty_json.contains("\"$box\":"));
        assert!(!pretty_json.contains("\"content\":"));
        assert!(!pretty_json.contains("\"$box\": true"));

        // Test creating a map with boxed values
        let mut map = ValIndexMap::default();
        map.insert(Val::from("boxed"), boxed_val);
        map.insert(Val::from("normal"), Val::Int(123));

        let map_val = Val::map(map);

        // Downcast the value in the map
        if let Val::Map(m) = &map_val {
            if let Some(Val::Box(b)) = m.get(&Val::from("boxed")) {
                if let Some(custom) = b.as_any().downcast_ref::<CustomType>() {
                    assert_eq!(custom.id, 42);
                } else {
                    panic!("Failed to downcast box inside map");
                }
            } else {
                panic!("Failed to get boxed value");
            }
        } else {
            panic!("Not a map");
        }
    }

    #[test]
    fn test_typed_map() {
        // Create a typed map
        let mut content = ValIndexMap::default();
        content.insert(Val::from("key"), Val::Int(42));
        let typed_map = Val::typed_map("Tag", content);

        // Check if it's a typed map (uses is_type)
        assert!(typed_map.is_type("Tag"));

        // Check content
        if let Val::Map(map) = &typed_map {
            assert_eq!(map.get(&Val::from("key")), Some(&Val::Int(42)));
            assert_eq!(str_entry(map, "$type"), Some(&Val::from("Tag")));
        } else {
            panic!("Expected map with $type field");
        }
    }

    #[test]
    fn test_result_ok() {
        // Create an Ok result
        let ok_val = Val::ok(Val::Int(42));

        // Check if it's an Ok result
        assert!(ok_val.is_ok());

        // Extract the value
        if let Some(ok_value) = ok_val.unwrap_ok() {
            assert_eq!(*ok_value, Val::Int(42));
        } else {
            panic!("Expected Ok value");
        }
    }

    #[test]
    fn test_result_err() {
        // Create an Err result
        let err_val = Val::err(Val::from("Error"));

        // Check if it's an Err result
        assert!(err_val.is_err());

        // Extract the error
        if let Some(err_value) = err_val.unwrap_err() {
            assert_eq!(*err_value, Val::from("Error"));
        } else {
            panic!("Expected Err value");
        }
    }

    #[test]
    fn test_is_truthy() {
        // In Hot language semantics, only Bool(false) and Null are falsy
        assert!(Val::Bool(true).is_truthy());
        assert!(!Val::Bool(false).is_truthy());

        // All integers are truthy, including 0
        assert!(Val::Int(1).is_truthy());
        assert!(Val::Int(-1).is_truthy());
        assert!(Val::Int(0).is_truthy()); // 0 is truthy in Hot

        // All decimals are truthy, including 0.0
        assert!(Val::Dec(D256::from_str("1.0", Context::default()).unwrap()).is_truthy());
        assert!(Val::Dec(D256::from_str("-1.0", Context::default()).unwrap()).is_truthy());
        assert!(Val::Dec(D256::from_str("0.0", Context::default()).unwrap()).is_truthy()); // 0.0 is truthy in Hot

        // All strings are truthy, including empty strings
        assert!(Val::from("hello").is_truthy());
        assert!(Val::from("").is_truthy()); // Empty string is truthy in Hot

        // All vectors are truthy, including empty vectors
        assert!(Val::vec(vec![Val::Int(1)]).is_truthy());
        assert!(Val::vec(vec![]).is_truthy()); // Empty vector is truthy in Hot

        // All maps are truthy, including empty maps
        let mut map = ValIndexMap::default();
        map.insert(Val::from("key"), Val::Int(1));
        assert!(Val::map(map).is_truthy());
        assert!(Val::map_empty().is_truthy()); // Empty map is truthy in Hot

        // Only Null is falsy (besides Bool(false))
        assert!(!Val::Null.is_truthy());
    }

    /// `Val::eq` holds Bytes equal to a Vec of the same numbers, so compare as
    /// `{:?}` shows them: the variant and the order of a map's keys both count.
    #[test]
    fn reading_json_gives_what_reading_through_serde_json_value_gives() {
        let bytes = r#""$type":"::hot::type/Bytes""#;
        let byte = r#""$type":"::hot::type/Byte""#;
        let cases = [
            "null".to_string(),
            "true".to_string(),
            r#""text""#.to_string(),
            "0".to_string(),
            "-1".to_string(),
            "255".to_string(),
            "256".to_string(),
            "9223372036854775807".to_string(),
            "9223372036854775808".to_string(),
            "18446744073709551616".to_string(),
            "1.5".to_string(),
            "1.0".to_string(),
            "1e3".to_string(),
            "0.1234567890123456789012345".to_string(),
            "[]".to_string(),
            "[1,2,3]".to_string(),
            "[1,300,2]".to_string(),
            "[1,-1,2]".to_string(),
            r#"[1,"a",2]"#.to_string(),
            "[1,2.0]".to_string(),
            "[[1,2],[],[3,null]]".to_string(),
            "{}".to_string(),
            r#"{"a":1,"b":[1,2]}"#.to_string(),
            r#"{"a":1,"b":2,"a":3}"#.to_string(),
            format!(r#"{{{bytes},"$val":[1,2,255]}}"#),
            format!(r#"{{"$val":[1,2],{bytes}}}"#),
            format!(r#"{{{bytes},"$val":[]}}"#),
            format!(r#"{{{bytes},"$val":[1,256]}}"#),
            format!(r#"{{{bytes},"$val":"text"}}"#),
            format!(r#"{{{bytes}}}"#),
            format!(r#"{{"outer":[{{{bytes},"$val":[1]}}]}}"#),
            format!(r#"{{{byte},"$val":7}}"#),
            format!(r#"{{{byte},"$val":256}}"#),
            format!(r#"{{{byte},"$val":[7]}}"#),
            r#"{"x":1,"$type":"::my/Type","y":[1,2]}"#.to_string(),
            r#"{"$type":1,"$val":[1,2]}"#.to_string(),
            r#"{"$box":{"x":[1,2]}}"#.to_string(),
            r#"{"a":1,"$box":[1,2]}"#.to_string(),
            r#"{"a":1,"$serde_json::private::Number":"12"}"#.to_string(),
        ];
        for json in &cases {
            let value: JsonValue = serde_json::from_str(json).unwrap();
            let expected = format!("{:?}", serde_json_to_val(value.clone()));
            let direct: Val = serde_json::from_str(json).unwrap();
            assert_eq!(format!("{direct:?}"), expected, "from_str of {json}");
            let from_value: Val = serde_json::from_value(value).unwrap();
            assert_eq!(format!("{from_value:?}"), expected, "from_value of {json}");
        }
    }

    #[test]
    fn reading_json_refuses_what_serde_json_refuses() {
        assert!(serde_json::from_str::<Val>("[1,").is_err());
        assert!(serde_json::from_str::<Val>("{\"a\":}").is_err());
        let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
        assert!(serde_json::from_str::<Val>(&deep).is_err());
    }

    /// Test using serde_json_to_val function which should preserve precision
    #[test]
    fn test_serde_json_to_val_precision() {
        let test_decimals = vec!["1.2", "0.2", "2.5"];

        for decimal_str in test_decimals {
            // Parse as JSON value first
            let json_value: serde_json::Value = serde_json::from_str(decimal_str).unwrap();

            // Convert using our precision-preserving function
            let val = serde_json_to_val(json_value);

            // Should preserve exact precision
            let expected = Val::Dec(D256::from_str(decimal_str, Context::default()).unwrap());
            assert_eq!(
                val, expected,
                "serde_json_to_val should preserve precision for {}",
                decimal_str
            );
        }
    }

    #[test]
    fn test_to_dot_separated_basic() {
        // Test basic functionality of dot-separated output
        let val = val!({
            "simple": "value"
        });
        let output = val.to_dot_separated_with_depth("hot.", 0);
        assert_eq!(output, "hot.simple \"value\"");
    }

    #[test]
    fn test_to_dot_separated() {
        // Test basic dot-separated output
        let val = val!({
            "app": {
                "port": 4680,
                "name": "myapp"
            },
            "database": {
                "host": "localhost",
                "port": 5432
            },
            "features": ["auth", "api"],
            "debug": true
        });

        let output = val.to_dot_separated_with_depth("hot.", 0);
        let lines: Vec<&str> = output.split('\n').collect();

        // Should contain all the expected dot-separated keys
        assert!(lines.iter().any(|line| line.contains("hot.app.port 4680")));
        assert!(
            lines
                .iter()
                .any(|line| line.contains("hot.app.name \"myapp\""))
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("hot.database.host \"localhost\""))
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("hot.database.port 5432"))
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("hot.features [\"auth\", \"api\"]"))
        );
        assert!(lines.iter().any(|line| line.contains("hot.debug true")));
    }

    #[test]
    fn test_to_dot_separated_with_depth_limit() {
        // Test with depth limit
        let val = val!({
            "app": {
                "server": {
                    "port": 4680,
                    "host": "localhost"
                }
            }
        });

        // With depth limit of 2, should stop at app.server level
        let output = val.to_dot_separated_with_depth("hot.", 2);
        let lines: Vec<&str> = output.split('\n').collect();

        // Should contain the server object as a whole, not individual keys
        assert!(lines.iter().any(|line| line.starts_with("hot.app.server ")));
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("hot.app.server.port"))
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("hot.app.server.host"))
        );
    }

    #[test]
    fn test_to_dot_separated_empty_prefix() {
        // Test with empty prefix
        let val = val!({
            "test": "value"
        });

        let output = val.to_dot_separated("");
        assert_eq!(output, "test \"value\"");
    }

    #[test]
    fn test_to_dot_separated_non_map() {
        // Test with non-map value
        let val = Val::from("hello");
        let output = val.to_dot_separated("prefix.");
        assert_eq!(output, "prefix \"hello\"");
    }

    #[test]
    fn test_to_dot_separated_empty_map() {
        // Test that empty maps are included in the output
        let val = val!({
            "project": {
                "my-project": {
                    "src": {
                        "paths": ["./src"]
                    },
                    "deps": {}
                }
            }
        });

        let output = val.to_dot_separated("hot.");
        let lines: Vec<&str> = output.split('\n').collect();

        // Should contain the empty deps map
        assert!(
            lines
                .iter()
                .any(|line| line.contains("hot.project.my-project.deps {}"))
        );
        // Should also contain the src paths
        assert!(
            lines
                .iter()
                .any(|line| line.contains("hot.project.my-project.src.paths"))
        );
    }

    #[test]
    fn test_to_dot_separated_full() {
        // Test the simplified version without depth parameter
        let val = val!({
            "app": {
                "server": {
                    "port": 4680,
                    "host": "localhost"
                }
            },
            "database": {
                "uri": "sqlite:test.db"
            }
        });

        let output = val.to_dot_separated("hot.");
        let lines: Vec<&str> = output.split('\n').collect();

        // Should traverse all depths
        assert!(
            lines
                .iter()
                .any(|line| line.contains("hot.app.server.port 4680"))
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("hot.app.server.host \"localhost\""))
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("hot.database.uri \"sqlite:test.db\""))
        );
    }

    #[test]
    fn test_struct_field_access_without_val() {
        // Create a struct-like type instance with $type and $val fields
        let mut struct_instance = ValIndexMap::default();
        struct_instance.insert(Val::from("$type"), Val::from("::test/A"));

        // Create the field data in $val
        let mut field_data = ValIndexMap::default();
        field_data.insert(Val::from("a"), Val::Int(42));
        field_data.insert(Val::from("b"), Val::from("hello"));
        struct_instance.insert(Val::from("$val"), Val::map(field_data));

        let struct_val = Val::map(struct_instance);

        // Test direct field access (should work without $val now)
        assert_eq!(struct_val.get("a"), Some(Val::Int(42)));
        assert_eq!(struct_val.get("b"), Some(Val::from("hello")));

        // Test that $val access still works
        assert_eq!(struct_val.get("$val.a"), Some(Val::Int(42)));
        assert_eq!(struct_val.get("$val.b"), Some(Val::from("hello")));

        // Test field setting without $val
        let updated_struct = struct_val.set("a", Val::Int(100));
        assert_eq!(updated_struct.get("a"), Some(Val::Int(100)));
        assert_eq!(updated_struct.get("b"), Some(Val::from("hello")));

        // Verify that $val was updated correctly
        assert_eq!(updated_struct.get("$val.a"), Some(Val::Int(100)));

        // Test setting a new field
        let struct_with_new_field = struct_val.set("c", Val::Bool(true));
        assert_eq!(struct_with_new_field.get("c"), Some(Val::Bool(true)));
        assert_eq!(struct_with_new_field.get("$val.c"), Some(Val::Bool(true)));
    }

    #[test]
    fn test_non_struct_map_unchanged() {
        // Test that regular maps (without $type and $val) are not affected
        let regular_map = val!({
            "a": 42,
            "b": "hello"
        });

        // Regular map access should work normally
        assert_eq!(regular_map.get("a"), Some(Val::Int(42)));
        assert_eq!(regular_map.get("b"), Some(Val::from("hello")));

        // Non-existent field should return None
        assert_eq!(regular_map.get("c"), None);
    }

    // =====================================================================
    // Serialization Round-Trip Tests
    // =====================================================================

    /// Helper to test round-trip serialization for a Val
    fn assert_roundtrip(val: &Val, description: &str) {
        let json = serde_json::to_string(val)
            .unwrap_or_else(|_| panic!("Failed to serialize {}: {:?}", description, val));
        let deserialized: Val = serde_json::from_str(&json)
            .unwrap_or_else(|_| panic!("Failed to deserialize {}: {}", description, json));
        assert_eq!(
            *val, deserialized,
            "Round-trip failed for {}: original={:?}, json={}, deserialized={:?}",
            description, val, json, deserialized
        );
    }

    #[test]
    fn test_val_roundtrip_int() {
        assert_roundtrip(&Val::Int(0), "zero");
        assert_roundtrip(&Val::Int(42), "positive int");
        assert_roundtrip(&Val::Int(-42), "negative int");
        assert_roundtrip(&Val::Int(i64::MAX), "max i64");
        assert_roundtrip(&Val::Int(i64::MIN), "min i64");
    }

    #[test]
    fn test_val_roundtrip_dec() {
        assert_roundtrip(
            &Val::Dec(D256::from_str("3.14159", Context::default()).unwrap()),
            "decimal pi",
        );
        assert_roundtrip(
            &Val::Dec(D256::from_str("0.0", Context::default()).unwrap()),
            "decimal zero",
        );
        assert_roundtrip(
            &Val::Dec(D256::from_str("-123.456", Context::default()).unwrap()),
            "negative decimal",
        );
    }

    #[test]
    fn test_val_roundtrip_str() {
        assert_roundtrip(&Val::from(""), "empty string");
        assert_roundtrip(&Val::from("hello"), "simple string");
        assert_roundtrip(&Val::from("with\nnewline"), "string with newline");
        assert_roundtrip(&Val::from("with\ttab"), "string with tab");
        assert_roundtrip(&Val::from("unicode: 日本語 🎉"), "unicode string");
        assert_roundtrip(&Val::from("quotes: \"hello\""), "string with quotes");
    }

    #[test]
    fn test_val_roundtrip_bool() {
        assert_roundtrip(&Val::Bool(true), "true");
        assert_roundtrip(&Val::Bool(false), "false");
    }

    #[test]
    fn test_val_roundtrip_null() {
        assert_roundtrip(&Val::Null, "null");
    }

    #[test]
    fn test_val_roundtrip_byte() {
        assert_roundtrip(&Val::Byte(0), "byte zero");
        assert_roundtrip(&Val::Byte(255), "byte max");
        assert_roundtrip(&Val::Byte(42), "byte 42");
    }

    #[test]
    fn test_val_roundtrip_bytes() {
        assert_roundtrip(&Val::bytes(vec![]), "empty bytes");
        assert_roundtrip(&Val::bytes(vec![0, 1, 2, 3]), "bytes sequence");
        assert_roundtrip(&Val::bytes(vec![255, 0, 127, 128]), "bytes edge values");
        // Test binary data that looks like base64
        assert_roundtrip(&Val::bytes(vec![0xDE, 0xAD, 0xBE, 0xEF]), "bytes deadbeef");
    }

    #[test]
    fn test_byte_and_bytes_serialize_with_qualified_type_names() {
        let byte_json = serde_json::to_value(Val::Byte(42)).unwrap();
        assert_eq!(byte_json["$type"], HOT_BYTE_TYPE);
        assert_eq!(byte_json["$val"], serde_json::json!(42));

        let bytes_json = serde_json::to_value(Val::bytes(vec![1, 2, 3])).unwrap();
        assert_eq!(bytes_json["$type"], HOT_BYTES_TYPE);
        assert_eq!(bytes_json["$val"], serde_json::json!([1, 2, 3]));
    }

    #[test]
    fn test_byte_and_bytes_deserialize_typed_val_repr() {
        let byte: Val = serde_json::from_value(serde_json::json!({
            "$type": "::hot::type/Byte",
            "$val": 42,
        }))
        .unwrap();
        assert_eq!(byte, Val::Byte(42));

        let bytes: Val = serde_json::from_value(serde_json::json!({
            "$type": "::hot::type/Bytes",
            "$val": [1, 2, 3],
        }))
        .unwrap();
        assert_eq!(bytes, Val::bytes(vec![1, 2, 3]));
    }

    #[test]
    fn test_val_roundtrip_vec() {
        assert_roundtrip(&Val::vec(vec![]), "empty vec");
        assert_roundtrip(
            &Val::vec(vec![Val::Int(1), Val::Int(2), Val::Int(3)]),
            "vec of ints",
        );
        assert_roundtrip(
            &Val::vec(vec![Val::from("a"), Val::from("b")]),
            "vec of strings",
        );
        // Nested vec
        assert_roundtrip(
            &Val::vec(vec![
                Val::vec(vec![Val::Int(1), Val::Int(2)]),
                Val::vec(vec![Val::Int(3), Val::Int(4)]),
            ]),
            "nested vec",
        );
        // Mixed types
        assert_roundtrip(
            &Val::vec(vec![
                Val::Int(1),
                Val::from("hello"),
                Val::Bool(true),
                Val::Null,
            ]),
            "mixed type vec",
        );
    }

    #[test]
    fn test_val_roundtrip_map_string_keys() {
        // Empty map
        let empty_map = Val::map_empty();
        assert_roundtrip(&empty_map, "empty map");

        // Map with string keys (the common case)
        let mut string_key_map = ValIndexMap::default();
        string_key_map.insert(Val::from("name"), Val::from("Alice"));
        string_key_map.insert(Val::from("age"), Val::Int(30));
        assert_roundtrip(&Val::map(string_key_map), "map with string keys");
    }

    #[test]
    fn test_val_roundtrip_map_int_keys() {
        // Map with integer keys - these get serialized as strings
        // and deserialized back as strings, so we expect the keys to change type
        let mut int_key_map = ValIndexMap::default();
        int_key_map.insert(Val::Int(1), Val::from("one"));
        int_key_map.insert(Val::Int(2), Val::from("two"));

        let json = serde_json::to_string(&Val::map(int_key_map)).unwrap();
        let deserialized: Val = serde_json::from_str(&json).unwrap();

        // Check that the values are accessible (keys become strings in JSON)
        if let Val::Map(m) = deserialized {
            // Keys should now be strings "1" and "2"
            assert!(m.contains_key(&Val::from("1")), "Should have key '1'");
            assert!(m.contains_key(&Val::from("2")), "Should have key '2'");
        } else {
            panic!("Expected Map");
        }
    }

    #[test]
    fn test_val_roundtrip_nested_structures() {
        // Complex nested structure
        let mut inner_map = ValIndexMap::default();
        inner_map.insert(Val::from("x"), Val::Int(10));
        inner_map.insert(Val::from("y"), Val::Int(20));

        let mut outer_map = ValIndexMap::default();
        outer_map.insert(Val::from("point"), Val::map(inner_map));
        outer_map.insert(
            Val::from("tags"),
            Val::vec(vec![Val::from("a"), Val::from("b")]),
        );
        outer_map.insert(Val::from("active"), Val::Bool(true));

        assert_roundtrip(&Val::map(outer_map), "deeply nested structure");
    }

    #[test]
    fn test_val_roundtrip_all_variants() {
        // Test that all Val variants are covered (compile-time check)
        // This ensures we don't miss a variant when adding new ones
        let all_variants: Vec<Val> = vec![
            Val::Int(42),
            Val::Dec(D256::from_str("1.5", Context::default()).unwrap()),
            Val::from("test"),
            Val::Bool(true),
            Val::vec(vec![Val::Int(1)]),
            Val::map({
                let mut m = ValIndexMap::default();
                m.insert(Val::from("key"), Val::Int(1));
                m
            }),
            // Val::Box is special - tested separately
            Val::Byte(42),
            Val::bytes(vec![1, 2, 3]),
            Val::Null,
        ];

        for (i, val) in all_variants.iter().enumerate() {
            assert_roundtrip(val, &format!("variant {}", i));
        }
    }

    #[test]
    fn test_resolve_boxes_ast_node_var_ref() {
        use crate::lang::ast::{AstNode, Ref, Source, Sym, Value, Var, VarRef};

        let ast = AstNode(Value::Ref(Ref::Var(VarRef {
            var: Var {
                sym: Sym::String("LeadQualifier".to_string()),
                deep_set: None,
                deep_path: None,
                meta: None,
                type_annotation: None,
                src: None,
            },
            src: Some(Source {
                file: Some("agents.hot".to_string()),
                line: 36,
                column: 25,
                position: 877,
                length: 13,
            }),
        })));

        let boxed = Val::Box(Box::new(ast));
        let resolved = boxed.resolve_boxes();
        assert_eq!(resolved, Val::from("LeadQualifier"));
    }

    #[test]
    fn test_resolve_boxes_nested_meta_map() {
        use crate::lang::ast::{AstNode, Ref, Sym, Value, Var, VarRef};

        let agent_ref = Val::Box(Box::new(AstNode(Value::Ref(Ref::Var(VarRef {
            var: Var {
                sym: Sym::String("LeadQualifier".to_string()),
                deep_set: None,
                deep_path: None,
                meta: None,
                type_annotation: None,
                src: None,
            },
            src: None,
        })))));

        let meta = val!({
            "on-event": "lead:new",
            "agent": agent_ref,
            "retry": 3i64,
        });

        let resolved = meta.resolve_boxes();
        assert_eq!(resolved.get_str("on-event"), "lead:new".to_string());
        assert_eq!(resolved.get_str("agent"), "LeadQualifier".to_string());
        assert_eq!(resolved.get("retry"), Some(Val::Int(3)));
    }

    #[test]
    fn test_resolve_boxes_ast_node_fn_call_renders_hot_source() {
        use crate::lang::ast::{AstNode, FnCall, FnCallArg, Ref, Sym, Value, Var, VarRef};

        let var_ref = |name: &str| {
            Value::Ref(Ref::Var(VarRef {
                var: Var {
                    sym: Sym::String(name.to_string()),
                    deep_set: None,
                    deep_path: None,
                    meta: None,
                    type_annotation: None,
                    src: None,
                },
                src: None,
            }))
        };

        let ast = AstNode(Value::FnCall(FnCall {
            function: Box::new(var_ref("or")),
            args: vec![
                FnCallArg {
                    value: var_ref("label"),
                    lazy: false,
                    spread: false,
                    src: None,
                    name: None,
                },
                FnCallArg {
                    value: Value::Val(Val::from("default"), Some("Str".to_string())),
                    lazy: false,
                    spread: false,
                    src: None,
                    name: None,
                },
            ],
            result_path: None,
            src: None,
        }));

        let boxed = Val::Box(Box::new(ast));
        assert_eq!(ToString::to_string(&boxed), "or(label, \"default\")");
        assert_eq!(boxed.resolve_boxes(), Val::from("or(label, \"default\")"));
    }

    #[test]
    fn test_resolve_boxes_type_ref() {
        let type_ref =
            crate::lang::refs::TypeRef::new("::myapp/User".to_string(), indexmap::IndexMap::new());
        let boxed = Val::Box(Box::new(type_ref));
        assert_eq!(boxed.resolve_boxes(), Val::from("::myapp/User"));
    }

    #[test]
    fn test_resolve_boxes_function_ref() {
        let func_ref =
            crate::lang::runtime::function_ref::FunctionRef::new("::hot::http/get".to_string());
        let boxed = Val::Box(Box::new(func_ref));
        assert_eq!(boxed.resolve_boxes(), Val::from("::hot::http/get"));
    }

    #[test]
    fn test_resolve_boxes_namespace_ref() {
        let ns_ref = crate::lang::refs::NamespaceRef::new("::hot::http".to_string());
        let boxed = Val::Box(Box::new(ns_ref));
        assert_eq!(boxed.resolve_boxes(), Val::from("::hot::http"));
    }

    #[test]
    fn test_resolve_boxes_vec_with_mixed_content() {
        use crate::lang::ast::{AstNode, Ref, Sym, Value, Var, VarRef};

        let ast_box = Val::Box(Box::new(AstNode(Value::Ref(Ref::Var(VarRef {
            var: Var {
                sym: Sym::String("MyType".to_string()),
                deep_set: None,
                deep_path: None,
                meta: None,
                type_annotation: None,
                src: None,
            },
            src: None,
        })))));

        let vec_val = Val::vec(vec![Val::from("plain"), ast_box, Val::Int(42)]);
        let resolved = vec_val.resolve_boxes();

        if let Val::Vec(items) = resolved {
            assert_eq!(items[0], Val::from("plain"));
            assert_eq!(items[1], Val::from("MyType"));
            assert_eq!(items[2], Val::Int(42));
        } else {
            panic!("Expected Vec");
        }
    }

    #[test]
    fn test_resolve_boxes_passthrough() {
        assert_eq!(Val::Int(42).resolve_boxes(), Val::Int(42));
        assert_eq!(Val::from("hello").resolve_boxes(), Val::from("hello"));
        assert_eq!(Val::Bool(true).resolve_boxes(), Val::Bool(true));
        assert_eq!(Val::Null.resolve_boxes(), Val::Null);
    }

    #[test]
    fn test_hot_data_repr_for_simple_lazy_lambda_returns_captured_value() {
        let mut closure_env = ahash::AHashMap::new();
        closure_env.insert("value".to_string(), Val::from("captured"));

        let lambda = crate::lang::bytecode::LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            parameters: vec![],
            instructions: vec![
                crate::lang::bytecode::Instruction::LoadVar {
                    dest: 0,
                    var_name: 0,
                },
                crate::lang::bytecode::Instruction::Return { value: 0 },
            ],
            register_count: 1,
            moves: Vec::new(),
            capture_vars: vec!["value".to_string()],
            closure_env,
            defining_namespace: "::hot::test".to_string(),
            is_lazy_param: true,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });

        let boxed = Val::Box(Box::new(lambda));
        let display = ToString::to_string(&boxed);
        let json = serde_json::to_string(&boxed.to_hot_data_repr()).unwrap();

        assert_eq!(display, "\"captured\"");
        assert_eq!(json, "\"captured\"");
        assert!(!display.contains("instructions"));
        assert!(!display.contains("register_count"));
        assert!(!json.contains("\"$box\""));
        assert!(!json.contains("instructions"));
        assert!(!json.contains("register_count"));
    }

    #[test]
    fn test_hot_data_repr_for_complex_lambda_hides_vm_instructions() {
        let mut closure_env = ahash::AHashMap::new();
        closure_env.insert("value".to_string(), Val::from("captured"));

        let lambda = crate::lang::bytecode::LambdaInfo::from(crate::lang::bytecode::LambdaParts {
            parameters: vec![],
            instructions: vec![
                crate::lang::bytecode::Instruction::LoadVar {
                    dest: 0,
                    var_name: 0,
                },
                crate::lang::bytecode::Instruction::LoadConst {
                    dest: 1,
                    constant: 0,
                },
                crate::lang::bytecode::Instruction::Return { value: 1 },
            ],
            register_count: 2,
            moves: Vec::new(),
            capture_vars: vec!["value".to_string()],
            closure_env,
            defining_namespace: "::hot::test".to_string(),
            is_lazy_param: true,
            structural_hash_cache: Default::default(),
            defining_frame: None,
            result_params: Vec::new(),
            overloads: None,
        });

        let boxed = Val::Box(Box::new(lambda));
        let display = ToString::to_string(&boxed);
        let json = serde_json::to_string(&boxed.to_hot_data_repr()).unwrap();

        assert!(!display.contains("instructions"));
        assert!(!display.contains("register_count"));
        assert!(!json.contains("\"$box\""));
        assert!(!json.contains("instructions"));
        assert!(!json.contains("register_count"));

        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["$type"], "::hot::type/Fn");
        assert_eq!(parsed["$val"]["lazy"], true);
        assert_eq!(parsed["$val"]["captures"]["value"], "captured");
    }

    #[test]
    fn test_hot_data_repr_for_function_ref() {
        let func_ref =
            crate::lang::runtime::function_ref::FunctionRef::new("::hot::math/add".to_string());
        let boxed = Val::Box(Box::new(func_ref));
        let json = serde_json::to_value(boxed.to_hot_data_repr()).unwrap();

        assert_eq!(ToString::to_string(&boxed), "::hot::math/add");
        assert_eq!(json["$type"], "::hot::type/Fn");
        assert_eq!(json["$val"], "::hot::math/add");
    }

    fn omitted_reason(val: &Val) -> Option<String> {
        let json = serde_json::to_value(val).ok()?;
        (json["$type"] == crate::blob::OMITTED_TYPE).then(|| {
            json["$val"]["reason"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
    }

    fn nested(levels: usize) -> Val {
        (0..levels).fold(Val::Int(1), |inner, _| Val::vec(vec![inner]))
    }

    fn lambda_capturing(value: Val) -> Val {
        let mut closure_env = ahash::AHashMap::new();
        closure_env.insert("value".to_string(), value);
        Val::Box(Box::new(crate::lang::bytecode::LambdaInfo::from(
            crate::lang::bytecode::LambdaParts {
                parameters: vec!["x".to_string()],
                instructions: vec![],
                register_count: 1,
                moves: Vec::new(),
                capture_vars: vec!["value".to_string()],
                closure_env,
                defining_namespace: "::hot::test".to_string(),
                is_lazy_param: false,
                structural_hash_cache: Default::default(),
                defining_frame: None,
                result_params: Vec::new(),
                overloads: None,
            },
        )))
    }

    #[test]
    fn record_repr_is_the_hot_data_repr_of_ordinary_values() {
        let boxed = Val::Box(Box::new(
            crate::lang::runtime::function_ref::FunctionRef::new("::hot::math/add".to_string()),
        ));
        let value = val!({
            "text": "a",
            "number": 1,
            "list": [1, "two", null, true],
            "map": {"nested": {"deeper": [1.5]}}
        });
        for value in [
            value,
            Val::Null,
            Val::Bytes(Arc::new(vec![1, 2, 3])),
            Val::vec(vec![boxed, lambda_capturing(val!({"kept": [1, 2]}))]),
        ] {
            assert_eq!(
                serde_json::to_string(&value.to_record_repr()).unwrap(),
                serde_json::to_string(&value.to_hot_data_repr()).unwrap(),
            );
        }
    }

    #[test]
    fn record_repr_leaves_out_what_shared_storage_repeats() {
        let big = Val::vec((0..1_000).map(Val::Int).collect());
        let many = Val::vec(vec![big.clone(); 10_000]);
        let reason = omitted_reason(&many.record_repr_within(64 * 1024));
        assert_eq!(reason.as_deref(), Some("too large to record"));

        let text = Val::from("x".repeat(100_000));
        let many = Val::vec(vec![text; 10_000]);
        assert!(omitted_reason(&many.record_repr_within(64 * 1024)).is_some());

        let bytes = Val::Bytes(Arc::new(vec![0; 100_000]));
        let many = Val::vec(vec![bytes; 10_000]);
        assert!(omitted_reason(&many.record_repr_within(64 * 1024)).is_some());

        let captured = Val::vec(vec![big; 10_000]);
        let lambda = lambda_capturing(captured);
        assert!(omitted_reason(&lambda.record_repr_within(64 * 1024)).is_some());
    }

    #[test]
    fn record_repr_stops_on_a_value_too_large_to_ever_expand() {
        // Each level holds the one below twice: 2^64 values in 64 Vecs.
        let mut value = Val::Int(1);
        for _ in 0..64 {
            value = Val::vec(vec![value.clone(), value]);
        }
        assert_eq!(
            omitted_reason(&value.record_repr_within(64 * 1024)).as_deref(),
            Some("too large to record")
        );
    }

    #[test]
    fn record_repr_keeps_a_value_that_really_is_large() {
        let floor = 1024;
        let large = Val::vec((0..10_000).map(Val::Int).collect());
        assert_eq!(large.record_repr_within(floor), large);

        let text = Val::from("x".repeat(10_000));
        let large = Val::vec(vec![text.clone(); 3]);
        assert_eq!(large.record_repr_within(floor), large);

        // Some repetition is fine, and past that the value is mostly repeats.
        let rows = Val::vec((0..1_000).map(Val::Int).collect());
        let some = Val::vec(vec![rows.clone(); 3]);
        assert_eq!(some.record_repr_within(floor), some);
        let mostly = Val::vec(vec![rows; 5]);
        assert!(omitted_reason(&mostly.record_repr_within(floor)).is_some());
    }

    #[test]
    fn record_repr_leaves_out_what_could_not_be_read_back() {
        let limit = crate::blob::MAX_RECORD_DEPTH;
        assert_eq!(nested(limit).to_record_repr(), nested(limit));
        assert_eq!(
            omitted_reason(&nested(limit + 1).to_record_repr()).as_deref(),
            Some("too deeply nested to record")
        );

        // A record holds its deepest value inside storage's own wrapping.
        let deepest = serde_json::to_string(&Val::vec(vec![nested(limit - 1)])).unwrap();
        serde_json::from_str::<serde_json::Value>(&format!("[[[[[[[{deepest}]]]]]]]"))
            .expect("the limit leaves room for a BlobRef");

        let inside_lambda = lambda_capturing(nested(limit));
        assert!(omitted_reason(&inside_lambda.to_record_repr()).is_some());
    }
}
