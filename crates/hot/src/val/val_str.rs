//! The text of a Hot Str.

use super::Val;
use crate::lang::runtime::limits;
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::sync::Arc;

/// The text of a [`Val::Str`], which its clones share.
///
/// It is stored exactly, until it is long and an append gives it up (see
/// [`JoinedText`]): then it moves to a buffer with room for the next append,
/// so that building a string one piece at a time doesn't copy it for every
/// piece. Nothing outside this file can tell which: both read as a `str`.
#[derive(Clone)]
pub struct ValStr(Text);

#[derive(Clone)]
enum Text {
    Exact(Arc<str>),
    /// Takes at most about twice the bytes of its text.
    Grown(Arc<String>),
}

/// The shortest text worth appending to in place. A copy of a shorter one
/// costs about what keeping a buffer for it does.
const MIN_GROWN: usize = 1024;

impl ValStr {
    /// Whether an append to this text is worth doing in place, so that a
    /// value on its way to one should be moved and not copied.
    pub(crate) fn is_long(&self) -> bool {
        self.len() >= MIN_GROWN
    }

    /// The text for a holder of its own kind: shared, or a copy of one that
    /// has been appended to.
    pub(crate) fn to_arc(&self) -> Arc<str> {
        match &self.0 {
            Text::Exact(text) => Arc::clone(text),
            Text::Grown(text) => Arc::from(text.as_str()),
        }
    }

    /// Move this text into a String to append to, with room for `size` bytes
    /// in all, and leave an empty text here. `None`, with the text still here,
    /// when something else holds it too.
    fn take_buffer(&mut self, size: usize) -> Option<String> {
        #[cfg(test)]
        super::write_stats::note(
            matches!(&self.0, Text::Grown(text) if Arc::strong_count(text) == 1),
            self.len(),
        );
        let buffer = match &mut self.0 {
            Text::Grown(text) => return Arc::get_mut(text).map(std::mem::take),
            Text::Exact(text) => {
                Arc::get_mut(text)?;
                let mut buffer = String::new();
                buffer.try_reserve_exact(size).ok()?;
                buffer.push_str(text);
                buffer
            }
        };
        *self = Self::from("");
        Some(buffer)
    }
}

/// A text being joined from parts the caller gives up.
///
/// A long first part that nothing else holds stays where it is and the others
/// are appended to it. It is then in `text` from the start and left empty
/// among the parts, so a caller appends every part either way.
pub(crate) struct JoinedText {
    pub(crate) text: String,
    in_place: bool,
}

impl JoinedText {
    pub(crate) fn from_parts(parts: &mut [Val]) -> Self {
        let max_bytes = limits::max_string_bytes();
        let size = parts
            .iter()
            .map(|part| match part {
                Val::Str(text) => text.len(),
                _ => 0,
            })
            .fold(0, usize::saturating_add)
            .min(max_bytes);
        // A first part over the limit is for the caller to refuse.
        if let Some(Val::Str(first)) = parts.first_mut()
            && first.is_long()
            && first.len() <= max_bytes
            && let Some(text) = first.take_buffer(size)
        {
            return Self {
                text,
                in_place: true,
            };
        }
        let mut text = String::new();
        // Room that can't be had is refused when a part needs it.
        let _ = text.try_reserve_exact(size);
        Self {
            text,
            in_place: false,
        }
    }

    pub(crate) fn into_val(self) -> Val {
        Val::Str(if self.in_place {
            ValStr(Text::Grown(Arc::new(self.text)))
        } else {
            ValStr::from(self.text)
        })
    }
}

impl Deref for ValStr {
    type Target = str;
    #[inline(always)]
    fn deref(&self) -> &str {
        match &self.0 {
            Text::Exact(text) => text,
            Text::Grown(text) => text,
        }
    }
}

impl AsRef<str> for ValStr {
    fn as_ref(&self) -> &str {
        self
    }
}

impl fmt::Debug for ValStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl fmt::Display for ValStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&**self, f)
    }
}

impl PartialEq for ValStr {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        // A clone holds the same text, whatever its length.
        std::ptr::eq(&**self, &**other) || **self == **other
    }
}

impl Eq for ValStr {}

impl PartialOrd for ValStr {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ValStr {
    fn cmp(&self, other: &Self) -> Ordering {
        (**self).cmp(&**other)
    }
}

impl Hash for ValStr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (**self).hash(state);
    }
}

impl From<&str> for ValStr {
    fn from(text: &str) -> Self {
        Self(Text::Exact(Arc::from(text)))
    }
}

impl From<String> for ValStr {
    fn from(text: String) -> Self {
        Self(Text::Exact(Arc::from(text)))
    }
}

