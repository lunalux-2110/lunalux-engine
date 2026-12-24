//! `LunaLux Settings.app`'s executable (R-43): the engine's page in a
//! window of its own.
//!
//! The owner, on the bench day of 2026-09-27: *"It shows up in the dock but
//! it just opens a browser. Clicking on the icon opens it in a browser
//! again. There's no way to quit it because there's no way to select it,
//! all cmd q does is quit the browser."* So Settings is an app with a
//! window (a WKWebView around the same page the browser shows):
//!
//! - **The Dock acts on it.** A click brings the window forward; ⌘Q quits
//!   Settings. Quitting Settings never stops the engine — patterns keep
//!   sending — because the engine is another process: `LunaLux.app`
//!   (`app_macos.rs`), the menu-bar item "LunaLux", whose own Quit is the
//!   one that stops everything (ADR 0033: the engine is "LunaLux" on
//!   screen, Settings is its page).
//! - **It starts the engine if it is not running**, and says so while it
//!   waits, rather than showing an error page.
//! - **The browser address keeps working** (ADR 0033 §3–4): this window is
//!   one more client of the page, not a replacement for it.
//! - Links to *other* pages (another engine's, a wall's) open here or in
//!   the browser, by the operator's choice (View menu).
//! - **It behaves like a Mac window** (R-51, bench days 3 and 3.5): View ▸
//!   Reload (⌘R) works wherever the focus is, the page's file inputs open
//!   a file or folder picker, and the title is the page's own, which says
//!   whose page it is ("LunaLux Settings — studio-mac").
//!
//! macOS only: on every other OS this binary is a one-line stub (the Linux
//! window is `scripts/assets/linux/lunalux-settings-window`).

#[path = "app_macos/engine.rs"]
mod engine;

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!(
        "lunalux-settings-app is LunaLux Settings.app's executable and only runs on macOS — \
         open http://127.0.0.1:7810 in a browser on this platform."
    );
    std::process::exit(1);
}

#[cfg(target_os = "macos")]
fn main() {
    macos::run();
}

