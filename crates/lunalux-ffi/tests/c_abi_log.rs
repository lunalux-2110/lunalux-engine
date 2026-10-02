//! TOOL-08: a C host's run log, driven through the exports exactly as the
//! OBS plugin drives them — the machine's setting asked, a log opened,
//! `stages` records written once a second, the log closed — and the file
//! read back the way Bench's Timing page reads it.
//!
//! A test binary of its own, and one test, because a run log is one per
//! process and the settings file is found through an environment variable
//! the whole process reads. The settings are a scratch file, so the
//! machine's own are never read or touched.

use std::ffi::{c_char, CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr;

use lunalux_ffi::{
    lunalux_last_error, lunalux_log_close, lunalux_log_open, lunalux_log_stages,
    lunalux_log_wanted, LL_ERR_CONFIG, LL_ERR_NULL_ARG, LL_OK,
};

fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lunalux-ffi-log-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn settings(path: &Path, results: &Path, logging: bool) {
    let mut config = lunalux_config::Config::default();
    config.bench.results = results.to_path_buf();
    config.bench.logging = logging;
    config.write(path).unwrap();
}

fn last_error() -> String {
    // SAFETY: the library's own thread-local, valid until the next call.
    unsafe { CStr::from_ptr(lunalux_last_error()) }
        .to_string_lossy()
        .into_owned()
}

/// A stages record through the C surface: `names` as C strings.
fn stages(subject: &str, frame_ms: f64, names: &[&str], ms: &[f64]) -> i32 {
    let subject = CString::new(subject).unwrap();
    let owned: Vec<CString> = names.iter().map(|n| CString::new(*n).unwrap()).collect();
    let pointers: Vec<*const c_char> = owned.iter().map(|n| n.as_ptr()).collect();
    // SAFETY: every pointer is a live C string for the call; `n` entries.
    unsafe {
        lunalux_log_stages(
            subject.as_ptr(),
            frame_ms,
            pointers.as_ptr(),
            ms.as_ptr(),
            names.len(),
        )
    }
}

fn field(line: &str, key: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    match value.get(key)? {
        serde_json::Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

#[test]
fn a_host_opens_a_run_log_writes_its_stages_and_closes_it() {
    let dir = scratch();
    let results = dir.join("results");
    let settings_file = dir.join("settings.toml");
    settings(&settings_file, &results, false);
    std::env::set_var(lunalux_config::CONFIG_ENV, &settings_file);

    // With no log open a record is free and looks at nothing — not even
    // the null pointers.
    // SAFETY: with no log open the function reads no argument.
    let off = unsafe { lunalux_log_stages(ptr::null(), 16.667, ptr::null(), ptr::null(), 99) };
    assert_eq!(off, LL_OK);

    // The machine's switch, followed without a restart.
    assert_eq!(lunalux_log_wanted(), 0);
    settings(&settings_file, &results, true);
    assert_eq!(lunalux_log_wanted(), 1);

    // A tool name is a folder name.
    let bad = CString::new("../obs").unwrap();
    // SAFETY: a live C string; no path buffer.
    let rc = unsafe { lunalux_log_open(bad.as_ptr(), ptr::null_mut(), 0) };
    assert_eq!(rc, LL_ERR_CONFIG, "{}", last_error());
    // SAFETY: null is the case under test.
    let rc = unsafe { lunalux_log_open(ptr::null(), ptr::null_mut(), 0) };
    assert_eq!(rc, LL_ERR_NULL_ARG);

    // Opened where the settings' results location says, and said so.
    let tool = CString::new("obs").unwrap();
    let mut path = [0 as c_char; 1024];
    // SAFETY: a live C string and a buffer of the length given.
    let rc = unsafe { lunalux_log_open(tool.as_ptr(), path.as_mut_ptr(), path.len()) };
    assert_eq!(rc, LL_OK, "{}", last_error());
    // SAFETY: the library NUL-terminated it.
    let path = PathBuf::from(unsafe { CStr::from_ptr(path.as_ptr()) }.to_str().unwrap());
    assert!(
        path.starts_with(results.join("logs").join("obs")),
        "{}",
        path.display()
    );
    assert!(path.is_file(), "{}", path.display());

    // The output's stages, in LAT-02's names; a stage nothing went
    // through (NaN) is left out.
    let rc = stages(
        "LunaLux Output",
        16.667,
        &["canvas", "output", "handover", "queue", "slot", "encode"],
        &[0.25, 27.5, 0.75, 0.5, 15.25, f64::NAN],
    );
    assert_eq!(rc, LL_OK, "{}", last_error());
    // A source's receive, and no frame period known.
    assert_eq!(stages("Cam 1", 0.0, &["receive"], &[31.5]), LL_OK);

    // A name that would write over the record is refused, and nothing of
    // that record is written.
    let rc = stages("Refused", 16.667, &["canvas", "order"], &[1.0, 2.0]);
    assert_eq!(rc, LL_ERR_CONFIG);
    assert!(last_error().contains("\"order\""), "{}", last_error());
    // A null name is refused too.
    let subject = CString::new("Refused").unwrap();
    let names = [ptr::null::<c_char>()];
    // SAFETY: one entry each, the name null as the case under test.
    let rc =
        unsafe { lunalux_log_stages(subject.as_ptr(), 16.667, names.as_ptr(), [1.0].as_ptr(), 1) };
    assert_eq!(rc, LL_ERR_NULL_ARG);

    lunalux_log_close();
    // Closed means off: free again.
    // SAFETY: with no log open the function reads no argument.
    let off = unsafe { lunalux_log_stages(ptr::null(), 0.0, ptr::null(), ptr::null(), 1) };
    assert_eq!(off, LL_OK);

    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(field(lines[0], "kind").as_deref(), Some("header"));
    assert_eq!(field(lines[0], "tool").as_deref(), Some("obs"));
    assert!(
        lines
            .last()
            .is_some_and(|l| field(l, "kind").as_deref() == Some("closed")),
        "{text}"
    );
    let records: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| field(l, "event").as_deref() == Some("stages"))
        .collect();
    assert_eq!(records.len(), 2, "{text}");
    let output = records[0];
    assert_eq!(field(output, "subject").as_deref(), Some("LunaLux Output"));
    assert_eq!(
        field(output, "order").as_deref(),
        Some("canvas,output,handover,queue,slot")
    );
    assert_eq!(field(output, "output").as_deref(), Some("27.5"));
    assert_eq!(field(output, "frame_ms").as_deref(), Some("16.667"));
    assert_eq!(field(output, "encode"), None, "{output}");
    let source = records[1];
    assert_eq!(field(source, "subject").as_deref(), Some("Cam 1"));
    assert_eq!(field(source, "receive").as_deref(), Some("31.5"));
    assert_eq!(field(source, "frame_ms"), None, "{source}");
    assert!(!text.contains("Refused"), "{text}");

    std::env::remove_var(lunalux_config::CONFIG_ENV);
    let _ = std::fs::remove_dir_all(&dir);
}
