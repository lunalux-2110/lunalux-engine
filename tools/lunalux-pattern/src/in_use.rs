//! A pattern keeps to its own group (P-08).
//!
//! MV-28 found two streams mixed on one group: `lunalux-pattern` with no
//! `--dest` sent to the first send group, where Settings' "Pattern 1" was
//! already sending on the same machine. Every receiver of either counted
//! millions of damaged frames, and nothing said why.
//!
//! So before it picks a default, a pattern asks this machine's engine what
//! its senders send to — `GET /api/v1/engine`, the documented automation
//! API (`interfaces/engine-api.md`), on loopback, where it needs no token.
//! Every sender on this machine's node is listed there: Settings' rows,
//! OBS outputs, a wall's re-send, another pattern started from a terminal.
//!
//! - **No `--dest`:** the first group of the send range that none of them
//!   names, said in one line when that is not the first group.
//! - **A `--dest` one of them names:** sent to as asked, with one warning
//!   line naming the other sender. Never refused — the operator may mean
//!   it.
//!
//! A sender switched off still names its group: a controller can switch it
//! on at any moment, so its group is kept clear too. With no engine
//! answering, nothing is known and nothing is said: the first group, as
//! before.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::time::Duration;

use lunalux_config::MulticastRange;
use serde_json::Value;

/// How long the engine has to answer. Loopback, and a document it builds
/// from memory: no answer in this long is no engine worth waiting for, and
/// a pattern's start should not wait on one.
const PATIENCE: Duration = Duration::from_millis(500);

/// One of this machine's senders, as its engine lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sender {
    /// What a person calls it.
    pub name: String,
    /// Where it sends.
    pub destination: SocketAddrV4,
    /// Whether it is sending now. `None` when the engine could not say,
    /// which is read as sending.
    pub sending: Option<bool>,
}

impl Sender {
    fn is_sending(&self) -> bool {
        self.sending != Some(false)
    }
}

/// This machine's senders, or `None` when no engine answered on `port`.
pub fn ask(port: u16) -> Option<Vec<Sender>> {
    get(port, "/api/v1/engine").map(|engine| senders(&engine))
}

/// The senders out of an engine document. One with no destination it can
/// read (a sender with nothing plugged in) is left out.
pub fn senders(engine: &Value) -> Vec<Sender> {
    engine["senders"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|sender| {
            Some(Sender {
                name: sender["name"].as_str().unwrap_or("a sender").to_string(),
                destination: sender["destination"].as_str()?.parse().ok()?,
                sending: sender["sending"].as_bool(),
            })
        })
        .collect()
}

/// Where a pattern given no `--dest` sends, and the line that says why
/// when it is not the range's first group.
///
/// `twin` is a run whose compressed twin takes the next group
/// (`compressed::default_destination`), so that group must be clear too.
pub fn choose(
    range: &MulticastRange,
    senders: &[Sender],
    twin: bool,
) -> (SocketAddrV4, Option<String>) {
    let taken = |group: Ipv4Addr| senders.iter().any(|s| *s.destination.ip() == group);
    let free = |index: u32| {
        let Some(group) = range.nth(index) else {
            return false;
        };
        let next = Ipv4Addr::from(u32::from(group).wrapping_add(1));
        !taken(group) && !(twin && taken(next))
    };
    let Some(index) = (0..range.group_count).find(|&index| free(index)) else {
        let first = range.first();
        let line = format!(
            "pattern: every group in {} is in use here — sending to {first} beside {} as \
             well. The streams will mix: give --dest to choose.",
            range.describe(),
            names(senders, *first.ip()),
        );
        return (first, Some(line));
    };
    let chosen = range.socket(index).unwrap_or_else(|| range.first());
    if index == 0 {
        return (chosen, None);
    }
    let passed: Vec<String> = (0..index)
        .filter_map(|i| range.nth(i))
        .filter(|&group| taken(group))
        .map(|group| format!("{group} ({})", names(senders, group)))
        .collect();
    // Never empty: a group is passed over only when it, or the twin's
    // group just after it — itself one of those passed over — is in use.
    let line = format!(
        "pattern: sending to {chosen} — in use here: {}",
        passed.join(", ")
    );
    (chosen, Some(line))
}

