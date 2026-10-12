//! MV-17: a wall's app menu in the Mac menu bar.
//!
//! MV-10 turned winit's default menu off, because its Quit item sends
//! AppKit's `terminate:` straight to the application, which ends the
//! process with no chance to ask first. That left the menu bar saying only
//! "LunaLux Multiview", with nothing under it — and the owner, at the
//! 2026-09-27 bench day, with no way to find the wall's settings: *"⌘, did
//! nothing … should have a shortcut to take us to settings"*.
//!
//! So a wall now has a menu of its own ([`crate::chrome::bar_menus`] says
//! what is in it): *Settings…* on ⌘, (the Mac's Settings key, handled here
//! as a key equivalent, before the key ever reaches the window), *Show
//! Menu*, *Fullscreen* on ⌘F (V-07), the tool's outputs, and *Quit* on ⌘Q.
//! A desk of windows (V-06's Viewer) has a *Window* menu beside it (V-07):
//! *New Window…*, *Close Window*, and every window, open or closed.
//!
//! The *Window* menu is deliberately **not** AppKit's `windowsMenu`: that
//! would have AppKit append its own list of `NSWindow`s, which knows
//! nothing of the windows the operator closed (they are not windows any
//! more, only names Viewer keeps).
//!
//! **Quit still asks.** Rather than dropping the menu to keep ⌘Q, this
//! keeps AppKit's `terminate:` and intercepts it one step later:
//! `applicationShouldTerminate:` is added to winit's application delegate
//! (which does not answer it), and it hands the question to the wall — the
//! same prompt ⌘Q, the close button and the in-window Quit put up. That
//! makes the Dock's Quit ask too, which MV-10 could not (its decision 7).
//! A logout, restart or shutdown is let through without asking: a wall
//! must never be the thing that stops a machine going down.
//!
//! Everything here runs on the main thread (AppKit's rule, and winit's
//! event loop's), and a choice made in the menu is posted to the event
//! loop as a [`MenuChoice`] rather than acted on here: this is the thread
//! that owes the mouse an answer (V-02).

use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSControlStateValueOff, NSControlStateValueOn, NSEventModifierFlags,
    NSF1FunctionKey, NSMenu, NSMenuItem, NSRunningApplication,
};
use objc2_foundation::{
    NSAppleEventDescriptor, NSAppleEventManager, NSObject, NSObjectProtocol, NSString,
};

use crate::chrome::{BarKey, BarLine, BarMenus, MenuChoice, WindowItem};

/// What the menu's target needs to answer a click.
struct TargetIvars {
    /// What each item's tag stands for, as the menu was last built.
    choices: RefCell<Vec<MenuChoice>>,
    /// Posts a choice to the event loop.
    send: Box<dyn Fn(MenuChoice)>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and this type
    // implements no `Drop` that would need to run before dealloc.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LunaLuxWallMenuTarget"]
    #[ivars = TargetIvars]
    struct MenuTarget;

    impl MenuTarget {
        #[unsafe(method(choose:))]
        fn choose(&self, sender: Option<&NSMenuItem>) {
            let Some(item) = sender else {
                return;
            };
            let tag = item.tag();
            let choice = usize::try_from(tag)
                .ok()
                .and_then(|at| self.ivars().choices.borrow().get(at).cloned());
            if let Some(choice) = choice {
                (self.ivars().send)(choice);
            }
        }
    }

    unsafe impl NSObjectProtocol for MenuTarget {}
);

impl MenuTarget {
    fn new(mtm: MainThreadMarker, send: Box<dyn Fn(MenuChoice)>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TargetIvars {
            choices: RefCell::new(Vec::new()),
            send,
        });
        unsafe { msg_send![super(this), init] }
    }
}

/// The wall's app menu, installed as the application's main menu.
pub(crate) struct MenuBar {
    mtm: MainThreadMarker,
    target: Retained<MenuTarget>,
    /// The bar itself: the app menu's item, then the *Window* menu's
    /// while there is one.
    bar: Retained<NSMenu>,
    /// The app menu: the one under the application's name.
    menu: Retained<NSMenu>,
    /// The *Window* menu (V-07), and its item in the bar.
    window_menu: Retained<NSMenu>,
    window_item: Retained<NSMenuItem>,
    /// What the menus say now, so an unchanged refresh touches nothing.
    shown: BarMenus,
    app: String,
}

