//! `LunaLux Bench.app`'s executable (R-02).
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
//! 3. Open the default browser on the page, and be an app: in the Dock
//!    while it runs, the page again when it is opened again, and gone on
//!    ⌘Q or Quit (LX-07). A menu-bar item offers the same two things.
//!
//! macOS only: on every other OS this binary is a one-line stub so
//! `cargo build --workspace` stays green on Linux CI (`Cargo.toml` gates
//! the AppKit dependencies the same way).

// Not `mod probe;` (which, for this file as a bin *root*, would resolve to
// a sibling `src/bin/probe.rs` — and Cargo's autobins discovery would then
// treat that sibling as a *second* binary target of its own, with no
// `main`, and fail the build). The explicit path keeps this helper module
// out of `src/bin/`'s top level entirely.
#[path = "app_macos/probe.rs"]
mod probe;

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!(
        "lunalux-bench-app is the LunaLux Bench.app bundle's executable and only runs on \
         macOS — use `lunalux-bench` directly on this platform."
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
        NSApplicationActivationPolicy, NSApplicationDelegate, NSMenu, NSMenuItem, NSStatusBar,
        NSVariableStatusItemLength,
    };
    use objc2_foundation::{NSNotification, NSObject, NSObjectProtocol, NSString};

    use lunalux_bench::app::App;
    use lunalux_config::Config;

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
        let Some(mtm) = MainThreadMarker::new() else {
            eprintln!("lunalux-bench-app: not on the main thread — cannot start AppKit.");
            std::process::exit(1);
        };

        // The one tool allowed to *create* the settings file (main.rs's
        // own doc comment explains why: this is the one an operator opens
        // on a machine that has never been configured).
        let loaded = match Config::open_or_create(None) {
            Ok(loaded) => loaded,
            Err(e) => {
                alert(
                    mtm,
                    "LunaLux Bench could not start",
                    &e.to_string(),
                    &["Quit"],
                );
                std::process::exit(1);
            }
        };
        for warning in &loaded.warnings {
            eprintln!("lunalux-bench-app: {} — {warning}", loaded.path.display());
        }
        let config = loaded.config;
        let config_path = loaded.path;

        let Some(action) = decide(mtm, config.bench.port) else {
            // The operator chose Quit from the stale-build dialog.
            std::process::exit(0);
        };

        // The server this process runs, kept so that quitting can take it
        // off the network the way `/api/shutdown` does. `None` when this
        // launch adopted a Bench that was already running.
        let mut served: Option<std::sync::Arc<App>> = None;
        let port = match action {
            Action::Serve(port) => {
                let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
                // L-01, and here for the same reason the NMOS call below
                // is: a switch an operator set on the page must mean the
                // same thing whichever way this machine was started.
                if let Some(note) = lunalux_bench::startup::open_run_log(&config, &config_path) {
                    eprintln!("lunalux-bench-app: {note}");
                }
                // R-35, and only on this branch: `Action::Adopt` means
                // another Bench is already serving here and owns whatever
                // it launched, so sweeping from here would be reaping a
                // running Bench's children out from under it.
                for note in lunalux_bench::startup::clear_leftovers() {
                    lunalux_log::say!("lunalux-bench-app: {note}");
                }
                let app = App::new(config.clone(), config_path);
                app.spawn_status_poller();
                // The whole of M6 lives behind this call, and this binary
                // did not make it until R-23: the operator's app served the
                // page and nothing else, so the NMOS tab said "not
                // looking", nothing could route here, and nothing on the
                // network could see this machine. Held for the process's
                // life — dropping the advertisement withdraws it.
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
                for note in lunalux_bench::startup::bring_up_ptp(&app, &config) {
                    lunalux_log::say!("lunalux-bench-app: {note}");
                }
                let nmos = lunalux_bench::startup::bring_up_nmos(&app, &config, None);
                for note in &nmos.notes {
                    lunalux_log::say!("lunalux-bench-app: {note}");
                }
                // Deliberately leaked rather than bound: this match arm
                // returns a port and then the process runs the menu bar
                // forever, so a binding would drop here and withdraw the
                // advertisement seconds after making it.
                std::mem::forget(nmos.advertisement);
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
                            eprintln!("lunalux-bench-app: {message}");
                        }
                    })
                    .expect("a thread for the server");
                port
            }
            Action::Adopt(port) => port,
        };

        let url = format!("http://127.0.0.1:{port}");
        open_url(&url);
        run_app(mtm, url, port, served)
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
                    "LunaLux Bench is using a different port this time",
                    &format!(
                        "Port {preferred} is already in use by something else on this Mac — \
                         LunaLux Bench will run on {alternative} instead."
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

    /// A raw `GET /api/shutdown` — the graceful stop `server.rs` answers
    /// before exiting, used instead of anything more forceful because the
    /// process being replaced is asked to let go on its own terms rather
    /// than killed from outside.
    fn request_shutdown(port: u16) {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
            let _ = stream.write_all(b"GET /api/shutdown HTTP/1.0\r\nConnection: close\r\n\r\n");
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
            "LunaLux Bench is already running a different build",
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
            #[unsafe(method(openBench:))]
            fn open_bench(&self, _sender: Option<&AnyObject>) {
                open_url(&self.ivars().url);
            }
        }

        unsafe impl NSObjectProtocol for AppDelegate {}

        unsafe impl NSApplicationDelegate for AppDelegate {
            /// LX-07: opening the app again while it runs — a click on its
            /// Dock icon, a double click in Finder, `open -a` — opens the
            /// page again. There is no window to bring forward; the page is
            /// the window.
            #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
            fn should_handle_reopen(&self, _sender: &NSApplication, _visible: bool) -> bool {
                open_url(&self.ivars().url);
                false
            }

            /// Every way of quitting — ⌘Q, the app menu, the Dock's Quit, the
            /// menu-bar item, logging out — comes through here, so Bench is
            /// stopped the same way each time. Quitting the app quits Bench
            /// (LX-07: on the bench day it "ignored Quit"): a Bench this app
            /// adopted is asked to stop too, because to the operator there
            /// is one LunaLux Bench and they just quit it.
            #[unsafe(method(applicationWillTerminate:))]
            fn will_terminate(&self, _notification: &NSNotification) {
                match &self.ivars().served {
                    // What `/api/shutdown` does before it exits (N-04,
                    // ADR 0030): AppKit's exit runs no destructors, so the
                    // registry and the clock are let go deliberately or a
                    // clean quit looks like a crash to everything reading
                    // them.
                    Some(app) => {
                        app.leave_registry();
                        app.stop_ptp();
                    }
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

    /// Open Bench, a line, Quit — the same two things in the app menu and
    /// the menu-bar item.
    fn bench_menu(
        mtm: MainThreadMarker,
        delegate: &AppDelegate,
        with_keys: bool,
    ) -> Retained<NSMenu> {
        let (open_key, quit_key) = if with_keys { ("o", "q") } else { ("", "") };
        let menu = NSMenu::new(mtm);
        menu.addItem(&menu_item(
            mtm,
            "Open Bench",
            sel!(openBench:),
            open_key,
            Some(delegate),
        ));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&menu_item(
            mtm,
            "Quit LunaLux Bench",
            sel!(terminate:),
            quit_key,
            None,
        ));
        menu
    }

    /// Runs the app until the operator quits it.
    ///
    /// LX-07: a Dock app, not a menu-bar agent. On the bench day of
    /// 2026-09-26 Bench was "not in my Dock" and could not be quit — an
    /// agent has no Dock icon and no app menu, so ⌘Q went nowhere, and a
    /// status item alone is easy to lose behind a MacBook's notch. The
    /// status item stays as a second way in.
    fn run_app(mtm: MainThreadMarker, url: String, port: u16, served: Option<std::sync::Arc<App>>) {
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);

        let delegate = AppDelegate::new(mtm, url, port, served);
        app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));

        // The app menu: the first item of the main menu, which macOS titles
        // with the app's own name whatever this one says.
        let main_menu = NSMenu::new(mtm);
        let app_item = NSMenuItem::new(mtm);
        app_item.setSubmenu(Some(&bench_menu(mtm, &delegate, true)));
        main_menu.addItem(&app_item);
        app.setMainMenu(Some(&main_menu));

        let status_bar = NSStatusBar::systemStatusBar();
        let item = status_bar.statusItemWithLength(NSVariableStatusItemLength);
        if let Some(button) = item.button(mtm) {
            button.setTitle(&NSString::from_str("LunaLux Bench"));
        }
        item.setMenu(Some(&bench_menu(mtm, &delegate, false)));

        app.run();
    }
}
