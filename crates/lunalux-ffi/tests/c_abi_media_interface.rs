//! OBS-08: the interface a fresh receiver should join on, through the C
//! ABI — the settings file's choice first, and "not the default route's"
//! as the tie-break when the file says nothing.
//!
//! One file of its own because it points `$LUNALUX_CONFIG` at settings of
//! its own, and the environment is the whole process's: in the node tests'
//! binary this would move the port every other test's client dials.

use std::ffi::{CStr, CString};

use lunalux_ffi::*;

fn media_interface() -> Option<String> {
    let raw = lunalux_media_interface();
    if raw.is_null() {
        return None;
    }
    // SAFETY: a non-null return is an owned NUL-terminated string.
    let name = unsafe { CStr::from_ptr(raw) }.to_str().unwrap().to_string();
    // SAFETY: returned by this library, freed exactly once.
    unsafe { lunalux_string_free(raw) };
    Some(name)
}

fn settings(dir: &std::path::Path, interface: &str) -> std::path::PathBuf {
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        format!("version = 1\n\n[network]\ninterface = \"{interface}\"\n"),
    )
    .unwrap();
    path
}

/// All three cases in one test, because each sets the environment the
/// others read.
#[test]
fn a_new_receiver_joins_where_this_machines_settings_say() {
    let dir = std::env::temp_dir().join(format!("obs08-media-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    // The settings file names it: that is the answer, whatever it is —
    // the operator's choice outranks every heuristic, including for a NIC
    // that is unplugged today.
    std::env::set_var("LUNALUX_CONFIG", settings(&dir, "en-obs08"));
    assert_eq!(media_interface().as_deref(), Some("en-obs08"));

    // Empty: discovery, which never picks loopback and prefers a NIC with
    // no default route on it.
    std::env::set_var("LUNALUX_CONFIG", settings(&dir, ""));
    let interfaces = lunalux_net::list_interfaces().unwrap();
    let expected = lunalux_config::discover_interface(&interfaces);
    let chosen = media_interface();
    assert_eq!(chosen, expected);
    if let Some(chosen) = &chosen {
        let iface = interfaces.iter().find(|i| &i.name == chosen).unwrap();
        assert!(!iface.flags.is_loopback, "{chosen} is loopback");
        let routes = lunalux_net::default_route_interfaces();
        let route_free_exists = interfaces.iter().any(|i| {
            i.is_usable_for_multicast()
                && !i.flags.is_loopback
                && i.primary_ipv4().is_some()
                && !routes.contains(&i.name)
        });
        if route_free_exists {
            assert!(
                !routes.contains(chosen),
                "{chosen} holds the default route, and a route-free NIC was there"
            );
        }
    }

    // No settings file at all is the same as an empty one.
    std::env::set_var("LUNALUX_CONFIG", dir.join("missing.toml"));
    assert_eq!(media_interface(), expected);

    let _ = std::fs::remove_dir_all(&dir);
}

/// The default route's interface says so; anything else, and null, does not.
#[test]
fn the_default_routes_interface_is_known_by_name() {
    for routed in lunalux_net::default_route_interfaces() {
        let name = CString::new(routed.clone()).unwrap();
        // SAFETY: a NUL-terminated string that outlives the call.
        assert_eq!(
            unsafe { lunalux_interface_has_default_route(name.as_ptr()) },
            1,
            "{routed}"
        );
    }
    let lo = CString::new("lo0").unwrap();
    // SAFETY: as above; and null is documented as refused with 0.
    unsafe {
        assert_eq!(lunalux_interface_has_default_route(lo.as_ptr()), 0);
        assert_eq!(lunalux_interface_has_default_route(std::ptr::null()), 0);
    }
}
