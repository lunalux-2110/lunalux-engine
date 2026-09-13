//! How one interface is described to a person, in one place.
//!
//! `en5` is not an answer to the question an operator is actually asking,
//! which is "which of these is the media network" (R-26, ADR 0020). The
//! answer is the address on it, whether the link is up, what it will carry
//! in one packet, and — where there is one — the human name of the thing
//! the kernel called `bridge0`.
//!
//! This module exists so that sentence is written once. Two pickers show
//! it: Bench's Settings panel, which reads these values straight out of
//! [`Interface`], and the OBS plugin's properties panel, which gets them
//! through the C ABI's `lunalux_interface_list`. They described an
//! interface differently before N-02 — the plugin not at all — and an
//! operator moving between them had to learn both.

use std::net::Ipv4Addr;

use crate::iface::Interface;

/// What the kernel says about the link itself.
///
/// Three states rather than a bool because an operator does something
/// different about each: switch it on, plug it in, or use it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    /// `IFF_UP` and `IFF_RUNNING`: enabled, and the driver sees a carrier.
    Up,
    /// Enabled, but the driver sees no carrier — nothing plugged in.
    NoLink,
    /// Not `IFF_UP`: administratively off.
    Down,
}

impl LinkState {
    /// The state as a picker says it out loud.
    pub fn as_str(self) -> &'static str {
        match self {
            LinkState::Up => "up",
            LinkState::NoLink => "nothing plugged in",
            LinkState::Down => "switched off",
        }
    }

    /// The state as a machine reads it: `up`, `no-link` or `down`.
    ///
    /// Separate from [`LinkState::as_str`] because the two have different
    /// audiences and only one of them may be reworded. A C consumer of
    /// `lunalux_interface_list` branches on this; an operator reads the
    /// other, and improving that sentence must never break a consumer.
    pub fn token(self) -> &'static str {
        match self {
            LinkState::Up => "up",
            LinkState::NoLink => "no-link",
            LinkState::Down => "down",
        }
    }
}

impl Interface {
    /// What the kernel says about this link.
    pub fn link_state(&self) -> LinkState {
        if !self.flags.is_up {
            LinkState::Down
        } else if !self.flags.is_running {
            LinkState::NoLink
        } else {
            LinkState::Up
        }
    }

    /// Whether this interface could carry a 2110 flow right now: up,
    /// running, multicast-capable *and* addressed.
    ///
    /// [`Interface::is_usable_for_multicast`] answers the first three; the
    /// address is what turns "the NIC works" into "a join on it will
    /// succeed", and a picker offering an addressless NIC as a media
    /// choice only produces a confusing failure a minute later.
    pub fn is_usable_for_media(&self) -> bool {
        self.is_usable_for_multicast() && self.primary_ipv4().is_some()
    }

    /// Whether the address this interface would be used by is a
    /// self-assigned `169.254.x.x` one — nothing answered DHCP, and macOS
    /// made one up.
    ///
    /// Worth saying and *not* worth refusing: two Macs on one cable with
    /// self-assigned addresses is the Thunderbolt-bridge case (R-28), and
    /// media does flow over it. A picker names it so a person who expected
    /// their plant's addressing knows they are not on it.
    pub fn has_self_assigned_ipv4(&self) -> bool {
        self.primary_ipv4().is_some_and(|a| a.is_link_local())
    }

