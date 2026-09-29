//! Finding plugins on disk.
//!
//! `~/Library/Application Support/LunaLux/codecs/` is where an installed
//! plugin lives on a Mac (`codec-plugin.md`), and the XDG data directory's
//! `lunalux/codecs/` (`~/.local/share/lunalux/codecs/`) everywhere else —
//! beside the results folder, the same data directory `lunalux-config`
//! uses (LX-08). `--codec-dir` overrides it, which is what every test in
//! this crate uses.
//!
//! # Three rules, each of which is an acceptance criterion
//!
//! 1. **A missing codec directory is a normal empty result, not an error.**
//!    An engine with no codecs installed receives, identifies and measures
//!    compressed streams perfectly well — it just cannot turn them into
//!    pixels (ADR 0015 §1). Treating the absence as a failure would make a
//!    perfectly good installation look broken.
//! 2. **Nothing is skipped silently.** Every candidate file that does not
//!    become a plugin produces a [`LoadNote`] saying which file and why, in
//!    the words the error itself used. A plugin from an ABI version this
//!    host does not speak is the case the brief names, and it reads like a
//!    log line because it is one.
//! 3. **One bad plugin does not stop the others.** Loading is per-file;
//!    a library that will not open, or lies about its capabilities, costs
//!    exactly itself.
//!
//! Notes rather than a logging crate: this project reports non-fatal
//! findings by returning them (`lunalux-sdp`'s `SdpWarning`,
//! `lunalux-nmos-node`'s `warnings()`), because a returned note is
//! testable and a log line is not.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::error::CodecError;
use crate::plugin::CodecPlugin;

/// The file extension a plugin has on this platform.
pub const PLUGIN_EXTENSION: &str = if cfg!(target_os = "macos") {
    "dylib"
} else if cfg!(windows) {
    "dll"
} else {
    "so"
};

/// Something worth saying about one candidate file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadNote {
    /// A plugin loaded and validated.
    Loaded { path: PathBuf, describes: String },
    /// A candidate that did not become a plugin, and why.
    Skipped { path: PathBuf, reason: String },
}

impl fmt::Display for LoadNote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadNote::Loaded { path, describes } => {
                write!(f, "codec loaded: {describes} [{}]", path.display())
            }
            LoadNote::Skipped { path, reason } => {
                write!(f, "codec skipped: {} — {reason}", path.display())
            }
        }
    }
}

impl LoadNote {
    /// Whether this note is a plugin that did not load.
    pub fn is_skip(&self) -> bool {
        matches!(self, LoadNote::Skipped { .. })
    }
}

/// Every plugin found in a directory, plus what was said about the ones
/// that were not.
#[derive(Debug, Clone, Default)]
pub struct CodecRegistry {
    plugins: Vec<CodecPlugin>,
    notes: Vec<LoadNote>,
    directory: Option<PathBuf>,
}

impl CodecRegistry {
    /// An empty registry: no codecs, nothing to say about it.
    pub fn empty() -> Self {
        Self::default()
    }

    /// The default location an installed plugin lives in, if this user has
    /// a home directory at all.
    pub fn default_directory() -> Option<PathBuf> {
        default_directory_from(
            std::env::var_os("HOME").map(PathBuf::from),
            std::env::var_os("XDG_DATA_HOME").map(PathBuf::from),
        )
    }

