//! What a person hand-editing a layout file is told when they get it
//! wrong — MV-01's "a malformed file is a named error, not a blank
//! window", driven through the real binary.
//!
//! None of these open a window: every one of them is a refusal that
//! happens before a GPU is asked for, which is exactly the property being
//! pinned. A layout mistake must cost a sentence, not a black rectangle.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn multiview(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lunalux-multiview"))
        .args(args)
        .output()
        .expect("the multiviewer binary should run")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

/// A layout file in a scratch directory of this test's own, so nothing
/// here reads or writes a developer's real files.
fn write_layout(name: &str, text: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lunalux-mv-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    let path = dir.join(format!("{name}.lmv"));
    std::fs::write(&path, text).expect("writing the layout");
    path
}

#[test]
fn the_presets_and_the_format_are_printed_on_request() {
    let output = multiview(&["--list-layouts"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = String::from_utf8_lossy(&output.stdout);
    for preset in ["2x2", "3x3", "4x4", "1+5", "latency-pair", "difference"] {
        assert!(text.contains(preset), "{preset} is not in {text}");
    }
    for line in ["tile <x> <y> <w> <h> <key>", "diff <x> <y> <w> <h> <key>"] {
        assert!(text.contains(line), "the format is not shown: {text}");
    }
}

#[test]
fn the_layouts_shipped_with_the_tool_parse() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("layouts");
    let mut seen = 0;
    for entry in std::fs::read_dir(&dir).expect("the layouts directory") {
        let path = entry.expect("a directory entry").path();
        if path.extension().is_none_or(|ext| ext != "lmv") {
            continue;
        }
        seen += 1;
        let text = std::fs::read_to_string(&path).expect("reading the layout");
        lunalux_view::layout::Layout::parse(&text)
            .unwrap_or_else(|e| panic!("{} does not parse: {e}", path.display()));
    }
    assert!(seen >= 2, "expected the example layouts to be there");
}

#[test]
fn a_typo_in_a_layout_file_names_the_line_rather_than_opening_a_blank_window() {
    let path = write_layout(
        "broken",
        "name Studio A\ntile 0 0 0.5 1 left\ntile 0.5 0 half 1 right\n",
    );
    let output = multiview(&["--layout", path.to_str().unwrap(), "--synthetic", "1"]);
    assert!(!output.status.success(), "a broken layout should not run");
    let message = stderr(&output);
    assert!(message.contains("line 3"), "{message}");
    assert!(message.contains("half"), "{message}");
}

#[test]
fn a_layout_that_leaves_the_window_is_refused_by_tile_name() {
    let path = write_layout("overflow", "tile 0.5 0 0.75 1 wide Too wide\n");
    let output = multiview(&["--layout", path.to_str().unwrap(), "--synthetic", "1"]);
    assert!(!output.status.success());
    let message = stderr(&output);
    assert!(message.contains("wide"), "{message}");
    assert!(message.contains("outside the window"), "{message}");
}

#[test]
fn a_preset_that_does_not_exist_lists_the_ones_that_do() {
    let output = multiview(&["--layout", "2x3", "--synthetic", "1"]);
    assert!(!output.status.success());
    let message = stderr(&output);
    assert!(message.contains("2x2"), "{message}");
    assert!(message.contains("not a layout preset"), "{message}");
}

#[test]
fn a_stream_sent_to_a_tile_that_is_not_there_says_which_tiles_are() {
    let path = write_layout("named", "tile 0 0 0.5 1 left\ntile 0.5 0 0.5 1 right\n");
    let output = multiview(&[
        "--layout",
        path.to_str().unwrap(),
        "--tile",
        "middle=nowhere.sdp",
    ]);
    assert!(!output.status.success());
    let message = stderr(&output);
    assert!(message.contains("no tile called `middle`"), "{message}");
    assert!(message.contains("left"), "{message}");
    assert!(message.contains("right"), "{message}");
}

#[test]
fn a_wall_with_nothing_in_it_and_no_way_to_fill_it_says_so() {
    let output = multiview(&["--no-nmos"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("nothing to show"),
        "{}",
        stderr(&output)
    );
}
