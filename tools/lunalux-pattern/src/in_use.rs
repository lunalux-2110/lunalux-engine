//! A pattern keeps to a group of its own (P-08, N-29).
//!
//! MV-28 found two streams mixed on one group: `lunalux-pattern` with no
//! `--dest` sent to the first send group, where Settings' "Pattern 1" was
//! already sending on the same machine. P-08 made it ask this machine's
//! engine what *its* senders used. The owner, bench day 3, of the group it
//! then chose: *"I have no way to know if the group its chosen is even
//! valid or used by anything else."*
//!
//! So since N-29 (ADR 0037) a pattern asks the same question every new
//! sender's group gets asked, through the machine's node service on
//! loopback ([`lunalux_node_service::groups`]): the engine answers from the
//! whole network — every LunaLux node's senders, every other IS-04
//! device's (the converters), and the groups the site reserved.
//!
//! - **No `--dest`:** the first free group of the site's pool, and one line
//!   saying it was checked.
//! - **A `--dest` someone has:** sent to as asked, with one warning line
//!   naming who. Never refused — the operator typed it and may mean it
//!   (P-08's ruling, kept).
//!
//! With no engine answering, nothing could be checked, and the line says
//! so: the pool's first group, as before P-08.

use std::net::{Ipv4Addr, SocketAddrV4};

use lunalux_config::MulticastRange;
use lunalux_node_service::groups;

/// How many free groups to ask for when the compressed twin needs the one
/// after its own clear too: enough to find a free pair past a few taken
/// ones.
const PAIRS_TO_LOOK_AT: usize = 16;

/// Where a pattern given no `--dest` sends, and the line that says why.
///
/// `twin` is a run whose compressed twin takes the next group
/// (`compressed::default_destination`), so that group must be free too.
/// `asking` is what this pattern will be called on the node.
pub fn choose(
    port: u16,
    pool: &MulticastRange,
    asking: &str,
    twin: bool,
) -> (SocketAddrV4, String) {
    let count = if twin { PAIRS_TO_LOOK_AT } else { 1 };
    match groups::suggest(port, asking, count).map(|offered| pick(&offered.groups, twin)) {
        Ok(Some(group)) => (
            group,
            format!("pattern: sending to {group} — free on this network."),
        ),
        Ok(None) => (
            pool.first(),
            format!(
                "pattern: no free pair of groups for the stream and its twin; sending to {}.\n\
                 Give --dest to choose.",
                pool.first()
            ),
        ),
        Err(why) => (
            pool.first(),
            format!("pattern: sending to {} — {why}", pool.first()),
        ),
    }
}

/// The first of `free` — or, for a run with a twin, the first whose next
/// group is free as well.
fn pick(free: &[SocketAddrV4], twin: bool) -> Option<SocketAddrV4> {
    if !twin {
        return free.first().copied();
    }
    free.iter().copied().find(|group| {
        let next = Ipv4Addr::from(u32::from(*group.ip()).wrapping_add(1));
        free.iter().any(|other| *other.ip() == next)
    })
}

/// The one warning line for a `--dest` someone on the network already
/// has, or `None` when nobody does — or when no engine answered, which is
/// what a pattern on a machine without LunaLux running has always done.
pub fn sharing(port: u16, dest: SocketAddrV4, asking: &str) -> Option<String> {
    let check = groups::check(port, dest, asking).ok()?;
    (!check.is_free()).then(|| warning(&check.sentence()))
}

fn warning(sentence: &str) -> String {
    format!("pattern: WARNING — {sentence} Sending there as asked; the streams will mix.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(text: &str) -> SocketAddrV4 {
        text.parse().unwrap()
    }

    #[test]
    fn the_first_free_group_and_for_a_twin_the_first_free_pair() {
        let free = [
            group("239.21.10.2:5004"),
            group("239.21.10.4:5004"),
            group("239.21.10.5:5004"),
        ];
        assert_eq!(pick(&free, false), Some(free[0]));
        assert_eq!(pick(&free, true), Some(free[1]));
        assert_eq!(pick(&free[..2], true), None);
        assert_eq!(pick(&[], false), None);
    }

    #[test]
    fn a_dest_someone_has_is_one_line_naming_them() {
        let line = warning("239.21.10.1 is in use by the-brain · Pattern 1.");
        assert!(line.starts_with("pattern: WARNING — 239.21.10.1 is in use by the-brain"));
        assert!(!line.contains('\n'));
    }

    /// No engine on this machine: nothing to check, and said.
    #[test]
    fn with_no_engine_the_pools_first_group_and_it_says_so() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let pool = MulticastRange::default();
        let (dest, line) = choose(closed, &pool, "x", false);
        assert_eq!(dest, pool.first());
        assert!(line.contains("not running"), "{line}");
        assert_eq!(
            sharing(closed, dest, "x"),
            None,
            "nothing known, nothing warned"
        );
    }
}
