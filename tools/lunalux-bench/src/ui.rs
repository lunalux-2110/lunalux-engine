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
            // M4-11: the sender half of the demo loop, not just the
            // receiver-patching panel that already existed.
            "Demo mode",
        ] {
            assert!(PAGE.contains(panel), "the page has no {panel:?} section");
        }
        // The button Stage C names, by its label.
        assert!(PAGE.contains("Copy for analysis"));
        // The Demo panel's controls, by the ids its script drives — a demo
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
