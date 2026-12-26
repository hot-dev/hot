//! A recorded value's JSON, in parts that a run's records share.
//!
//! An agent loop passes its messages or its state through many calls, and the
//! record of each holds them in full. Here the JSON of a collection is written,
//! masked and made ready for its column once for as long as the collection
//! stays the same, and the records that hold it share that one copy until the
//! database writer puts a record's text together.
//!
//! The text is byte for byte what writing out, masking and reading back the
//! whole value gives. Each of those takes a value one part at a time, so it can
//! be done to a part alone. The few values that isn't true of go the whole way:
//! [`record_json`] and [`RecordJson::masked`] return `None` for them.

use super::postgres_safety::sanitize_json_for_jsonb;
use crate::lang::bytecode::LambdaInfo;
use crate::lang::masking::{MaskHints, MaskId, RecordMask, holds_credential};
use crate::lang::runtime::limits;
use crate::val::{HOT_BYTES_TYPE, ShapeIdentity, Val};
use ahash::AHashMap;
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::fmt::Write;
use std::hash::Hasher;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};
use uuid::Uuid;

/// The size of a leaf that keeps a value out of here. The run holds it already,
/// and JSON would write Bytes out at four times their size.
pub(super) const LARGE_LEAF_BYTES: usize = 64 * 1024;

/// The smallest collection worth sharing by itself.
const MIN_PART_BYTES: usize = 1024;

/// A long Vec of collections is shared this many items at a time, so that one
/// that grows at its end is written out once in all, not once at each step.
const RUN_ITEMS: usize = 32;

/// The largest value recorded here. Within the least [`Val::to_record_repr`]
/// allows a record, whose limits no value of this size can then be over: none
/// spends more than 9 bytes for each byte of its JSON, 8 for a node and 1 for
/// what a leaf holds.
const MAX_BYTES: usize = 2 * 1024 * 1024;
const _: () = assert!(9 * MAX_BYTES <= crate::blob::RECORD_BUDGET_FLOOR_BYTES);

/// The deepest value recorded here, for the same reason.
const MAX_HEIGHT: usize = 100;
const _: () = assert!(MAX_HEIGHT < crate::blob::MAX_RECORD_DEPTH);

/// How much each VM thread keeps for the values to come: the JSON, and what
/// masking it and reading it back made of it.
const MAX_KEPT_BYTES: usize = 8 * 1024 * 1024;

/// JSON for a Postgres `jsonb` column, without the characters that one rejects
/// (see [`super::postgres_safety`]).
#[derive(Clone)]
pub struct RecordJson(Arc<Node>);

struct Node {
    /// The JSON, without what is in `parts`.
    text: String,
    /// What goes into `text`, each at its offset there.
    parts: Vec<(usize, RecordJson)>,
    /// `text` is some of a Vec's items, not a value.
    items: bool,
    size: usize,
    height: usize,
    hints: OnceLock<MaskHints>,
    reread: OnceLock<(Pass, usize)>,
    masked: Mutex<Option<(Arc<MaskId>, Pass)>>,
    /// Unless this is only in the one record.
    counted: Option<Counted>,
}

/// Memory that counts towards what a VM thread keeps, until it's freed. The
/// processor adds to it too, as it masks what the thread keeps.
struct Counted {
    total: Arc<AtomicUsize>,
    bytes: usize,
}

impl Counted {
    fn new(total: &Arc<AtomicUsize>, bytes: usize) -> Self {
        total.fetch_add(bytes, Ordering::Relaxed);
        Self {
            total: Arc::clone(total),
            bytes,
        }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.total.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// What masking or reading back a [`RecordJson`] gives.
#[derive(Clone)]
enum Pass {
    Same,
    Changed(RecordJson),
    /// It can't be done to this part alone.
    Whole,
}

impl std::fmt::Debug for RecordJson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RecordJson").field(&self.text()).finish()
    }
}

impl From<String> for RecordJson {
    fn from(json: String) -> Self {
        Self::new(json, Vec::new(), 0, false, None)
    }
}

impl From<&str> for RecordJson {
    fn from(json: &str) -> Self {
        json.to_string().into()
    }
}

/// What stands in for a part while the text around it is masked or read: a
/// string that says nothing, and that no value holds.
static MARKER: LazyLock<String> = LazyLock::new(|| format!("{}:", Uuid::new_v4().simple()));

impl RecordJson {
    fn new(
        text: String,
        parts: Vec<(usize, RecordJson)>,
        height: usize,
        items: bool,
        kept: Option<&Arc<AtomicUsize>>,
    ) -> Self {
        // An escape is replaced by one as long, so the parts keep their places.
        let scrubbed = match sanitize_json_for_jsonb(&text) {
            Cow::Borrowed(_) => None,
            Cow::Owned(scrubbed) => Some(scrubbed),
        };
        let text = scrubbed.unwrap_or(text);
        let size = text.len() + parts.iter().map(|(_, part)| part.size()).sum::<usize>();
        let bytes = size_of::<Node>()
            + text.capacity()
            + parts.capacity() * size_of::<(usize, RecordJson)>();
        Self(Arc::new(Node {
            text,
            parts,
            items,
            size,
            height,
            hints: OnceLock::new(),
            reread: OnceLock::new(),
            masked: Mutex::new(None),
            counted: kept.map(|total| Counted::new(total, bytes)),
        }))
    }