    /// The human hint for an interface whose kernel name hides what it is,
    /// or `None` for one whose name is the whole story.
    ///
    /// Only `bridge0` earns one today: macOS's Thunderbolt Bridge is
    /// *always* in the list, cable or no cable (R-28), which makes it the
    /// one interface a person picks by accident.
    pub fn hint(&self) -> Option<&'static str> {
        match self.name.as_str() {
            "bridge0" if self.ipv4.is_empty() => {
                Some("Thunderbolt Bridge (always listed, even with nothing plugged in)")
            }
            "bridge0" => Some("Thunderbolt Bridge"),
            _ => None,
        }
    }

    /// Everything worth knowing about this interface in one line, for a
    /// picker to show beside its name: `10.0.0.100 · MTU 9000 · up`.
    ///
    /// Ordered by what an operator looks for first — the address, because
    /// that is how they recognise their own network — and ending with the
    /// reasons this NIC may not be the one they want.
    pub fn picker_note(&self) -> String {
        let mut notes: Vec<String> = Vec::new();
        if let Some(hint) = self.hint() {
            notes.push(hint.to_string());
        }
        let addresses: Vec<String> = self.ipv4.iter().map(Ipv4Addr::to_string).collect();
        if addresses.is_empty() {
            notes.push("no IPv4 address".to_string());
        } else {
            notes.push(addresses.join(", "));
            // R-30's audit: `primary_ipv4` is `ipv4.first()` — whichever
            // address `getifaddrs` happened to report first is the one
            // this machine binds and advertises, silently. An interface
            // with one address has nothing to be ambiguous about; one with
            // several is told which is in play rather than leaving a
            // person to guess which of the addresses just listed is used.
            if addresses.len() > 1 {
                notes.push(format!(
                    "using {} (the first of {})",
                    addresses[0],
                    addresses.len()
                ));
            }
            if self.has_self_assigned_ipv4() {
                notes.push("self-assigned — no DHCP answered".to_string());
            }
        }
        if let Some(mtu) = self.mtu {
            notes.push(format!("MTU {mtu}"));
        }
        if self.flags.is_loopback {
            notes.push("loopback".to_string());
        }
        notes.push(self.link_state().as_str().to_string());
        if !self.flags.supports_multicast {
            notes.push("no multicast".to_string());
        }
        notes.join(" · ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iface::InterfaceFlags;

    /// A NIC that is on, plugged in and multicast-capable — every test
    /// below turns exactly one thing about it off.
    fn working(name: &str, ipv4: &[Ipv4Addr]) -> Interface {
        Interface {
            name: name.into(),
            index: 4,
            ipv4: ipv4.to_vec(),
            netmask: vec![Ipv4Addr::new(255, 255, 255, 0); ipv4.len()],
            flags: InterfaceFlags {
                is_up: true,
                is_running: true,
                is_loopback: false,
                supports_multicast: true,
            },
            mtu: Some(9000),
            mac: None,
        }
    }

    #[test]
    fn a_working_nic_is_named_by_its_address_and_state() {
        let en5 = working("en5", &[Ipv4Addr::new(10, 0, 0, 100)]);
        assert_eq!(en5.picker_note(), "10.0.0.100 · MTU 9000 · up");
        assert!(en5.is_usable_for_media());
        assert_eq!(en5.link_state(), LinkState::Up);
    }

    /// The three link states are three different things to do about it,
    /// and each says which.
    #[test]
    fn the_link_state_says_what_to_do_about_it() {
        let mut nic = working("en5", &[Ipv4Addr::new(10, 0, 0, 100)]);
        assert_eq!(nic.link_state().token(), "up");

        nic.flags.is_running = false;
        assert_eq!(nic.link_state(), LinkState::NoLink);
        assert_eq!(nic.link_state().token(), "no-link");
        assert!(nic.picker_note().contains("nothing plugged in"));
        assert!(!nic.is_usable_for_media(), "no carrier, no media");

        nic.flags.is_up = false;
        assert_eq!(nic.link_state(), LinkState::Down);
        assert_eq!(nic.link_state().token(), "down");
        assert!(nic.picker_note().contains("switched off"));
    }

    /// An addressless NIC cannot carry a join, and the note has to say the
    /// address is what is missing — not leave a blank where one would be.
    #[test]
    fn an_addressless_nic_says_so_and_is_not_a_media_choice() {
        let en5 = working("en5", &[]);
        assert!(en5.picker_note().contains("no IPv4 address"));
        assert!(!en5.is_usable_for_media());
    }

    /// R-28: the Thunderbolt Bridge is in every Mac's list whether or not
    /// anything is plugged into it, which makes it the interface a person
    /// picks by accident. It is named, and named more fully when it has no
    /// address to offer.
    #[test]
    fn the_thunderbolt_bridge_is_named_not_just_numbered() {
        let empty = working("bridge0", &[]);
        let note = empty.picker_note();
        assert!(
            note.starts_with("Thunderbolt Bridge (always listed"),
            "{note}"
        );
        assert!(note.contains("no IPv4 address"), "{note}");

        let cabled = working("bridge0", &[Ipv4Addr::new(10, 0, 0, 104)]);
        let note = cabled.picker_note();
        assert!(
            note.starts_with("Thunderbolt Bridge · 10.0.0.104"),
            "{note}"
        );

        assert_eq!(working("en5", &[]).hint(), None);
    }

    /// A self-assigned address is a working configuration — two Macs on
    /// one cable — so it is named, not refused.
    #[test]
    fn a_self_assigned_address_is_flagged_but_still_usable() {
        let nic = working("bridge0", &[Ipv4Addr::new(169, 254, 12, 9)]);
        assert!(nic.has_self_assigned_ipv4());
        assert!(nic
            .picker_note()
            .contains("self-assigned — no DHCP answered"));
        assert!(
            nic.is_usable_for_media(),
            "media flows over a self-assigned link; it is only surprising"
        );

        let routed = working("en5", &[Ipv4Addr::new(10, 0, 0, 100)]);
        assert!(!routed.has_self_assigned_ipv4());
        assert!(!routed.picker_note().contains("self-assigned"));
    }

    /// Which of several addresses is the one in play, said out loud.
    #[test]
    fn several_addresses_say_which_one_is_used() {
        let nic = working(
            "en5",
            &[Ipv4Addr::new(10, 0, 0, 5), Ipv4Addr::new(10, 0, 0, 6)],
        );
        let note = nic.picker_note();
        assert!(note.contains("10.0.0.5, 10.0.0.6"), "{note}");
        assert!(note.contains("using 10.0.0.5 (the first of 2)"), "{note}");
    }

    /// A NIC that cannot carry multicast at all — Linux's `lo` — says the
    /// thing that disqualifies it rather than only looking healthy.
    #[test]
    fn an_interface_without_multicast_says_that_too() {
        let mut lo = working("lo0", &[Ipv4Addr::LOCALHOST]);
        lo.flags.is_loopback = true;
        lo.flags.supports_multicast = false;
        let note = lo.picker_note();
        assert!(note.contains("loopback"), "{note}");
        assert!(note.contains("no multicast"), "{note}");
        assert!(!lo.is_usable_for_media());
    }

    /// The note is one line: a picker puts it in a dropdown row, and a
    /// newline or a tab in it would break the C ABI's line format.
    #[test]
    fn the_note_is_always_one_line() {
        for interface in crate::iface::list_interfaces().expect("getifaddrs") {
            let note = interface.picker_note();
            assert!(
                !note.contains('\n') && !note.contains('\t'),
                "{}: {note:?}",
                interface.name
            );
        }
    }
}
