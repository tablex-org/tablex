//! Type-ahead in the connection tree: the characters typed while the tree has focus make a prefix, and
//! the selection jumps to the next visible row whose label starts with it. The prefix starts over after
//! a pause of [`RESET_AFTER`]; Backspace edits it.

use std::time::{Duration, Instant};

/// How long a pause ends a prefix.
pub(super) const RESET_AFTER: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct TypeAhead {
    prefix: String,
    last: Option<Instant>,
}

impl TypeAhead {
    fn expire(&mut self, now: Instant) {
        if self.last.is_none_or(|last| now.saturating_duration_since(last) >= RESET_AFTER) {
            self.prefix.clear();
        }
    }

    /// Whether a prefix is being typed now (a space then goes on it, and is not a key of its own).
    pub(super) fn in_progress(&self, now: Instant) -> bool {
        !self.prefix.is_empty() && self.last.is_some_and(|last| now.saturating_duration_since(last) < RESET_AFTER)
    }

    /// Adds `typed` to the prefix (a new one after a pause) and returns it; blank text never starts one.
    pub(super) fn push(&mut self, typed: &str, now: Instant) -> &str {
        self.expire(now);
        if self.prefix.is_empty() && typed.trim().is_empty() {
            return &self.prefix;
        }
        self.prefix.push_str(typed);
        self.last = Some(now);
        &self.prefix
    }

    /// Takes the last character off the prefix; `None` when there is no prefix being typed.
    pub(super) fn backspace(&mut self, now: Instant) -> Option<&str> {
        self.expire(now);
        self.prefix.pop()?;
        self.last = Some(now);
        Some(&self.prefix)
    }
}

/// Whether `label` starts with `prefix`, whatever the case and the diacritics ("d" and "đ" find "Đơn hàng"):
/// the command palette's one-char-for-one-char folding, so nothing is allocated.
pub(super) fn starts_with_ignore_case(label: &str, prefix: &str) -> bool {
    let mut label = label.chars().map(super::command_palette::fold_char);
    prefix.chars().map(super::command_palette::fold_char).all(|wanted| label.next() == Some(wanted))
}