    #[cfg(test)]
    pub(super) fn has_parts(&self) -> bool {
        !self.0.parts.is_empty()
    }

    /// The parts, for a test to see how long they're there.
    #[cfg(test)]
    pub(super) fn watch_parts(&self) -> Vec<std::sync::Weak<dyn std::any::Any + Send + Sync>> {
        let parts = self.0.parts.iter();
        parts
            .map(|(_, part)| {
                let node: Arc<dyn std::any::Any + Send + Sync> = part.0.clone();
                Arc::downgrade(&node)
            })
            .collect()
    }

    /// The length of [`Self::text`].
    pub fn size(&self) -> usize {
        self.0.size
    }

    pub fn text(&self) -> Cow<'_, str> {
        if self.0.parts.is_empty() {
            return Cow::Borrowed(self.0.text.as_str());
        }
        let mut text = String::with_capacity(self.size());
        self.write_to(&mut text);
        Cow::Owned(text)
    }

    fn write_to(&self, out: &mut String) {
        let mut from = 0;
        for (at, part) in &self.0.parts {
            out.push_str(&self.0.text[from..*at]);
            part.write_to(out);
            from = *at;
        }
        out.push_str(&self.0.text[from..]);
    }

    /// This with registered secrets and credential fields masked, or `None`
    /// when it has to be masked as a whole.
    pub(super) fn masked(&self, mask: &RecordMask) -> Option<RecordJson> {
        if !mask.applies_to(|| self.hints()) {
            return Some(self.clone());
        }
        self.after(self.mask_pass(mask))
    }

    /// This read as a value and written again, which reorders some fields, and
    /// the size of the largest leaf in it. `None` when it can't be read.
    pub(super) fn reread(&self) -> Option<(RecordJson, usize)> {
        let (pass, largest_leaf) = self.reread_pass();
        Some((self.after(pass)?, largest_leaf))
    }

    fn after(&self, pass: Pass) -> Option<RecordJson> {
        match pass {
            Pass::Same => Some(self.clone()),
            Pass::Changed(json) => Some(json),
            Pass::Whole => None,
        }
    }

    fn hints(&self) -> MaskHints {
        *self.0.hints.get_or_init(|| {
            let parts = self.0.parts.iter();
            parts.fold(MaskHints::of(&self.0.text), |hints, (_, part)| {
                hints.or(part.hints())
            })
        })
    }

    /// Kept for as long as the run registers nothing else.
    fn mask_pass(&self, mask: &RecordMask) -> Pass {
        let mut masked = self.0.masked.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((id, pass)) = masked.as_ref()
            && mask.is(id)
        {
            return pass.clone();
        }
        let pass = self.pass(
            |json| match self.0.height {
                // Nothing holds a leaf.
                0 => mask.mask_read_json(json),
                _ => mask.mask_part_json(json, self.0.items),
            },
            |part| part.mask_pass(mask),
        );
        *masked = Some((mask.id(), pass.clone()));
        pass
    }

    fn reread_pass(&self) -> (Pass, usize) {
        let reread = || {
            let largest = Cell::new(0);
            let pass = self.pass(
                |json| {
                    let value = serde_json::from_str::<Val>(json).ok()?;
                    largest.set(largest.get().max(largest_leaf(&value)));
                    serde_json::to_string(&value).ok()
                },
                |part| {
                    let (pass, leaf) = part.reread_pass();
                    largest.set(largest.get().max(leaf));
                    pass
                },
            );
            (pass, largest.get())
        };
        self.0.reread.get_or_init(reread).clone()
    }

    /// Put the text through `on_text`, which takes and returns a value's JSON,
    /// and each part through `on_part`.
    fn pass(
        &self,
        on_text: impl Fn(&str) -> Option<String>,
        on_part: impl Fn(&RecordJson) -> Pass,
    ) -> Pass {
        let mut changed = false;
        let mut parts = Vec::with_capacity(self.0.parts.len());
        for (_, part) in &self.0.parts {
            parts.push(match on_part(part) {
                Pass::Same => part.clone(),
                Pass::Changed(part) => {
                    changed = true;
                    part
                }
                Pass::Whole => return Pass::Whole,
            });
        }
        let before = self.with_markers();
        let Some(after) = on_text(&before) else {
            return Pass::Whole;
        };
        if !changed && *before == *after {
            return Pass::Same;
        }
        match self.without_markers(&after, &parts) {
            Some(json) => Pass::Changed(json),
            None => Pass::Whole,
        }
    }

    /// The text as a value's JSON, with a marker for each part.
    fn with_markers(&self) -> Cow<'_, str> {
        let Node { text, parts, .. } = &*self.0;
        if parts.is_empty() && !self.0.items {
            return Cow::Borrowed(text.as_str());
        }
        let mut json = String::with_capacity(text.len() + 2 + parts.len() * (MARKER.len() + 8));
        if self.0.items {
            json.push('[');
        }
        let mut from = 0;
        for (index, (at, _)) in parts.iter().enumerate() {
            json.push_str(&text[from..*at]);
            let _ = write!(json, "\"{}{index}\"", *MARKER);
            from = *at;
        }
        json.push_str(&text[from..]);
        if self.0.items {
            json.push(']');
        }
        Cow::Owned(json)
    }

    /// The inverse of [`Self::with_markers`]. Parts may have moved or gone.
    fn without_markers(&self, json: &str, parts: &[RecordJson]) -> Option<RecordJson> {
        let mut rest = json;
        if self.0.items {
            rest = rest.strip_prefix('[')?.strip_suffix(']')?;
        }
        let mut text = String::with_capacity(rest.len());
        let mut placed = Vec::with_capacity(parts.len());
        while let Some(at) = rest.find(&**MARKER) {
            text.push_str(rest[..at].strip_suffix('"')?);
            let (index, after) = rest[at + MARKER.len()..].split_once('"')?;
            placed.push((text.len(), parts.get(index.parse::<usize>().ok()?)?.clone()));
            rest = after;
        }
        text.push_str(rest);
        let kept = self.0.counted.as_ref().map(|counted| &counted.total);
        Some(Self::new(text, placed, self.0.height, self.0.items, kept))
    }
}

