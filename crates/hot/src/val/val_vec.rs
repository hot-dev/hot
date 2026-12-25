//! The storage of a Hot Vec.

use super::{Val, drop_value_children, recursive_value};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut, Range};
use std::sync::Arc;

/// Shared collection storage drains through a per-thread worklist. Dropping
/// the last reference to a deeply nested value never recurses through children.
///
/// It either owns its items, or reads part of another one's (see
/// [`ValVec::cut`]), so that `rest` in a loop doesn't copy the Vec each time.
/// Nothing outside this file can tell which: both read as a `Vec`, and one
/// that reads another's items gets its own before it is written.
pub struct ValVec {
    /// The items. With a `base`, a `Vec` over part of the base's buffer, which
    /// must not be dropped, grown or written: [`DerefMut`], [`Drop`] and
    /// [`ValVec::append`] look at `base` first, and nothing else gives out
    /// more than `&Vec`.
    items: ManuallyDrop<Vec<Val>>,
    /// The storage `items` lies in when it isn't this one's own. It has no
    /// base itself, and isn't written while anything else holds it.
    base: Option<Arc<ValVec>>,
}

/// The fewest items worth sharing. A copy of fewer costs about as much as the
/// view does, and holds on to nothing.
const MIN_VIEW: usize = 64;

/// A `Vec` that reads `items` where they are, for [`ValVec::items`].
fn view(items: &[Val]) -> ManuallyDrop<Vec<Val>> {
    let start = items.as_ptr().cast_mut();
    // SAFETY: the callers keep the base that `items` lies in, unwritten, for
    // as long as the view is read. The Vec is never dropped, grown or
    // written, so the buffer it names is never freed or changed through it.
    ManuallyDrop::new(unsafe { Vec::from_raw_parts(start, items.len(), items.len()) })
}

impl ValVec {
    /// The items of `items` in `range`, which lies within them. They stay
    /// where they are when they are many and at least half of what the
    /// storage holds; fewer are copied, so a small part never keeps a large
    /// Vec, and taking one item at a time off a Vec copies each item about
    /// once in all.
    pub(crate) fn cut(items: Arc<Self>, range: Range<usize>) -> Arc<Self> {
        if range.len() == items.len() {
            return items;
        }
        let held = items.base.as_ref().unwrap_or(&items).len();
        if range.len() < MIN_VIEW || range.len() < held / 2 {
            return Arc::new(Self::from(items[range].to_vec()));
        }
        let start = items.start();
        let range = start + range.start..start + range.end;
        let mut base = Arc::clone(items.base.as_ref().unwrap_or(&items));
        drop(items);
        if Arc::strong_count(&base) == 1 {
            // Nothing else reads what the cut leaves out. Let go of it, as a
            // copy would: whoever took an item off the Vec then holds it
            // alone, and writes it in place. An earlier cut did so for what
            // is before a Null.
            let storage = Arc::make_mut(&mut base);
            storage.truncate(range.end);
            for item in storage[..range.start].iter_mut().rev() {
                if matches!(item, Val::Null) {
                    break;
                }
                *item = Val::Null;
            }
        }
        let items = view(&base[range]);
        Arc::new(Self {
            items,
            base: Some(base),
        })
    }

    /// Where the items start in the base's.
    fn start(&self) -> usize {
        self.base.as_ref().map_or(0, |base| {
            (self.items.as_ptr().addr() - base.items.as_ptr().addr()) / size_of::<Val>()
        })
    }

    /// Add to the end with `write`: in the base's buffer when nothing else
    /// reads it, so that a queue (`rest` at one end, an append at the other)
    /// isn't copied at each step. [`ValVec::cut`] bounds how much of the
    /// buffer the items left out can take.
    #[inline]
    fn append(&mut self, write: impl FnOnce(&mut Vec<Val>)) {
        let start = self.start();
        let end = start + self.len();
        let Some(mut base) = self.base.take_if(|base| Arc::strong_count(base) == 1) else {
            write(self);
            return;
        };
        // This owns an empty Vec while the write, which can move the buffer
        // or panic, runs.
        self.items = ManuallyDrop::new(Vec::new());
        let storage = Arc::make_mut(&mut base);
        storage.truncate(end);
        write(storage);
        self.items = view(&base[start..]);
        self.base = Some(base);
    }

    #[inline]
    pub fn push(&mut self, value: Val) {
        self.append(|items| items.push(value));
    }

    #[inline]
    pub fn extend(&mut self, values: impl IntoIterator<Item = Val>) {
        self.append(|items| items.extend(values));
    }

