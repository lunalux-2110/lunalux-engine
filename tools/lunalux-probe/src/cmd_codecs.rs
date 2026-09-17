//! `probe codecs`: what this machine can decode, and what it could not
//! load.
//!
//! The bench surface T-02 sized. A compressed stream that will not become
//! pixels has two very different causes — no plugin answers to its media
//! subtype, or a plugin that should have is sitting in the directory
//! refusing to load — and from the outside they look identical: a tile
//! that never gets a picture. This says which, before a stream is
//! involved at all.
//!
//! Nothing here decides anything: [`CodecRegistry::load`] is the same
//! loader `probe live` and every other tool takes, so a plugin listed
//! here is a plugin that will be found, and one skipped here is one that
//! will be skipped there for the same stated reason.

use std::path::Path;

use lunalux_codec_host::{CodecRegistry, LoadNote, PLUGIN_EXTENSION};

/// Render the listing for `dir` (or the installed codec directory).
///
/// A missing directory is a normal empty result rather than an error —
/// registry rule 1, and the reason is worth repeating here: an engine
/// with no codecs installed receives, identifies and measures compressed
/// streams perfectly well, it simply cannot turn them into pixels.
pub fn render(dir: Option<&Path>) -> Result<String, String> {
    let registry =
        CodecRegistry::load(dir).map_err(|e| format!("looking for codec plugins: {e}"))?;
    let mut out = String::new();

    match registry.directory() {
        Some(path) => out.push_str(&format!("codec directory: {}\n", path.display())),
        // `load` reaches this only with no override and no home
        // directory, which is a service account or a stripped container.
        None => out.push_str(
            "codec directory: none — no --codec-dir was given and this user has no home \
             directory to hold the installed one\n",
        ),
    }

    if registry.is_empty() {
        out.push_str("no codecs loaded\n");
    } else {
        out.push_str(&format!("{} codec(s):\n", registry.plugins().len()));
        for plugin in registry.plugins() {
            let info = plugin.info();
            out.push_str(&format!(
                "  video/{}  {} ({}) {}\n",
                info.media_subtype, info.display_name, info.codec_id, info.plugin_version
            ));
            out.push_str(&format!(
                "    {} | chroma {} | depth {}\n",
                match (info.can_encode(), info.can_decode()) {
                    (true, true) => "encode, decode",
                    (true, false) => "encode only",
                    (false, true) => "decode only",
                    (false, false) => "neither encode nor decode",
                },
                join(info.chroma.iter().map(|c| c.to_string())),
                join(info.depths.iter().map(|d| d.to_string())),
            ));
            out.push_str(&format!("    {}\n", info.path.display()));
        }
    }

    // The skips, always — including on a successful load, because "loaded
    // three, skipped one" is the case this listing exists for and a
    // skipped plugin printed only on failure would be invisible in it.
    //
    // A note *about the directory itself* is not one of them: the loader
    // reports a missing directory as a skip, and printing "1 candidate did
    // not load" for it would name a plugin that was never there. It is
    // said in the directory's own words instead.
    let (about_dir, candidates): (Vec<_>, Vec<_>) = registry
        .notes()
        .iter()
        .filter(|note| note.is_skip())
        .partition(|note| matches!(note, LoadNote::Skipped { path, .. } if Some(path.as_path()) == registry.directory()));

    for note in &about_dir {
        if let LoadNote::Skipped { reason, .. } = note {
            out.push_str(&format!("({reason})\n"));
        }
    }
    if !candidates.is_empty() {
        out.push_str(&format!(
            "\n{} candidate(s) did not load:\n",
            candidates.len()
        ));
        for note in &candidates {
            out.push_str(&format!("  {note}\n"));
        }
    }

    if registry.is_empty() && candidates.is_empty() && about_dir.is_empty() {
        out.push_str(&format!(
            "(a plugin is a *.{PLUGIN_EXTENSION} file in that directory; --codec-dir points at \
             another one)\n"
        ));
    }
    Ok(out)
}

fn join(values: impl Iterator<Item = String>) -> String {
    let joined: Vec<String> = values.collect();
    if joined.is_empty() {
        "none declared".to_string()
    } else {
        joined.join(", ")
    }
}
