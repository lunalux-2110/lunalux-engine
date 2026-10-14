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

    /// The body of `drawDestination`, which is where every rule about a
    /// destination row's action lives. Its end is the helper UI-03 added
    /// beside it — `carrying` — rather than the chip updater further down,
    /// so a test about the row cannot be satisfied by something outside it.
    fn draw_destination() -> &'static str {
        let start = PAGE
            .find("function drawDestination(node, destination) {")
            .expect("drawDestination exists");
        let end = start
            + PAGE[start..]
                .find("\nfunction carrying(destination, choice) {")
                .expect("drawDestination ends before the carrying check");
        &PAGE[start..end]
    }

    /// **The page's JavaScript must parse.**
    ///
    /// This is the one defect class every other test here is blind to.
    /// Everything below reads `PAGE` as *text* — it asks whether a control
    /// exists, whether a handler is named, whether a colour is used — and
    /// a single syntax error satisfies all of it while taking the entire
    /// page down: no nav, no status line, no panel, just the markup with
    /// nothing driving it. PTP-04 shipped exactly that for twenty minutes
    /// (a `const` shadowing its own function's parameter) with all 36 page
    /// tests green, and found it by rendering the page rather than by
    /// testing it.
    ///
    /// There is no build step and no bundler here by design — the page is
    /// one inline document so it opens on a bench with no network — so
    /// this is the only place a parse error can be caught before an
    /// operator finds it.
    ///
    /// macOS-only because `jsc` is what ships with the OS. The Linux gate
    /// skips it the same way it skips every other Darwin test; that is a
    /// gap worth naming rather than hiding, and it is not a large one
    /// while the owner's machine is a Mac.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_pages_javascript_parses() {
        const JSC: &str =
            "/System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc";
        if !std::path::Path::new(JSC).exists() {
            // Not a failure: a machine without it is a machine where this
            // check cannot run, and saying so beats a red gate nobody can
            // act on. It is present on every stock macOS.
            eprintln!("jsc is not on this machine; the page's JavaScript was not parsed");
            return;
        }
        let script = script_of(PAGE);
        assert!(
            script.len() > 50_000,
            "the script extraction found {} bytes — if the page stopped being one \
             inline <script>, move this rule with it",
            script.len()
        );
        let dir = std::env::temp_dir().join(format!("lunalux-page-parse-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a directory for the extracted script");
        let path = dir.join("page.js");
        std::fs::write(&path, &script).expect("write the extracted script");

        // `new Function(...)` parses without running: the page's script
        // touches `document` and `fetch` on its very first lines, and this
        // test is about syntax, not about a headless DOM.
        let probe = format!(
            "try {{ new Function(read('{}')); print('OK'); }} \
             catch (e) {{ print('' + e); }}",
            path.display()
        );
        let out = std::process::Command::new(JSC)
            .arg("-e")
            .arg(&probe)
            .output()
            .expect("run jsc");
        let _ = std::fs::remove_dir_all(&dir);
        let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert_eq!(
            said, "OK",
            "the page's JavaScript does not parse, so the whole page is dead: {said}"
        );
    }

    /// The page's one inline `<script>`, as text. Only the Darwin parse
    /// test above uses it, so it is compiled where that test is.
    #[cfg(target_os = "macos")]
    fn script_of(page: &str) -> String {
        let open = page.find("<script>").expect("the page has a script");
        let body = &page[open + "<script>".len()..];
        let close = body.find("</script>").expect("the script is closed");
        assert!(
            !body[close + "</script>".len()..].contains("<script>"),
            "the page has grown a second <script>; the parse check only reads the first"
        );
        body[..close].to_string()
    }

    #[test]
    fn the_page_is_a_whole_document_with_the_panels_the_brief_asks_for() {
        assert!(PAGE.starts_with("<!doctype html>"));
        for panel in [
            // UI-09: this machine, as labelled lists.
            "This machine",
            "Sending on",
            "Receiving on",
            "Tests",
            "Earlier runs",
            "Test in progress",
            // R-01: the operator changes what this machine is from here,
            // not from a text editor. UI-09: under System.
            "Configuration",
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
        // The Test Pattern Sender panel's own controls are asserted by
        // `each_sender_gets_its_own_card_and_the_cards_are_not_redrawn_under_the_operator`:
        // since G-02 they live in a template and there is one set per
        // sender, so they are checked by the name the template gives them
        // rather than by an id no longer unique on the page.
        // L-01's run-log switch and the two ways off this machine. The
        // download link is asserted by its href, not just its id: it is
        // the affordance the brief asks for by name, and a button that
        // points nowhere would still pass an id check.
        for control in [
            "log-enabled",
            "log-directory",
            "log-reveal",
            "log-download",
            "api/v1/logging/download",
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

    /// TOOL-06: the machine's load and bandwidth have a page of their own,
    /// read from the automation API rather than a private route (ADR 0033
    /// §4: Settings is the API's first client), and a chip that names
    /// whatever is past the line from any tab.
    #[test]
    fn utilization_has_a_page_and_reads_the_automation_api() {
        assert!(PAGE.contains("<a href=\"#utilization\" data-section=\"utilization\">"));
        assert!(PAGE.contains("<section id=\"section-utilization\" class=\"page\">"));
        assert!(PAGE.contains("'utilization', 'system'"));
        assert!(PAGE.contains("fetch('api/v1/utilization')"));
        for control in [
            "util-nic-rows",
            "util-session-rows",
            "util-process-rows",
            "util-other",
            "util-indicator",
        ] {
            assert!(PAGE.contains(control), "the page has no {control}");
        }
        // The threshold is the server's, not a second copy in the page.
        assert!(PAGE.contains("data.hot_above"));
    }

    /// PTP-04: the clock gets its own place in the nav and its own page,
    /// with the settings and the diagnostics on one surface.
    ///
    /// ADR 0030 §8 makes this a deliverable rather than a nicety: "PTP is
    /// the most opaque part of 2110, and making its state legible is
    /// product value, not decoration."
    #[test]
    fn the_machines_clock_has_a_page_of_its_own() {
        assert!(PAGE.contains("<a href=\"#ptp\" data-section=\"ptp\">"));
        assert!(
            PAGE.contains("'sender', 'ptp', 'tests'"),
            "the nav order moved"
        );
        assert!(PAGE.contains("<section id=\"section-ptp\" class=\"page\">"));
        // Everything a person needs, read from the machine service's own
        // document — through `/api/v1/ptp`, which serves it verbatim, so
        // another machine's Settings reads it through the door (N-12).
        assert!(
            PAGE.contains("const PTP_URL = 'api/v1/ptp'"),
            "the page does not read the machine service's clock"
        );
        for control in [
            // The settings half (ADR 0030 §5).
            "ptp-toggle",
            "ptp-interface",
            "ptp-domain",
            "ptp-apply",
            // The diagnostics half (§8).
            "ptp-state-word",
            "ptp-offset",
            "ptp-worst",
            "ptp-freq",
            "ptp-delay",
            "ptp-steps",
            "ptp-spark",
            "ptp-gm-fields",
            // The mechanism, displayed and not chosen (§4) — and, since
            // UI-08, a badge beside the lock word.
            "ptp-mechanism",
            "ptp-stamps",
        ] {
            assert!(PAGE.contains(control), "the clock page has no {control}");
        }
        // The NIC is a picker of real interfaces, not a text field — the
        // same rule R-01 set for the other two.
        assert!(PAGE.contains("<select id=\"ptp-interface\">"));
    }

    /// The states ADR 0030 §8 names, each with a colour, and **locked is
    /// the only green one**.
    ///
    /// The colour is the whole point of the line: "is my clock locked" is
    /// meant to be answerable from across the room.
    #[test]
    fn the_clocks_state_is_colour_coded_and_only_locked_is_green() {
        assert!(
            PAGE.contains(".clockstate.locked .word { color: var(--good); }"),
            "locked is not green"
        );
        assert!(
            PAGE.contains(".clockstate.fault .word { color: var(--bad); }"),
            "a clock that was asked for and is not running is not red"
        );
        // Acquiring, settling, stepping and holdover are amber: a clock on
        // its way to a lock is working, not broken, and one coasting is
        // not a failure either — but neither may read as green.
        for state in ["holdover", "acquiring", "settling", "stepping"] {
            assert!(
                PAGE.contains(&format!(".clockstate.{state} .word")),
                "{state} has no colour of its own"
            );
        }
        let amber = PAGE
            .split_once(".clockstate.holdover .word")
            .expect("the amber rule")
            .1;
        assert!(
            amber.starts_with(", .clockstate.acquiring .word,"),
            "the amber states are no longer one rule; check none of them went green"
        );
        // Every word the service can send has a word for a person.
        for state in [
            "locked",
            "settling",
            "stepping",
            "acquiring",
            "holdover",
            "off",
        ] {
            assert!(
                PAGE.contains(&format!("'{state}':")),
                "the page has no operator's word for {state}"
            );
        }
    }

    /// **Holdover is only ever said when the master has actually gone.**
    ///
    /// The service used to report every excursion outside the lock band as
    /// holdover, and the page duly told the operator "the master has gone
    /// quiet" — on a platform measured at ±50 µs with a 50 µs band, which
    /// is to say constantly. The words are the product here, so the words
    /// are a test.
    #[test]
    fn the_clock_only_claims_the_master_has_gone_when_it_has() {
        assert!(
            PAGE.contains("The grandmaster has gone quiet."),
            "nothing on the page says the master has gone"
        );
        assert!(
            PAGE.contains("Tracking the grandmaster, a little outside the lock band."),
            "settling is not distinguished from holdover in words"
        );
        // And the service has to be telling it which is which.
        assert!(
            PAGE.contains("hears_master") || PAGE.contains("'holdover'"),
            "the page cannot tell the two apart"
        );
    }

    /// The switch is an action, coloured by what pressing it does — the
    /// same convention as the per-row Patch/Unpatch buttons (UI-02).
    ///
    /// It was briefly a lamp instead: filled green and labelled "Following
    /// PTP", which on a machine whose NIC did not exist sat green and
    /// claiming to follow, beside a red NOT RUNNING. A button may not be
    /// the one misleading thing on a page about honesty.
    #[test]
    fn the_clock_switch_says_what_pressing_it_does() {
        assert!(
            PAGE.contains("button.ptp-on { background: var(--good);"),
            "Follow is not green"
        );
        assert!(
            PAGE.contains("button.ptp-off { background: var(--bad);"),
            "Stop is not red"
        );
        assert!(
            PAGE.contains("status.enabled ? 'Stop' : 'Follow PTP'"),
            "the switch's label does not follow what it will do"
        );
        assert!(
            !PAGE.contains("'Following PTP'"),
            "the switch is claiming to be following rather than offering to stop"
        );
    }

    /// PTP off is said plainly, and the live grid is **absent** rather
    /// than full of dashes: a grid of empty boxes reads as a broken page,
    /// not as an off switch (the brief's region-absent state).
    #[test]
    fn a_machine_with_no_clock_says_so_instead_of_showing_an_empty_grid() {
        assert!(
            PAGE.contains("<dl class=\"readout hidden\" id=\"ptp-facts\">"),
            "the live numbers must start hidden"
        );
        assert!(
            PAGE.contains("<div class=\"trend hidden\" id=\"ptp-trend\">"),
            "the trend must start hidden"
        );
        assert!(
            PAGE.contains("<details class=\"fold hidden\" id=\"ptp-gm-fold\">"),
            "the grandmaster panel must start hidden"
        );
        assert!(
            PAGE.contains("Streams from this machine are free-running and say so."),
            "nothing says what PTP being off means for what this machine sends"
        );
    }

    /// The trend is the **service's**, not this page's.
    ///
    /// A page that accumulated its own lost it on every reload, collected
    /// nothing while hidden, and — the poll cadence being what it is —
    /// could draw a line whose samples were one second apart at one end
    /// and four at the other.
    #[test]
    fn the_offset_trend_comes_from_the_service() {
        assert!(
            PAGE.contains("drawPtpSpark($('ptp-spark'), status.trend"),
            "the page is not drawing the service's trend"
        );
        assert!(
            PAGE.contains("kept by the service"),
            "the trend does not say whose it is"
        );
        // R-31, and it needs saying out loud here: the trend changes every
        // poll, so a diff over the whole payload would never match and the
        // grandmaster panel would be rebuilt under the operator once a
        // second.
        assert!(
            PAGE.contains("const {trend, ...rest} = status;"),
            "the DOM diff does not exclude the trend, so the panel is rebuilt every poll"
        );
    }

    /// The mechanism is displayed, never chosen (ADR 0030 §4), and it
    /// carries the number it was measured at rather than a claim (§10).
    #[test]
    fn the_timestamping_mechanism_is_shown_with_its_measured_number() {
        assert!(
            PAGE.contains("Software timestamps"),
            "the mechanism is not named"
        );
        assert!(
            PAGE.contains("Hardware timestamps"),
            "the page has no words for a machine with a NIC clock"
        );
        assert!(
            PAGE.contains("\\u00b150 \\u00b5s") || PAGE.contains("±50"),
            "the software claim carries no measured number (ADR 0030 §10)"
        );
        // And nothing on the page offers to *pick* one.
        assert!(
            !PAGE.contains("id=\"ptp-mechanism-select\""),
            "soft/hard is displayed, not chosen"
        );
    }

    /// PTP-08: the clock's thread waking with nothing to read reaches the
    /// page, against the limit the service sends rather than one written
    /// here.
    #[test]
    fn the_page_shows_a_clock_thread_that_wakes_for_nothing() {
        assert!(
            PAGE.contains("status.empty_wakes_per_s"),
            "a spinning clock thread is not shown on the PTP page"
        );
        assert!(
            PAGE.contains("status.empty_wakes_limit"),
            "the page decides the limit for itself"
        );
    }

    /// PTP-09: the PTP page counts this clock's lock losses in the last
    /// hour and says why the last one happened, from what the service
    /// sends.
    #[test]
    fn the_page_counts_lock_losses_and_says_the_last_reason() {
        assert!(
            PAGE.contains("status.lock_losses_last_hour"),
            "the page does not count lock losses"
        );
        assert!(
            PAGE.contains("status.last_lock_loss") && PAGE.contains("last.why"),
            "the page does not say why the clock last lost its lock"
        );
    }

    /// PTP-06 gives the page two more things to be honest about, and
    /// both are the kind that is quietly dropped in a redesign.
    ///
    /// A hardware lock is measured in the network card's clock and the
    /// rest of the machine tells the time by another one; the bridge
    /// between them costs something, and a hardware claim that hid that
    /// cost would be a claim the machine cannot keep (ADR 0030 §10). And
    /// a Linux box that fell back to software did so for a nameable
    /// reason, which is the operator's only question when they see it.
    #[test]
    fn the_page_shows_what_hardware_timestamps_cost_and_why_software_happened() {
        assert!(
            PAGE.contains("status.reconcile_us"),
            "a hardware lock is shown without what reconciling it costs"
        );
        assert!(
            PAGE.contains("status.timestamp_note"),
            "a software fallback is shown without saying why it happened"
        );
        // The third answer: a machine with no follower running does not
        // know what its own NIC will turn out to do, and must not
        // pre-announce either — no paragraph, no badge (UI-08), just the
        // one dim line under the switch while PTP is off.
        assert!(
            PAGE.contains("status.mechanism !== 'unknown'"),
            "the page assumes a mechanism before a follower has opened a socket"
        );
        assert!(
            PAGE.contains("Shows hardware or software timestamps once on."),
            "PTP off does not say when the mechanism will be known"
        );
        assert!(
            !PAGE.contains("Timestamping is decided when the follower opens its socket."),
            "the pre-enable explanation is back, and it read as a warning (UI-08)"
        );
    }

    /// PTP-05, ADR 0030 §9: the scanner turns "you must already know your
    /// domain" into a list.
    ///
    /// It is a section of its own rather than part of the clock panel,
    /// because the panel answers "what is my clock doing" and this
    /// answers "what is out there" — and an operator reaching for this
    /// usually has no clock yet.
    #[test]
    fn the_operator_can_find_out_which_domains_have_grandmasters() {
        assert!(PAGE.contains("<section id=\"ptp-scan-section\">"));
        assert!(PAGE.contains("Find grandmasters"));
        for control in [
            "ptp-scan-go",
            "ptp-scan-seconds",
            "ptp-scan-rows",
            "ptp-scan-advice",
            "ptp-scan-counts",
        ] {
            assert!(PAGE.contains(control), "the scanner has no {control}");
        }
        // Read from the machine service's own control channel, beside the
        // status route and derived from the same constant.
        assert!(
            PAGE.contains("PTP_URL + '-scan?seconds='"),
            "the scan is not read from the node service's own route"
        );
        // Every field ADR 0030 §9 names has a column.
        for column in [
            "Domain",
            "Grandmaster",
            "Pri&nbsp;1",
            "Pri&nbsp;2",
            "Class",
            "Steps",
            "Timescale",
        ] {
            assert!(
                PAGE.contains(&format!("<th>{column}</th>"))
                    || PAGE.contains(&format!("<th class=\"num\">{column}</th>")),
                "the scan table has no {column} column"
            );
        }
    }

    /// **On request only.** A scan is a bounded listen with a person
    /// waiting at the end of it; a page that started one on a timer would
    /// be a permanent second listener on the wire, which is the thing the
    /// brief is at pains to avoid.
    #[test]
    fn the_scanner_never_runs_itself() {
        assert!(
            !PAGE.contains("poll(renderPtpScan") && !PAGE.contains("poll(ptpScan"),
            "the scanner is on a timer"
        );
        assert!(
            PAGE.contains("$('ptp-scan-go').onclick"),
            "nothing but a button starts a scan"
        );
    }

    /// The list is only worth having if it can be *acted* on: each row
    /// fills the domain box in, which is the whole errand an operator
    /// came here for.
    #[test]
    fn a_scan_row_sets_the_domain_it_found() {
        assert!(
            PAGE.contains("'Use domain ' + master.domain"),
            "a scan row offers no way to use what it found"
        );
        assert!(
            PAGE.contains("$('ptp-domain').value = master.domain;"),
            "the row's action does not reach the domain field"
        );
    }

    /// A grandmaster on an arbitrary timescale keeps time that is a
    /// counter since it started — legal, and not traceable to real time.
    /// PTP-01 found it on this bench, and it belongs in front of anyone
    /// choosing a domain rather than in a commit message.
    #[test]
    fn the_scan_says_whether_a_masters_time_is_traceable() {
        assert!(
            PAGE.contains("master.traceable ? 'PTP' : 'arbitrary'"),
            "the scan does not say whether a master's timescale is traceable"
        );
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
            PAGE.contains("api/v1/nodes/forget") && PAGE.contains("Forget this device"),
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
            PAGE.contains("api/v1/ps/stop"),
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

    /// R-33: the "no NMOS node is running" dead end. The operator who just
    /// fixed the NMOS link is looking at this dropdown, not the NMOS page,
    /// so the restart-to-pick-this-up sentence has to be shown right here
    /// too, not only on the page they came from.
    #[test]
    fn the_nmos_link_dropdown_can_say_a_restart_is_needed() {
        assert!(
            PAGE.contains("<p class=\"advice hidden\" id=\"set-node-interface-restart\">"),
            "there is nowhere beside the dropdown to say a restart would pick up the change"
        );
        assert!(
            PAGE.contains("data.settings.node.restart_note"),
            "the page never reads the note the server computed"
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
        assert!(PAGE.contains("api/v1/sdp/describe"));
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
        for route in [
            "api/v1/streams",
            "api/v1/streams/save",
            "api/v1/streams/forget",
        ] {
            assert!(PAGE.contains(route), "the page never calls {route}");
        }
    }

    /// R-03: the operator is never guessing which source a value came
    /// from.
    #[test]
    fn the_page_says_which_mode_it_is_working_in() {
        assert!(PAGE.contains("mode-badge"));
        // UI-09: what the mode means is the badge's hover, never a
        // paragraph opening the section.
        assert!(PAGE.contains("badge.title = data.mode.explanation;"));
        assert!(!PAGE.contains("id=\"settings-mode\""));
    }

    /// R-02: a stale tab must say so, unmistakably — the bug was an
    /// operator pressing Watch three times against a page whose server was
    /// long gone and seeing nothing at all.
    #[test]
    fn a_dead_server_gets_an_overlay_no_reader_could_mistake_for_a_live_page() {
        assert!(PAGE.contains("id=\"dead-overlay\""));
        assert!(PAGE.contains("LunaLux is not running"));
        assert!(PAGE.contains("function heartbeat()"));
    }

    /// R-51, bench day 3.5: Quit LunaLux, reopen, and the window said
    /// "bench is not running". The cover names LunaLux, never Bench, and
    /// LunaLux Settings' window (and only it) offers to start it.
    #[test]
    fn the_not_running_cover_says_lunalux_and_offers_start_in_the_window() {
        let start = PAGE.find("id=\"dead-overlay\"").expect("the cover");
        let end = start + PAGE[start..].find("</div>\n</div>").expect("its end");
        let cover = &PAGE[start..end];
        assert!(!cover.to_lowercase().contains("bench"), "{cover}");
        assert!(cover.contains("lunalux-settings:start"), "{cover}");
        assert!(cover.contains(">Start LunaLux</button>"), "{cover}");
        assert!(PAGE.contains("IN_SETTINGS_WINDOW = /LunaLuxSettings/"));
    }

    /// R-51: another machine's page says whose it is in a bar that never
    /// scrolls away ("the yellow bar gets scrolled off the top of the
    /// screen and is useless"), with a Back button, above even the
    /// not-answering cover; and its title is "LunaLux Settings — <machine>".
    #[test]
    fn another_machines_page_keeps_its_name_and_back_on_screen() {
        let rule = PAGE
            .split("\n  .remote-banner {")
            .nth(1)
            .and_then(|rest| rest.split('}').next())
            .expect("the bar's rule");
        assert!(rule.contains("position: sticky; top: 0"), "{rule}");
        assert!(rule.contains("z-index: 10000"), "{rule}");
        // Above the cover's own z-index.
        assert!(PAGE.contains(".dead-overlay { position: fixed; inset: 0; z-index: 9999;"));
        // First in the page, so nothing above it scrolls it away.
        let bar = PAGE.find("<div class=\"remote-banner").expect("the bar");
        let header = PAGE.find("<header>").expect("the header");
        assert!(bar < header);
        assert!(PAGE.contains("<button type=\"button\" id=\"remote-back\""));
        assert!(PAGE.contains("location.href = '/#machines'"));
        assert!(PAGE.contains("document.title = 'LunaLux Settings — ' + data.machine"));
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
            "patch-from-chip",
            "connections-result",
        ] {
            assert!(PAGE.contains(control), "the page has no {control} control");
        }
        for route in [
            "api/v1/connections",
            "api/v1/connections/patch",
            "api/v1/connections/unpatch",
            // N-21: a source row's switch, and a device's Turn all on.
            "api/v1/connections/switch",
            "api/v1/connections/switch-all",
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
        // UI-02 supersedes R-34's label rule here. R-34 kept the source's
        // name on the button because the destination was implicit in the
        // row; the owner's answer at the 2026-09-20 bench was that the
        // source is implicit too, once the banner names it, and that N
        // rows repeating it is what made the buttons three times row
        // height. So the face of the button is now just the verb — and the
        // full sentence naming both ends survives where it costs no space,
        // in the title an operator sees on hover.
        // N-28: both ends host first.
        assert!(PAGE.contains(
            "`Patch ${hostFirst(PATCH_FROM.nodeLabel, PATCH_FROM.name)} to \
             ${hostFirst(node.label, destination.name)}`"
        ));
    }

    #[test]
    fn the_timing_page_draws_from_this_machines_logs_with_nothing_fetched_from_outside() {
        // TOOL-05: a page of its own, reached from the nav, reading the
        // results folder through the page's own API — relative, so it
        // works through N-12's proxy — and saving what it draws.
        assert!(PAGE.contains("<a href=\"#timing\" data-section=\"timing\">Timing</a>"));
        assert!(PAGE.contains("<section id=\"section-timing\" class=\"page\">"));
        assert!(PAGE.contains("'tests', 'timing',"));
        assert!(PAGE.contains("getJSON('api/v1/timing')"));
        assert!(PAGE.contains("fetch('api/v1/timing/log?id=' + encodeURIComponent(log.id))"));
        assert!(PAGE.contains("canvas.toBlob("));
        assert!(PAGE.contains("'Save PNG'"));
        // Plain canvas, no packages: the page is one file with nothing to
        // fetch from the internet (a bench room has no route to it).
        assert!(!PAGE.contains("<script src="));
    }

    /// The `.hidden` utility must be declared after every class rule that
    /// sets its own `display`, because they share its specificity and the
    /// later declaration wins. Declared earlier it loses silently: the
    /// element keeps its `display: flex` and stays on screen while every
    /// bit of markup and JS believes it is hidden.
    ///
    /// This has bitten four times — `.run-indicator` and `.dead-overlay`
    /// carry one-off `.x.hidden` patches from earlier rounds, R-34's
    /// "Patching from:" chip shipped permanently visible and empty, and
    /// `.mode` would have shown an empty pill the first time the badge had
    /// no text. Ordering fixes all of them at once, including rules nobody
    /// has written yet, so it is worth a test rather than a comment.
    #[test]
    fn the_hidden_rule_is_declared_last() {
        let css = PAGE.split("</style>").next().expect("a stylesheet");
        let hidden = css
            .find("\n  .hidden { display: none; }")
            .expect("the generic .hidden utility rule");
        for (offset, _) in css.match_indices("display:") {
            if offset <= hidden {
                continue;
            }
            // Find the selector this declaration belongs to.
            let selector_start = css[..offset].rfind('}').map_or(0, |i| i + 1);
            let selector = css[selector_start..offset].trim();
            assert!(
                !selector.starts_with('.') || selector.contains(".hidden"),
                "`{}` sets a display after `.hidden` is declared, so it wins on \
                 equal specificity and `.hidden` will not hide it — move `.hidden` \
                 back to the end of the stylesheet, or give this one its own \
                 `.x.hidden` rule",
                selector.lines().next().unwrap_or(selector)
            );
        }
    }

    /// R-34: "select a source, then every destination is one click" — the
    /// owner's own description of how a broadcast routing panel works. Each
    /// destination row gets its own Patch action, disabled with the same
    /// refusal vocabulary the panel already uses elsewhere until a source
    /// is chosen, and wired to the same route the old bottom-of-panel
    /// button used.
    #[test]
    fn each_destination_row_carries_its_own_patch_button() {
        let start = PAGE
            .find("function drawDestination")
            .expect("drawDestination exists");
        let end = start
            + PAGE[start..]
                .find("\nfunction updatePatchFromChip")
                .expect("drawDestination ends before the chip updater");
        let body = &PAGE[start..end];
        assert!(
            body.contains("take.className = 'take'"),
            "the destination row has no per-row Patch button"
        );
        assert!(
            body.contains("Pick a source first"),
            "the per-row button gives no reason for being disabled without a source"
        );
        assert!(
            body.contains("does not take routing changes yet"),
            "the per-row button does not reuse the panel's existing refusal vocabulary"
        );
        assert!(
            body.contains("api/v1/connections/patch") && body.contains("to_node: node.key"),
            "the per-row button is not wired to patch this destination"
        );
        // Unpatch is unchanged: still per-destination, still its own button.
        assert!(body.contains("api/v1/connections/unpatch"));
    }

    /// R-34: the selected source survives a patch — this is what turns
    /// one-to-many routing into a click per destination instead of a
    /// re-pick per destination — and stays visible near the top of the
    /// panel so an operator scrolled down to a distant destination is never
    /// guessing what they chose. Only an explicit re-click, via the chip's
    /// own clear affordance, gives it up.
    #[test]
    fn the_chosen_source_survives_a_patch_and_only_clears_on_request() {
        assert!(PAGE.contains("id=\"patch-from-chip\""));
        assert!(PAGE.contains("Patching from:"));
        let start = PAGE
            .find("function drawDestination")
            .expect("drawDestination exists");
        let end = start
            + PAGE[start..]
                .find("\nfunction updatePatchFromChip")
                .expect("drawDestination ends before the chip updater");
        assert!(
            !PAGE[start..end].contains("PATCH_FROM = null"),
            "a per-row patch must not clear the selected source"
        );
        assert!(PAGE.contains("$('patch-from-chip-clear').onclick"));
    }

    /// UI-06, bench 2026-09-27: after the OBS output switched codec,
    /// Patch stayed greyed until another source was clicked and back —
    /// the choice kept the media type it had when it was clicked. Every
    /// render now reads the chosen source again from what the poll says.
    #[test]
    fn the_chosen_source_is_judged_by_what_it_sends_now() {
        let start = PAGE
            .find("function renderConnections(data) {")
            .expect("renderConnections exists");
        let end = start
            + PAGE[start..]
                .find("\nfunction stillThere(")
                .expect("renderConnections ends before stillThere");
        assert!(
            PAGE[start..end].contains("PATCH_FROM = rejudged(PATCH_FROM);"),
            "the choice must be re-read on every render"
        );
        // N-20: and what it sends includes its datagram size.
        assert!(
            PAGE.contains("mediaType: source.media_type || null, maxUdp: source.max_udp || null};")
        );
    }

    /// UI-06: a pictures-only page (Video) patches without moving the
    /// audio; Both, the default, carries it (NMOS-FIX-01). The choice is
    /// this browser's, so two engineers each keep their own.
    #[test]
    fn a_video_only_page_leaves_the_audio_where_it_is() {
        assert!(
            draw_destination().contains("follow_audio: ESSENCES === 'both',"),
            "the patch says whether the sound follows"
        );
        assert!(PAGE.contains("data-essences=\"both\""));
        assert!(PAGE.contains("data-essences=\"video\""));
        assert!(PAGE.contains("data-essences=\"audio\""));
        assert!(PAGE.contains("localStorage.getItem(ESSENCES_KEY)"));
        assert!(PAGE.contains("return ESSENCE_CHOICES.includes(saved) ? saved : 'both';"));
    }

    /// R-34: "do not keep two competing patch affordances" — the bottom
    /// bar's single Patch button and its "Start again" clear are gone now
    /// that every destination row carries its own.
    #[test]
    fn the_bottom_patch_bar_is_gone_in_favour_of_the_per_row_button() {
        assert!(!PAGE.contains("id=\"connections-patch\""));
        assert!(!PAGE.contains("id=\"connections-clear\""));
    }

    /// R-34: "reduce the scrolling itself where it is cheap" — each
    /// column's own header stays on screen while its list scrolls past it,
    /// so the operator always knows which half of the patchbay they are in.
    #[test]
    fn each_pick_columns_header_is_sticky() {
        assert!(PAGE.contains(".pick h3 { position: sticky; top: 0;"));
    }

    /// UI-01 Part 1: selecting a source lengthens every destination row's
    /// Patch label ("Patch" -> "Patch <source name> here"). `.port-row .port`
    /// and its buttons used to be `min-width: 0` next to `flex: none`, so
    /// the entire squeeze from a long label landed on the info column — its
    /// text collapsed to one word per line, and `align-items: stretch` (the
    /// row's cross-axis rule, kept for the big-click-target reason R-34
    /// recorded) handed that inflated height straight back to the buttons,
    /// producing a page-quarter block that overlapped the node list. Both
    /// sides need a bound: a floor under the info column so its text cannot
    /// collapse to a single-word column, and a ceiling over the buttons so a
    /// long label wraps within its own box instead of demanding the row's
    /// entire width.
    #[test]
    fn a_destination_rows_patch_button_is_bounded_when_its_label_grows() {
        assert!(
            PAGE.contains(".port-row .port { margin-bottom: 0; flex: 1 1 140px; min-width: 140px;"),
            "the info column beside a destination's Patch button has no width floor \
             — a long selected-source label will squeeze it back to one word per line"
        );
        let start = PAGE
            .find(".port-row button.unpatch, .port-row button.take {")
            .expect("the take/unpatch button rule");
        let end = start + PAGE[start..].find('}').expect("the rule closes");
        let rule = &PAGE[start..end];
        assert!(
            rule.contains("max-width"),
            "the per-row Patch/Unpatch buttons have no width ceiling — a long \
             selected-source label will grow them into a page-quarter block"
        );
        assert!(
            !rule.contains("flex: none"),
            "`flex: none` never shrinks — the entire squeeze from a long label \
             would land back on `.port-row .port` alone"
        );
    }

    /// UI-02: the whole of a destination's action is the word for it. The
    /// owner's complaint was that every row repeated the selected source
    /// ("Patch LunaLux (10.0.0.100).Pattern 1 here" x N rows), which made
    /// the buttons roughly three times the size they need to be and said
    /// the same fact nine times. The source is named once, in the banner.
    ///
    /// Source text cannot see a colour or a height, so this test pins only
    /// what it can — that no interpolation is left on either label. The
    /// rendered proof (green/red, 84px buttons, rows halved) is in the
    /// brief's SESSION-NOTES, per R-29.
    #[test]
    fn a_destination_rows_action_says_only_patch_or_unpatch() {
        let body = draw_destination();
        assert!(
            body.contains("take.textContent = 'Patch';")
                && body.contains("stop.textContent = 'Unpatch';"),
            "a destination's action must read exactly Patch or Unpatch"
        );
        assert!(
            !body.contains("`Patch ${PATCH_FROM.name} here`")
                && !body.contains("Patch ${PATCH_FROM.name} here"),
            "the selected source's name is back on every destination row's \
             button — that is the redundancy UI-02 removed, and it is what \
             made the buttons three times row height"
        );
        // The full sentence still exists, in the tooltip, where it is free.
        assert!(
            body.contains("take.title = refusal ||"),
            "the button dropped its label without keeping the long form \
             anywhere — hover is where that sentence belongs now"
        );
    }

    /// UI-02: green = patch, red = unpatch — the routing-panel convention
    /// the owner asked for by name. `--action-ink` exists because --good
    /// and --bad are bright in the dark theme and dark in the light one,
    /// so the text on a filled button has to flip with them; the page's
    /// older `button.primary` hardcodes its ink and is not a model to copy.
    #[test]
    fn the_row_action_is_green_to_patch_and_red_to_unpatch() {
        assert!(
            PAGE.contains(".port-row button.take { background: var(--good); }"),
            "Patch is not green"
        );
        assert!(
            PAGE.contains(".port-row button.unpatch { background: var(--bad); }"),
            "Unpatch is not red"
        );
        assert!(
            PAGE.contains("--action-ink: #08121b;") && PAGE.contains("--action-ink: #ffffff;"),
            "the ink on a filled action button does not follow the theme, so one \
             of light or dark will render it unreadably low-contrast"
        );
    }

    /// **UI-03: a receiver that is receiving always offers Unpatch.**
    ///
    /// This is the bench bug of 2026-09-23. UI-02 gated the red button on
    /// recognising *which* source the row was carrying — `destination.receiving
    /// && node.can_be_routed && (!PATCH_FROM || carryingChoice)` — and at the
    /// bench the recognition missed. The row's own text said it was
    /// receiving, the button stayed green "Patch", and there was no way to
    /// free the receiver from the page at all; the owner had to route
    /// something else over it.
    ///
    /// So the rule the page must never lose: **the Unpatch affordance
    /// depends on the receiver's state and nothing else.** Not on what is
    /// selected, not on whether the controller could work out who is
    /// sending. Anything that ANDs `carryingChoice` (or `PATCH_FROM`) back
    /// into that condition reintroduces the bug.
    #[test]
    fn a_receiving_row_always_offers_to_unpatch_it() {
        let body = draw_destination();
        assert!(
            body.contains("const busy = destination.receiving && node.can_be_routed;"),
            "the row's state is no longer read straight off the receiver — \
             UI-03's whole finding was a button that followed the selection \
             instead of the box"
        );
        assert!(
            body.contains("if (busy) {"),
            "Unpatch is not drawn from the receiver's own state"
        );
        // The negative half, and the one worth keeping: the old gate must
        // not creep back in.
        assert!(
            !body.contains("(!PATCH_FROM || carryingChoice)"),
            "Unpatch is gated on the selection again — that is exactly the \
             UI-03 bug, where a patched row kept a green Patch button"
        );
    }

    /// UI-03: the identity check that replaced UI-02's string compare.
    ///
    /// UI-02 had only the sentence `connections.rs` writes for a row
    /// ("<sender> on <node>") and had to rebuild it in JavaScript to ask
    /// "is this the source I picked?", which coupled the page to a format
    /// string in a file it cannot see — and flagged that as its one
    /// fragility. `DestinationView` now carries the attributed sender's
    /// node key and id, so the comparison is an identity. The string
    /// compare stays as a fallback and nothing else: a page served by an
    /// older build should degrade to UI-02's behaviour, not to none.
    #[test]
    fn the_row_knows_its_source_by_identity_rather_than_by_its_name() {
        let body = PAGE
            .split("function carrying(destination, choice) {")
            .nth(1)
            .expect("the page asks whether a row is carrying the chosen source");
        assert!(
            body.contains("destination.source_node === choice.node")
                && body.contains("destination.source_id === choice.id"),
            "the row still identifies its source by name, which is the compare \
             that missed at the bench"
        );
        assert!(
            body.contains("`${choice.name} on ${choice.nodeLabel}`"),
            "the older answer shape has no fallback, so a page served by a \
             build without source_node would lose the comparison entirely"
        );
    }

    /// UI-03: a refused unpatch — the wedged receiver that answers 400 —
    /// must not leave a dead button behind.
    ///
    /// The trap is specific and it is not hypothetical: a refusal changes
    /// nothing on the box, so the re-read that follows returns a
    /// byte-identical answer, so `changed()` says no and the panel does
    /// **not** re-render. A button disabled on the way in is therefore
    /// never rebuilt, and the operator is left looking at a greyed-out
    /// control with the reason for the refusal beside it and no way to try
    /// again. Both actions re-enable themselves in a `finally`, so this
    /// holds for a thrown fetch too.
    #[test]
    fn a_refused_action_gives_the_button_back() {
        let body = draw_destination();
        assert!(
            body.matches("} finally {").count() == 2,
            "one of the row's actions can leave its button disabled after a \
             refusal, and a refusal is exactly when the panel does not \
             re-render"
        );
        assert!(
            body.contains("stop.disabled = false;"),
            "Unpatch never comes back after it is refused"
        );
    }

    /// UI-03: the page must not believe an action it has only *sent*.
    ///
    /// `/api/v1/connections/patch` returns when the box has confirmed the
    /// change, but the panel's picture is rebuilt by a background thread
    /// that walks every node — `refresh_now` asks for that walk, it does
    /// not wait for it. A single read straight after the POST therefore
    /// often returns the picture from before the change, and the row would
    /// sit wrong until the next five-second poll: the "a patch that took a
    /// moment" half of the brief.
    #[test]
    fn an_action_reads_the_routing_back_until_it_has_changed() {
        let body = PAGE
            .split("async function settleConnections() {")
            .nth(1)
            .expect("an action settles the routing rather than reading it once");
        assert!(
            body.contains("for (const wait of ["),
            "the re-read happens once, which is the read that races the rebuild"
        );
        let row = draw_destination();
        assert!(
            row.matches("await settleConnections();").count() == 2,
            "an action still takes the first answer it gets"
        );
        assert!(
            !row.contains("await refreshConnections();"),
            "an action still reads the routing exactly once after changing it"
        );
    }

    /// UI-02: the source is named once, and this is the once. It gained the
    /// node it is on now that no row repeats the choice — two boxes can
    /// both publish a "Pattern Sender", and the banner is the only thing
    /// left that tells them apart.
    #[test]
    fn the_banner_names_the_chosen_source_and_the_box_it_is_on() {
        assert!(PAGE.contains("id=\"patch-from-chip-where\""));
        assert!(
            PAGE.contains("$('patch-from-chip-where').textContent ="),
            "the banner's node label is never filled in"
        );
    }

    /// UI-01 Part 2: a real fleet (two Macs, two converters, several ports
    /// each) does not fit on screen as two long flat lists, so every
    /// node-group is a collapsible `<details>`. Like R-29's selection
    /// survival, the collapsed state must not be a per-render local:
    /// `drawPorts` tears the whole column down and rebuilds it every 5s
    /// poll, so anything not held outside `drawNode` would silently reopen
    /// on the very next refresh — the opposite of what collapsing a node
    /// the operator is not routing right now is for.
    #[test]
    fn a_collapsed_node_group_survives_the_next_refresh() {
        assert!(
            PAGE.contains("const COLLAPSED_NODES = new Set();"),
            "collapse state must live outside drawNode/renderConnections, or a \
             5s poll (R-29) would reopen every node the operator just collapsed"
        );
        let start = PAGE.find("function drawNode").expect("drawNode exists");
        let end = start
            + PAGE[start..]
                .find("\nfunction drawSource")
                .expect("drawNode ends before drawSource");
        let body = &PAGE[start..end];
        assert!(
            body.contains("document.createElement('details')"),
            "each node-group must be a real <details> element so it can collapse"
        );
        assert!(
            body.contains("COLLAPSED_NODES.has(collapseKey)"),
            "drawNode must read the persisted collapse state back rather than \
             always opening"
        );
        assert!(
            body.contains("addEventListener('toggle'"),
            "drawNode must write the operator's toggle back into COLLAPSED_NODES, \
             or a click would not outlive the next refresh"
        );
    }

    /// V-06: the Viewer tab opens LunaLux Viewer and links to its page;
    /// the viewer slots — their cards, their paste door and their setting
    /// — are gone.
    #[test]
    fn the_viewer_tab_opens_viewer_and_offers_no_slots() {
        assert!(PAGE.contains("Viewer windows are made in LunaLux Viewer."));
        assert!(PAGE.contains("id=\"viewer-open\""));
        assert!(PAGE.contains("'api/v1/viewer/open'"));
        assert!(PAGE.contains("id=\"viewer-settings\""));
        for gone in ["api/v1/slots", "slot-list", "set-slots", "slot-target"] {
            assert!(!PAGE.contains(gone), "{gone} is still on the page");
        }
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

    /// R-31: a hidden tab must stop polling, not merely slow down — the
    /// owner's four forgotten tabs were still forking `ps` and repainting
    /// while behind another window. `document.visibilityState` is the only
    /// signal a page has for "nobody could be looking at this", and it has
    /// to gate every one of the recurring polls, not just one of them.
    #[test]
    fn a_hidden_tab_stops_every_poll_and_a_visible_one_restarts_them_at_once() {
        assert!(
            PAGE.contains("document.visibilityState"),
            "nothing on the page reads whether the tab is hidden"
        );
        assert!(
            PAGE.contains("addEventListener('visibilitychange'"),
            "nothing reacts when the tab is hidden or shown"
        );
        assert!(
            PAGE.contains("function stopPolling()") && PAGE.contains("function startPolling("),
            "hiding and showing the tab has nothing to stop or restart"
        );
        // Every poll started at the bottom of the file goes through the
        // shared registry — a `setInterval` started on its own would keep
        // running while the tab is hidden.
        assert!(
            !PAGE.contains("setInterval("),
            "a poll still uses its own setInterval, so hiding the tab cannot stop it"
        );
        for refresh in [
            "heartbeat",
            "refreshStatus",
            "refreshRun",
            "refreshWatch",
            "refreshDemo",
            "refreshConnections",
            "refreshInterfaceList",
            "refreshPs",
        ] {
            assert!(
                PAGE.contains(&format!("poll({refresh}")),
                "{refresh} is not registered with the pausable poller"
            );
        }
    }

    /// R-31 review: stopping and restarting must not leave a poller with
    /// two chains. While a poller's `fn()` is in flight its `timer` still
    /// holds the already-fired handle, so `stopPolling` nulling it and
    /// `startPolling` scheduling a fresh chain can race the in-flight
    /// continuation into rescheduling as well — one hidden/visible flip
    /// caught mid-fetch and that poller runs at double rate for the life
    /// of the page. An epoch the chain carries is what tells a stale
    /// continuation it no longer owns its poller.
    #[test]
    fn a_stopped_chain_cannot_reschedule_itself_after_polling_restarts() {
        assert!(
            PAGE.contains("let POLL_EPOCH = 0;"),
            "the poll registry needs an epoch to invalidate in-flight chains"
        );
        assert!(
            PAGE.contains("POLL_EPOCH += 1;"),
            "stopPolling must bump the epoch — clearing timers cannot reach a \
             poller between fn() and its .finally"
        );
        assert!(
            PAGE.contains("if (PAGE_HIDDEN || epoch !== POLL_EPOCH) return;"),
            "both the entry and the continuation must bail on a stale epoch, \
             and must do so without touching p.timer"
        );
        assert!(
            !PAGE.contains("p.timer = PAGE_HIDDEN ? null : setTimeout"),
            "the old unguarded continuation must be gone"
        );
    }

    /// The heartbeat drives the "Bench is gone" overlay
    /// (`HEARTBEAT_MISSES_BEFORE_DEAD`), so a tab that paused while hidden
    /// must not count the paused stretch as missed beats and flash that
    /// overlay the moment it is looked at again.
    #[test]
    fn waking_from_hidden_resets_the_heartbeat_before_judging_it_again() {
        let start = PAGE
            .find("addEventListener('visibilitychange'")
            .expect("the visibility handler exists");
        let end = start
            + PAGE[start..]
                .find("});")
                .expect("the visibility handler has a body");
        let handler = &PAGE[start..end];
        assert!(
            handler.contains("heartbeatMisses = 0"),
            "waking from hidden does not reset the miss counter: {handler}"
        );
        assert!(
            handler.contains("startPolling(true)"),
            "waking from hidden does not do an immediate refresh: {handler}"
        );
    }

    /// R-31: "only touch the DOM when something changed." Every poller that
    /// redraws a panel with an `innerHTML` teardown compares the payload it
    /// just fetched against the last one it rendered first, so an idle tick
    /// with nothing new never reaches that teardown.
    #[test]
    fn a_refresh_skips_its_own_render_when_the_payload_has_not_changed() {
        assert!(PAGE.contains("function changed(key, data, omit)"));
        for pair in [
            ("refreshStatus", "renderStatus"),
            ("refreshRun", "renderRun"),
            ("refreshWatch", "renderWatchSection"),
            ("refreshDemo", "renderDemo"),
            ("refreshConnections", "renderConnections"),
            ("refreshPs", "renderPs"),
        ] {
            let (refresh, render) = pair;
            let start = PAGE
                .find(&format!("async function {refresh}("))
                .unwrap_or_else(|| panic!("{refresh} does not exist"));
            let end = start
                + PAGE[start..]
                    .find("\n}")
                    .unwrap_or_else(|| panic!("{refresh} has no closing brace"));
            let body = &PAGE[start..end];
            assert!(
                body.contains("changed(") && body.contains(render),
                "{refresh} redraws {render} without checking whether the payload changed: {body}"
            );
        }
    }

    /// R-31: "a 1-second poll should have to justify itself." refreshRun
    /// and refreshDemo only need that cadence while there is something
    /// actually measuring or sending to watch in real time — idle, they
    /// fall back like the rest of the page.
    #[test]
    fn the_two_one_second_polls_slow_down_once_theres_nothing_to_watch() {
        for refresh in ["refreshRun", "refreshDemo"] {
            assert!(
                PAGE.contains(&format!("poll({refresh}, () =>")),
                "{refresh} still polls at a flat cadence regardless of whether anything is running"
            );
        }
    }

    /// Every field the sender panel's script reaches for must exist in the
    /// card template, and vice versa.
    ///
    /// This is the one way a template-and-clone panel breaks that nothing
    /// else here would catch: `$f(card, 'demo-with')` against a template
    /// that spells it `demo-where` is not a compile error, not a parse
    /// error, and not a failing request — it is a silently blank panel on
    /// the machine of whoever opens the page. Both directions are checked,
    /// because a field in the template that nothing drives is a control an
    /// operator can set that goes nowhere.
    #[test]
    fn every_field_the_sender_panel_drives_is_one_its_template_has() {
        let named = |text: &str, pattern: &str| -> Vec<String> {
            let mut found: Vec<String> = Vec::new();
            let mut rest = text;
            while let Some(at) = rest.find(pattern) {
                rest = &rest[at + pattern.len()..];
                let end = rest
                    .find(['\'', '"'])
                    .expect("a field name is a quoted string");
                let name = &rest[..end];
                if !found.iter().any(|f| f == name) {
                    found.push(name.to_string());
                }
            }
            found
        };
        let driven = named(PAGE, "$f(card, '");
        assert!(
            driven.len() > 20,
            "the panel drives only {driven:?} — this test is no longer finding them"
        );
        let template = PAGE
            .split_once("<template id=\"demo-sender-template\">")
            .expect("the card template exists")
            .1
            .split_once("</template>")
            .expect("the card template ends")
            .0;
        for field in &driven {
            assert!(
                template.contains(&format!("data-f=\"{field}\"")),
                "the script drives {field}, which the card template does not have"
            );
        }
        // Scanned in the template rather than the whole page: `$f`'s own
        // selector builds `data-f="` out of a variable, and would read as
        // a field with no name.
        for field in named(template, "data-f=\"") {
            assert!(
                driven.contains(&field),
                "the card template has {field}, which nothing on the page drives"
            );
        }
    }

    /// R-31: the operator who is actually looking at Run output or a Watch
    /// session must not see it get slower because the idle-cost fix
    /// touched the same code path.
    ///
    /// The senders' half reads a flag rather than one session's `finished`
    /// (G-02): *any* row sending is something to watch in real time, and a
    /// page that slowed down because row 1 had stopped would be showing
    /// row 2's counters at a quarter of the rate it used to.
    #[test]
    fn a_live_run_or_demo_still_polls_every_second() {
        assert!(PAGE.contains("(RUN && !RUN.finished) ? 1000"));
        assert!(PAGE.contains("DEMO_LIVE ? 1000"));
        assert!(
            PAGE.contains("if (sender.state && !sender.state.finished) DEMO_LIVE = true;"),
            "nothing sets DEMO_LIVE from the rows, so the fast cadence can never start"
        );
    }

    /// G-02: the panel is a card per sender, and the cards are built once
    /// rather than redrawn on every poll.
    ///
    /// The single panel was static HTML with only its status half
    /// refreshed, which is what let an operator type a destination while a
    /// run was going. Cards rebuilt on each tick would wipe whatever was
    /// half-typed in one — worse than the old behaviour, and invisible in
    /// any test that only checks the numbers arrive.
    #[test]
    fn each_sender_gets_its_own_card_and_the_cards_are_not_redrawn_under_the_operator() {
        assert!(
            PAGE.contains("<template id=\"demo-sender-template\">"),
            "the sender card has no template to be built from"
        );
        assert!(
            PAGE.contains("id=\"demo-senders\""),
            "there is nowhere to put the sender cards"
        );
        // Every control the panel's script drives, by the name the
        // template gives it — a sender that cannot be started or stopped
        // from the page is not this brief's acceptance criterion.
        for control in [
            "demo-pattern",
            "demo-group",
            "demo-channel",
            "demo-start",
            "demo-stop",
        ] {
            assert!(
                PAGE.contains(&format!("data-f=\"{control}\"")),
                "the sender card has no {control} control"
            );
        }
        // The one rebuild there is, guarded by the row list rather than run
        // every tick — and guarded by the *names*, not by how many there
        // are: ADR 0024 lets an operator rename a row without changing the
        // count, and a card still showing the old name would be offering
        // something this machine no longer advertises.
        assert!(
            PAGE.contains("if (shape !== DEMO_SHAPE) {"),
            "the sender cards are rebuilt without checking whether anything changed"
        );
        assert!(
            PAGE.contains("const shape = senders.map((s) => s.label).join("),
            "the rebuild is guarded by a count, which a rename would slip past"
        );
        let start = PAGE
            .find("function renderDemoSender(")
            .expect("the per-card update exists");
        let end = start
            + PAGE[start..]
                .find("\n}")
                .expect("renderDemoSender has a closing brace");
        assert!(
            !PAGE[start..end].contains("innerHTML"),
            "updating a live card tears its own form down: {}",
            &PAGE[start..end]
        );
    }

    /// R-31, found by actually watching a live tab through Chrome's own
    /// devtools rather than by reading the diff: `/api/v1/status`'s
    /// `checked_at` field is refreshed by the background status poller
    /// every three seconds (`app.rs`'s `POLL_INTERVAL`) whether or not
    /// anything it reports changed, and nothing on the page ever reads it.
    /// Left in the comparison, it would make every status payload compare
    /// different from the last and quietly defeat "only touch the DOM when
    /// something changed" for the page's busiest panel — an idle tab would
    /// still rebuild the channels grid once every three seconds, forever.
    #[test]
    fn the_status_diff_ignores_the_field_nothing_on_the_page_reads() {
        assert!(
            !PAGE.contains(".checked_at"),
            "the page reads a .checked_at property now — the diff exclusion this test pins may \
             no longer be safe, and should be reconsidered rather than just widened"
        );
        assert!(
            PAGE.contains("changed('status', data, ['checked_at'])"),
            "refreshStatus no longer excludes the field that changes on every poll regardless \
             of what the operator would see differently"
        );
    }

    /// One of the page's site-token word lists (N-25), as the page splits it.
    fn token_words(name: &str) -> Vec<&'static str> {
        let start = PAGE
            .find(&format!("const {name} = `"))
            .unwrap_or_else(|| panic!("the page has {name}"))
            + name.len()
            + 10;
        let end = start + PAGE[start..].find('`').expect("the list ends");
        PAGE[start..end].split_whitespace().collect()
    }

    /// The owner, 2026-10-02: a token "humans can remember and talk about
    /// on headset", "one word and lowercase", with no words "difficult to
    /// spell". What a test can hold: the shape, the sizes, and the
    /// homophones the brief names and their kind.
    #[test]
    fn the_site_token_words_are_short_lowercase_and_distinct() {
        let adjectives = token_words("TOKEN_ADJECTIVES");
        let animals = token_words("TOKEN_ANIMALS");
        for (list, words) in [("adjectives", &adjectives), ("animals", &animals)] {
            assert!(
                (100..=160).contains(&words.len()),
                "about 120 {list}, not {}",
                words.len()
            );
            for word in words.iter() {
                assert!(
                    word.chars().all(|c| c.is_ascii_lowercase()),
                    "{list}: {word:?} is not only a-z"
                );
                assert!(
                    (3..=8).contains(&word.len()),
                    "{list}: {word:?} is not 3-8 letters"
                );
            }
            let unique: std::collections::BTreeSet<_> = words.iter().collect();
            assert_eq!(unique.len(), words.len(), "{list} has a word twice");
        }
        let both: Vec<_> = adjectives.iter().filter(|w| animals.contains(w)).collect();
        assert!(both.is_empty(), "both an adjective and an animal: {both:?}");

        // Each of these has a twin a listener could write instead.
        let homophones = [
            "dear", "deer", "hoarse", "horse", "great", "grate", "bare", "bear", "hare", "hair",
            "whale", "wail", "blue", "blew", "red", "read", "fair", "fare", "plain", "plane",
            "new", "gnu", "knew", "boar", "bore", "flea", "flee", "doe", "dough", "ewe", "moose",
            "mousse", "stork", "stalk", "koi", "coy", "merry", "marry", "teal", "tern", "turn",
            "toad", "towed", "hearty", "hardy", "mussel", "muscle", "lynx", "links",
        ];
        for word in adjectives.iter().chain(animals.iter()) {
            assert!(!homophones.contains(word), "{word:?} has a homophone");
        }

        // Every pairing is one token; a short one is picked again, so
        // nearly all must be long enough or a press could spin.
        let pairs = adjectives.len() * animals.len();
        let long = adjectives
            .iter()
            .flat_map(|a| animals.iter().map(move |b| a.len() + b.len()))
            .filter(|&n| n >= 8)
            .count();
        assert!(
            long * 10 >= pairs * 9,
            "only {long} of {pairs} pairings reach 8 letters"
        );
        assert!(long >= 10_000, "only {long} tokens");
    }

    /// *New token*: the platform's secure generator, and a pairing under
    /// the contract's eight characters picked again rather than offered.
    #[test]
    fn a_new_token_is_picked_securely_and_never_short() {
        let start = PAGE.find("function secureIndex(n) {").expect("secureIndex");
        let end = start
            + PAGE[start..]
                .find("\n$('site-token-save')")
                .expect("the picker comes before Save");
        let picker = &PAGE[start..end];
        assert!(picker.contains("crypto.getRandomValues"));
        assert!(!picker.contains("Math.random"));
        assert!(picker.contains("if (token.length >= 8) return token;"));
        assert!(PAGE.contains("$('site-token').value = newSiteToken();"));
        // Save sends one lowercase word, and refuses spaces in one sentence.
        assert!(PAGE.contains("const token = $('site-token').value.trim().toLowerCase();"));
        assert!(PAGE.contains("toast('A site token is one word, with no spaces.');"));
    }
    /// R-41: no word the operator reads says Bench — not the title, not a
    /// tab, not a heading, not a message (the owner, bench days 3 and 3.5;
    /// UI-09 named the tests' tab Tests). Comments are the page's own
    /// business. A `#bench` link lands on Tests.
    #[test]
    fn nothing_the_operator_reads_says_bench() {
        assert!(PAGE.contains("<a href=\"#tests\" data-section=\"tests\">Tests</a>"));
        assert!(
            PAGE.contains("bench: 'tests'"),
            "a #bench link lands on Tests"
        );
        let mut text = String::new();
        let mut rest = PAGE;
        // Drop HTML and block comments, then line comments.
        while let Some(start) = rest.find("<!--").into_iter().chain(rest.find("/*")).min() {
            text.push_str(&rest[..start]);
            let close = if rest[start..].starts_with("<!--") {
                "-->"
            } else {
                "*/"
            };
            rest = match rest[start..].find(close) {
                Some(end) => &rest[start + end + close.len()..],
                None => "",
            };
        }
        text.push_str(rest);
        let spoken: Vec<&str> = text
            .lines()
            .map(|line| match line.find("// ") {
                Some(i) if !line[..i].ends_with(':') => &line[..i],
                _ => line,
            })
            .filter(|line| line.contains("Bench"))
            .collect();
        assert!(spoken.is_empty(), "{spoken:#?}");
    }
}
