//! Short text that repeats across many records, such as terms and entity
//! names. Equal values share one copy, so a store with thousands of records
//! keeps each word once instead of once per use.

use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashSet;
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

/// Records load in parallel, so the pool is split to keep threads from
/// waiting on one lock.
const POOL_PARTS: usize = 64;
/// A pool part is not swept for unused text before it holds this many values.
const MIN_SWEEP_LEN: usize = 1024;
/// How many values each thread can reuse without taking a lock.
const RECENT_PER_THREAD: usize = 4096;

struct PoolPart {
    texts: HashSet<Arc<str>>,
    /// Length at which text that only the pool still holds is dropped.
    sweep_at: usize,
}

impl PoolPart {
    fn share(&mut self, text: &str) -> Arc<str> {
        if let Some(shared) = self.texts.get(text) {
            return Arc::clone(shared);
        }
        if self.texts.len() >= self.sweep_at {
            self.texts.retain(|text| Arc::strong_count(text) > 1);
            // Doubling keeps the cost of sweeping proportional to insertions.
            self.sweep_at = (self.texts.len() * 2).max(MIN_SWEEP_LEN);
        }
        let shared: Arc<str> = Arc::from(text);
        self.texts.insert(Arc::clone(&shared));
        shared
    }
}

struct Pool {
    hasher: RandomState,
    parts: Vec<Mutex<PoolPart>>,
}

static POOL: LazyLock<Pool> = LazyLock::new(|| Pool {
    hasher: RandomState::new(),
    parts: (0..POOL_PARTS)
        .map(|_| {
            Mutex::new(PoolPart {
                texts: HashSet::new(),
                sweep_at: MIN_SWEEP_LEN,
            })
        })
        .collect(),
});

thread_local! {
    /// Text this thread used last, by hash. A few values, such as entity
    /// labels, make up much of a store, and without this every loading thread
    /// would wait for the lock of the pool part that holds them.
    static RECENT: RefCell<Vec<Option<Arc<str>>>> =
        RefCell::new(vec![None; RECENT_PER_THREAD]);
}

impl Pool {
    fn share(&self, text: &str) -> Arc<str> {
        let hash = self.hasher.hash_one(text) as usize;
        RECENT
            .try_with(|recent| {
                let slot = &mut recent.borrow_mut()[hash / POOL_PARTS % RECENT_PER_THREAD];
                match slot {
                    Some(shared) if **shared == *text => Arc::clone(shared),
                    _ => Arc::clone(slot.insert(self.share_across_threads(hash, text))),
                }
            })
            // The thread is ending and its cache is gone.
            .unwrap_or_else(|_| self.share_across_threads(hash, text))
    }

    fn share_across_threads(&self, hash: usize, text: &str) -> Arc<str> {
        // A panic cannot leave a part half changed, so a poisoned one is fine.
        self.parts[hash % POOL_PARTS]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .share(text)
    }
}

/// Read-only text whose equal values share memory. It reads, compares, hashes
/// and serializes like a `String`.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InternedText(Arc<str>);

impl InternedText {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for InternedText {
    fn from(text: &str) -> Self {
        Self(POOL.share(text))
    }
}

impl From<String> for InternedText {
    fn from(text: String) -> Self {
        Self::from(text.as_str())
    }
}

impl From<&String> for InternedText {
    fn from(text: &String) -> Self {
        Self::from(text.as_str())
    }
}

impl From<InternedText> for String {
    fn from(text: InternedText) -> Self {
        text.0.to_string()
    }
}

impl Default for InternedText {
    fn default() -> Self {
        Self::from("")
    }
}

impl std::ops::Deref for InternedText {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for InternedText {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::borrow::Borrow<str> for InternedText {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for InternedText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&*self.0, f)
    }
}

impl std::fmt::Display for InternedText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&*self.0, f)
    }
}

impl PartialEq<str> for InternedText {
    fn eq(&self, other: &str) -> bool {
        &*self.0 == other
    }
}

impl PartialEq<&str> for InternedText {
    fn eq(&self, other: &&str) -> bool {
        &*self.0 == *other
    }
}

impl PartialEq<String> for InternedText {
    fn eq(&self, other: &String) -> bool {
        &*self.0 == other.as_str()
    }
}

impl Serialize for InternedText {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for InternedText {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TextVisitor;

        impl serde::de::Visitor<'_> for TextVisitor {
            type Value = InternedText;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a string")
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<InternedText, E> {
                Ok(InternedText::from(text))
            }
        }

        deserializer.deserialize_str(TextVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_text_shares_one_copy_however_it_was_made() {
        let first = InternedText::from("interned-shared-word");
        let second = InternedText::from("interned-shared-word".to_string());
        let read: InternedText = serde_json::from_str("\"interned-shared-word\"").unwrap();
        let escaped: InternedText = serde_json::from_str("\"interned\\u002dshared-word\"").unwrap();
        for other in [&second, &read, &escaped] {
            assert!(Arc::ptr_eq(&first.0, &other.0));
        }
        assert_eq!(
            serde_json::to_string(&first).unwrap(),
            "\"interned-shared-word\""
        );
        assert_ne!(first, InternedText::from("another-word"));
    }

    #[test]
    fn text_nobody_uses_is_dropped_from_the_pool() {
        let mut part = PoolPart {
            texts: HashSet::new(),
            sweep_at: MIN_SWEEP_LEN,
        };
        let kept = part.share("kept");
        for i in 0..MIN_SWEEP_LEN * 10 {
            part.share(&format!("unused-{i}"));
        }
        assert!(part.texts.len() <= MIN_SWEEP_LEN, "{}", part.texts.len());
        assert!(Arc::ptr_eq(&kept, &part.share("kept")));
    }
}
