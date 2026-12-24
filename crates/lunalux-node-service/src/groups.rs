//! A sender's group, suggested and checked by the machine (ADR 0037, N-29).
//!
//! A multicast group belongs to a sender and is chosen when the sender is
//! created. The engine suggests the first free group of the site's pool;
//! the operator may type any multicast group instead; and before it is
//! taken the engine checks every sender on the network — its own, every
//! LunaLux node's, and **every other IS-04 device's** (the converters have
//! groups of their own we did not choose) — plus the groups the site keeps
//! for senders that do not advertise (`[send] reserved`).
//!
//! The host (Bench) holds the network view, so the answers are its: it
//! hands the service a [`GroupOracle`] and the two routes ask it. An app —
//! the OBS output through `lunalux-ffi`, a wall, `lunalux-pattern` from a
//! terminal — asks with [`suggest`] and [`check`], on loopback, with no
//! lease: a question about the network is not a resource it owns.
//!
//! **A group is one source, whatever ports it carries.** A sender's sound
//! and its compressed twin take the next ports on its own group (ADR 0037
//! §3), so a group is in use when any port of it is, and a sender is never
//! in its own way: `for` names the asking sender, and it and its own
//! `/Audio` are not counted.
//!
//! In use is a refusal the operator may override ("use it anyway"): two
//! senders on one group is a legal, deliberate thing. It is never silent.

use std::net::SocketAddrV4;
use std::time::Duration;

use serde_json::{json, Value};

use crate::wire;

/// How long an app waits for the answer. Loopback, and the host answers
/// from what it already holds.
const PATIENCE: Duration = Duration::from_secs(2);

/// What the network says about one group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupCheck {
    /// The group asked about, with its port.
    pub group: SocketAddrV4,
    /// Every other sender using any port of this group, by the name the
    /// network gives it: `studio-mac · Pattern 1`, `BMD Unit A · SDI 1`.
    pub in_use_by: Vec<String>,
    /// The reserved span it falls in, as the settings spell it, when it
    /// does.
    pub reserved: Option<String>,
    /// Why the network could not be asked yet, when it could not — an
    /// engine that has only just started and has not found the rest of
    /// the network. Not free: a check that has not looked must not read
    /// as one that looked and found nothing (N-29's first network run put
    /// a stream on the-brain's group that way).
    pub unchecked: Option<String>,
}

impl GroupCheck {
    /// Nothing else has it, the site has not kept it, and the network
    /// was read.
    pub fn is_free(&self) -> bool {
        self.in_use_by.is_empty() && self.reserved.is_none() && self.unchecked.is_none()
    }

    /// One short line for a person: who has it, or that it is free.
    pub fn sentence(&self) -> String {
        let group = self.group.ip();
        match (self.in_use_by.as_slice(), &self.reserved) {
            ([], None) => match &self.unchecked {
                Some(why) => format!("{group} was not checked: {why}"),
                None => format!("{group} is free."),
            },
            ([], Some(span)) => format!("{group} is reserved in Settings ({span})."),
            ([one], _) => format!("{group} is in use by {one}."),
            ([first, rest @ ..], _) => {
                format!("{group} is in use by {first} and {} more.", rest.len())
            }
        }
    }
}

/// The groups suggested for a new sender.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSuggestion {
    /// Free groups of the pool, lowest first, each with the pool's port.
    pub groups: Vec<SocketAddrV4>,
    /// The pool they came from: `239.21.10.1–239.21.10.254 port 5004`.
    pub pool: String,
}

/// The host's answers, handed to [`crate::Service::answer_groups`].
pub trait GroupOracle: Send + Sync {
    /// `count` free groups for the sender named `for_sender`, or why there
    /// are none (the pool is used up).
    fn suggest(&self, for_sender: &str, count: usize) -> Result<GroupSuggestion, String>;
    /// What the network says about `group` for the sender named
    /// `for_sender`.
    fn check(&self, group: SocketAddrV4, for_sender: &str) -> GroupCheck;
}

/// The check as it crosses the wire.
pub fn check_json(check: &GroupCheck) -> Value {
    json!({
        "group": check.group.to_string(),
        "free": check.is_free(),
        "in_use_by": check.in_use_by,
        "reserved": check.reserved,
        "unchecked": check.unchecked,
        "sentence": check.sentence(),
    })
}

