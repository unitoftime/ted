//! The kill ring, kept in step with the system clipboard: every kill is copied out, and text
//! copied in other applications joins the ring before the next yank.

use parking_lot::Mutex;
use std::collections::VecDeque;

/// Where kills are copied out to and other applications' copies are read from. The GUI
/// installs one suited to its display server; without one, arboard is used.
pub trait SystemClipboard: Send {
    fn get_text(&mut self) -> Option<String>;
    fn set_text(&mut self, text: &str);
}

impl SystemClipboard for arboard::Clipboard {
    fn get_text(&mut self) -> Option<String> {
        arboard::Clipboard::get_text(self).ok()
    }

    fn set_text(&mut self, text: &str) {
        let _ = arboard::Clipboard::set_text(self, text);
    }
}

static SYSTEM_CLIPBOARD: Mutex<Option<Box<dyn SystemClipboard>>> = Mutex::new(None);
static LAST_CLIPBOARD_TEXT: Mutex<Option<String>> = Mutex::new(None);

/// Replaces the system clipboard. `None` drops the current one and returns to arboard,
/// opened on next use.
pub fn set_clipboard_backend(backend: Option<Box<dyn SystemClipboard>>) {
    *SYSTEM_CLIPBOARD.lock() = backend;
}

fn with_clipboard<R>(f: impl FnOnce(&mut dyn SystemClipboard) -> R) -> Option<R> {
    let mut lock = SYSTEM_CLIPBOARD.lock();
    if lock.is_none() {
        *lock = arboard::Clipboard::new().ok().map(|cb| Box::new(cb) as Box<dyn SystemClipboard>);
    }
    lock.as_mut().map(|cb| f(cb.as_mut()))
}

pub fn get_system_clipboard() -> Option<String> {
    with_clipboard(|cb| cb.get_text()).flatten()
}

pub fn set_system_clipboard(text: &str) {
    *LAST_CLIPBOARD_TEXT.lock() = Some(text.to_string());
    with_clipboard(|cb| cb.set_text(text));
}

/// How a kill combines with the previous one. Consecutive kills merge into one entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillMode {
    New,
    Append,
    Prepend,
}

pub struct KillRing {
    entries: VecDeque<String>,
    max_entries: usize,
}

impl Default for KillRing {
    fn default() -> Self {
        Self::new(64)
    }
}

impl KillRing {
    pub fn new(max_entries: usize) -> Self {
        Self { entries: VecDeque::new(), max_entries: max_entries.max(1) }
    }

    pub fn push(&mut self, text: String, mode: KillMode) {
        if text.is_empty() {
            return;
        }
        if let (Some(front), KillMode::Append | KillMode::Prepend) = (self.entries.front_mut(), mode) {
            if mode == KillMode::Append {
                front.push_str(&text);
            } else {
                front.insert_str(0, &text);
            }
            set_system_clipboard(front);
            return;
        }
        if self.entries.len() >= self.max_entries {
            self.entries.pop_back();
        }
        set_system_clipboard(&text);
        self.entries.push_front(text);
    }

    /// Pulls in text copied from other applications since our last kill.
    pub fn sync_from_system_clipboard(&mut self) {
        let Some(text) = get_system_clipboard().filter(|t| !t.is_empty()) else {
            return;
        };
        let mut last = LAST_CLIPBOARD_TEXT.lock();
        if last.as_deref() == Some(text.as_str()) {
            return;
        }
        *last = Some(text.clone());
        if self.entries.front() != Some(&text) {
            if self.entries.len() >= self.max_entries {
                self.entries.pop_back();
            }
            self.entries.push_front(text);
        }
    }

    pub fn current(&self) -> Option<&str> {
        self.entries.front().map(|s| s.as_str())
    }

    pub fn peek(&self, index: usize) -> Option<&str> {
        self.entries.get(index).map(|s| s.as_str())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Serializes tests that touch the process-wide system clipboard.
pub static TEST_CLIPBOARD_LOCK: Mutex<()> = Mutex::new(());