    /// Whether another Vec reads these items too, so that taking one out of
    /// this one would copy them all first.
    pub(crate) fn shares_items(&self) -> bool {
        self.base
            .as_ref()
            .is_some_and(|base| Arc::strong_count(base) > 1)
    }

    /// Give this its own items in place of the base's.
    #[cold]
    fn detach(&mut self) {
        let start = self.start();
        let range = start..start + self.len();
        let Some(base) = self.base.take() else {
            return;
        };
        // This owns an empty Vec if a copy panics.
        self.items = ManuallyDrop::new(Vec::new());
        let items = match Arc::try_unwrap(base) {
            Ok(base) => {
                let mut items = base.into_inner();
                items.truncate(range.end);
                items.drain(..range.start);
                items
            }
            Err(base) => {
                #[cfg(test)]
                super::write_stats::note(false, range.len());
                base[range].to_vec()
            }
        };
        self.items = ManuallyDrop::new(items);
    }

    pub fn into_inner(mut self) -> Vec<Val> {
        std::mem::take(&mut *self)
    }
}

impl Deref for ValVec {
    type Target = Vec<Val>;
    #[inline]
    fn deref(&self) -> &Vec<Val> {
        &self.items
    }
}

impl DerefMut for ValVec {
    #[inline]
    fn deref_mut(&mut self) -> &mut Vec<Val> {
        if self.base.is_some() {
            self.detach();
        }
        &mut self.items
    }
}

impl Drop for ValVec {
    fn drop(&mut self) {
        if self.base.is_some() {
            return; // The items are the base's to drop.
        }
        // SAFETY: nothing reads `items` after this.
        let mut items = unsafe { ManuallyDrop::take(&mut self.items) };
        if !items.iter().any(recursive_value) {
            return; // Rust drops flat storage in place, without a worklist.
        }
        drop_value_children(items.drain(..));
    }
}

impl From<Vec<Val>> for ValVec {
    #[inline]
    fn from(items: Vec<Val>) -> Self {
        Self {
            items: ManuallyDrop::new(items),
            base: None,
        }
    }
}

impl IntoIterator for ValVec {
    type Item = Val;
    type IntoIter = std::vec::IntoIter<Val>;
    fn into_iter(self) -> Self::IntoIter {
        self.into_inner().into_iter()
    }
}

/// A copy owns its items.
impl Clone for ValVec {
    fn clone(&self) -> Self {
        Self::from(self.to_vec())
    }
}

/// Storage is transparent to formatting: `{:?}` reads as the plain Vec.
impl fmt::Debug for ValVec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl PartialEq for ValVec {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Eq for ValVec {}

impl PartialOrd for ValVec {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ValVec {
    fn cmp(&self, other: &Self) -> Ordering {
        Ord::cmp(&**self, &**other)
    }
}

impl Hash for ValVec {
    fn hash<H: Hasher>(&self, state: &mut H) {
        Hash::hash(&**self, state);
    }
}

impl Serialize for ValVec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Serialize::serialize(&**self, serializer)
    }
}