/// The largest leaf that blob storage could take out of `value`.
fn largest_leaf(value: &Val) -> usize {
    match value {
        Val::Str(text) => text.len(),
        Val::Bytes(bytes) => bytes.len(),
        Val::Vec(items) => items.iter().map(largest_leaf).max().unwrap_or(0),
        Val::Map(entries) => entries.values().map(largest_leaf).max().unwrap_or(0),
        _ => 0,
    }
}

/// The collections whose JSON a VM thread has for its current run. An identity
/// doesn't keep a value alive, and a write to a collection gives it another.
#[derive(Default)]
struct Kept {
    run: Uuid,
    json: AHashMap<u64, (Identity, Option<RecordJson>)>,
    /// About what the entries take, with the emptied storage that an identity
    /// leaves allocated.
    entry_bytes: usize,
    /// What the JSON takes. See [`Counted`].
    json_bytes: Arc<AtomicUsize>,
}

enum Identity {
    /// With no JSON, it isn't recorded here.
    Collection(ShapeIdentity),
    Items(Box<[ShapeIdentity]>),
}

thread_local! {
    static KEPT: RefCell<Kept> = RefCell::default();
}

impl Kept {
    fn is_full(&self) -> bool {
        self.entry_bytes + self.json_bytes.load(Ordering::Relaxed) > MAX_KEPT_BYTES
    }

    fn keep(&mut self, key: u64, identity: Identity, json: Option<RecordJson>) {
        // The next record starts with nothing kept.
        if self.is_full() {
            return;
        }
        let identities = match &identity {
            Identity::Collection(_) => 1,
            Identity::Items(items) => items.len(),
        };
        self.entry_bytes += 128 * (1 + identities);
        self.json.insert(key, (identity, json));
    }
}

/// Let go of what this thread keeps. None of it is masked.
pub(super) fn forget() {
    // The thread may be ending.
    let _ = KEPT.try_with(RefCell::take);
}

/// Why a value isn't recorded here.
enum Unshared {
    /// Nothing that holds it can be: it has a large leaf, say.
    Value,
    /// Too large or deep, with what it is in.
    Record,
}

/// The JSON of `value` as `run` records it, on the thread that runs its code.
/// `None` for a value that a record may keep in another form, or leave out,
/// which takes [`Val::to_record_repr`]. `is_new` for one no other call has,
/// whose JSON isn't kept.
pub(super) fn record_json(run: Uuid, value: &Val, is_new: bool) -> Option<RecordJson> {
    // An operator can lower these to less than what is recorded here.
    if limits::max_expanded_value_nodes() < MAX_BYTES
        || limits::max_expanded_value_bytes() < 9 * MAX_BYTES
    {
        return None;
    }
    KEPT.with_borrow_mut(|kept| {
        if kept.run != run || kept.is_full() {
            *kept = Kept {
                run,
                ..Kept::default()
            };
        }
        let mut writer = Writer {
            kept,
            text: Vec::with_capacity(128),
            parts: Vec::new(),
            parts_size: 0,
        };
        let height = match value {
            Val::Vec(_) | Val::Map(_) if is_new => writer.collection(value, 0, true),
            _ => writer.value(value, 0, true),
        };
        let height = height.ok()?;
        if writer.text.is_empty()
            && let [(_, json)] = writer.parts.as_slice()
        {
            return Some(json.clone());
        }
        // A lazy argument can hold nothing. A column has NULL for that.
        if writer.text == b"null" {
            return None;
        }
        writer.cut(&Mark::default(), height, false, false)
    })
}

#[cfg(test)]
pub(super) fn keeps_any() -> bool {
    KEPT.with_borrow(|kept| !kept.json.is_empty())
}

/// Writes a value as `serde_json` does the value's [`Val::to_hot_data_repr`].
struct Writer<'a> {
    kept: &'a mut Kept,
    text: Vec<u8>,
    parts: Vec<(usize, RecordJson)>,
    parts_size: usize,
}

/// Where in a [`Writer`] a part begins.
#[derive(Default)]
struct Mark {
    text: usize,
    parts: usize,
    parts_size: usize,
}

