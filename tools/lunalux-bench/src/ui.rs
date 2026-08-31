//! The page, as one self-contained file.
//!
//! Inline CSS and JavaScript, no external assets — the same rule the
//! project's artifacts follow, and here it is not a style preference: a
//! bench machine is often on an isolated network with no route to the
//! internet, and a page that needs a CDN is a page that does not open.

/// The whole UI: HTML, CSS and JavaScript in one document.
pub const PAGE: &str = include_str!("ui/index.html");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_is_a_whole_document_with_the_panels_the_brief_asks_for() {
        assert!(PAGE.starts_with("<!doctype html>"));
        for panel in [
            "The bench right now",
            "Tests",
            "Earlier runs",
            "Test in progress",
            // R-01: the operator changes what this machine is from here,
            // not from a text editor.
            "Settings",
            // M4-11: the sender half of the loop, not just the
            // receiver-patching panel that already existed. Renamed from
            // "Demo mode" by the owner at M6-07 — "Demo" was a working
            // name that stuck, and the panel sends test patterns.
            "Test Pattern Sender",
            // M6-05: the controller.
            "Connections",
        ] {
            assert!(PAGE.contains(panel), "the page has no {panel:?} section");
        }
        // The button Stage C names, by its label.
        assert!(PAGE.contains("Copy for analysis"));
        // The panel's controls, by the ids its script drives — a sender
        // that cannot be started or stopped from the page is not this
        // brief's acceptance criterion.
        for control in [
            "demo-pattern",
            "demo-group",
            "demo-channel",
            "demo-start",
            "demo-stop",
        ] {
            assert!(PAGE.contains(control), "the page has no {control} control");
        }
        // The Settings panel's controls, by the ids its script drives.
        // A picker of real NICs, not a text field (R-01).
        assert!(PAGE.contains("<select id=\"set-interface\">"));
        for control in [
            "set-device-address",
            "set-results",
            "set-streams",
            "set-send-group",
            "set-receive-group",
            "settings-save",
        ] {
            assert!(PAGE.contains(control), "the page has no {control} control");
        }
    }

    /// R-25: a node that has gone quiet gets a row in the tab the
    /// operator was already looking at — not a log line they would have
    /// to go and find, and not a silence.
    #[test]
    fn a_node_that_has_gone_quiet_gets_a_row_the_operator_can_dismiss() {
        assert!(
            PAGE.contains("Devices that have gone quiet"),
            "the page has nowhere to say a box stopped answering"
        );
        assert!(
            PAGE.contains("renderGoneQuiet") && PAGE.contains("nodes.missing"),
            "nothing on the page reads the remembered-node list"
        );
        // Removable by the operator, so a box that has genuinely left the
        // bench can be dismissed rather than nagging forever.
        assert!(
            PAGE.contains("/api/nodes/forget") && PAGE.contains("Forget this device"),
            "a row that cannot be dismissed nags forever"
        );
        // And it is absent, not empty, on a bench where nothing has gone:
        // an empty "gone quiet" box is a thing to worry about for no
        // reason.
        assert!(
            PAGE.contains("<section id=\"gone-section\" class=\"hidden\">"),
            "the panel must start hidden"
        );
    }

    /// R-24: the Processes panel does something as well as showing
    /// something. The owner's finding was that a page which names a
    /// 45-minute-old orphan and offers no way to end it is only half a
    /// tool — so every row carries a Stop, it asks first because the act
    /// cannot be undone, and it reports what actually happened.
    #[test]
    fn every_process_row_can_be_stopped_by_the_operator_who_is_looking_at_it() {
        assert!(
            PAGE.contains("/api/ps/stop"),
            "the page cannot stop anything"
        );
        assert!(
            PAGE.contains("stopProcess"),
            "no per-row handler drives that route"
        );
        assert!(
            PAGE.contains("confirm('Stop "),
            "an act with no undo must be confirmed"
        );
        // The two link states R-24 separated must both colour a row; the
        // vanished-adapter one is the case P-03 shipped silent.
        assert!(
            PAGE.contains("'no-carrier'") && PAGE.contains("'gone'"),
            "the page still reads carrier as a single yes/no"
        );
    }

    /// R-24: an empty device list has three different meanings and the
    /// page must not collapse them. "This build cannot look" and "nothing
    /// is there" were already distinguished; "LunaLux is not looking
    /// right now" is the one that was missing, and it is the state an
    /// operator sees in the seconds after a NIC goes away.
    #[test]
    fn a_stopped_search_does_not_read_as_an_empty_network() {
        assert!(
            PAGE.contains("data.running === false"),
            "the page cannot tell a stopped search from an empty one"
        );
        assert!(
            PAGE.contains("Not looking right now"),
            "there is no sentence for a search that has stopped"
        );
        // …and what is wrong with *this* machine's presence on the
        // network is a separate report from what it can see of anyone
        // else's.
        assert!(
            PAGE.contains("data.self_note"),
            "the page cannot say this machine is advertising a stale address"
        );
    }

    /// R-03: a stream is chosen by *pasting the SDP*, not only by naming a
    /// file on disk, and what LunaLux understood is shown before anything
    /// is sent to a device.
    #[test]
    fn a_stream_can_be_pasted_and_is_described_before_it_is_patched() {
        // The box itself, and the readout it fills in.
        assert!(PAGE.contains("<textarea id=\"receiver-sdp\""));
        assert!(PAGE.contains("sdp-understood"));
        assert!(PAGE.contains("/api/sdp/describe"));
        // Every field the readout is required to show.
        for field in ["Group", "Port", "Format", "Rate", "Clock"] {
            assert!(
                PAGE.contains(&format!("['{field}'")),
                "the readout does not show {field}"
            );
        }
        // Warnings are shown as warnings rather than swallowed.
        assert!(PAGE.contains("'Warning: '"));
        // The file path stays available: it is how a run patched onto
        // `lunalux-pattern --sdp-out` still works.
        assert!(PAGE.contains("receiver-sdp-path"));
    }

    /// R-03: once understood, a stream can be kept by name, so the second
    /// use is a click.
    #[test]
    fn a_stream_can_be_kept_by_name_and_used_again_with_one_click() {
        for control in ["stream-saved", "stream-use", "stream-forget", "stream-save"] {
            assert!(PAGE.contains(control), "the page has no {control} control");
        }
        for route in ["/api/streams", "/api/streams/save", "/api/streams/forget"] {
            assert!(PAGE.contains(route), "the page never calls {route}");
        }
    }

    /// R-03: the operator is never guessing which source a value came
    /// from.
    #[test]
    fn the_page_says_which_mode_it_is_working_in() {
        assert!(PAGE.contains("mode-badge"));
        assert!(PAGE.contains("settings-mode"));
        assert!(PAGE.contains("data.mode.explanation"));
    }

    /// R-02: a stale tab must say so, unmistakably — the bug was an
    /// operator pressing Watch three times against a page whose server was
    /// long gone and seeing nothing at all.
    #[test]
    fn a_dead_server_gets_an_overlay_no_reader_could_mistake_for_a_live_page() {
        assert!(PAGE.contains("id=\"dead-overlay\""));
        assert!(PAGE.contains("LunaLux Bench is not running"));
        assert!(PAGE.contains("function heartbeat()"));
    }

    /// Every `placeholder="…"` value in the page, so a rule about
    /// placeholders is checked against all of them, not the ones someone
    /// remembered to look at (R-19 fixed one panel and missed another).
    fn placeholders() -> Vec<String> {
        PAGE.match_indices("placeholder=\"")
            .map(|(start, marker)| {
                let value = &PAGE[start + marker.len()..];
                let end = value.find('"').expect("an unterminated placeholder");
                value[..end].to_string()
            })
            .collect()
    }

    /// Whether any whole token of `text` parses as an IPv4 address — the
    /// thing that makes a placeholder read as a working configuration.
    fn contains_ipv4(text: &str) -> bool {
        text.split(|c: char| !c.is_ascii_digit() && c != '.')
            .any(|token| token.parse::<std::net::Ipv4Addr>().is_ok())
    }

    /// R-20: twice now a placeholder that read as real data has cost the
    /// owner an evening — first addresses in Settings (R-19), then a
    /// complete, valid-looking SDP document in the one box the operator had
    /// nothing else to put in ("sample text that looked correct but didnt
    /// count as being entered and couldnt be copied"). "Remember not to
    /// write convincing placeholders" has failed twice, so the whole class
    /// is a rule a machine checks: no placeholder may contain a newline
    /// (a document), an `=` (an SDP/config line), or a literal IPv4
    /// address (a working endpoint).
    #[test]
    fn no_placeholder_can_be_mistaken_for_content() {
        let placeholders = placeholders();
        assert!(
            !placeholders.is_empty(),
            "the extraction found nothing — if placeholders moved, move this rule with them"
        );
        for text in placeholders {
            assert!(
                !text.contains("&#10;") && !text.contains('\n'),
                "a multi-line placeholder reads as a document: {text:?}"
            );
            assert!(
                !text.contains('='),
                "a placeholder with `=` reads as an SDP or config line: {text:?}"
            );
            assert!(
                !contains_ipv4(&text),
                "a placeholder with a literal IPv4 address reads as a working endpoint: {text:?}"
            );
        }
    }

    /// The specific box that burned the owner (R-20 §2): the SDP paste
    /// area gets its hint outside the box, never a body of fake content
    /// inside it.
    #[test]
    fn the_sdp_paste_box_has_no_placeholder_at_all() {
        let start = PAGE
            .find("<textarea id=\"receiver-sdp\"")
            .expect("the paste box exists");
        let tag = &PAGE[start..start + PAGE[start..].find('>').unwrap()];
        assert!(
            !tag.contains("placeholder"),
            "the paste box has grown a placeholder again: {tag}"
        );
    }

    /// R-20: every sender this page starts shows the SDP it generated,
    /// copyable, with a way to keep it — the Test Pattern Sender panel and
    /// the loopback
    /// check both, and a refreshable interface list next to the picker.
    #[test]
    fn a_sender_run_hands_the_operator_its_sdp_and_the_nic_list_refreshes() {
        for control in [
            "demo-sdp-box",
            "demo-sdp-copy",
            "demo-sdp-save",
            "run-sdp-box",
            "run-sdp-copy",
            "run-sdp-save",
            "set-interface-refresh",
        ] {
            assert!(PAGE.contains(control), "the page has no {control} control");
        }
        assert!(PAGE.contains("function updateSdpBox"));
        assert!(PAGE.contains("function refreshInterfaceList"));
    }

    /// M6-05: the controller is built from what discovery found, and the
    /// manual receiver panel is still there beside it. Both halves matter:
    /// a controller that reads the single configured device is a device
    /// panel, and removing the manual path is the one thing the owner
    /// asked outright not to do ("i dont want to strip out the manual
    /// stuff from the testing tool").
    #[test]
    fn the_controller_routes_between_discovered_nodes_and_the_manual_panel_survives() {
        for control in [
            "connections-sources",
            "connections-destinations",
            "connections-patch",
            "connections-result",
        ] {
            assert!(PAGE.contains(control), "the page has no {control} control");
        }
        for route in [
            "/api/connections",
            "/api/connections/patch",
            "/api/connections/unpatch",
        ] {
            assert!(PAGE.contains(route), "the page never calls {route}");
        }
        // Built from every node, not from one: the panel walks the list.
        assert!(PAGE.contains("CONNECTIONS.nodes"));
        assert!(PAGE.contains("function renderConnections"));
        // Both ends carry the node they are on, which is what makes a
        // sender on node A patchable onto a receiver on node B.
        assert!(PAGE.contains("from_node") && PAGE.contains("to_node"));
        // And the manual panel is untouched.
        assert!(PAGE.contains("Point a receiver at a stream"));
        assert!(PAGE.contains("<textarea id=\"receiver-sdp\""));
    }

    /// M6-05's operator rule: the action, then the thing it acts on — and
    /// no protocol vocabulary anywhere a person reads. The button says
    /// "Patch SDI 1 to Viewer"; what it sends is nobody's business.
    #[test]
    fn the_controller_speaks_to_a_person_rather_than_to_a_protocol() {
        let start = PAGE
            .find("function renderConnections")
            .expect("the controller's script");
        let end = PAGE[start..]
            .find("function renderStatus")
            .expect("the controller's script ends");
        // Comment lines are skipped: this rule is about what reaches the
        // operator, and the comments explaining it necessarily quote the
        // very words it forbids.
        let script: String = PAGE[start..start + end]
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for jargon in [
            "IS-04",
            "IS-05",
            "master_enable",
            "transport_params",
            "staged",
            "manifest_href",
            "sr-ctrl",
            "NMOS",
        ] {
            assert!(
                !script.contains(jargon),
                "the controller's own text leaks {jargon:?}"
            );
        }
        // The button names both ends of what it is about to do.
        assert!(PAGE.contains("`Patch ${PATCH_FROM.name} to ${PATCH_TO.name}`"));
    }

    /// M6-04: a stream routed *to* this machine that could not be shown is
    /// the one thing NMOS itself cannot say, so the page says it.
    #[test]
    fn what_this_machine_could_not_show_is_said_on_the_page() {
        assert!(PAGE.contains("STATUS.receivers"));
        assert!(PAGE.contains("node.is_self"));
    }

    /// R-18: a test that asks a device for a channel says so in the list,
    /// rather than only failing when it is clicked — and that note tracks
    /// live status rather than being drawn once and left stale.
    #[test]
    fn a_test_that_needs_a_device_says_so_in_the_list() {
        assert!(PAGE.contains("device-note"));
        assert!(PAGE.contains("test.requires_device"));
        assert!(PAGE.contains("function updateDeviceNotes()"));
        assert!(PAGE.contains("device_configured"));
    }
}