    /// Load every plugin in `directory`.
    ///
    /// A directory that is not there is an empty registry with a note, not
    /// an error — see rule 1 in the module docs. A directory that exists
    /// but cannot be read *is* an error, because that is a permissions
    /// problem an operator can fix and should hear about.
    pub fn load_dir(directory: &Path) -> Result<Self, CodecError> {
        let mut registry = Self {
            directory: Some(directory.to_path_buf()),
            ..Self::default()
        };
        if !directory.exists() {
            registry.notes.push(LoadNote::Skipped {
                path: directory.to_path_buf(),
                reason: "no codec directory: this engine can carry compressed streams but not \
                         decode them"
                    .to_string(),
            });
            return Ok(registry);
        }

        let entries = std::fs::read_dir(directory).map_err(|e| CodecError::ReadDir {
            path: directory.to_path_buf(),
            reason: e.to_string(),
        })?;

        // Sorted, so that a registry built twice on one machine is the
        // same registry — which matters the moment two plugins answer to
        // the same subtype and `find_by_subtype` has to pick one.
        let mut candidates: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().and_then(|e| e.to_str()) == Some(PLUGIN_EXTENSION)
                    && path.is_file()
            })
            .collect();
        candidates.sort();

        for path in candidates {
            match CodecPlugin::load(&path) {
                Ok(plugin) => {
                    registry.notes.push(LoadNote::Loaded {
                        path: path.clone(),
                        describes: plugin.info().to_string(),
                    });
                    registry.plugins.push(plugin);
                }
                Err(err) => registry.notes.push(LoadNote::Skipped {
                    path,
                    reason: err.to_string(),
                }),
            }
        }
        Ok(registry)
    }

    /// Load from `override_dir` if given, otherwise from the default
    /// location, otherwise nothing.
    pub fn load(override_dir: Option<&Path>) -> Result<Self, CodecError> {
        match override_dir {
            Some(dir) => Self::load_dir(dir),
            None => match Self::default_directory() {
                Some(dir) => Self::load_dir(&dir),
                None => Ok(Self::empty()),
            },
        }
    }

    /// Every plugin that loaded.
    pub fn plugins(&self) -> &[CodecPlugin] {
        &self.plugins
    }

    /// Everything worth saying about this load — what came up, and what
    /// did not and why.
    pub fn notes(&self) -> &[LoadNote] {
        &self.notes
    }

    /// The directory this registry was built from, if any.
    pub fn directory(&self) -> Option<&Path> {
        self.directory.as_deref()
    }

    /// Whether any codec loaded.
    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    /// The plugin answering to an SDP media subtype (`"pyrowave"` for
    /// `video/pyrowave`), matched case-insensitively as SDP is.
    pub fn find_by_subtype(&self, subtype: &str) -> Option<&CodecPlugin> {
        self.plugins
            .iter()
            .find(|p| p.info().media_subtype.eq_ignore_ascii_case(subtype))
    }

    /// The plugin with this codec id.
    pub fn find_by_id(&self, codec_id: &str) -> Option<&CodecPlugin> {
        self.plugins.iter().find(|p| p.info().codec_id == codec_id)
    }

    /// What a receiver that decodes through this registry can be given:
    /// `video/raw`, then `video/<subtype>` for every plugin that decodes,
    /// each once, in load order. See [`decodable_media_types`].
    pub fn decodable_media_types(&self) -> Vec<String> {
        let mut types = vec!["video/raw".to_string()];
        for plugin in &self.plugins {
            let media_type = format!("video/{}", plugin.info().media_subtype);
            if plugin.info().can_decode() && !types.contains(&media_type) {
                types.push(media_type);
            }
        }
        types
    }
}

/// What a receiver on this machine can be given, as IS-04 `caps.media_types`
/// (OBS-10, MV-07): uncompressed video, and the media type of every codec
/// plugin in `override_dir` — or the operator's codec directory when it is
/// `None` — that decodes.
///
/// Every LunaLux receiver that advertises itself on a node asks this, and
/// asks the same loader its own decoder is found by. So a receiver
/// advertises `video/pyrowave` exactly when a stream routed to it would
/// find a PyroWave decoder, and a controller is never offered a route that
/// ends in "no codec". A directory that cannot be read advertises
/// uncompressed video alone. Bench's viewer slots and the wall's tiles both
/// call this; a new receiver should too.
pub fn decodable_media_types(override_dir: Option<&Path>) -> Vec<String> {
    CodecRegistry::load(override_dir)
        .map(|registry| registry.decodable_media_types())
        .unwrap_or_else(|_| CodecRegistry::empty().decodable_media_types())
}

