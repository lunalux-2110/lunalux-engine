//! Where a stream goes, typed by the operator (UI-05).
//!
//! The owner, at the bench on 2026-09-26: *"I need the ability to
//! arbitrarily define the multicast IP. Usually I would change the 3rd
//! octet of the IP per machine but you only let me change the last octet
//! to 1-16."* The pattern rows offered only the groups of the send range.
//! Now every row takes any group typed in, and the range is a list of
//! suggestions.
//!
//! [`parse`] says, in words, whether what was typed is a group a 2110
//! stream can be sent to — IPv4 multicast, and not one of the link-local
//! control groups every host on the segment listens to. Whether anybody
//! else already has it is the network's to say:
//! [`crate::app::App::check_group`] (N-29, ADR 0037), which reads this
//! machine's own senders live with [`advertised`].

use std::net::{Ipv4Addr, SocketAddrV4};

use lunalux_nmos_node::Node;
use serde_json::Value;

/// A destination as typed: `239.21.155.1:5004`, or a bare group, which
/// takes `default_port` — the send range's port, so a person typing only
/// the address they care about gets the port every other row uses.
pub fn parse(text: &str, default_port: u16) -> Result<SocketAddrV4, String> {
    let text = text.trim();
    let (group, port) = match text.rsplit_once(':') {
        Some((group, port)) => {
            let port: u16 = port.trim().parse().map_err(|_| {
                format!("\"{port}\" is not a port. Write a destination like 239.21.10.1:5004.")
            })?;
            (group.trim(), port)
        }
        None => (text, default_port),
    };
    let group: Ipv4Addr = group
        .parse()
        .map_err(|_| format!("\"{group}\" is not an address. Write a group like 239.21.10.1."))?;
    if !group.is_multicast() {
        return Err(format!(
            "{group} is not a multicast group. Multicast groups run from 224.0.0.0 to \
             239.255.255.255; this project's own start at 239.21.10.1."
        ));
    }
    // 224.0.0.0/24 is the local network control block (RFC 5771): every
    // host on the segment is in some of it and no switch prunes it, so a
    // stream sent there floods the whole segment.
    if group.octets()[..3] == [224, 0, 0] {
        return Err(format!(
            "{group} is a network control group that every machine on the segment receives. \
             Pick a group outside 224.0.0.x — 239.x.y.z is the usual choice."
        ));
    }
    if port == 0 {
        return Err("Port 0 is not somewhere a stream can be sent.".to_string());
    }
    Ok(SocketAddrV4::new(group, port))
}

/// One destination a sender on this machine's node advertises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advertised {
    /// The sender's IS-04 id.
    pub id: String,
    /// Its label: `studio-mac · Pattern 1`.
    pub label: String,
    /// `video` or `audio`: which section of its transport file.
    pub essence: &'static str,
    pub destination: SocketAddrV4,
}

/// Every group and port a sender on `node` advertises: its picture, and
/// its sound when it has any.
///
/// Read from the node's own API — the IS-04 sender list, then each
/// sender's transport file at its `manifest_href` — which is exactly what
/// a controller reads, so this cannot disagree with what the network is
/// told, and it is now: the Connections view's copy of this node can be a
/// poll old (N-29).
pub fn advertised(node: &Node) -> Vec<Advertised> {
    let Some(version) = node.api_versions().last() else {
        return Vec::new();
    };
    let list = node.read(&format!("/x-nmos/node/{version}/senders"));
    let Ok(Value::Array(senders)) = serde_json::from_str::<Value>(&list.body) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for sender in &senders {
        let text = |key: &str| {
            sender
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let Some(path) = sender
            .get("manifest_href")
            .and_then(Value::as_str)
            .and_then(manifest_path)
        else {
            continue;
        };
        let sdp = node.read(path);
        if sdp.status != 200 {
            continue;
        }
        for (essence, destination) in destinations_in(&sdp.body) {
            found.push(Advertised {
                id: text("id"),
                label: text("label"),
                essence,
                destination,
            });
        }
    }
    found
}

/// `http://10.0.0.5:7811/x-manifest/<id>.sdp` → `/x-manifest/<id>.sdp`.
fn manifest_path(href: &str) -> Option<&str> {
    let after_scheme = href.split_once("://").map_or(href, |(_, rest)| rest);
    after_scheme.find('/').map(|slash| &after_scheme[slash..])
}

/// Every destination a transport file names: its video section's and its
/// audio section's.
fn destinations_in(sdp: &str) -> Vec<(&'static str, SocketAddrV4)> {
    let Ok(parsed) = lunalux_sdp::parse(sdp) else {
        return Vec::new();
    };
    let video = lunalux_nmos::StreamFormat::from_sdp(sdp, &parsed.description)
        .and_then(|video| video.destination)
        .map(|destination| ("video", destination));
    let audio = lunalux_nmos::AudioStream::from_sdp(sdp, &parsed.description)
        .and_then(|audio| audio.destination)
        .map(|destination| ("audio", destination));
    [video, audio]
        .into_iter()
        .flatten()
        .filter_map(|(essence, destination)| {
            let ip: Ipv4Addr = destination.ip.parse().ok()?;
            Some((essence, SocketAddrV4::new(ip, destination.port)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_multicast_group_can_be_typed_with_or_without_a_port() {
        assert_eq!(
            parse("239.21.155.7:20000", 5004),
            Ok("239.21.155.7:20000".parse().unwrap())
        );
        // The owner's convention: the third octet per machine.
        assert_eq!(
            parse(" 239.21.155.1 ", 5004),
            Ok("239.21.155.1:5004".parse().unwrap())
        );
        assert_eq!(
            parse("232.1.2.3", 5004),
            Ok("232.1.2.3:5004".parse().unwrap())
        );
    }

    #[test]
    fn what_is_not_a_group_is_refused_in_words() {
        for (typed, says) in [
            ("10.0.0.5:5004", "not a multicast group"),
            ("127.0.0.1", "not a multicast group"),
            ("224.0.0.251", "network control group"),
            ("239.21.10", "not an address"),
            ("239.21.10.1:http", "not a port"),
            ("239.21.10.1:0", "Port 0"),
            ("", "not an address"),
        ] {
            let why = parse(typed, 5004).expect_err(typed);
            assert!(why.contains(says), "{typed}: {why}");
        }
    }

    #[test]
    fn a_manifest_href_is_read_back_from_its_path() {
        assert_eq!(
            manifest_path("http://10.0.0.5:7811/x-manifest/abc.sdp"),
            Some("/x-manifest/abc.sdp")
        );
        assert_eq!(
            manifest_path("/x-manifest/abc.sdp"),
            Some("/x-manifest/abc.sdp")
        );
    }
}