impl Writer<'_> {
    fn mark(&self) -> Mark {
        Mark {
            text: self.text.len(),
            parts: self.parts.len(),
            parts_size: self.parts_size,
        }
    }

    fn size(&self) -> usize {
        self.text.len() + self.parts_size
    }

    /// What was written from `mark` on, taken out. `keep` if the thread is to
    /// keep it.
    fn cut(&mut self, mark: &Mark, height: usize, items: bool, keep: bool) -> Option<RecordJson> {
        let text = match mark.text {
            0 => std::mem::take(&mut self.text),
            at => self.text.split_off(at),
        };
        let text = String::from_utf8(text).ok()?;
        let mut parts = self.parts.split_off(mark.parts);
        for (at, _) in &mut parts {
            *at -= mark.text;
        }
        self.parts_size = mark.parts_size;
        let kept = keep.then_some(&self.kept.json_bytes);
        Some(RecordJson::new(text, parts, height, items, kept))
    }

    fn part(&mut self, json: RecordJson, depth: usize) -> Result<usize, Unshared> {
        let height = json.0.height;
        if depth + height > MAX_HEIGHT {
            return Err(Unshared::Record);
        }
        self.parts_size += json.size();
        self.parts.push((self.text.len(), json));
        Ok(height)
    }

    /// Write `value`, `depth` collections down, and return how many it nests.
    /// Only a value with `share` may have parts.
    fn value(&mut self, value: &Val, depth: usize, share: bool) -> Result<usize, Unshared> {
        let height = match value {
            Val::Vec(_) | Val::Map(_) if share => self.shared_collection(value, depth)?,
            Val::Vec(_) | Val::Map(_) => self.collection(value, depth, false)?,
            Val::Str(text) if text.len() >= LARGE_LEAF_BYTES => return Err(Unshared::Value),
            Val::Bytes(bytes) if bytes.len() >= LARGE_LEAF_BYTES => return Err(Unshared::Value),
            Val::Box(_) => {
                if !can_fit(value) {
                    return Err(Unshared::Value);
                }
                self.value(&value.to_hot_data_repr(), depth, false)?
            }
            leaf => {
                serde_json::to_writer(&mut self.text, leaf).map_err(|_| Unshared::Value)?;
                0
            }
        };
        if self.size() > MAX_BYTES {
            return Err(Unshared::Record);
        }
        Ok(height)
    }

    fn shared_collection(&mut self, value: &Val, depth: usize) -> Result<usize, Unshared> {
        let Some(key) = address(value) else {
            return self.collection(value, depth, true);
        };
        let key = key as u64;
        if let Some((Identity::Collection(known), json)) = self.kept.json.get(&key)
            && known.matches(value)
        {
            let json = json.clone().ok_or(Unshared::Value)?;
            return self.part(json, depth);
        }
        let mark = self.mark();
        let start = self.size();
        let json = match self.collection(value, depth, true) {
            Ok(height) if self.size() - start < MIN_PART_BYTES => return Ok(height),
            Ok(height) => self.cut(&mark, height, false, true),
            Err(Unshared::Value) => None,
            // Too large mostly by itself, so it would be the next time too.
            Err(Unshared::Record) if self.size() - start > MAX_BYTES / 2 => None,
            Err(Unshared::Record) => return Err(Unshared::Record),
        };
        if let Some(identity) = ShapeIdentity::of(value) {
            let identity = Identity::Collection(identity);
            self.kept.keep(key, identity, json.clone());
        }
        self.part(json.ok_or(Unshared::Value)?, depth)
    }

    fn collection(&mut self, value: &Val, depth: usize, share: bool) -> Result<usize, Unshared> {
        if depth >= MAX_HEIGHT {
            return Err(Unshared::Record);
        }
        let mut height = 0;
        match value {
            Val::Vec(items) => {
                self.text.push(b'[');
                for (index, run) in items.chunks(RUN_ITEMS).enumerate() {
                    if index > 0 {
                        self.text.push(b',');
                    }
                    height = height.max(self.items(run, depth + 1, share)?);
                }
                self.text.push(b']');
            }
            Val::Map(entries) => {
                // Reading a value back looks into what these hold, where a
                // marker would read as something else.
                let share = share
                    && !entries.iter().any(|(key, item)| match key {
                        Val::Str(key) if &**key == "$box" => true,
                        Val::Str(key) if &**key == "$type" => {
                            !matches!(item, Val::Str(name) if &**name != HOT_BYTES_TYPE)
                        }
                        _ => false,
                    });
                self.text.push(b'{');
                for (index, (key, item)) in entries.iter().enumerate() {
                    if index > 0 {
                        self.text.push(b',');
                    }
                    let written = match key {
                        Val::Str(key) => serde_json::to_writer(&mut self.text, &**key),
                        Val::Int(_) | Val::Dec(_) | Val::Bool(_) | Val::Byte(_) | Val::Null => {
                            serde_json::to_writer(&mut self.text, &format!("{key}"))
                        }
                        // Two of these can have the same representation.
                        _ => return Err(Unshared::Value),
                    };
                    written.map_err(|_| Unshared::Value)?;
                    self.text.push(b':');
                    height = height.max(self.value(item, depth + 1, share)?);
                }
                self.text.push(b'}');
            }
            _ => return Err(Unshared::Value),
        }
        Ok(height + 1)
    }

    /// Write some of a Vec's items, sharing them if they're a full run of
    /// collections, and not all empty: a run of those doesn't show whether the
    /// Vec it's in was registered as a secret.
    fn items(&mut self, items: &[Val], depth: usize, share: bool) -> Result<usize, Unshared> {
        let key = (share && items.len() == RUN_ITEMS)
            .then(|| address_of_all(items))
            .flatten();
        if let Some(key) = key
            && let Some((Identity::Items(known), Some(json))) = self.kept.json.get(&key)
            && known.len() == items.len()
            && known.iter().zip(items).all(|(id, item)| id.matches(item))
        {
            let json = json.clone();
            return self.part(json, depth);
        }
        let mark = self.mark();
        let mut height = 0;
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                self.text.push(b',');
            }
            height = height.max(self.value(item, depth, share)?);
        }
        let Some(key) = key.filter(|_| items.iter().any(holds_credential)) else {
            return Ok(height);
        };
        let json = self.cut(&mark, height, true, true).ok_or(Unshared::Value)?;
        let identity = Identity::Items(items.iter().filter_map(ShapeIdentity::of).collect());
        self.kept.keep(key, identity, Some(json.clone()));
        self.part(json, depth)
    }
}

