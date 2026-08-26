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
        ] {
            assert!(PAGE.contains(panel), "the page has no {panel:?} section");
        }
        // The button Stage C names, by its label.
        assert!(PAGE.contains("Copy for analysis"));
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

    /// R-02: a stale tab must say so, unmistakably — the bug was an
    /// operator pressing Watch three times against a page whose server was
    /// long gone and seeing nothing at all.
    #[test]
    fn a_dead_server_gets_an_overlay_no_reader_could_mistake_for_a_live_page() {
        assert!(PAGE.contains("id=\"dead-overlay\""));
        assert!(PAGE.contains("LunaLux Bench is not running"));
        assert!(PAGE.contains("function heartbeat()"));
    }
}