#[cfg(target_os = "macos")]
mod macos {
    use std::cell::{Cell, RefCell};
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::ptr::NonNull;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool, ProtocolObject, Sel};
    use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication,
        NSApplicationActivationPolicy, NSApplicationDelegate, NSBackingStoreType, NSMenu,
        NSMenuItem, NSModalResponse, NSModalResponseOK, NSOpenPanel, NSWindow, NSWindowStyleMask,
        NSWorkspace,
    };
    use objc2_foundation::{
        NSArray, NSBundle, NSHTTPURLResponse, NSKeyValueObservingOptions, NSNotification, NSObject,
        NSObjectNSKeyValueObserverRegistration, NSObjectProtocol, NSPoint, NSRect, NSSize,
        NSString, NSTimer, NSURLRequest, NSUserDefaults, NSURL,
    };
    use objc2_web_kit::{
        WKFrameInfo, WKNavigation, WKNavigationAction, WKNavigationActionPolicy,
        WKNavigationDelegate, WKNavigationResponse, WKNavigationResponsePolicy,
        WKOpenPanelParameters, WKUIDelegate, WKWebView, WKWebViewConfiguration, WKWindowFeatures,
    };

    use super::engine;

    /// The engine this window shows, by bundle identifier, for when it is
    /// not beside this app (`scripts/lib-build.sh`).
    const ENGINE_BUNDLE_ID: &str = "org.lunalux.engine";
    /// Its bundle's name beside this one: the dev install
    /// (~/Applications/LunaLux) and the .pkg (/Applications) both put the
    /// two apps in one folder, so a dev Settings starts the dev engine.
    const ENGINE_BUNDLE: &str = "LunaLux.app";
    /// How long a starting engine may take to serve its page. Its first
    /// launch after an install includes macOS's own first look at it.
    const START_PATIENCE: Duration = Duration::from_secs(25);
    /// The user default behind View ▸ Open Other Pages in the Browser.
    const LINKS_IN_BROWSER: &str = "OpenOtherPagesInBrowser";
    /// A link the "not answering" page offers to start the engine again.
    /// The engine's own page offers it too, when it loses its engine.
    const START_LINK: &str = "lunalux-settings:start";
    /// Added to the web view's user agent, so the page knows it is in this
    /// window (and may offer Start LunaLux, which only a window can do).
    const USER_AGENT_APP: &str = "LunaLuxSettings";
    /// The window's title while there is no page title to show.
    const TITLE: &str = "LunaLux Settings";
    /// R-41: LunaLux Sender.app is this same executable in a bundle of its
    /// own (`scripts/lib-build.sh`), opened on the page's Test Pattern
    /// Sender: the pattern generator as an app icon (ADR 0033 "The words").
    const SENDER_BUNDLE_ID: &str = "org.lunalux.sender";
    const SENDER_TITLE: &str = "LunaLux Sender";

    /// Whether this process is the Sender app rather than Settings.
    fn is_sender() -> bool {
        NSBundle::mainBundle()
            .bundleIdentifier()
            .is_some_and(|id| id.to_string() == SENDER_BUNDLE_ID)
    }

    /// The name this app goes by in its menus and its window.
    fn app_title() -> &'static str {
        if is_sender() {
            SENDER_TITLE
        } else {
            TITLE
        }
    }

    /// The page this app opens on: the Sender opens on its section.
    fn home(base: &str) -> String {
        if is_sender() {
            format!("{base}/#sender")
        } else {
            base.to_string()
        }
    }

    /// Where the worker thread's start-up has got to, read by a timer on
    /// the main thread (AppKit is main-thread only; the waiting is not).
    enum Startup {
        Waiting,
        /// The engine answers; its machine name, for the window title.
        Up(Option<String>),
        Failed(String),
    }

    pub fn run() {
        let Some(mtm) = MainThreadMarker::new() else {
            eprintln!("lunalux-settings-app: not on the main thread — cannot start AppKit.");
            std::process::exit(1);
        };
        let base = base_url();
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        let delegate = Delegate::new(mtm, base);
        app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        app.setMainMenu(Some(&main_menu(mtm, &delegate)));
        app.run();
    }

    /// `--url <address>` when given (the engine passes its own, which may
    /// not be the configured port); otherwise this machine's configured
    /// page. Reading the settings never creates them — that is the
    /// engine's job.
    fn base_url() -> String {
        let args: Vec<String> = std::env::args().collect();
        if let Some(i) = args.iter().position(|a| a == "--url") {
            if let Some(url) = args.get(i + 1) {
                return url.trim_end_matches('/').to_string();
            }
        }
        let port = lunalux_config::Config::open(None)
            .map(|loaded| loaded.config.bench.port)
            .unwrap_or_else(|_| lunalux_config::Config::default().bench.port);
        engine::local_url(port)
    }

    /// The engine's bundle: beside this app when it is there, else wherever
    /// Launch Services knows it by identifier.
    fn engine_bundle() -> Option<PathBuf> {
        let here = PathBuf::from(NSBundle::mainBundle().bundlePath().to_string());
        let beside = here.parent()?.join(ENGINE_BUNDLE);
        if beside.is_dir() {
            return Some(beside);
        }
        let workspace = NSWorkspace::sharedWorkspace();
        let url = workspace
            .URLForApplicationWithBundleIdentifier(&NSString::from_str(ENGINE_BUNDLE_ID))?;
        url.path().map(|p| PathBuf::from(p.to_string()))
    }

    /// Makes sure an engine answers at `base`, starting this machine's if
    /// none does, and waits for it. Blocking: run on a worker thread.
    fn bring_up(base: &str) -> Startup {
        if let Some(status) = engine::status(base) {
            return Startup::Up(machine(&status));
        }
        // Only an engine on this machine can be started from here.
        if !base.starts_with("http://127.0.0.1:") && !base.starts_with("http://localhost:") {
            return Startup::Failed(format!("Nothing answers at {base}."));
        }
        let Some(bundle) = engine_bundle() else {
            return Startup::Failed(
                "LunaLux is not installed beside LunaLux Settings, so it cannot be started."
                    .to_string(),
            );
        };
        // `-g`: in the background, so this window keeps the focus.
        // `--from-settings`: the engine does not open Settings again.
        let mut open = std::process::Command::new("/usr/bin/open");
        open.arg("-g");
        // A Settings pointed at another settings file (a test, a second
        // engine) starts its engine on that file too: Launch Services
        // hands an app none of the caller's environment by itself.
        if let Some(config) = std::env::var_os(lunalux_config::CONFIG_ENV) {
            let mut pair = std::ffi::OsString::from(format!("{}=", lunalux_config::CONFIG_ENV));
            pair.push(config);
            open.arg("--env").arg(pair);
        }
        let started = open
            .arg(&bundle)
            .args(["--args", "--from-settings"])
            .status();
        if !started.is_ok_and(|s| s.success()) {
            return Startup::Failed(format!(
                "LunaLux could not be started ({}).",
                bundle.display()
            ));
        }
        let deadline = Instant::now() + START_PATIENCE;
        while Instant::now() < deadline {
            if let Some(status) = engine::status(base) {
                return Startup::Up(machine(&status));
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        Startup::Failed(format!(
            "LunaLux was started but its page did not answer at {base} within {} seconds.",
            START_PATIENCE.as_secs()
        ))
    }

    fn machine(status: &serde_json::Value) -> Option<String> {
        status["machine"].as_str().map(str::to_string)
    }

    /// A page of our own, in the page's own quiet style, for while there is
    /// no engine page to show.
    fn notice(lines: &[&str], link: Option<(&str, &str)>) -> String {
        let escape = |s: &str| {
            s.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
        };
        let body: String = lines
            .iter()
            .map(|line| format!("<p>{}</p>", escape(line)))
            .collect();
        let link = link
            .map(|(href, words)| format!("<p><a href=\"{href}\">{}</a></p>", escape(words)))
            .unwrap_or_default();
        format!(
            "<!doctype html><meta charset=utf-8><style>\
             body{{font:15px -apple-system,system-ui;margin:0;display:flex;align-items:center;\
             justify-content:center;height:100vh;color:#1d1d1f;background:#f5f5f7}}\
             @media(prefers-color-scheme:dark){{body{{color:#f5f5f7;background:#1d1d1f}}}}\
             div{{max-width:32em;text-align:center}}a{{color:#0a84ff}}</style>\
             <div>{body}{link}</div>"
        )
    }

    /// What the delegate holds: the page's address, the one window, and
    /// the start-up the timer is watching.
    struct Ivars {
        base: String,
        window: RefCell<Option<Retained<NSWindow>>>,
        web: RefCell<Option<Retained<WKWebView>>>,
        startup: Arc<Mutex<Startup>>,
        timer: RefCell<Option<Retained<NSTimer>>>,
        /// Whether the window is showing the engine's page (as opposed to
        /// a notice of our own).
        showing_page: Cell<bool>,
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements, and this type
        // implements no `Drop` that would need to run before dealloc.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = Ivars]
        struct Delegate;

        impl Delegate {
            #[unsafe(method(goHome:))]
            fn go_home(&self, _sender: Option<&AnyObject>) {
                self.load_page();
            }

            /// View ▸ Reload (R-51: "cant reload. this is no longer a web
            /// browser"). Aimed at this delegate rather than the responder
            /// chain, so it works whether or not the page has the focus.
            /// With a notice of ours showing, it is "try the engine again".
            #[unsafe(method(reloadPage:))]
            fn reload_page(&self, _sender: Option<&AnyObject>) {
                if !self.ivars().showing_page.get() {
                    self.start();
                    return;
                }
                if let Some(web) = self.ivars().web.borrow().as_ref() {
                    unsafe { web.reload() };
                }
            }

            #[unsafe(method(pageBack:))]
            fn page_back(&self, _sender: Option<&AnyObject>) {
                if let Some(web) = self.ivars().web.borrow().as_ref() {
                    unsafe { web.goBack() };
                }
            }

            #[unsafe(method(pageForward:))]
            fn page_forward(&self, _sender: Option<&AnyObject>) {
                if let Some(web) = self.ivars().web.borrow().as_ref() {
                    unsafe { web.goForward() };
                }
            }

            /// The web view's title changed (KVO, registered in
            /// `open_window`): the page sets it once it knows whose page it
            /// is, after the load has finished.
            #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
            fn observe_value(
                &self,
                _key_path: Option<&NSString>,
                _object: Option<&AnyObject>,
                _change: Option<&AnyObject>,
                _context: *mut c_void,
            ) {
                self.follow_page_title();
            }

            #[unsafe(method(toggleLinksInBrowser:))]
            fn toggle_links_in_browser(&self, sender: Option<&NSMenuItem>) {
                let defaults = NSUserDefaults::standardUserDefaults();
                let key = NSString::from_str(LINKS_IN_BROWSER);
                let now = !defaults.boolForKey(&key);
                defaults.setBool_forKey(now, &key);
                if let Some(item) = sender {
                    item.setState(if now { 1 } else { 0 });
                }
            }

            #[unsafe(method(openInBrowser:))]
            fn open_in_browser(&self, _sender: Option<&AnyObject>) {
                let current = self
                    .ivars()
                    .web
                    .borrow()
                    .as_ref()
                    .and_then(|web| unsafe { web.URL() })
                    .and_then(|url| url.absoluteString())
                    .map(|s| s.to_string())
                    .filter(|s| s.starts_with("http"))
                    .unwrap_or_else(|| self.ivars().base.clone());
                open_externally(&current);
            }

            /// "Quit LunaLux…": the engine, and everything it hosts —
            /// asked first when anything is on air, then Settings too.
            #[unsafe(method(quitEngine:))]
            fn quit_engine(&self, _sender: Option<&AnyObject>) {
                let mtm = self.mtm();
                let base = self.ivars().base.clone();
                if let Some(status) = engine::status(&base) {
                    if let Some(question) = engine::quit_question(&status) {
                        if !confirm(mtm, "Quit LunaLux?", &question, "Quit LunaLux") {
                            return;
                        }
                    }
                    engine::shut_down(&base);
                }
                NSApplication::sharedApplication(mtm).terminate(None);
            }
        }

        unsafe impl NSObjectProtocol for Delegate {}

        unsafe impl NSApplicationDelegate for Delegate {
            #[unsafe(method(applicationDidFinishLaunching:))]
            fn did_finish_launching(&self, _notification: &NSNotification) {
                self.open_window();
                self.start();
                let app = NSApplication::sharedApplication(self.mtm());
                #[allow(deprecated)]
                app.activateIgnoringOtherApps(true);
            }

            /// Closing the window is quitting Settings: there is one window,
            /// and the engine goes on without it.
            #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
            fn terminate_after_last_window(&self, _sender: &NSApplication) -> bool {
                true
            }
        }

        unsafe impl WKNavigationDelegate for Delegate {
            /// Where a click may go: this engine's page stays here; another
            /// page opens here or in the browser, as the View menu says; a
            /// link that is not the web (mailto:) goes to its own app.
            #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
            fn decide_action(
                &self,
                _web: &WKWebView,
                action: &WKNavigationAction,
                decision: &block2::DynBlock<dyn Fn(WKNavigationActionPolicy)>,
            ) {
                let url = unsafe { action.request() }
                    .URL()
                    .and_then(|u| u.absoluteString())
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                if url == START_LINK {
                    decision.call((WKNavigationActionPolicy::Cancel,));
                    self.start();
                    return;
                }
                let web_page = url.starts_with("http://") || url.starts_with("https://");
                let ours = self.is_this_engine(&url);
                let stays_here = url.starts_with("about:")
                    || url.starts_with("data:")
                    || ours
                    || (web_page && !links_in_browser());
                let decision_now = if stays_here {
                    WKNavigationActionPolicy::Allow
                } else {
                    open_externally(&url);
                    WKNavigationActionPolicy::Cancel
                };
                decision.call((decision_now,));
            }

            /// A file the page offers (the run log) is saved to Downloads
            /// and shown in the Finder, as a browser would: this window has
            /// no download bar, and WebKit's own downloads need macOS 11.3.
            #[unsafe(method(webView:decidePolicyForNavigationResponse:decisionHandler:))]
            fn decide_response(
                &self,
                _web: &WKWebView,
                response: &WKNavigationResponse,
                decision: &block2::DynBlock<dyn Fn(WKNavigationResponsePolicy)>,
            ) {
                let answer = unsafe { response.response() };
                let url = answer
                    .URL()
                    .and_then(|u| u.absoluteString())
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                let attachment = answer
                    .downcast_ref::<NSHTTPURLResponse>()
                    .and_then(|http| {
                        http.valueForHTTPHeaderField(&NSString::from_str("Content-Disposition"))
                    })
                    .is_some_and(|d| d.to_string().to_ascii_lowercase().contains("attachment"));
                let showable = unsafe { response.canShowMIMEType() };
                if attachment || !showable {
                    decision.call((WKNavigationResponsePolicy::Cancel,));
                    save_to_downloads(url);
                } else {
                    decision.call((WKNavigationResponsePolicy::Allow,));
                }
            }

            #[unsafe(method(webView:didFinishNavigation:))]
            fn did_finish(&self, _web: &WKWebView, _navigation: Option<&WKNavigation>) {
                self.follow_page_title();
            }

            /// The engine went away under the window (quit from the menu
            /// bar, or stopped): say so, and offer to start it again.
            #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
            fn did_fail(
                &self,
                _web: &WKWebView,
                _navigation: Option<&WKNavigation>,
                error: &objc2_foundation::NSError,
            ) {
                let code = error.code();
                // -999: a navigation this window cancelled itself (a
                // download, a link sent to the browser). Not a failure.
                if code == -999 || !self.ivars().showing_page.get() {
                    return;
                }
                self.show_notice(&notice(
                    &[
                        "LunaLux is not running.",
                        "It was quit, or it stopped.",
                    ],
                    Some((START_LINK, "Start LunaLux")),
                ));
            }
        }

        unsafe impl WKUIDelegate for Delegate {
            /// The page's `confirm()` (the Processes panel's Stop).
            #[unsafe(method(webView:runJavaScriptConfirmPanelWithMessage:initiatedByFrame:completionHandler:))]
            fn js_confirm(
                &self,
                _web: &WKWebView,
                message: &NSString,
                _frame: &WKFrameInfo,
                completion: &block2::DynBlock<dyn Fn(Bool)>,
            ) {
                let yes = confirm(self.mtm(), &message.to_string(), "", "OK");
                completion.call((Bool::new(yes),));
            }

            /// The page's `alert()`.
            #[unsafe(method(webView:runJavaScriptAlertPanelWithMessage:initiatedByFrame:completionHandler:))]
            fn js_alert(
                &self,
                _web: &WKWebView,
                message: &NSString,
                _frame: &WKFrameInfo,
                completion: &block2::DynBlock<dyn Fn()>,
            ) {
                let alert = NSAlert::new(self.mtm());
                alert.setMessageText(message);
                alert.runModal();
                completion.call(());
            }

            /// The page's file inputs (Timing's Open files… and Open a
            /// folder…). Without this a WKWebView acts as if Cancel were
            /// pressed, so the buttons did nothing (R-51). WebKit lists a
            /// chosen folder's files itself, for `webkitdirectory`.
            #[unsafe(method(webView:runOpenPanelWithParameters:initiatedByFrame:completionHandler:))]
            fn open_panel(
                &self,
                _web: &WKWebView,
                parameters: &WKOpenPanelParameters,
                _frame: &WKFrameInfo,
                completion: &block2::DynBlock<dyn Fn(*mut NSArray<NSURL>)>,
            ) {
                let panel = NSOpenPanel::openPanel(self.mtm());
                let folders = unsafe { parameters.allowsDirectories() };
                panel.setCanChooseDirectories(folders);
                panel.setCanChooseFiles(!folders);
                panel.setAllowsMultipleSelection(unsafe { parameters.allowsMultipleSelection() });
                // The handler outlives this call: the panel is a sheet.
                let completion = completion.copy();
                let chosen = panel.clone();
                let answer = RcBlock::new(move |response: NSModalResponse| {
                    if response == NSModalResponseOK {
                        let urls = chosen.URLs();
                        completion.call((Retained::as_ptr(&urls).cast_mut(),));
                    } else {
                        completion.call((std::ptr::null_mut(),));
                    }
                });
                match self.ivars().window.borrow().as_ref() {
                    Some(window) => panel.beginSheetModalForWindow_completionHandler(window, &answer),
                    None => answer.call((panel.runModal(),)),
                }
            }

            /// `window.open` and `target="_blank"`: one window, so the page
            /// opens in it, or in the browser when the View menu says so.
            #[unsafe(method(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
            fn new_window(
                &self,
                web: &WKWebView,
                _configuration: &WKWebViewConfiguration,
                action: &WKNavigationAction,
                _features: &WKWindowFeatures,
            ) -> *mut WKWebView {
                let request = unsafe { action.request() };
                let url = request
                    .URL()
                    .and_then(|u| u.absoluteString())
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                if links_in_browser() && !self.is_this_engine(&url) {
                    open_externally(&url);
                } else {
                    unsafe { web.loadRequest(&request) };
                }
                std::ptr::null_mut()
            }
        }
    );

    impl Delegate {
        fn new(mtm: MainThreadMarker, base: String) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(Ivars {
                base,
                window: RefCell::new(None),
                web: RefCell::new(None),
                startup: Arc::new(Mutex::new(Startup::Waiting)),
                timer: RefCell::new(None),
                showing_page: Cell::new(false),
            });
            unsafe { msg_send![super(this), init] }
        }

        /// Whether `url` is on this window's own engine.
        fn is_this_engine(&self, url: &str) -> bool {
            let ours = engine::split_url(&self.ivars().base).map(|(h, p, _)| (h, p));
            let theirs = engine::split_url(url).map(|(h, p, _)| (h, p));
            let local = |h: &str| h == "127.0.0.1" || h == "localhost";
            match (ours, theirs) {
                (Some((h1, p1)), Some((h2, p2))) => {
                    p1 == p2 && (h1 == h2 || (local(&h1) && local(&h2)))
                }
                _ => false,
            }
        }

        fn open_window(&self) {
            let mtm = self.mtm();
            let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1280.0, 860.0));
            let style = NSWindowStyleMask::Titled
                | NSWindowStyleMask::Closable
                | NSWindowStyleMask::Miniaturizable
                | NSWindowStyleMask::Resizable;
            let window = unsafe {
                NSWindow::initWithContentRect_styleMask_backing_defer(
                    NSWindow::alloc(mtm),
                    frame,
                    style,
                    NSBackingStoreType::Buffered,
                    false,
                )
            };
            // Owned by `Ivars`, so AppKit must not also release it on close.
            unsafe { window.setReleasedWhenClosed(false) };
            window.center();
            // Where the operator last put it, across launches.
            window.setFrameAutosaveName(&NSString::from_str(app_title()));
            window.setTitle(&NSString::from_str(app_title()));

            let configuration = unsafe { WKWebViewConfiguration::new(mtm) };
            unsafe {
                configuration
                    .setApplicationNameForUserAgent(Some(&NSString::from_str(USER_AGENT_APP)))
            };
            let web = unsafe {
                WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), frame, &configuration)
            };
            unsafe {
                web.setNavigationDelegate(Some(ProtocolObject::from_ref(self)));
                web.setUIDelegate(Some(ProtocolObject::from_ref(self)));
                // The page names its machine in its title once its status
                // answers, which is after the load finished: watch it. The
                // web view lives as long as this delegate, so the
                // observation never outlives either.
                web.addObserver_forKeyPath_options_context(
                    self,
                    &NSString::from_str("title"),
                    NSKeyValueObservingOptions::New,
                    std::ptr::null_mut(),
                );
            }
            window.setContentView(Some(&web));
            // Keys (arrows, Page Down, Space) scroll the page from the start.
            window.setInitialFirstResponder(Some(&web));
            window.makeKeyAndOrderFront(None);
            *self.ivars().window.borrow_mut() = Some(window);
            *self.ivars().web.borrow_mut() = Some(web);
        }

        fn set_title(&self, title: &str) {
            if let Some(window) = self.ivars().window.borrow().as_ref() {
                window.setTitle(&NSString::from_str(title));
            }
        }

        /// The window's title is the page's: "LunaLux Settings — studio-mac"
        /// on another machine's page, and on a wall's or Viewer's page the
        /// title the engine's bar gives it (R-51). A notice of ours keeps
        /// the title it was given.
        fn follow_page_title(&self) {
            if !self.ivars().showing_page.get() {
                return;
            }
            let title = self
                .ivars()
                .web
                .borrow()
                .as_ref()
                .and_then(|web| unsafe { web.title() })
                .map(|t| t.to_string())
                .unwrap_or_default();
            self.set_title(&window_title(&title));
        }

        fn show_notice(&self, html: &str) {
            self.ivars().showing_page.set(false);
            if let Some(web) = self.ivars().web.borrow().as_ref() {
                unsafe { web.loadHTMLString_baseURL(&NSString::from_str(html), None) };
            }
        }

        fn load_page(&self) {
            let home = home(&self.ivars().base);
            let Some(url) = NSURL::URLWithString(&NSString::from_str(&home)) else {
                return;
            };
            let request = NSURLRequest::requestWithURL(&url);
            self.ivars().showing_page.set(true);
            if let Some(web) = self.ivars().web.borrow().as_ref() {
                unsafe { web.loadRequest(&request) };
            }
        }

        /// Brings the engine up on a worker thread and loads its page when
        /// it answers, saying what is happening meanwhile.
        fn start(&self) {
            if self.ivars().timer.borrow().is_some() {
                return; // already starting
            }
            *self.ivars().startup.lock().unwrap() = Startup::Waiting;
            {
                let base = self.ivars().base.clone();
                let startup = Arc::clone(&self.ivars().startup);
                std::thread::spawn(move || {
                    let outcome = bring_up(&base);
                    *startup.lock().unwrap() = outcome;
                });
            }
            self.show_notice(&notice(&["Starting LunaLux…"], None));

            // A timer on the main thread reads what the worker found.
            let this: Retained<Self> = self.retain();
            let block = RcBlock::new(move |timer: NonNull<NSTimer>| {
                let outcome =
                    std::mem::replace(&mut *this.ivars().startup.lock().unwrap(), Startup::Waiting);
                match outcome {
                    Startup::Waiting => return,
                    Startup::Up(machine) => {
                        let title = match machine {
                            Some(machine) => format!("{} — {machine}", app_title()),
                            None => app_title().to_string(),
                        };
                        this.set_title(&title);
                        this.load_page();
                    }
                    Startup::Failed(why) => {
                        this.show_notice(&notice(&[&why], Some((START_LINK, "Try again"))));
                    }
                }
                unsafe { timer.as_ref() }.invalidate();
                *this.ivars().timer.borrow_mut() = None;
            });
            let timer =
                unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.2, true, &block) };
            *self.ivars().timer.borrow_mut() = Some(timer);
        }

        fn retain(&self) -> Retained<Self> {
            // SAFETY: `self` is a live, valid object; retaining it keeps it
            // alive for as long as the timer's block holds it.
            unsafe { Retained::retain(self as *const Self as *mut Self) }.expect("non-null self")
        }
    }

    /// What the window says for a page titled `page`: the page's own title
    /// when it has one, this app's name when it does not. The Sender says
    /// "LunaLux Sender — <machine>" over the same page (R-41). An engine
    /// from before R-51 titles its page "LunaLux Bench — <machine>".
    fn window_title(page: &str) -> String {
        let page = page.trim();
        if page.is_empty() {
            return app_title().to_string();
        }
        match ["LunaLux Settings", "LunaLux Bench"]
            .iter()
            .find_map(|prefix| page.strip_prefix(prefix))
        {
            Some(rest) => format!("{}{rest}", app_title()),
            None => page.to_string(),
        }
    }

    fn links_in_browser() -> bool {
        NSUserDefaults::standardUserDefaults().boolForKey(&NSString::from_str(LINKS_IN_BROWSER))
    }

    fn open_externally(url: &str) {
        if let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) {
            NSWorkspace::sharedWorkspace().openURL(&url);
        }
    }

    /// Fetches `url` into ~/Downloads off the main thread, then shows it in
    /// the Finder.
    fn save_to_downloads(url: String) {
        std::thread::spawn(move || {
            let downloads = std::env::var_os("HOME")
                .map(|home| PathBuf::from(home).join("Downloads"))
                .unwrap_or_else(std::env::temp_dir);
            match engine::download(&url, &downloads) {
                Ok(path) => {
                    let _ = std::process::Command::new("/usr/bin/open")
                        .arg("-R")
                        .arg(&path)
                        .status();
                }
                Err(why) => eprintln!("lunalux-settings-app: saving {url}: {why}"),
            }
        });
    }

    /// A two-button question; `true` for the first (default) button.
    fn confirm(mtm: MainThreadMarker, title: &str, detail: &str, yes: &str) -> bool {
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(title));
        alert.setInformativeText(&NSString::from_str(detail));
        alert.setAlertStyle(NSAlertStyle::Warning);
        alert.addButtonWithTitle(&NSString::from_str(yes));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        alert.runModal() == NSAlertFirstButtonReturn
    }

    fn item(
        mtm: MainThreadMarker,
        title: &str,
        action: Sel,
        key: &str,
        target: Option<&AnyObject>,
    ) -> Retained<NSMenuItem> {
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                Some(action),
                &NSString::from_str(key),
            )
        };
        unsafe { item.setTarget(target) };
        item
    }

    fn submenu(
        mtm: MainThreadMarker,
        title: &str,
        items: &[Retained<NSMenuItem>],
    ) -> Retained<NSMenuItem> {
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(title));
        for item in items {
            menu.addItem(item);
        }
        let holder = NSMenuItem::new(mtm);
        holder.setSubmenu(Some(&menu));
        holder
    }

    /// The menus a Mac app is expected to have. The Edit menu is not
    /// decoration: without it ⌘C and ⌘V do nothing in a web view's fields.
    fn main_menu(mtm: MainThreadMarker, delegate: &Delegate) -> Retained<NSMenu> {
        let me: Option<&AnyObject> = Some(delegate);
        let separator = || NSMenuItem::separatorItem(mtm);
        let links = item(
            mtm,
            "Open Other Pages in the Browser",
            sel!(toggleLinksInBrowser:),
            "",
            me,
        );
        links.setState(if links_in_browser() { 1 } else { 0 });
        let menu = NSMenu::new(mtm);
        menu.addItem(&submenu(
            mtm,
            app_title(),
            &[
                item(
                    mtm,
                    &format!("Hide {}", app_title()),
                    sel!(hide:),
                    "h",
                    None,
                ),
                separator(),
                item(mtm, "Quit LunaLux…", sel!(quitEngine:), "", me),
                item(
                    mtm,
                    &format!("Quit {}", app_title()),
                    sel!(terminate:),
                    "q",
                    None,
                ),
            ],
        ));
        menu.addItem(&submenu(
            mtm,
            "Edit",
            &[
                item(mtm, "Undo", sel!(undo:), "z", None),
                item(mtm, "Redo", sel!(redo:), "Z", None),
                separator(),
                item(mtm, "Cut", sel!(cut:), "x", None),
                item(mtm, "Copy", sel!(copy:), "c", None),
                item(mtm, "Paste", sel!(paste:), "v", None),
                item(mtm, "Select All", sel!(selectAll:), "a", None),
            ],
        ));
        menu.addItem(&submenu(
            mtm,
            "View",
            &[
                item(mtm, "This machine's Settings", sel!(goHome:), "H", me),
                item(mtm, "Back", sel!(pageBack:), "[", me),
                item(mtm, "Forward", sel!(pageForward:), "]", me),
                item(mtm, "Reload", sel!(reloadPage:), "r", me),
                separator(),
                item(mtm, "Open in the Browser", sel!(openInBrowser:), "", me),
                links,
            ],
        ));
        menu.addItem(&submenu(
            mtm,
            "Window",
            &[
                item(mtm, "Minimize", sel!(performMiniaturize:), "m", None),
                item(mtm, "Close", sel!(performClose:), "w", None),
            ],
        ));
        menu
    }
}