/// Whether what `value` holds, a closure's captures included, can be within
/// [`MAX_BYTES`] and [`MAX_HEIGHT`]. Copies nothing, and stops once it can't.
fn can_fit(value: &Val) -> bool {
    let mut left = MAX_BYTES;
    let mut pending = vec![(value, 0)];
    while let Some((value, depth)) = pending.pop() {
        // At the least, a digit or a pair of quotes or brackets, and a comma.
        let (least, held) = match value {
            Val::Str(text) => (2 + text.len(), 0),
            Val::Bytes(bytes) => (2 + 2 * bytes.len(), 0),
            Val::Vec(items) => (2, items.len()),
            Val::Map(entries) => (2, 2 * entries.len()),
            _ => (2, 0),
        };
        if depth > MAX_HEIGHT || least + 2 * held > left {
            return false;
        }
        left -= least;
        match value {
            Val::Vec(items) => pending.extend(items.iter().map(|item| (item, depth + 1))),
            Val::Map(entries) => pending.extend(
                entries
                    .iter()
                    .flat_map(|(key, item)| [(key, depth + 1), (item, depth + 1)]),
            ),
            Val::Box(boxed) => {
                if let Some(lambda) = boxed.as_any().downcast_ref::<LambdaInfo>() {
                    pending.extend(lambda.closure_env.values().map(|held| (held, depth + 3)));
                }
            }
            _ => {}
        }
    }
    true
}

/// Where a collection is stored, which tells it from any other that exists.
fn address(value: &Val) -> Option<usize> {
    match value {
        Val::Vec(items) => Some(Arc::as_ptr(items) as usize),
        Val::Map(entries) => Some(Arc::as_ptr(entries) as usize),
        _ => None,
    }
}

