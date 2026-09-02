//! A short, fixed-capacity, `Copy` string.
//!
//! Every tick record carries the label of the thing it is about — an SDP
//! session name, a viewer slot, a sender's destination — and a tick record
//! is put on the queue by a thread the no-allocation rule covers. Cloning
//! a `String` there would allocate once a second on a media-adjacent
//! thread, which is exactly the cost L-01 says logging may not add.
//!
//! So a name is copied into 64 bytes of inline storage instead. That is
//! long enough for every label this project produces (an SDP `s=` line, a
//! slot name, `en5`), and a longer one is truncated on a character
//! boundary with an ellipsis rather than refused or silently cut mid-UTF-8
//! — a log record with a shortened label is still a useful record, and a
//! panic in a diagnostics path would be worse than anything it reports.

use std::fmt;

/// How much text a [`Name`] holds. Bytes, not characters.
pub const NAME_BYTES: usize = 64;

/// A label attached to a record: `Copy`, inline, never allocates.
#[derive(Clone, Copy)]
pub struct Name {
    bytes: [u8; NAME_BYTES],
    len: u8,
}

impl Name {
    /// The empty name — a record about nothing in particular.
    pub const EMPTY: Name = Name {
        bytes: [0; NAME_BYTES],
        len: 0,
    };

    /// Copies as much of `s` as fits, truncating on a character boundary
    /// and marking a truncation with `…` so a reader is never shown a
    /// shortened label that looks complete.
    pub fn new(s: &str) -> Name {
        let mut name = Name::EMPTY;
        if s.len() <= NAME_BYTES {
            name.bytes[..s.len()].copy_from_slice(s.as_bytes());
            name.len = s.len() as u8;
            return name;
        }
        // Three bytes of the budget go to the ellipsis, so find the last
        // character boundary at or before that.
        const ELLIPSIS: &[u8] = "…".as_bytes();
        let mut cut = NAME_BYTES - ELLIPSIS.len();
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        name.bytes[..cut].copy_from_slice(&s.as_bytes()[..cut]);
        name.bytes[cut..cut + ELLIPSIS.len()].copy_from_slice(ELLIPSIS);
        name.len = (cut + ELLIPSIS.len()) as u8;
        name
    }

    pub fn as_str(&self) -> &str {
        // The only writer is `new`, which copies whole characters out of a
        // `&str` and appends a whole `…`, so the bytes are always valid
        // UTF-8. `from_utf8` rather than the unchecked form anyway: this
        // is not a hot path, and a diagnostics crate has no business
        // holding an unsafe invariant it does not need.
        std::str::from_utf8(&self.bytes[..self.len as usize]).unwrap_or("")
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl From<&str> for Name {
    fn from(s: &str) -> Name {
        Name::new(s)
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Default for Name {
    fn default() -> Name {
        Name::EMPTY
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_name_round_trips_exactly() {
        assert_eq!(Name::new("SDI 1").as_str(), "SDI 1");
        assert_eq!(Name::new("").as_str(), "");
        assert!(Name::EMPTY.is_empty());
    }

    #[test]
    fn a_name_of_exactly_the_capacity_is_not_truncated() {
        let s = "x".repeat(NAME_BYTES);
        assert_eq!(Name::new(&s).as_str(), s);
    }

    #[test]
    fn a_longer_name_is_truncated_and_says_so() {
        let s = "x".repeat(NAME_BYTES + 20);
        let name = Name::new(&s);
        assert!(
            name.as_str().ends_with('…'),
            "{name} does not say it was cut"
        );
        assert!(name.as_str().len() <= NAME_BYTES);
    }

    #[test]
    fn truncation_never_splits_a_character() {
        // Every character is three bytes, so the cut cannot land on a
        // boundary by luck — this is the case that would produce invalid
        // UTF-8 if the boundary search were missing.
        let s = "あ".repeat(40);
        let name = Name::new(&s);
        assert!(name.as_str().len() <= NAME_BYTES);
        assert!(name.as_str().ends_with('…'));
        // `as_str` returning something non-empty is the proof the bytes
        // decoded: an invalid sequence would have fallen back to "".
        assert!(name.as_str().starts_with('あ'));
    }

    #[test]
    fn a_name_is_copy_and_therefore_costs_no_allocation_to_move() {
        fn takes_by_value(_: Name) {}
        let name = Name::new("SDI 1");
        takes_by_value(name);
        // Still usable: it was copied, not moved out.
        assert_eq!(name.as_str(), "SDI 1");
    }
}