/// The one warning line for a `--dest` another sender on this machine
/// already sends to, or `None` when none does.
pub fn sharing(dest: SocketAddrV4, senders: &[Sender]) -> Option<String> {
    let group = *dest.ip();
    let here: Vec<&Sender> = senders
        .iter()
        .filter(|s| *s.destination.ip() == group)
        .collect();
    if here.is_empty() {
        return None;
    }
    let names = names(senders, group);
    Some(if here.iter().any(|s| s.is_sending()) {
        format!(
            "pattern: WARNING — {names} already sends to {group} from this machine. Sending \
             there as asked; the streams will mix."
        )
    } else {
        format!(
            "pattern: WARNING — {names} is set to send to {group} from this machine (off now). \
             Sending there as asked; if it starts, the streams will mix."
        )
    })
}

/// The names of the senders on `group`, each once.
fn names(senders: &[Sender], group: Ipv4Addr) -> String {
    let mut names: Vec<&str> = Vec::new();
    for sender in senders.iter().filter(|s| *s.destination.ip() == group) {
        if !names.contains(&sender.name.as_str()) {
            names.push(&sender.name);
        }
    }
    names.join(", ")
}

/// A `GET` to `127.0.0.1:port`, and the JSON that came back with a 2xx —
/// or `None`. Hand-rolled for the reason viewer-dev's `report::request`
/// is: one request shape, to a server in this project, on loopback.
fn get(port: u16, path: &str) -> Option<Value> {
    let address = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&address, PATIENCE).ok()?;
    stream.set_read_timeout(Some(PATIENCE)).ok()?;
    stream.set_write_timeout(Some(PATIENCE)).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).ok()?;
    let (head, body) = reply.split_once("\r\n\r\n")?;
    if !head.starts_with("HTTP/1.1 2") {
        return None;
    }
    serde_json::from_str(body).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn range() -> MulticastRange {
        MulticastRange {
            first_group: "239.21.10.1".parse().unwrap(),
            group_count: 4,
            port: 5004,
        }
    }

    fn sender(name: &str, destination: &str, sending: Option<bool>) -> Sender {
        Sender {
            name: name.into(),
            destination: destination.parse().unwrap(),
            sending,
        }
    }

    /// The engine document's shape (`network.rs` `senders_json`), with the
    /// cases it really carries: an audio leg on the same group, a sender
    /// that has not said where it sends, one that could not say whether.
    #[test]
    fn the_senders_are_read_off_the_engine_document() {
        let engine = json!({
            "label": "prawnstar",
            "senders": [
                { "id": "a", "name": "Pattern 1", "essence": "video",
                  "destination": "239.21.10.1:5004", "sending": true },
                { "id": "b", "name": "Pattern 1/Audio", "essence": "audio",
                  "destination": "239.21.10.1:5006", "sending": true },
                { "id": "c", "name": "PGM", "essence": "video",
                  "destination": null, "sending": false },
                { "id": "d", "name": "Pattern 2", "essence": "video",
                  "destination": "239.21.10.2:5004", "sending": null },
            ]
        });
        assert_eq!(
            senders(&engine),
            vec![
                sender("Pattern 1", "239.21.10.1:5004", Some(true)),
                sender("Pattern 1/Audio", "239.21.10.1:5006", Some(true)),
                sender("Pattern 2", "239.21.10.2:5004", None),
            ]
        );
        assert!(senders(&json!({})).is_empty());
    }

    /// Nothing here sends: the first group, and nothing to say — exactly
    /// what a pattern did before P-08.
    #[test]
    fn with_nothing_in_use_the_first_group_is_chosen_quietly() {
        assert_eq!(choose(&range(), &[], false), (range().first(), None));
        let elsewhere = [sender("Unicast", "10.0.0.5:5004", Some(true))];
        assert_eq!(choose(&range(), &elsewhere, false), (range().first(), None));
    }

    /// MV-28's case: Settings' Pattern 1 on the first group. The pattern
    /// takes the next, and says which and why.
    #[test]
    fn a_group_in_use_here_is_skipped_and_the_choice_is_said() {
        let here = [
            sender("Pattern 1", "239.21.10.1:5004", Some(true)),
            sender("Pattern 1/Audio", "239.21.10.1:5006", Some(true)),
        ];
        let (dest, line) = choose(&range(), &here, false);
        assert_eq!(dest, "239.21.10.2:5004".parse().unwrap());
        let line = line.expect("a skip is said");
        assert!(line.contains("239.21.10.2:5004"), "{line}");
        assert!(
            line.contains("239.21.10.1 (Pattern 1, Pattern 1/Audio)"),
            "{line}"
        );
    }

    /// A sender switched off keeps its group: a controller may switch it
    /// on, and then the two would mix.
    #[test]
    fn a_sender_switched_off_still_keeps_its_group() {
        let here = [
            sender("Pattern 1", "239.21.10.1:5004", Some(true)),
            sender("Pattern 2", "239.21.10.2:5004", Some(false)),
        ];
        let (dest, line) = choose(&range(), &here, false);
        assert_eq!(dest, "239.21.10.3:5004".parse().unwrap());
        assert!(line.unwrap().contains("239.21.10.2 (Pattern 2)"));
    }

    /// `--codec`'s twin goes to the next group, so that one must be clear
    /// as well.
    #[test]
    fn a_compressed_twin_needs_the_next_group_clear_too() {
        let here = [sender("Pattern 3", "239.21.10.2:5004", Some(true))];
        assert_eq!(choose(&range(), &here, false).0, range().first());
        let (dest, line) = choose(&range(), &here, true);
        assert_eq!(dest, "239.21.10.3:5004".parse().unwrap());
        assert!(line.unwrap().contains("239.21.10.2 (Pattern 3)"));
    }

    /// Every group taken: never refused — the first, with the warning a
    /// `--dest` there would get, and how to choose instead.
    #[test]
    fn a_full_range_still_sends_and_says_so() {
        let here: Vec<Sender> = (1..=4)
            .map(|n| {
                sender(
                    &format!("Pattern {n}"),
                    &format!("239.21.10.{n}:5004"),
                    Some(true),
                )
            })
            .collect();
        let (dest, line) = choose(&range(), &here, false);
        assert_eq!(dest, range().first());
        let line = line.unwrap();
        assert!(
            line.contains("Pattern 1") && line.contains("--dest"),
            "{line}"
        );
    }

    /// A `--dest` another sender here uses is sent to as asked, with one
    /// line naming that sender — and none when no sender uses it.
    #[test]
    fn a_dest_in_use_is_warned_about_by_name() {
        let here = [
            sender("Pattern 1", "239.21.10.1:5004", Some(true)),
            sender("Pattern 2", "239.21.10.2:5004", Some(false)),
        ];
        let line = sharing("239.21.10.1:5004".parse().unwrap(), &here).unwrap();
        assert!(
            line.contains("Pattern 1 already sends to 239.21.10.1"),
            "{line}"
        );
        assert!(!line.contains('\n'));
        // Another port on the same group is the same group to a receiver.
        assert!(sharing("239.21.10.1:6000".parse().unwrap(), &here).is_some());
        let off = sharing("239.21.10.2:5004".parse().unwrap(), &here).unwrap();
        assert!(
            off.contains("Pattern 2") && off.contains("off now"),
            "{off}"
        );
        assert_eq!(sharing("239.21.10.3:5004".parse().unwrap(), &here), None);
    }
}