/// One key for where `items` are stored, if they're all collections.
fn address_of_all(items: &[Val]) -> Option<u64> {
    let mut hasher = ahash::AHasher::default();
    for item in items {
        hasher.write_usize(address(item)?);
    }
    Some(hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::masking::{MASK, SecretValues};
    use crate::val;
    use ahash::AHashSet;

    fn message(id: i64) -> Val {
        val!({"id": id, "role": "user", "content": format!("message number {id}")})
    }

    fn state(messages: &Val, step: i64) -> Val {
        val!({"messages": messages.clone(), "step": step, "model": "m"})
    }

    /// Bytes of JSON that `json` has and `seen` doesn't, which now does.
    fn new_bytes(json: &RecordJson, seen: &mut Vec<RecordJson>) -> usize {
        if seen.iter().any(|known| Arc::ptr_eq(&known.0, &json.0)) {
            return 0;
        }
        seen.push(json.clone());
        let parts = json.0.parts.iter();
        json.0.text.len() + parts.map(|(_, part)| new_bytes(part, seen)).sum::<usize>()
    }

    #[test]
    fn what_a_changing_state_keeps_is_written_and_masked_once() {
        let run = Uuid::now_v7();
        let messages = Val::vec((0..200).map(message).collect());
        let secrets = SecretValues::default();
        secrets.register(&Val::from("a registered secret"));
        let hashes = AHashSet::new();
        let (mut written, mut masked) = (Vec::new(), Vec::new());
        let (mut written_bytes, mut masked_bytes) = (0, 0);
        for step in 0..100 {
            let args = Val::vec(vec![state(&messages, step), Val::Int(step)]);
            let json = record_json(run, &args, true).unwrap();
            assert_eq!(json.text(), serde_json::to_string(&args).unwrap());
            written_bytes += new_bytes(&json, &mut written);
            let json = json.masked(&RecordMask::new(&secrets, &hashes)).unwrap();
            assert_eq!(json.text(), serde_json::to_string(&args).unwrap());
            masked_bytes += new_bytes(&json, &mut masked);
        }
        let once = serde_json::to_string(&messages).unwrap().len();
        assert!(written_bytes < 2 * once, "{written_bytes} bytes written");
        assert!(masked_bytes < 2 * once, "{masked_bytes} bytes masked");
    }

    #[test]
    fn a_vec_that_grows_is_written_about_once() {
        let run = Uuid::now_v7();
        let mut items = Vec::new();
        let mut seen = Vec::new();
        let mut written_bytes = 0;
        for id in 0..1_000 {
            items.push(message(id));
            let args = Val::vec(vec![Val::vec(items.clone())]);
            let json = record_json(run, &args, true).unwrap();
            if id % 97 == 0 {
                assert_eq!(json.text(), serde_json::to_string(&args).unwrap());
            }
            written_bytes += new_bytes(&json, &mut seen);
        }
        let once = serde_json::to_string(&items).unwrap().len();
        // At each step, the items after the last full run.
        assert!(written_bytes < 30 * once, "{written_bytes} bytes written");
    }

    #[test]
    fn a_write_in_place_is_recorded() {
        let run = Uuid::now_v7();
        let messages = Val::vec((0..200).map(message).collect());
        let mut state = state(&messages, 0);
        // Nothing else holds what is written below.
        drop(messages);
        for id in 0..100 {
            let json = record_json(run, &state, false).unwrap();
            assert_eq!(json.text(), serde_json::to_string(&state).unwrap());
            let Val::Map(fields) = &mut state else {
                unreachable!()
            };
            let Some(Val::Vec(items)) = Arc::make_mut(fields).get_mut(&Val::from("messages"))
            else {
                unreachable!()
            };
            Arc::make_mut(items)[id as usize] = Val::Int(id);
        }
    }

    #[test]
    fn nothing_recorded_is_kept_alive() {
        let value = Val::vec((0..200).map(message).collect());
        let Val::Vec(items) = &value else {
            unreachable!()
        };
        let (items, first) = (Arc::downgrade(items), ShapeIdentity::of(&items[0]));
        let _json = record_json(Uuid::now_v7(), &value, false).unwrap();
        drop(value);
        assert!(items.upgrade().is_none());
        let Some(ShapeIdentity::Map(first)) = first else {
            unreachable!()
        };
        assert!(first.upgrade().is_none());
    }

    #[test]
    fn a_secret_registered_after_a_value_was_masked_is_masked_in_it() {
        let run = Uuid::now_v7();
        let messages = Val::vec((0..200).map(message).collect());
        let secrets = SecretValues::default();
        let hashes = AHashSet::new();
        let masked = |step| {
            let args = Val::vec(vec![state(&messages, step)]);
            let json = record_json(run, &args, true).unwrap();
            let json = json.masked(&RecordMask::new(&secrets, &hashes)).unwrap();
            json.text().into_owned()
        };
        assert!(masked(1).contains("message number 77\""));
        secrets.register(&Val::from("message number 77"));
        assert!(!masked(2).contains("message number 77\""));
        // One that a native made, which leaves what was written alone.
        assert!(masked(3).contains("message number 78\""));
        secrets.register_minted(&Val::from("message number 78"));
        assert!(!masked(4).contains("message number 78\""));
        assert!(masked(5).contains("message number 79\""));
    }

    /// The bytes of JSON this thread keeps, in all its forms.
    fn kept_text() -> usize {
        fn text(json: &RecordJson) -> usize {
            let masked = json.0.masked.lock().unwrap();
            let masked = masked.as_ref().map(|(_, pass)| pass);
            let reread = json.0.reread.get().map(|(pass, _)| pass);
            let forms = [masked, reread].into_iter().flatten();
            let changed = forms.map(|pass| match pass {
                Pass::Changed(json) => text(json),
                _ => 0,
            });
            json.0.text.len() + changed.sum::<usize>()
        }
        KEPT.with_borrow(|kept| {
            let json = kept.json.values().filter_map(|(_, json)| json.as_ref());
            json.map(text).sum()
        })
    }

    #[test]
    fn what_a_thread_keeps_is_bounded_in_all_its_forms() {
        let hashes = AHashSet::new();
        for (secret, text) in [
            (None, "some text"),
            // Apart, or one mask would replace them all.
            (Some("a secret text"), "a secret text, "),
        ] {
            let run = Uuid::now_v7();
            let secrets = SecretValues::default();
            if let Some(secret) = secret {
                secrets.register(&Val::from(secret));
            }
            // Read back, `$type` comes first.
            let state =
                |id: i64| val!({"text": text.repeat(3_000), "id": id, "$type": "::app/State"});
            let one = serde_json::to_string(&state(0)).unwrap().len();
            let mut most = 0;
            for id in 0..500 {
                let state = state(id);
                let json = record_json(run, &state, false).unwrap();
                let json = json.masked(&RecordMask::new(&secrets, &hashes)).unwrap();
                json.reread().unwrap();
                let kept = kept_text();
                assert!(id > 0 || kept > one + one / 2, "{kept} bytes are one form");
                most = most.max(kept);
            }
            assert!(most <= MAX_KEPT_BYTES + 3 * one, "{most} bytes kept");
            assert!(most > MAX_KEPT_BYTES / 2, "{most} bytes kept");
        }
        assert!(keeps_any());
        forget();
        assert!(!keeps_any());
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % limit as u64) as usize
        }

        fn pick(&mut self, from: &[Val]) -> Val {
            from[self.below(from.len())].clone()
        }
    }

    /// Values that say nothing, and some too long to be written with the value
    /// that holds them. With `bytes`, Maps that are read back as Bytes too.
    fn small_values(bytes: bool) -> Vec<Val> {
        let junk = "j".repeat(MIN_PART_BYTES);
        let mut values = vec![
            Val::Null,
            Val::Bool(true),
            Val::from(""),
            Val::from("text"),
            Val::from("a secret text"),
            Val::from(junk.clone()),
            Val::Int(112),
            Val::Byte(9),
            Val::bytes(vec![]),
            Val::bytes(b"password=hunter2".to_vec()),
            Val::vec(vec![]),
            Val::map_empty(),
            Val::vec(vec![Val::vec(vec![])]),
            Val::vec(vec![Val::Null]),
            val!({"id": 1}),
            val!({"text": "a secret text"}),
            val!({"text": junk.clone(), "id": 1}),
            val!({"text": junk.clone(), "$type": "::app/State"}),
            Val::vec(vec![Val::from(junk.clone())]),
        ];
        if bytes {
            for (name, val) in [
                (HOT_BYTES_TYPE, Val::vec(vec![])),
                (HOT_BYTES_TYPE, Val::vec(vec![Val::Int(1), Val::Int(2)])),
                ("::hot::type/Byte", Val::Int(9)),
            ] {
                values.push(val!({"$type": name, "$val": val.clone()}));
                values.push(val!({"$type": name, "$val": val, "junk": junk.clone()}));
            }
        }
        values
    }

    /// A credential, each byte of it a Map until it's read back.
    fn bytes_as_maps(random: &mut Random) -> Val {
        let text = format!("{}password=hunter2", "-".repeat(random.below(RUN_ITEMS)));
        let byte = |byte: u8| val!({"$type": "::hot::type/Byte", "$val": i64::from(byte)});
        Val::vec(text.bytes().map(byte).collect())
    }

    fn some_vec(random: &mut Random, pool: &[Val]) -> Val {
        let length = match random.below(3) {
            0 => random.below(4),
            1 => RUN_ITEMS - 1 + random.below(4),
            _ => 2 * RUN_ITEMS - 1 + random.below(4),
        };
        // Vecs of one kind of thing, of a few and of many.
        let kinds: Vec<Val> = match random.below(4) {
            0 => pool.to_vec(),
            1 => vec![random.pick(pool)],
            2 => vec![Val::map_empty(), Val::vec(vec![]), random.pick(pool)],
            _ => (0..3).map(|_| random.pick(pool)).collect(),
        };
        let mut items: Vec<Val> = (0..length).map(|_| random.pick(&kinds)).collect();
        if let Some(last) = items.last_mut() {
            *last = random.pick(pool);
        }
        Val::vec(items)
    }

    fn some_map(random: &mut Random, pool: &[Val]) -> Val {
        const KEYS: [&str; 6] = ["a", "b", "text", "password", "a secret text", "$type"];
        let mut map = crate::val::ValIndexMap::default();
        for _ in 0..random.below(5) {
            let key = Val::from(KEYS[random.below(KEYS.len())]);
            map.insert(key, random.pick(pool));
        }
        Val::map(map)
    }

    /// A collection of some of `pool`, small enough to compare many of.
    fn some_value(random: &mut Random, pool: &[Val]) -> Val {
        loop {
            let value = match random.below(16) {
                0..=7 => some_vec(random, pool),
                8..=10 => some_map(random, pool),
                11 => bytes_as_maps(random),
                _ => {
                    let last = pool[pool.len() - 1 - random.below(8)].clone();
                    Val::vec(vec![random.pick(pool), last])
                }
            };
            if crate::blob::estimate_val_size(&value) <= 10_000 {
                return value;
            }
        }
    }

    /// Whatever is registered, and however a value is put together, it is
    /// recorded as when all of it is written out, masked and read back.
    #[test]
    fn a_value_in_parts_is_masked_as_the_whole_is() {
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        let (mut in_parts, mut masked_in_parts, mut whole) = (0, 0, 0);
        for set in 0..16 {
            let mut pool = small_values(set % 4 == 3);
            for _ in 0..40 {
                let value = some_value(&mut random, &pool);
                pool.push(value);
            }
            // What matches inside text is costly to prepare, so it's one short
            // text. The collections match whole.
            let secrets = SecretValues::default();
            if set % 2 == 0 {
                secrets.register(&Val::from("a secret text"));
            }
            for _ in 0..set / 4 {
                secrets.register_exact(&random.pick(&pool));
            }
            let hashes = AHashSet::new();
            let mask = RecordMask::new(&secrets, &hashes);
            let run = Uuid::now_v7();
            for _ in 0..150 {
                let value = some_value(&mut random, &pool);
                let written = serde_json::to_string(&value.to_record_repr()).unwrap();
                let json = record_json(run, &value, random.below(2) == 0).unwrap();
                assert_eq!(json.text(), written);
                let Some(masked) = json.masked(&mask) else {
                    whole += 1;
                    continue;
                };
                let expected = mask.mask_json(&written).unwrap_or(written);
                assert_eq!(masked.text(), expected);
                let read = serde_json::from_str::<Val>(&expected).unwrap();
                let (reread, _) = masked.reread().unwrap();
                assert_eq!(reread.text(), serde_json::to_string(&read).unwrap());
                if json.has_parts() {
                    in_parts += 1;
                    masked_in_parts += usize::from(expected.contains(MASK));
                }
            }
        }
        assert!(in_parts > 500, "{in_parts} values had parts");
        assert!(
            masked_in_parts > 100,
            "{masked_in_parts} of them were masked"
        );
        assert!(whole > 50, "{whole} were left to be masked whole");
    }

    /// Most calls return one. It isn't masked again as a whole.
    #[test]
    fn a_leaf_is_masked_once() {
        let secrets = SecretValues::default();
        secrets.register(&Val::from("a secret text"));
        let hashes = AHashSet::new();
        let mask = RecordMask::new(&secrets, &hashes);
        for (value, expected) in [
            (Val::from("holds a secret text"), r#""holds <secret>""#),
            (Val::from("text"), r#""text""#),
            (Val::Int(7), "7"),
        ] {
            let json = record_json(Uuid::now_v7(), &value, false).unwrap();
            assert_eq!(json.masked(&mask).unwrap().text(), expected);
        }
    }

    /// A long Vec's items are masked some at a time, and what they are can
    /// still mean that the whole Vec is masked.
    #[test]
    fn a_long_vec_that_is_a_secret_is_masked_whole() {
        let row = |id: i64| val!({"id": id});
        let empty = Val::map_empty;
        let rows = |count: usize| (0..count as i64).map(row);
        let mixed = std::iter::once(empty()).chain(rows(RUN_ITEMS)).collect();
        let empty_first = std::iter::repeat_n(empty(), RUN_ITEMS)
            .chain(rows(1))
            .collect();
        let hashes = AHashSet::new();
        for (name, items) in [("one empty", mixed), ("all empty", empty_first)] {
            let secret = Val::vec(items);
            let secrets = SecretValues::default();
            secrets.register(&secret);
            let mask = RecordMask::new(&secrets, &hashes);
            let args = Val::vec(vec![secret, Val::from("beside")]);
            let json = record_json(Uuid::now_v7(), &args, true).unwrap();
            let masked = json.masked(&mask).map(|json| json.text().into_owned());
            let masked = masked.or_else(|| mask.mask_json(&json.text()));
            assert_eq!(masked.unwrap(), r#"["<secret>","beside"]"#, "{name}");
        }

        // `password=` is before the 32nd byte and what it's for after it.
        let byte = |byte: u8| val!({"$type": "::hot::type/Byte", "$val": i64::from(byte)});
        let text = format!("{}password=hunter2", "-".repeat(RUN_ITEMS - 9));
        let bytes = Val::vec(text.bytes().map(byte).collect());
        let secrets = SecretValues::default();
        secrets.register(&Val::from("another secret"));
        let mask = RecordMask::new(&secrets, &hashes);
        let json = record_json(Uuid::now_v7(), &Val::vec(vec![bytes]), true).unwrap();
        let masked = json.masked(&mask).map(|json| json.text().into_owned());
        let masked = masked.or_else(|| mask.mask_json(&json.text()));
        assert_eq!(masked.unwrap(), r#"["<secret>"]"#);
    }

    /// What a closure holds is copied to write it, so not when it's too large.
    #[test]
    fn a_closure_that_holds_too_much_is_not_copied() {
        use crate::lang::bytecode::LambdaParts;

        static WRITTEN: AtomicUsize = AtomicUsize::new(0);
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
        struct Handle;
        impl std::fmt::Display for Handle {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                WRITTEN.fetch_add(1, Ordering::Relaxed);
                f.write_str("handle")
            }
        }
        let closure = |held: Val| {
            let handle = Val::Box(Box::new(Handle));
            let held = [("handle", handle), ("held", held)];
            let held = held.map(|(name, value)| (name.to_string(), value));
            Val::Box(Box::new(LambdaInfo::from(LambdaParts {
                parameters: vec!["x".to_string()],
                instructions: vec![],
                register_count: 1,
                moves: Vec::new(),
                capture_vars: held.iter().map(|(name, _)| name.clone()).collect(),
                closure_env: held.into_iter().collect(),
                defining_namespace: "::app".to_string(),
                is_lazy_param: false,
                structural_hash_cache: Default::default(),
                defining_frame: None,
                result_params: Vec::new(),
                overloads: None,
            })))
        };
        let run = Uuid::now_v7();
        let rows = |count: usize| Val::vec(vec![Val::vec(vec![Val::Int(1); 1_000]); count]);

        let small = Val::vec(vec![closure(rows(10))]);
        let json = record_json(run, &small, true).unwrap();
        assert_eq!(
            json.text(),
            serde_json::to_string(&small.to_record_repr()).unwrap()
        );
        assert!(WRITTEN.swap(0, Ordering::Relaxed) > 0);

        let large = Val::vec(vec![closure(rows(1_100))]);
        assert!(record_json(run, &large, true).is_none());
        assert_eq!(WRITTEN.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn nothing_is_left_to_its_column() {
        let run = Uuid::now_v7();
        assert!(record_json(run, &Val::Null, false).is_none());
        let json = record_json(run, &Val::vec(vec![Val::Null]), false).unwrap();
        assert_eq!(json.text(), "[null]");
    }

    #[test]
    fn values_a_record_may_leave_out_are_not_recorded_here() {
        let run = Uuid::now_v7();
        let json = |value: Val| record_json(run, &Val::vec(vec![value]), true);
        assert!(json(Val::from("x".repeat(LARGE_LEAF_BYTES))).is_none());
        assert!(json(Val::bytes(vec![0; LARGE_LEAF_BYTES])).is_none());
        let deep = (0..1_000).fold(Val::Null, |inner, _| Val::vec(vec![inner]));
        assert!(json(deep).is_none());
        let shared = Val::vec(vec![Val::from("x".repeat(1024)); 100]);
        assert!(json(shared.clone()).is_some());
        let large = Val::vec(vec![shared; 100]);
        assert!(json(large.clone()).is_none());
        assert!(json(large).is_none());
    }
}