/// [`CodecRegistry::default_directory`], with the environment passed in so
/// both platforms' answers are testable on either.
///
/// On Linux this was the Mac path until LX-08, which is how the-brain came
/// to have a `~/Library/Application Support` of its own. The rule for the
/// data directory is `lunalux-config`'s: `$XDG_DATA_HOME` when it is set
/// and absolute (the XDG spec says to ignore a relative one), otherwise
/// `~/.local/share`.
fn default_directory_from(
    home: Option<PathBuf>,
    xdg_data_home: Option<PathBuf>,
) -> Option<PathBuf> {
    let home = home.filter(|h| !h.as_os_str().is_empty());
    if cfg!(target_os = "macos") {
        return home.map(|h| {
            h.join("Library")
                .join("Application Support")
                .join("LunaLux")
                .join("codecs")
        });
    }
    let data = match xdg_data_home.filter(|x| x.is_absolute()) {
        Some(xdg) => xdg,
        None => home?.join(".local").join("share"),
    };
    Some(data.join("lunalux").join("codecs"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_codec_directory_is_an_empty_registry_and_a_note() {
        let registry = CodecRegistry::load_dir(Path::new("/nonexistent/lunalux/codecs"))
            .expect("a missing directory is not an error");
        assert!(registry.is_empty());
        assert_eq!(registry.notes().len(), 1);
        assert!(registry.notes()[0].is_skip());
        assert!(
            registry.notes()[0]
                .to_string()
                .contains("no codec directory"),
            "{}",
            registry.notes()[0]
        );
    }

    #[test]
    fn an_empty_codec_directory_is_an_empty_registry_and_no_complaint() {
        let dir = std::env::temp_dir().join(format!("lunalux-codecs-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a directory");
        let registry = CodecRegistry::load_dir(&dir).expect("loads");
        assert!(registry.is_empty());
        assert!(registry.notes().is_empty(), "nothing to say about nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_is_not_a_library_is_skipped_by_name() {
        let dir = std::env::temp_dir().join(format!("lunalux-codecs-junk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a directory");
        let junk = dir.join(format!("not-a-codec.{PLUGIN_EXTENSION}"));
        std::fs::write(&junk, b"nope").expect("writes");
        // A file with the wrong extension is not even a candidate.
        std::fs::write(dir.join("README.txt"), b"nope").expect("writes");

        let registry = CodecRegistry::load_dir(&dir).expect("loads");
        assert!(registry.is_empty());
        assert_eq!(registry.notes().len(), 1, "only the candidate is reported");
        let note = registry.notes()[0].to_string();
        assert!(note.contains("not-a-codec"), "{note}");
        assert!(note.starts_with("codec skipped:"), "{note}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_default_directory_is_the_one_the_interface_doc_names() {
        if let Some(dir) = CodecRegistry::default_directory() {
            let expected = if cfg!(target_os = "macos") {
                "Library/Application Support/LunaLux/codecs"
            } else {
                "lunalux/codecs"
            };
            assert!(dir.ends_with(expected), "{dir:?}");
        }
    }

    #[test]
    fn off_the_mac_the_codecs_live_in_the_xdg_data_directory() {
        if cfg!(target_os = "macos") {
            return;
        }
        let home = Some(PathBuf::from("/home/me"));
        assert_eq!(
            default_directory_from(home.clone(), None),
            Some(PathBuf::from("/home/me/.local/share/lunalux/codecs"))
        );
        assert_eq!(
            default_directory_from(home.clone(), Some(PathBuf::from("/data"))),
            Some(PathBuf::from("/data/lunalux/codecs"))
        );
        // A relative XDG_DATA_HOME is invalid by the spec and ignored.
        assert_eq!(
            default_directory_from(home, Some(PathBuf::from("rel"))),
            Some(PathBuf::from("/home/me/.local/share/lunalux/codecs"))
        );
        assert_eq!(default_directory_from(None, None), None);
    }

    #[test]
    fn on_the_mac_the_codecs_stay_in_application_support() {
        if !cfg!(target_os = "macos") {
            return;
        }
        assert_eq!(
            default_directory_from(
                Some(PathBuf::from("/Users/me")),
                Some(PathBuf::from("/data"))
            ),
            Some(PathBuf::from(
                "/Users/me/Library/Application Support/LunaLux/codecs"
            ))
        );
    }
}
