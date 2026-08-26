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
            "set-send-group",
            "set-receive-group",
            "settings-save",
        ] {
            assert!(PAGE.contains(control), "the page has no {control} control");
        }
    }
}
