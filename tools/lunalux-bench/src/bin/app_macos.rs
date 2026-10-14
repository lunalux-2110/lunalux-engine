//! `LunaLux.app`'s executable (R-02, R-41): the engine, on screen as the
//! menu-bar item "LunaLux" (R-43, ADR 0033 "The words").
//!
//! R-43 split what LX-07 had made one Dock app in two, because the owner
//! could not select, bring forward or quit a page that lived in a browser
//! tab (bench day, 2026-09-27):
//!
//! - **This process is the engine.** No Dock icon (the bundle is an agent);
//!   a menu-bar item, "LunaLux", with *Open Settings…* and *Quit LunaLux*,
//!   which asks first when anything is on air. Quitting it stops everything
//!   it hosts, as `/api/v1/shutdown` does.
//! - **LunaLux Settings.app is the window** (`settings_macos.rs`): the page
//!   in a WKWebView, in the Dock, closed with ⌘Q while this goes on
//!   sending. Opening this app, or its menu's *Open Settings…*, opens that
//!   one — never another browser tab.
//!
//! A menu-bar wrapper around the same `lunalux_bench` library the CLI
//! (`lunalux-bench`, `src/main.rs`) runs — not a fork of it. Its whole job:
//!
//! 1. Look at whatever is already on the configured port before touching
//!    anything (`probe`). Nothing there → serve. This exact build already
//!    there → adopt it rather than start a silent duplicate. A *different*
//!    build already there → say so and ask, never share the port quietly
//!    (M4-10: a four-day-old bench held a port and answered for tests
//!    nobody knew were running the old binary). Something else on the port
//!    entirely → pick another one and say so.
//! 2. Start the server **in this same process**, on a background thread —
//!    never a spawned child. That is what makes "quit the app" and "the
//!    server is gone, no orphan process holding the port" the same fact:
//!    there is nothing left to leak once this process exits.
//! 3. Open LunaLux Settings on the page (the browser only when Settings.app
//!    is not installed beside it), again whenever it is opened again, and
//!    be gone on Quit LunaLux (LX-07, R-43).
//!
//! macOS only: on every other OS this binary is a one-line stub so
//! `cargo build --workspace` stays green on Linux CI (`Cargo.toml` gates
//! the AppKit dependencies the same way).

// Not `mod probe;` (which, for this file as a bin *root*, would resolve to
// a sibling `src/bin/probe.rs` — and Cargo's autobins discovery would then
// treat that sibling as a *second* binary target of its own, with no
// `main`, and fail the build). The explicit path keeps this helper module
// out of `src/bin/`'s top level entirely.
#[path = "app_macos/engine.rs"]
mod engine;
#[path = "app_macos/probe.rs"]
mod probe;

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!(
        "lunalux-app is LunaLux.app's executable and only runs on macOS — use `lunalux` \
         directly on this platform."
    );
    std::process::exit(1);
}

#[cfg(target_os = "macos")]
fn main() {
    macos::run();
}

