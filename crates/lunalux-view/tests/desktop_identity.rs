//! LX-05: a Linux desktop shows a window's icon by matching its app id
//! against the name of an installed `.desktop` file. The id is set in this
//! crate, and the file lives in `scripts/assets/linux/`. Nothing links the
//! two, so a rename of either would quietly bring back the generic cog
//! icon. That is exactly the "Linux-ness in the operator's face" LX-05
//! removed. This test is the link.

use std::path::PathBuf;

use lunalux_view::app::{MULTIVIEW_APP_ID, VIEWER_APP_ID};

fn assets() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/assets/linux")
}

fn entry(app_id: &str) -> String {
    let path = assets().join(format!("{app_id}.desktop"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "{} is what a window claiming `{app_id}` is matched to, and it cannot be read: {e}",
            path.display()
        )
    })
}

#[test]
fn every_window_identity_has_a_launcher_of_that_name() {
    for app_id in [VIEWER_APP_ID, MULTIVIEW_APP_ID] {
        let text = entry(app_id);
        // X11 matches on WM_CLASS rather than the file name, so the entry
        // has to name the class as well.
        assert!(
            text.lines()
                .any(|line| line == format!("StartupWMClass={app_id}")),
            "{app_id}.desktop does not name its own window class:\n{text}"
        );
    }
}

#[test]
fn every_launcher_icon_is_shipped_at_the_sizes_it_is_installed_at() {
    for app_id in [VIEWER_APP_ID, MULTIVIEW_APP_ID] {
        let text = entry(app_id);
        let icon = text
            .lines()
            .find_map(|line| line.strip_prefix("Icon="))
            .unwrap_or_else(|| panic!("{app_id}.desktop names no icon"));
        for size in ["48x48", "128x128", "256x256", "512x512"] {
            let png = assets().join(format!("icons/{size}/{icon}.png"));
            assert!(
                png.is_file(),
                "{app_id}.desktop asks for {icon}, but {} is missing",
                png.display()
            );
        }
    }
}