impl MenuBar {
    /// Install the wall's menu as the application's main menu. `send`
    /// posts a menu choice to the event loop; `ask_to_quit` asks the wall
    /// to quit its own way and says whether it could (`false` once the
    /// event loop has gone, when AppKit's quit should simply proceed).
    pub fn install(
        mtm: MainThreadMarker,
        send: Box<dyn Fn(MenuChoice)>,
        ask_to_quit: Box<dyn Fn() -> bool>,
    ) -> Self {
        let app_name = NSRunningApplication::currentApplication()
            .localizedName()
            .map(|name| name.to_string())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "LunaLux".to_string());
        let target = MenuTarget::new(mtm, send);
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(&app_name));
        // Each item says for itself whether it can be chosen: an output a
        // platform cannot send is shown greyed, with its reason.
        menu.setAutoenablesItems(false);
        let app_item = NSMenuItem::new(mtm);
        app_item.setSubmenu(Some(&menu));
        let bar = NSMenu::new(mtm);
        bar.addItem(&app_item);
        let window_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Window"));
        window_menu.setAutoenablesItems(false);
        let window_item = NSMenuItem::new(mtm);
        window_item.setTitle(&NSString::from_str("Window"));
        window_item.setSubmenu(Some(&window_menu));
        NSApplication::sharedApplication(mtm).setMainMenu(Some(&bar));
        intercept_terminate(mtm, ask_to_quit);
        Self {
            mtm,
            target,
            bar,
            menu,
            window_menu,
            window_item,
            shown: BarMenus::default(),
            app: app_name,
        }
    }

    /// The name the menu bar shows for this application.
    pub fn app_name(&self) -> &str {
        &self.app
    }

    /// Make the menus say `menus`, if they do not already.
    pub fn show(&mut self, menus: BarMenus) {
        if menus == self.shown {
            return;
        }
        let mut choices = Vec::new();
        self.fill(&self.menu, &menus.app, &mut choices);
        self.fill(&self.window_menu, &menus.window, &mut choices);
        // The *Window* menu is in the bar only while it has something in it.
        let in_bar = self.bar.indexOfItem(&self.window_item) >= 0;
        match (menus.window.is_empty(), in_bar) {
            (false, false) => self.bar.addItem(&self.window_item),
            (true, true) => self.bar.removeItem(&self.window_item),
            _ => {}
        }
        *self.target.ivars().choices.borrow_mut() = choices;
        self.shown = menus;
    }

    /// Put `lines` in `menu`, numbering each item's tag on from `choices`,
    /// which collects what each tag stands for.
    fn fill(&self, menu: &NSMenu, lines: &[BarLine], choices: &mut Vec<MenuChoice>) {
        menu.removeAllItems();
        for line in lines {
            let BarLine::Item {
                title,
                key,
                checked,
                enabled,
                tip,
                choice,
            } = line
            else {
                menu.addItem(&NSMenuItem::separatorItem(self.mtm));
                continue;
            };
            // Quit is AppKit's own `terminate:`, sent up the responder
            // chain to the application, so that ⌘Q here and the Dock's
            // Quit reach the wall by the same road.
            let quit = *choice == MenuChoice::Window(WindowItem::Quit);
            let action = if quit {
                sel!(terminate:)
            } else {
                sel!(choose:)
            };
            let (equivalent, mask) = key_equivalent(*key);
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(self.mtm),
                    &NSString::from_str(title),
                    Some(action),
                    &NSString::from_str(&equivalent),
                )
            };
            item.setKeyEquivalentModifierMask(mask);
            if !quit {
                let target: &AnyObject = &self.target;
                unsafe { item.setTarget(Some(target)) };
            }
            item.setTag(choices.len() as isize);
            choices.push(choice.clone());
            item.setState(if *checked {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            });
            item.setEnabled(*enabled);
            if let Some(tip) = tip {
                item.setToolTip(Some(&NSString::from_str(tip)));
            }
            menu.addItem(&item);
        }
    }
}

impl Drop for MenuBar {
    fn drop(&mut self) {
        // Once the wall has gone, AppKit's quit is simply a quit.
        ASK_TO_QUIT.with(|ask| ask.borrow_mut().take());
    }
}

/// What an `NSMenuItem` is given for `key`: its key equivalent and the
/// modifiers that go with it.
fn key_equivalent(key: BarKey) -> (String, NSEventModifierFlags) {
    match key {
        BarKey::None => (String::new(), NSEventModifierFlags::empty()),
        BarKey::Command(c) => (c.to_string(), NSEventModifierFlags::Command),
        BarKey::F1 => (
            char::from_u32(NSF1FunctionKey)
                .map(String::from)
                .unwrap_or_default(),
            NSEventModifierFlags::empty(),
        ),
    }
}

thread_local! {
    /// The wall's "may I ask first", for `applicationShouldTerminate:`,
    /// which is a plain function AppKit calls and so has nowhere else to
    /// find it. Main thread only, like every AppKit call.
    static ASK_TO_QUIT: RefCell<Option<Box<dyn Fn() -> bool>>> = const { RefCell::new(None) };
}

