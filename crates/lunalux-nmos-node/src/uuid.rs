//! The UUIDs every NMOS resource is named by.
//!
//! # Why this is hand-rolled rather than a crate
//!
//! Everything this crate needs of a UUID is: generate a version 4 one from
//! the operating system's randomness, print it in the canonical hyphenated
//! form, and read one back from the state file it was written to. IS-04's
//! own schema pins the shape — `^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-
//! [89ab][0-9a-f]{3}-[0-9a-f]{12}$` — so there is no format question to get
//! wrong and no parsing of anyone else's dialect involved. That is
//! `conventions.md`'s "when in doubt, build our own" case, and it keeps a
//! library crate that shipping products inherit at three dependencies.

use std::fmt;

/// A UUID, stored as its 16 bytes.
///
/// Only version 4 (random) UUIDs are minted here. Identity is *persisted*
/// rather than derived (ADR 0018), so there is nothing a name-based version
/// 5 UUID would buy: the state file is what makes a resource keep its id,
/// and a derived id would additionally mean two machines that happen to
/// share a hostname collide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Uuid([u8; 16]);

impl Uuid {
    /// A fresh random UUID.
    ///
    /// Randomness comes from `/dev/urandom`, which is the kernel CSPRNG on
    /// both platforms this project targets and needs no dependency to
    /// reach. If it cannot be read — a sandbox with no `/dev`, a process
    /// out of file descriptors — the fallback below is used rather than
    /// failing: a node that cannot name itself cannot start at all, and a
    /// weaker id in that corner is better than no node. The fallback is
    /// *not* cryptographic, and does not need to be: these ids are
    /// identifiers on a local network, not secrets.
    pub fn new_v4() -> Self {
        let bytes = os_random().unwrap_or_else(fallback_random);
        Self::from_random(bytes)
    }

    /// Stamps the version (4) and variant (RFC 4122) bits into 16 random
    /// bytes. Split out so a test can check the shape without depending on
    /// what the machine's randomness happened to produce.
    fn from_random(mut bytes: [u8; 16]) -> Self {
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Self(bytes)
    }

    /// Reads the canonical hyphenated form, e.g.
    /// `"6ba7b810-9dad-41d1-80b4-00c04fd430c8"`. `None` for anything that
    /// is not exactly that: the state file is hand-editable, so a mangled
    /// line has to be a refusal rather than a half-read id.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.len() != 36 {
            return None;
        }
        let hyphens = [8, 13, 18, 23];
        let mut bytes = [0u8; 16];
        let mut index = 0;
        let mut high: Option<u8> = None;
        for (position, character) in text.chars().enumerate() {
            if hyphens.contains(&position) {
                if character != '-' {
                    return None;
                }
                continue;
            }
            let nibble = character.to_digit(16)? as u8;
            match high.take() {
                None => high = Some(nibble),
                Some(first) => {
                    bytes[index] = (first << 4) | nibble;
                    index += 1;
                }
            }
        }
        (index == 16).then_some(Self(bytes))
    }
}

impl fmt::Display for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if matches!(index, 4 | 6 | 8 | 10) {
                f.write_str("-")?;
            }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// 16 bytes from the kernel's random device.
fn os_random() -> Option<[u8; 16]> {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    let mut file = std::fs::File::open("/dev/urandom").ok()?;
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

/// Randomness of last resort: SplitMix64 over the clock, the process id, a
/// stack address (which ASLR varies per process) and a call counter.
///
/// The counter is not decoration. Everything else in the mix is constant
/// across two calls made in the same clock tick — and minting the node's id
/// and its device's id back to back is exactly that — so without it this
/// function can and does return the same bytes twice, which would give two
/// resources the same UUID. Documented as weak where it is used; see
/// [`Uuid::new_v4`].
fn fallback_random() -> [u8; 16] {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CALLS: AtomicU64 = AtomicU64::new(0);

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let local = 0u8;
    let mut state = nanos
        ^ u64::from(std::process::id()).rotate_left(32)
        ^ (&local as *const u8 as u64)
        ^ CALLS
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let mut bytes = [0u8; 16];
    for chunk in bytes.chunks_mut(8) {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        chunk.copy_from_slice(&z.to_le_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// IS-04's own pattern for every resource id, checked here so the
    /// generator cannot drift away from what a registry will accept.
    fn matches_is04_pattern(text: &str) -> bool {
        let groups: Vec<&str> = text.split('-').collect();
        if groups.len() != 5 {
            return false;
        }
        let lengths = [8, 4, 4, 4, 12];
        if groups
            .iter()
            .zip(lengths)
            .any(|(group, want)| group.len() != want)
        {
            return false;
        }
        if !text
            .chars()
            .all(|c| c == '-' || c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return false;
        }
        let version = groups[2].chars().next().unwrap();
        let variant = groups[3].chars().next().unwrap();
        ('1'..='5').contains(&version) && "89ab".contains(variant)
    }

    #[test]
    fn a_generated_uuid_has_the_shape_is04_requires() {
        for _ in 0..64 {
            let text = Uuid::new_v4().to_string();
            assert!(matches_is04_pattern(&text), "{text}");
        }
    }

    #[test]
    fn version_and_variant_bits_are_stamped_over_whatever_randomness_gave() {
        // All-zero and all-one randomness are the two inputs that would
        // slip through an implementation that only masked one of the two.
        for raw in [[0x00u8; 16], [0xffu8; 16]] {
            let text = Uuid::from_random(raw).to_string();
            assert!(matches_is04_pattern(&text), "{text}");
        }
    }

    #[test]
    fn a_uuid_round_trips_through_its_text() {
        let uuid = Uuid::new_v4();
        assert_eq!(Uuid::parse(&uuid.to_string()), Some(uuid));
        assert_eq!(
            Uuid::parse("  6ba7b810-9dad-41d1-80b4-00c04fd430c8  ")
                .unwrap()
                .to_string(),
            "6ba7b810-9dad-41d1-80b4-00c04fd430c8"
        );
    }

    #[test]
    fn text_that_is_not_a_uuid_is_refused_rather_than_half_read() {
        for bad in [
            "",
            "6ba7b810-9dad-41d1-80b4-00c04fd430c", // too short
            "6ba7b810-9dad-41d1-80b4-00c04fd430c88", // too long
            "6ba7b810x9dad-41d1-80b4-00c04fd430c8", // hyphen in the wrong place
            "6ba7b810-9dad-41d1-80b4-00c04fd430cg", // not hex
            "not-a-uuid-at-all-really-truly-nope!",
        ] {
            assert_eq!(Uuid::parse(bad), None, "{bad:?} was accepted");
        }
    }

    /// Two resources minted back to back must not end up being the same
    /// resource. This failed before the call counter went into the mix:
    /// every other ingredient is identical within a clock tick.
    #[test]
    fn the_fallback_generator_never_hands_out_the_same_bytes_twice() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            let id = Uuid::from_random(fallback_random());
            assert!(matches_is04_pattern(&id.to_string()), "{id}");
            assert!(seen.insert(id), "the fallback repeated itself: {id}");
        }
    }
}
