//! The size of the editor's window, saved with the plugin's state.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nice_plug::params::persist::PersistentField;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A `(width, height)` in logical points.
type Points = (u32, u32);

/// The window's size, the size asked for, and whether the window is open. Only the size is saved.
#[derive(Debug, Serialize, Deserialize)]
pub struct EditorState {
    size: Size,
    #[serde(skip)]
    requested: std::sync::Mutex<Option<Points>>,
    #[serde(skip)]
    open: AtomicBool,
}

/// Both halves in one word, so that they always belong together.
#[derive(Debug)]
struct Size(std::sync::atomic::AtomicU64);

impl Size {
    fn new((width, height): Points) -> Self {
        Self(((u64::from(width) << 32) | u64::from(height)).into())
    }

    #[allow(clippy::cast_possible_truncation, reason = "each half is 32 bits")]
    fn get(&self) -> Points {
        let size = self.0.load(Ordering::Relaxed);
        ((size >> 32) as u32, size as u32)
    }

    fn set(&self, size: Points) {
        self.0.store(Self::new(size).0.into_inner(), Ordering::Relaxed);
    }
}

impl Serialize for Size {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.get().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Size {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Points::deserialize(deserializer).map(Self::new)
    }
}

impl PersistentField<'_, EditorState> for Arc<EditorState> {
    fn set(&self, new_value: EditorState) {
        self.set_size(new_value.size());
    }

    fn map<F: Fn(&EditorState) -> R, R>(&self, f: F) -> R {
        f(self)
    }
}

impl EditorState {
    #[must_use]
    pub fn from_size(width: u32, height: u32) -> Arc<Self> {
        Arc::new(Self { size: Size::new((width, height)), requested: None.into(), open: false.into() })
    }

    /// The window's size in logical points: the size it opens at while it is closed.
    #[must_use]
    pub fn size(&self) -> Points {
        self.size.get()
    }

    pub(crate) fn set_size(&self, size: Points) {
        self.size.set(size);
    }

    /// Ask for a window of this size. [`size`](Self::size) follows once the host agrees.
    pub fn set_requested_size(&self, size: Points) {
        if let Ok(mut requested) = self.requested.lock() {
            *requested = Some(size);
        }
    }

    /// The size asked for since the last call.
    pub(crate) fn take_requested_size(&self) -> Option<Points> {
        self.requested.lock().ok()?.take()
    }

    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    pub(crate) fn set_open(&self, open: bool) {
        self.open.store(open, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text that every version so far has saved.
    #[test]
    fn a_size_is_saved_as_before() {
        let state = EditorState::from_size(800, 600);
        state.set_requested_size((1, 2));
        state.set_open(true);
        let text = state.map(|state| serde_json::to_string(state).expect("it is saved"));
        assert_eq!(text, r#"{"size":[800,600]}"#);

        let other = EditorState::from_size(1, 1);
        other.set(serde_json::from_str(r#"{"size":[1280,960]}"#).expect("it is read"));
        assert_eq!(other.size(), (1280, 960));
        assert!(!other.is_open());
    }

    #[test]
    fn a_requested_size_is_taken_once() {
        let state = EditorState::from_size(800, 600);
        state.set_requested_size((400, 300));
        assert_eq!(state.size(), (800, 600));
        assert_eq!(state.take_requested_size(), Some((400, 300)));
        assert_eq!(state.take_requested_size(), None);
    }
}