impl From<Arc<str>> for ValStr {
    fn from(text: Arc<str>) -> Self {
        Self(Text::Exact(text))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{val_index_map, write_stats};
    use super::*;
    use crate::lang::hot::coll::fast_concat_str_given;
    use std::hash::DefaultHasher;

    fn append(first: Val, rest: &str) -> Val {
        fast_concat_str_given(vec![first, Val::from(rest)])
    }

    fn text_of(value: &Val) -> &ValStr {
        match value {
            Val::Str(text) => text,
            other => panic!("not a Str: {other:?}"),
        }
    }

    fn is_grown(value: &Val) -> bool {
        matches!(text_of(value).0, Text::Grown(_))
    }

    fn hash_of(value: &(impl Hash + ?Sized)) -> u64 {
        let mut hasher = DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    /// `text`, in the storage that an append leaves it in.
    fn grown(text: &str) -> Val {
        let mut last = text.len() - 1;
        while !text.is_char_boundary(last) {
            last -= 1;
        }
        let value = append(Val::from(&text[..last]), &text[last..]);
        assert!(is_grown(&value));
        value
    }

    #[test]
    fn a_grown_text_reads_as_an_exact_one() {
        let text = "naïve ☕\n\"quoted\" ".repeat(100);
        let exact = Val::from(text.as_str());
        let kept = grown(&text);
        let longer = grown(&format!("{text}z"));

        assert_eq!(kept, exact);
        assert_eq!(exact, kept);
        assert_ne!(longer, exact);
        assert_eq!(kept.cmp(&exact), Ordering::Equal);
        assert_eq!(longer.cmp(&exact), Ordering::Greater);
        assert_eq!(exact.cmp(&longer), Ordering::Less);
        assert_eq!(format!("{kept:?}"), format!("{exact:?}"));
        assert_eq!(kept.to_string(), exact.to_string());
        assert_eq!(
            serde_json::to_string(&kept).unwrap(),
            serde_json::to_string(&exact).unwrap()
        );

        assert_eq!(hash_of(&kept), hash_of(&exact));
        assert_eq!(hash_of(text_of(&kept)), hash_of(text.as_str()));
        let map = val_index_map! { kept.clone() => Val::Int(1) };
        assert_eq!(map.get(&exact), Some(&Val::Int(1)));
        assert_eq!(&*text_of(&kept).to_arc(), text.as_str());
    }

    #[test]
    fn appends_build_what_a_string_builds() {
        let pieces = ["", "a", "é", "☕☕", "a longer piece of text, ", "\0\n"];
        let mut expected = String::new();
        let mut built = Val::from("");
        let mut held = Vec::new();
        for step in 0..3000 {
            let piece = pieces[(step * 5 + step / 6) % pieces.len()];
            if step % 7 == 0 {
                held.push((built.clone(), expected.clone()));
            }
            expected.push_str(piece);
            built = append(built, piece);
            assert_eq!(&**text_of(&built), expected.as_str());
            if let Text::Grown(text) = &text_of(&built).0 {
                assert!(text.len() >= MIN_GROWN);
                assert!(text.capacity() <= 2 * text.len());
            }
        }
        assert!(is_grown(&built));
        // An append leaves the text of everything else that held it.
        for (value, text) in &held {
            assert_eq!(&**text_of(value), text.as_str());
        }
    }

    #[test]
    fn a_short_text_is_stored_exactly() {
        let short = append(Val::from("x".repeat(MIN_GROWN - 1)), "y");
        assert!(!is_grown(&short));
        assert!(is_grown(&append(short, "z")));
        assert!(!is_grown(&append(Val::from(""), &"x".repeat(5000))));
    }

    #[test]
    fn a_long_text_is_copied_once_however_often_it_is_appended_to() {
        let start = "x".repeat(MIN_GROWN);
        let before = write_stats::counts();
        let mut built = Val::from(start.as_str());
        for _ in 0..10_000 {
            built = append(built, "piece");
        }
        let after = write_stats::counts();
        assert_eq!(text_of(&built).len(), MIN_GROWN + 50_000);
        assert_eq!((after.0 - before.0, after.1 - before.1), (9_999, MIN_GROWN));

        // Another holder makes the next append copy it, once.
        let held = built.clone();
        let built = append(append(built, "a"), "b");
        let last = write_stats::counts();
        assert_eq!(text_of(&held).len(), MIN_GROWN + 50_000);
        assert_eq!(text_of(&built).len(), MIN_GROWN + 50_002);
        // The copy starts exact, so the append after it moves it to a buffer.
        assert_eq!(
            (last.0 - after.0, last.1 - after.1),
            (0, 2 * (MIN_GROWN + 50_000) + 1)
        );
    }
}
