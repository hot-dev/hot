//! The parts of a program that most runs never read.

use parking_lot::Mutex;
use std::sync::{Arc, OnceLock};

/// A part of a program that is worth making only for a run that reads it.
pub trait ReadLater: Sized {
    /// What a panic calls it.
    const NAME: &'static str;

    /// Decode what the part's own encoder wrote.
    fn decode(encoded: &[u8]) -> Result<Self, String>;
}

/// A `T` that is shared without cloning, and made when something first reads
/// it if it wasn't there to begin with.
pub struct Shared<T>(Arc<SharedCell<T>>);

struct SharedCell<T> {
    value: OnceLock<T>,
    /// What `value` is made from, until it is.
    source: Mutex<Option<Source<T>>>,
}

enum Source<T> {
    Encoded(Vec<u8>),
    Make(Box<dyn FnOnce() -> T + Send>),
}

impl<T> Shared<T> {
    pub fn new(value: T) -> Self {
        Self::from_parts(OnceLock::from(value), None)
    }

    /// What `make` returns, once something reads it.
    pub(crate) fn later(make: impl FnOnce() -> T + Send + 'static) -> Self {
        Self::from_parts(OnceLock::new(), Some(Source::Make(Box::new(make))))
    }

    /// A value that its own encoder wrote. The caller has checked that the
    /// bytes are the ones that were written.
    pub(crate) fn encoded(bytes: Vec<u8>) -> Self {
        Self::from_parts(OnceLock::new(), Some(Source::Encoded(bytes)))
    }

    fn from_parts(value: OnceLock<T>, source: Option<Source<T>>) -> Self {
        Self(Arc::new(SharedCell {
            value,
            source: Mutex::new(source),
        }))
    }

    /// Whether the value has been made, or was there to begin with.
    pub fn is_ready(&self) -> bool {
        self.0.value.get().is_some()
    }

    /// The encoded form, while the value is not decoded.
    pub(crate) fn encoded_bytes(&self) -> Option<Vec<u8>> {
        match &*self.0.source.lock() {
            Some(Source::Encoded(bytes)) => Some(bytes.clone()),
            _ => None,
        }
    }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<T: ReadLater + Clone> Shared<T> {
    /// The value to change, copied first if something else shares it.
    pub(crate) fn make_mut(&mut self) -> &mut T {
        let _: &T = self;
        if Arc::get_mut(&mut self.0).is_none() {
            *self = Self::new(T::clone(self));
        }
        Arc::get_mut(&mut self.0)
            .and_then(|cell| cell.value.get_mut())
            .expect("a value that was just read, held only here")
    }
}

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T: Default> Default for Shared<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for Shared<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: ReadLater> std::ops::Deref for Shared<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0.value.get_or_init(|| {
            let source = self.0.source.lock().take();
            match source {
                Some(Source::Make(make)) => make(),
                Some(Source::Encoded(bytes)) => T::decode(&bytes)
                    .unwrap_or_else(|error| panic!("{} does not decode: {error}", T::NAME)),
                None => panic!("{} could not be read before", T::NAME),
            }
        })
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for Shared<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.value.get() {
            Some(value) => value.fmt(f),
            None => f.write_str("Shared(not read yet)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl ReadLater for String {
        const NAME: &'static str = "a text";

        fn decode(encoded: &[u8]) -> Result<Self, String> {
            String::from_utf8(encoded.to_vec()).map_err(|e| e.to_string())
        }
    }

    #[test]
    fn a_value_is_made_once_when_it_is_first_read() {
        let made = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&made);
        let shared = Shared::later(move || {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            "made".to_string()
        });
        let other = shared.clone();
        assert!(!shared.is_ready());
        assert_eq!(made.load(std::sync::atomic::Ordering::Relaxed), 0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| assert_eq!(&**other, "made"));
            }
        });
        assert!(shared.is_ready());
        assert_eq!(&**shared, "made");
        assert_eq!(made.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn an_encoded_value_gives_its_bytes_until_it_is_read() {
        let shared: Shared<String> = Shared::encoded(b"text".to_vec());
        assert_eq!(shared.encoded_bytes().as_deref(), Some(&b"text"[..]));
        assert_eq!(&**shared, "text");
        assert_eq!(shared.encoded_bytes(), None);
    }

    #[test]
    fn a_change_leaves_the_other_holders_alone() {
        let mut one: Shared<String> = Shared::encoded(b"text".to_vec());
        let other = one.clone();
        one.make_mut().push('!');
        assert_eq!((&**one, &**other), ("text!", "text"));
        one.make_mut().push('!');
        assert_eq!(&**one, "text!!");
    }
}