impl<'de> Deserialize<'de> for ValVec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<Val>::deserialize(deserializer).map(Self::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ints(range: Range<i64>) -> Arc<ValVec> {
        Arc::new(ValVec::from(range.map(Val::Int).collect::<Vec<_>>()))
    }

    fn rest(items: Arc<ValVec>) -> Arc<ValVec> {
        let len = items.len();
        ValVec::cut(items, 1..len)
    }

    fn is_view(items: &ValVec) -> bool {
        items.base.is_some()
    }

    #[test]
    fn a_cut_reads_the_storage_it_came_from() {
        let whole = ints(0..200);
        let view = ValVec::cut(Arc::clone(&whole), 10..150);
        assert_eq!(view.as_ptr(), whole[10..].as_ptr());
        assert_eq!(**view, whole[10..150]);
        // A cut of a cut reads the same storage, not the cut.
        let inner = ValVec::cut(Arc::clone(&view), 5..120);
        assert_eq!(inner.as_ptr(), whole[15..].as_ptr());
        assert!(Arc::ptr_eq(inner.base.as_ref().unwrap(), &whole));
        // The whole of a Vec is that Vec.
        assert!(Arc::ptr_eq(
            &ValVec::cut(Arc::clone(&whole), 0..200),
            &whole
        ));
        drop((whole, view));
        assert_eq!(**inner, **ints(15..130));
    }

    #[test]
    fn a_small_part_is_a_copy() {
        for (len, range) in [
            (0, 0..0),
            (1, 1..1),
            (1, 0..0),
            (10, 1..10),
            (MIN_VIEW as i64, 1..MIN_VIEW),
            (1000, 0..499),
            (1000, 501..1000),
            (1000, 7..7),
        ] {
            let whole = ints(0..len);
            let part = ValVec::cut(Arc::clone(&whole), range.clone());
            assert!(!is_view(&part), "{range:?} of {len}");
            assert_eq!(**part, whole[range]);
        }
        assert!(is_view(&ValVec::cut(ints(0..1000), 0..500)));
        // Half of the storage, not of the cut before.
        let whole = ints(0..1000);
        let part = ValVec::cut(Arc::clone(&whole), 0..600);
        assert!(is_view(&part));
        assert!(!is_view(&ValVec::cut(part, 0..499)));
    }

    /// Any order of cuts and writes, with any of the Vecs so far held, reads
    /// as it does on plain Vecs, and every item is dropped once.
    #[test]
    fn cuts_and_writes_match_plain_vecs() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as usize % bound.max(1)
        };
        let token: Arc<str> = "token".into();
        let item = |n: usize| match n % 4 {
            0 => Val::Null,
            1 => Val::from(Arc::clone(&token)),
            2 => Val::vec(vec![Val::from(Arc::clone(&token)), Val::Int(n as i64)]),
            _ => Val::Int(n as i64),
        };
        let mut views = 0;
        for _ in 0..60 {
            let model: Vec<Val> = (0..next(400)).map(item).collect();
            let mut held = vec![(Arc::new(ValVec::from(model.clone())), model)];
            for step in 0..60 {
                let at = next(held.len());
                // Given up, or kept beside what comes of it.
                let (mut items, mut model) = if next(2) == 0 {
                    held.swap_remove(at)
                } else {
                    held[at].clone()
                };
                let len = model.len();
                match next(9) {
                    0..=3 => {
                        let start = next(4).min(len);
                        let end = len - next(4).min(len - start);
                        items = ValVec::cut(items, start..end);
                        model = model[start..end].to_vec();
                    }
                    4 => {
                        Arc::make_mut(&mut items).push(item(step));
                        model.push(item(step));
                    }
                    5 => {
                        let more = next(90);
                        Arc::make_mut(&mut items).extend((0..more).map(item));
                        model.extend((0..more).map(item));
                    }
                    6 if len > 0 => {
                        let at = next(len);
                        Arc::make_mut(&mut items)[at] = item(step);
                        model[at] = item(step);
                    }
                    7 => {
                        assert_eq!(Arc::make_mut(&mut items).pop(), model.pop());
                    }
                    _ => {
                        items = Arc::new(Arc::unwrap_or_clone(items).into_inner().into());
                    }
                }
                views += usize::from(is_view(&items));
                held.push((items, model));
                for (items, model) in &held {
                    assert_eq!(***items, *model);
                }
            }
        }
        assert!(views > 100, "only {views} steps made a view");
        assert_eq!(Arc::strong_count(&token), 1);
    }

    #[test]
    fn writing_a_view_leaves_the_storage_as_it_was() {
        let whole = ints(0..100);
        let mut view = rest(Arc::clone(&whole));
        Arc::make_mut(&mut view)[0] = Val::from("written");
        assert_eq!(view[0], Val::from("written"));
        let mut longer = rest(Arc::clone(&whole));
        Arc::make_mut(&mut longer).push(Val::Int(100));
        assert_eq!(**longer, **ints(1..101));
        assert_eq!(**whole, **ints(0..100));
        // And the other way round.
        let view = rest(Arc::clone(&whole));
        let mut whole = whole;
        Arc::make_mut(&mut whole).push(Val::Null);
        Arc::make_mut(&mut whole)[1] = Val::Null;
        assert_eq!(**view, **ints(1..100));
    }

    /// An item appended after `butlast` must not show through the storage
    /// where the item left out was.
    #[test]
    fn an_append_follows_the_end_of_the_view() {
        let mut stack = ValVec::cut(ints(0..100), 0..98);
        Arc::make_mut(&mut stack).push(Val::from("top"));
        assert!(is_view(&stack));
        assert_eq!(stack.len(), 99);
        assert_eq!(stack[97..], [Val::Int(97), Val::from("top")]);
    }

    /// A queue that is as long after each step as before moves its items to a
    /// new buffer about once per as many steps as it has items, and the
    /// buffer stays within a few times its length.
    #[test]
    fn a_queue_moves_its_items_seldom_and_does_not_grow() {
        const LEN: i64 = 1000;
        const STEPS: i64 = 100_000;
        let mut queue = ints(0..LEN);
        let mut moves = 0;
        for step in 0..STEPS {
            let kept = queue[1..].as_ptr();
            queue = rest(queue);
            Arc::make_mut(&mut queue).push(Val::Int(LEN + step));
            moves += i64::from(queue.as_ptr() != kept);
            let base = queue.base.as_ref().map_or(0, |base| base.capacity());
            assert!(base.max(queue.capacity()) <= 5 * LEN as usize);
        }
        assert!(moves <= 4 * STEPS / LEN, "{moves} moves");
        assert_eq!(**queue, **ints(STEPS..STEPS + LEN));
    }

    /// Whoever takes an item off a Vec that nothing else holds is then the
    /// only holder of the item.
    #[test]
    fn a_cut_lets_go_of_the_items_it_leaves_out() {
        let item: Arc<str> = "item".into();
        let all = || Arc::new(ValVec::from(vec![Val::from(Arc::clone(&item)); 200]));
        let mut items = all();
        for taken in 1..=50 {
            items = rest(items);
            assert_eq!(Arc::strong_count(&item), 201 - taken);
        }
        let len = items.len();
        items = ValVec::cut(items, 3..len - 7);
        assert_eq!(Arc::strong_count(&item), 1 + items.len());
        // Items another holder of the storage kept go with the next cut.
        let whole = all();
        let part = rest(Arc::clone(&whole));
        drop((items, whole));
        assert_eq!(Arc::strong_count(&item), 201);
        let part = rest(part);
        assert_eq!(Arc::strong_count(&item), 1 + part.len());
        // The storage itself was read through a weak reference.
        let whole = all();
        let weak = Arc::downgrade(&whole);
        let part = rest(whole);
        assert_eq!(Arc::strong_count(&item), 1 + 198 + 199);
        assert!(weak.upgrade().is_none());
        assert_eq!(part.len(), 199);
    }

    #[test]
    fn items_are_shared_while_another_vec_reads_them() {
        let whole = ints(0..100);
        let mut view = rest(Arc::clone(&whole));
        assert!(view.shares_items());
        drop(whole);
        assert!(is_view(&view) && !view.shares_items());
        Arc::make_mut(&mut view)[0] = Val::Null;
        assert!(!is_view(&view) && !view.shares_items());
        assert_eq!(view[1..], ints(2..100)[..]);
    }

    /// What reads a Vec's storage sees the view's items alone.
    #[test]
    fn a_view_reads_as_a_copy_of_it() {
        let view = ValVec::cut(ints(0..100), 1..99);
        let copy = ValVec::from(view.to_vec());
        assert!(is_view(&view) && !is_view(&copy));
        assert_eq!(*view, copy);
        assert_eq!((*view).cmp(&copy), Ordering::Equal);
        assert_eq!(format!("{view:?}"), format!("{copy:?}"));
        assert_eq!(
            serde_json::to_string(&*view).unwrap(),
            serde_json::to_string(&copy).unwrap()
        );
        let read: ValVec = serde_json::from_str(&serde_json::to_string(&*view).unwrap()).unwrap();
        assert_eq!(read, copy);
        assert!(!is_view(&(*view).clone()));

        let hash = |value: &dyn Fn(&mut std::hash::DefaultHasher)| {
            let mut state = std::hash::DefaultHasher::new();
            value(&mut state);
            state.finish()
        };
        assert_eq!(
            hash(&|state| Hash::hash(&*view, state)),
            hash(&|state| Hash::hash(&copy, state))
        );
        let (view, copy) = (Val::Vec(view), Val::Vec(Arc::new(copy)));
        assert_eq!(view, copy);
        assert_eq!(view.cmp(&copy), Ordering::Equal);
        assert_eq!(
            hash(&|state| Hash::hash(&view, state)),
            hash(&|state| Hash::hash(&copy, state))
        );
        assert_eq!(view.to_string(), copy.to_string());
        assert_eq!(
            serde_json::to_string(&view).unwrap(),
            serde_json::to_string(&copy).unwrap()
        );
    }

    #[test]
    fn deeply_nested_views_drop_on_a_small_stack() {
        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(|| {
                let mut value = Val::Null;
                for _ in 0..4000 {
                    let mut items = vec![Val::Null; MIN_VIEW + 1];
                    items[MIN_VIEW] = value;
                    value = Val::Vec(rest(Arc::new(ValVec::from(items))));
                }
                assert!(matches!(&value, Val::Vec(items) if is_view(items)));
                drop(value);
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