/// [`check_json`] read back.
pub fn check_from_json(body: &Value) -> Option<GroupCheck> {
    Some(GroupCheck {
        group: body["group"].as_str()?.parse().ok()?,
        in_use_by: body["in_use_by"]
            .as_array()?
            .iter()
            .filter_map(|name| name.as_str().map(str::to_string))
            .collect(),
        reserved: body["reserved"].as_str().map(str::to_string),
        unchecked: body["unchecked"].as_str().map(str::to_string),
    })
}

/// The suggestion as it crosses the wire.
pub fn suggestion_json(suggestion: &GroupSuggestion) -> Value {
    json!({
        "groups": suggestion.groups.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "pool": suggestion.pool,
    })
}

/// [`suggestion_json`] read back.
pub fn suggestion_from_json(body: &Value) -> Option<GroupSuggestion> {
    Some(GroupSuggestion {
        groups: body["groups"]
            .as_array()?
            .iter()
            .filter_map(|group| group.as_str()?.parse().ok())
            .collect(),
        pool: body["pool"].as_str().unwrap_or_default().to_string(),
    })
}

/// Asks the engine on `port` for `count` free groups for `for_sender`.
///
/// `Err` is the sentence to show: no engine answering, or the pool used
/// up. An app with no engine has no network to ask, and says so rather
/// than inventing a group.
pub fn suggest(port: u16, for_sender: &str, count: usize) -> Result<GroupSuggestion, String> {
    let body = json!({ "for": for_sender, "count": count }).to_string();
    let reply = ask(port, wire::GROUP_SUGGEST, &body)?;
    suggestion_from_json(&reply).ok_or_else(|| "The engine's answer was unreadable.".to_string())
}

/// Asks the engine on `port` what the network says about `group` for
/// `for_sender`. `Err` is the sentence to show when it could not be asked.
pub fn check(port: u16, group: SocketAddrV4, for_sender: &str) -> Result<GroupCheck, String> {
    let body = json!({ "group": group.to_string(), "for": for_sender }).to_string();
    let reply = ask(port, wire::GROUP_CHECK, &body)?;
    check_from_json(&reply).ok_or_else(|| "The engine's answer was unreadable.".to_string())
}

fn ask(port: u16, route: &str, body: &str) -> Result<Value, String> {
    let reply = crate::http::request(
        port,
        "POST",
        &wire::url(route, ""),
        Some(body),
        PATIENCE,
        |_| {},
    )
    .map_err(|fault| match fault {
        crate::Fault::Unreachable(_) => {
            "LunaLux is not running on this machine, so the network was not checked.".to_string()
        }
        other => format!("The engine did not answer: {other}"),
    })?;
    if reply.is_success() {
        Ok(reply.body)
    } else {
        Err(reply.message())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(in_use_by: &[&str], reserved: Option<&str>) -> GroupCheck {
        GroupCheck {
            group: "239.21.12.1:5004".parse().unwrap(),
            in_use_by: in_use_by.iter().map(|s| s.to_string()).collect(),
            reserved: reserved.map(str::to_string),
            unchecked: None,
        }
    }

    #[test]
    fn the_sentence_names_who_has_it() {
        assert_eq!(check(&[], None).sentence(), "239.21.12.1 is free.");
        assert_eq!(
            check(&["the-brain · Pattern 1"], None).sentence(),
            "239.21.12.1 is in use by the-brain · Pattern 1."
        );
        assert_eq!(
            check(&["the-brain · Pattern 1", "BMD Unit A · SDI 1"], None).sentence(),
            "239.21.12.1 is in use by the-brain · Pattern 1 and 1 more."
        );
        assert_eq!(
            check(&[], Some("239.21.12.0-239.21.12.255")).sentence(),
            "239.21.12.1 is reserved in Settings (239.21.12.0-239.21.12.255)."
        );
        assert!(!check(&[], Some("x")).is_free());
        let unread = GroupCheck {
            unchecked: Some("the network is still being read.".into()),
            ..check(&[], None)
        };
        assert!(!unread.is_free());
        assert_eq!(
            unread.sentence(),
            "239.21.12.1 was not checked: the network is still being read."
        );
    }

    #[test]
    fn both_answers_cross_the_wire_unchanged() {
        let taken = check(&["the-brain · Pattern 1"], Some("239.21.12.0/24"));
        assert_eq!(check_from_json(&check_json(&taken)), Some(taken));
        let suggestion = GroupSuggestion {
            groups: vec!["239.21.10.3:5004".parse().unwrap()],
            pool: "239.21.10.1–239.21.10.254 port 5004".into(),
        };
        assert_eq!(
            suggestion_from_json(&suggestion_json(&suggestion)),
            Some(suggestion)
        );
    }
}