/// `NSApplicationTerminateReply`'s two answers used here.
const TERMINATE_CANCEL: usize = 0;
const TERMINATE_NOW: usize = 1;

/// Add `applicationShouldTerminate:` to winit's application delegate, so
/// every `terminate:` — the menu's ⌘Q, the Dock's Quit, an AppleScript
/// `quit` — asks the wall first. Added only if the delegate does not
/// already answer it: a winit that one day does is left to.
fn intercept_terminate(mtm: MainThreadMarker, ask: Box<dyn Fn() -> bool>) {
    ASK_TO_QUIT.with(|slot| *slot.borrow_mut() = Some(ask));
    let Some(delegate) = NSApplication::sharedApplication(mtm).delegate() else {
        lunalux_log::say!("lunalux-view: no application delegate, so the Dock's Quit will not ask");
        return;
    };
    let object: &AnyObject = (*delegate).as_ref();
    let class: &AnyClass = object.class();
    let reply: extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject) -> usize = should_terminate;
    // SAFETY: the function's signature is the method's —
    // `- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender`,
    // an NSUInteger ("Q" on 64-bit) from an object and a selector — which
    // is what the type string says; and a class's methods may be added
    // while it is in use.
    let added = unsafe {
        objc2::ffi::class_addMethod(
            class as *const AnyClass as *mut AnyClass,
            sel!(applicationShouldTerminate:),
            std::mem::transmute::<
                extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject) -> usize,
                Imp,
            >(reply),
            c"Q@:@".as_ptr(),
        )
    };
    if !added.as_bool() {
        lunalux_log::say!(
            "lunalux-view: the application delegate already answers applicationShouldTerminate:, \
             so it is left to"
        );
    }
}

/// `applicationShouldTerminate:`. Cancels AppKit's quit and asks the wall
/// instead — the wall quits its own way, taking its tiles off the network
/// in order — unless the session is ending, or the wall has already gone.
extern "C-unwind" fn should_terminate(
    _this: &AnyObject,
    _cmd: Sel,
    _sender: *mut AnyObject,
) -> usize {
    if session_is_ending() {
        return TERMINATE_NOW;
    }
    let asked = ASK_TO_QUIT.with(|slot| slot.borrow().as_ref().is_some_and(|ask| ask()));
    if asked {
        TERMINATE_CANCEL
    } else {
        TERMINATE_NOW
    }
}

/// Whether this quit is the system logging out, restarting or shutting
/// down: the quit Apple event then carries a reason (`kAEQuitReason`).
/// A quit from the Dock, a script or the menu carries none.
fn session_is_ending() -> bool {
    /// `kAEQuitReason`, `'why?'`.
    const QUIT_REASON: u32 = u32::from_be_bytes(*b"why?");
    /// `kAELogOut`, `kAEReallyLogOut`, `kAEShowRestartDialog`,
    /// `kAEShowShutdownDialog`, `kAERestart`, `kAEShutDown`.
    const ENDING: [u32; 6] = [
        u32::from_be_bytes(*b"logo"),
        u32::from_be_bytes(*b"rlgo"),
        u32::from_be_bytes(*b"rrst"),
        u32::from_be_bytes(*b"rsdn"),
        u32::from_be_bytes(*b"rest"),
        u32::from_be_bytes(*b"shut"),
    ];
    let manager = NSAppleEventManager::sharedAppleEventManager();
    let Some(event) = manager.currentAppleEvent() else {
        return false;
    };
    // Sent by hand: objc2-foundation gates this method behind the
    // CoreServices bindings, a crate this tree does not otherwise need
    // for one four-character code.
    // SAFETY: `- (NSAppleEventDescriptor *)attributeDescriptorForKeyword:(AEKeyword)keyword`,
    // an AEKeyword being a `FourCharCode`, a `u32`; nullable, hence the
    // `Option`.
    let reason: Option<Retained<NSAppleEventDescriptor>> =
        unsafe { msg_send![&*event, attributeDescriptorForKeyword: QUIT_REASON] };
    let Some(reason) = reason else {
        return false;
    };
    let code = reason.typeCodeValue();
    ENDING.contains(&code) || ENDING.contains(&reason.enumCodeValue())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_what_appkit_expects() {
        assert_eq!(
            key_equivalent(BarKey::Command(',')),
            (",".to_string(), NSEventModifierFlags::Command)
        );
        assert_eq!(
            key_equivalent(BarKey::Command('f')),
            ("f".to_string(), NSEventModifierFlags::Command)
        );
        assert_eq!(
            key_equivalent(BarKey::F1),
            ("\u{F704}".to_string(), NSEventModifierFlags::empty())
        );
        assert_eq!(key_equivalent(BarKey::None).0, "");
    }
}