#[cfg(target_os = "macos")]
mod macos {
    use std::io::Write;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
    use std::time::Duration;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, ProtocolObject};
    use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSAlert, NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSAlertStyle, NSApplication,
        NSApplicationActivationPolicy, NSApplicationDelegate, NSMenu, NSMenuItem,
        NSRunningApplication, NSStatusBar, NSVariableStatusItemLength,
    };
    use objc2_foundation::{NSBundle, NSNotification, NSObject, NSObjectProtocol, NSString};

    use lunalux_bench::app::App;
    use lunalux_config::Config;

    use super::engine;
    use super::probe::{self, PortState};

    /// What this launch is going to do about the bench's port.
    enum Action {
        /// Nothing usable was there: start the server ourselves.
        Serve(u16),
        /// This exact build is already serving here — open the browser on
        /// it and put up a menu bar item with no server of our own to own
        /// or stop.
        Adopt(u16),
    }

    pub fn run() {
        // R-43: first, while this process is one thread (see the function).
        lunalux_bench::startup::hold_termination_signals();
        let Some(mtm) = MainThreadMarker::new() else {
            eprintln!("lunalux: not on the main thread — cannot start AppKit.");
            std::process::exit(1);
        };
        // Started by LunaLux Settings, which is already showing (or about
        // to show) the page: do not open it a second time.
        let from_settings = std::env::args().any(|a| a == "--from-settings");

        // The one tool allowed to *create* the settings file (main.rs's
        // own doc comment explains why: this is the one an operator opens
        // on a machine that has never been configured).
        let loaded = match Config::open_or_create(None) {
            Ok(loaded) => loaded,
            Err(e) => {
                alert(mtm, "LunaLux could not start", &e.to_string(), &["Quit"]);
                std::process::exit(1);
            }
        };
        for warning in &loaded.warnings {
            eprintln!("lunalux: {} — {warning}", loaded.path.display());
        }
        let config = loaded.config;
        let config_path = loaded.path;

        let Some(action) = decide(mtm, config.bench.port) else {
            // The operator chose Quit from the stale-build dialog.
            std::process::exit(0);
        };

        // The server this process runs, kept so that quitting can take it
        // off the network the way `/api/v1/shutdown` does. `None` when this
        // launch adopted a Bench that was already running.
        let mut served: Option<std::sync::Arc<App>> = None;
        let port = match action {
            Action::Serve(port) => {
                let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
                // L-01, and here for the same reason the NMOS call below
                // is: a switch an operator set on the page must mean the
                // same thing whichever way this machine was started.
                if let Some(note) = lunalux_bench::startup::open_run_log(&config, &config_path) {
                    eprintln!("lunalux: {note}");
                }
                // R-35, and only on this branch: `Action::Adopt` means
                // another Bench is already serving here and owns whatever
                // it launched, so sweeping from here would be reaping a
                // running Bench's children out from under it.
                for note in lunalux_bench::startup::clear_leftovers() {
                    lunalux_log::say!("lunalux: {note}");
                }
                let app = App::new(config.clone(), config_path);
                app.spawn_status_poller();
                // R-43: a SIGTERM (the uninstaller, `launchctl`, a
                // shutdown) quits the way Quit LunaLux does.
                {
                    let app = std::sync::Arc::clone(&app);
                    lunalux_bench::startup::quit_cleanly_on_termination("lunalux", move || {
                        app.shut_down()
                    });
                }
                // The whole of M6 lives behind this call, and this binary
                // did not make it until R-23: the operator's app served the
                // page and nothing else, so the NMOS tab said "not
                // looking", nothing could route here, and nothing on the
                // network could see this machine.
                // No flag here, and none possible: there is no command line
                // behind a double click. Hosting a registry is still a
                // deliberate act — it is `[registry] serve` in the settings
                // file, which `bring_up_nmos` reads (ADR 0023). That is the
                // whole of what makes this entry point able to host one, and
                // it is why the two entry points now agree.
                // The machine's clock, for the same reason as every
                // other call in this block: the switch an operator set on
                // the page means the same thing whichever way this
                // machine was started (ADR 0030 §2).
                // LX-18: now, or when an adapter plugged in late has an
                // address. What comes up is held by the `App` for the
                // process's life.
                let network = lunalux_bench::startup::bring_up_network(
                    &app,
                    &config,
                    None,
                    "lunalux",
                    |_| {},
                );
                for note in &network.notes {
                    lunalux_log::say!("lunalux: {note}");
                }
                served = Some(std::sync::Arc::clone(&app));
                std::thread::Builder::new()
                    .name("bench-app-server".into())
                    .spawn(move || {
                        // The whole reason this runs in-process rather than
                        // as a spawned child: when the operator quits, the
                        // process exits, this thread dies with it, and the
                        // socket is released by the kernel — there is no
                        // separate process left to leak.
                        if let Err(message) = lunalux_bench::server::serve(app, addr) {
                            eprintln!("lunalux: {message}");
                        }
                    })
                    .expect("a thread for the server");
                port
            }
            Action::Adopt(port) => {
                // Another process is the engine; this one only fronts it,
                // and a signal to it has nothing of its own to let go of.
                lunalux_bench::startup::quit_cleanly_on_termination("lunalux", || {});
                port
            }
        };

        let url = format!("http://127.0.0.1:{port}");
        if !from_settings {
            open_settings(&url);
        }
        run_app(mtm, url, port, served)
    }

    /// LunaLux Settings.app beside this bundle — the dev install
    /// (~/Applications/LunaLux) and the .pkg (/Applications) both put the
    /// two together, so a dev engine opens the dev Settings.
    fn settings_app() -> Option<std::path::PathBuf> {
        let exe = std::env::current_exe().ok()?;
        // …/LunaLux.app/Contents/MacOS/lunalux
        let folder = exe.parent()?.parent()?.parent()?.parent()?;
        let settings = folder.join("LunaLux Settings.app");
        settings.is_dir().then_some(settings)
    }

    /// R-51: Quit LunaLux leaves nothing in the Dock. LunaLux Settings is
    /// the Dock's icon, so it goes too (bench day 3.5: "you cant tell me to
    /// relaunch a still running app"). Only the Settings beside this
    /// engine, found by its own bundle: a test engine's quit must not close
    /// the owner's window.
    fn quit_settings() {
        let Some(ours) = settings_app().and_then(|p| p.canonicalize().ok()) else {
            return;
        };
        let Some(id) = NSBundle::bundleWithPath(&NSString::from_str(&ours.to_string_lossy()))
            .and_then(|bundle| bundle.bundleIdentifier())
        else {
            return;
        };
        let running = NSRunningApplication::runningApplicationsWithBundleIdentifier(&id);
        for settings in running.iter() {
            let path = settings
                .bundleURL()
                .and_then(|url| url.path())
                .and_then(|path| {
                    std::path::PathBuf::from(path.to_string())
                        .canonicalize()
                        .ok()
                });
            if path.as_ref() == Some(&ours) {
                settings.terminate();
            }
        }
    }

    /// Opens this engine's page in LunaLux Settings (R-43) — its window
    /// comes forward if it is already open — or in the browser when
    /// Settings is not installed beside this app (a bare `cargo run`).
    fn open_settings(url: &str) {
        match settings_app() {
            Some(settings) => {
                let mut open = std::process::Command::new("/usr/bin/open");
                // An engine on another settings file (a test, a second
                // engine) opens its Settings on it too.
                if let Some(config) = std::env::var_os(lunalux_config::CONFIG_ENV) {
                    let mut pair =
                        std::ffi::OsString::from(format!("{}=", lunalux_config::CONFIG_ENV));
                    pair.push(config);
                    open.arg("--env").arg(pair);
                }
                let _ = open
                    .arg("-a")
                    .arg(settings)
                    .args(["--args", "--url", url])
                    .spawn();
            }
            None => open_url(url),
        }
    }

    /// Looks at the configured port and decides what to do, asking the
    /// operator when the answer is not obvious. `None` means "quit
    /// entirely, do nothing" — the operator's own choice from the
    /// stale-build dialog.
    fn decide(mtm: MainThreadMarker, preferred: u16) -> Option<Action> {
        match probe::look(preferred, lunalux_bench::VERSION) {
            PortState::Free => Some(Action::Serve(preferred)),
            PortState::RunningSameBuild => Some(Action::Adopt(preferred)),
            PortState::OccupiedByOther => {
                let alternative = probe::pick_free_port(preferred);
                alert(
                    mtm,
                    "LunaLux is using a different port this time",
                    &format!(
                        "Port {preferred} is already in use by something else on this machine — \
                         LunaLux will run on {alternative} instead."
                    ),
                    &["OK"],
                );
                Some(Action::Serve(alternative))
            }
            PortState::RunningOtherBuild(other_version) => {
                match ask_about_stale_instance(mtm, preferred, &other_version) {
                    StaleChoice::OpenRunning => Some(Action::Adopt(preferred)),
                    StaleChoice::Replace => {
                        request_shutdown(preferred);
                        wait_for_port_to_free(preferred);
                        Some(Action::Serve(preferred))
                    }
                    StaleChoice::Quit => None,
                }
            }
        }
    }

    /// Gives a just-asked-to-stop instance up to two seconds to actually
    /// let go of the port before this process tries to bind it — a bind
    /// racing the old process's own socket teardown is the one way
    /// "replace it" could still fail right after the operator agreed to it.
    fn wait_for_port_to_free(port: u16) {
        for _ in 0..20 {
            if probe::look(port, lunalux_bench::VERSION) == PortState::Free {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// A raw `GET /api/v1/shutdown` — the graceful stop `server.rs`
    /// answers before exiting, used instead of anything more forceful
    /// because the process being replaced is asked to let go on its own
    /// terms rather than killed from outside. Then the same at `/api/…`,
    /// for an engine from before 0.4 (R-41); a newer one has gone by then.
    fn request_shutdown(port: u16) {
        for path in ["/api/v1/shutdown", "/api/shutdown"] {
            if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
                let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let _ = stream.write_all(
                    format!("GET {path} HTTP/1.0\r\nConnection: close\r\n\r\n").as_bytes(),
                );
                // Its answer (or the 404 of an older engine) before the next.
                let _ = std::io::Read::read_to_end(&mut stream, &mut Vec::new());
            }
        }
    }

    enum StaleChoice {
        OpenRunning,
        Replace,
        Quit,
    }

    /// The M4-10 case, put to the operator directly instead of guessed at:
    /// a different build is already answering on the bench's port.
    fn ask_about_stale_instance(
        mtm: MainThreadMarker,
        port: u16,
        other_version: &str,
    ) -> StaleChoice {
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(
            "LunaLux is already running a different build",
        ));
        alert.setInformativeText(&NSString::from_str(&format!(
            "Port {port} is already answering as build {other_version}. This app is build {}. \
             Starting a second one on the same port would leave one of them silently answering \
             for whatever the operator does next.",
            lunalux_bench::VERSION
        )));
        alert.setAlertStyle(NSAlertStyle::Warning);
        alert.addButtonWithTitle(&NSString::from_str("Open the Running One"));
        alert.addButtonWithTitle(&NSString::from_str("Replace It"));
        alert.addButtonWithTitle(&NSString::from_str("Quit"));
        let response = alert.runModal();
        if response == NSAlertFirstButtonReturn {
            StaleChoice::OpenRunning
        } else if response == NSAlertSecondButtonReturn {
            StaleChoice::Replace
        } else {
            StaleChoice::Quit
        }
    }

    /// A one-button (or few-button) informational alert — used for the
    /// errors that are not "which build should own this port" but still
    /// must never be a silent failure nobody launched from a terminal can
    /// see (R-02's first-run requirement).
    fn alert(mtm: MainThreadMarker, title: &str, message: &str, buttons: &[&str]) {
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(title));
        alert.setInformativeText(&NSString::from_str(message));
        for button in buttons {
            alert.addButtonWithTitle(&NSString::from_str(button));
        }
        alert.runModal();
    }

    fn open_url(url: &str) {
        let _ = std::process::Command::new("/usr/bin/open").arg(url).spawn();
    }

    /// What the app's delegate needs to answer the Dock, the menus and
    /// Quit.
    struct Ivars {
        url: String,
        port: u16,
        /// The server this process runs, or `None` when it adopted one
        /// that was already running.
        served: Option<std::sync::Arc<App>>,
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements, and this type
        // implements no `Drop` that would need to run before dealloc.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = Ivars]
        struct AppDelegate;

        impl AppDelegate {
            #[unsafe(method(openSettings:))]
            fn open_settings_item(&self, _sender: Option<&AnyObject>) {
                open_settings(&self.ivars().url);
            }

            /// "Quit LunaLux": asks first when anything is on air, because
            /// quitting the engine takes every pattern and window it hosts
            /// off with it (R-43). Nothing on air: quits at once.
            #[unsafe(method(quitEngine:))]
            fn quit_engine(&self, _sender: Option<&AnyObject>) {
                let mtm = self.mtm();
                let app = NSApplication::sharedApplication(mtm);
                if let Some(question) = engine::status(&self.ivars().url)
                    .as_ref()
                    .and_then(engine::quit_question)
                {
                    // An agent's alert would open behind whatever app is in
                    // front; this one has to be seen.
                    #[allow(deprecated)]
                    app.activateIgnoringOtherApps(true);
                    let alert = NSAlert::new(mtm);
                    alert.setMessageText(&NSString::from_str("Quit LunaLux?"));
                    alert.setInformativeText(&NSString::from_str(&question));
                    alert.setAlertStyle(NSAlertStyle::Warning);
                    alert.addButtonWithTitle(&NSString::from_str("Quit LunaLux"));
                    alert.addButtonWithTitle(&NSString::from_str("Cancel"));
                    if alert.runModal() != NSAlertFirstButtonReturn {
                        return;
                    }
                }
                app.terminate(None);
            }
        }

        unsafe impl NSObjectProtocol for AppDelegate {}

        unsafe impl NSApplicationDelegate for AppDelegate {
            /// LX-07, R-43: opening the engine's app again while it runs — a
            /// double click in Finder, `open -a`, Spotlight — opens LunaLux
            /// Settings, whose window comes forward if it is already open.
            #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
            fn should_handle_reopen(&self, _sender: &NSApplication, _visible: bool) -> bool {
                open_settings(&self.ivars().url);
                false
            }

            /// Every way of quitting the engine — the menu-bar item, logging
            /// out, a shutdown — comes through here, so it stops the same
            /// way each time. An engine this app adopted is asked to stop
            /// too, because to the operator there is one LunaLux and they
            /// just quit it (LX-07). LunaLux Settings goes too, so no icon
            /// is left in the Dock (R-51). A signal (an update's restart,
            /// `systemctl`-style stops) does not come through here, and
            /// leaves Settings saying LunaLux is not running.
            #[unsafe(method(applicationWillTerminate:))]
            fn will_terminate(&self, _notification: &NSNotification) {
                quit_settings();
                match &self.ivars().served {
                    // What `/api/v1/shutdown` does before it exits (N-04,
                    // ADR 0030): AppKit's exit runs no destructors, so the
                    // registry and the clock are let go deliberately or a
                    // clean quit looks like a crash to everything reading
                    // them.
                    Some(app) => app.shut_down(),
                    None => request_shutdown(self.ivars().port),
                }
            }
        }
    );

    impl AppDelegate {
        fn new(
            mtm: MainThreadMarker,
            url: String,
            port: u16,
            served: Option<std::sync::Arc<App>>,
        ) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(Ivars { url, port, served });
            unsafe { msg_send![super(this), init] }
        }
    }

    /// A menu item. `target: None` sends the action up the responder chain,
    /// which is how `terminate:` reaches the application.
    fn menu_item(
        mtm: MainThreadMarker,
        title: &str,
        selector: objc2::runtime::Sel,
        key: &str,
        target: Option<&AnyObject>,
    ) -> Retained<NSMenuItem> {
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                Some(selector),
                &NSString::from_str(key),
            )
        };
        unsafe { item.setTarget(target) };
        item
    }

    /// Open Settings…, a line, Quit LunaLux: the engine's whole menu.
    fn engine_menu(mtm: MainThreadMarker, delegate: &AppDelegate) -> Retained<NSMenu> {
        let menu = NSMenu::new(mtm);
        menu.addItem(&menu_item(
            mtm,
            "Open Settings…",
            sel!(openSettings:),
            "",
            Some(delegate),
        ));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&menu_item(
            mtm,
            "Quit LunaLux",
            sel!(quitEngine:),
            "",
            Some(delegate),
        ));
        menu
    }

    /// Runs the engine until the operator quits it.
    ///
    /// R-43: a menu-bar item, not a Dock app. LX-07 made the engine a Dock
    /// app because it had no other handle — "not in my Dock", and ⌘Q went
    /// nowhere — but a Dock icon whose click opened another browser tab
    /// was the next complaint. The Dock icon and ⌘Q now belong to LunaLux
    /// Settings, which also carries *Quit LunaLux…* in its own menu, so the
    /// engine can still be stopped when this item is lost behind a
    /// MacBook's notch.
    fn run_app(mtm: MainThreadMarker, url: String, port: u16, served: Option<std::sync::Arc<App>>) {
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

        let delegate = AppDelegate::new(mtm, url, port, served);
        app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));

        let status_bar = NSStatusBar::systemStatusBar();
        let item = status_bar.statusItemWithLength(NSVariableStatusItemLength);
        if let Some(button) = item.button(mtm) {
            button.setTitle(&NSString::from_str("LunaLux"));
        }
        item.setMenu(Some(&engine_menu(mtm, &delegate)));

        app.run();
    }
}
