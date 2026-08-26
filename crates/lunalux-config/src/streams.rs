//! Saved streams: the SDPs this machine has been told about, kept by name.
//!
//! # Why this exists
//!
//! Manual mode is the interim. Until an NMOS IS-04 registry can be asked
//! "what streams are there?", every stream an operator wants comes from
//! somewhere outside LunaLux — a device's web UI, an email, a chat message
//! — and the operator's only way to use it twice is to find it again. A
//! registry gives you the second use for free; this is the poorest version
//! of that which is still worth having: paste it once, name it, and it is
//! a click from then on.
//!
//! # Why a directory of files rather than a table in `config.toml`
//!
//! `interfaces/configuration.md` ratifies a hand-rolled TOML parser over a
//! deliberately small subset, with an explicit instruction attached: *"the
//! first time the schema genuinely needs arrays, nested tables or dotted
//! keys, take the dependency. Do not grow the hand-rolled parser to meet
//! it."* A set of named multi-line documents is exactly that shape.
//!
//! Neither branch of that instruction is the right answer here, because a
//! saved stream is already a file format. An SDP is what the device
//! emitted, what IS-05 carries, what every tool in this project already
//! reads, and what a person can open, read, mail to a colleague or drop
//! into this directory by hand. Flattening one into an escaped one-line
//! TOML string would take something legible and make it unreadable, in the
//! one file whose docs insist it is "meant to be opened by a person".
//!
//! So `config.toml` gains a single scalar — `[streams] directory` — which
//! the existing subset carries without growing, and the streams themselves
//! live as `<name>.sdp` files under it. Adding one by hand is `cp`.
//!
//! # Names
//!
//! A name is what the operator types and what they will see in a list, so
//! it is kept as typed — but it also becomes a filename, so
//! [`StreamLibrary::save`] refuses the shapes that would escape the
//! directory or collide with the filesystem's own rules, naming the
//! problem in a sentence rather than silently rewriting what was typed
//! into something the operator did not choose.

use std::path::{Path, PathBuf};

/// The file extension every saved stream is stored with.
const EXTENSION: &str = "sdp";

/// The longest name a stream may be given. Not a filesystem limit — well
/// under every one of those — but a list of streams is only useful if a
/// name fits on a line next to the others.
pub const MAX_NAME: usize = 64;

/// One stream this machine has saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedStream {
    /// The name the operator gave it, which is also its filename's stem.
    pub name: String,
    /// The file it lives in, so a message can name it.
    pub path: PathBuf,
    /// The SDP text, verbatim as it was saved.
    pub sdp: String,
}

/// A directory of saved streams.
///
/// Cheap to construct and holds no state beyond the path: everything is
/// read from the directory when it is asked for, so a stream someone
/// copied in by hand while a tool was running is found on the next look
/// rather than at the next restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamLibrary {
    directory: PathBuf,
}

impl StreamLibrary {
    /// A library over `directory`. The directory is not created here — an
    /// operator who never saves a stream should not find an empty folder
    /// they did not ask for; [`StreamLibrary::save`] creates it.
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    /// Where the streams live.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Every saved stream, by name.
    ///
    /// A directory that is not there yet is not an error — it means
    /// nothing has been saved. Anything in it that is not a readable
    /// `.sdp` file is skipped rather than failing the whole list: one
    /// unreadable file must not hide the other nine.
    pub fn list(&self) -> Vec<SavedStream> {
        let Ok(entries) = std::fs::read_dir(&self.directory) else {
            return Vec::new();
        };
        let mut streams: Vec<SavedStream> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension()?.to_str()? != EXTENSION {
                    return None;
                }
                let name = path.file_stem()?.to_str()?.to_string();
                let sdp = std::fs::read_to_string(&path).ok()?;
                Some(SavedStream { name, path, sdp })
            })
            .collect();
        // Alphabetical, so a list of streams reads the same way twice.
        streams.sort_by_key(|stream| stream.name.to_lowercase());
        streams
    }

    /// One saved stream by name, or a sentence saying it is not there and
    /// what is.
    pub fn load(&self, name: &str) -> Result<SavedStream, String> {
        let name = name.trim();
        check_name(name)?;
        let path = self.path_for(name);
        match std::fs::read_to_string(&path) {
            Ok(sdp) => Ok(SavedStream {
                name: name.to_string(),
                path,
                sdp,
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(format!(
                "There is no saved stream called \"{name}\" — this machine has {}.",
                self.name_list()
            )),
            Err(e) => Err(format!("Could not read {}: {e}", path.display())),
        }
    }

    /// Writes `sdp` down under `name`, replacing whatever was there.
    ///
    /// Deliberately no "that name is taken" refusal: re-pasting a stream
    /// whose group has moved and saving it under the name it already has
    /// is the *normal* second use of this, not a mistake to be protected
    /// from. What is refused is a name that could not be a file.
    pub fn save(&self, name: &str, sdp: &str) -> Result<SavedStream, String> {
        let name = name.trim();
        check_name(name)?;
        std::fs::create_dir_all(&self.directory).map_err(|e| {
            format!(
                "Saved streams cannot go in {}: {e}",
                self.directory.display()
            )
        })?;
        let path = self.path_for(name);
        std::fs::write(&path, sdp)
            .map_err(|e| format!("Could not write {}: {e}", path.display()))?;
        Ok(SavedStream {
            name: name.to_string(),
            path,
            sdp: sdp.to_string(),
        })
    }

    /// Forgets a saved stream. Removing one that is not there is not an
    /// error: the operator's intent — "that name should not be in the
    /// list" — is satisfied either way.
    pub fn remove(&self, name: &str) -> Result<(), String> {
        let name = name.trim();
        check_name(name)?;
        let path = self.path_for(name);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("Could not remove {}: {e}", path.display())),
        }
    }

    fn path_for(&self, name: &str) -> PathBuf {
        self.directory.join(format!("{name}.{EXTENSION}"))
    }

    /// The saved names as a phrase, for a "no such stream" message. Says
    /// "nothing saved yet" rather than an empty list, which reads as a
    /// bug.
    fn name_list(&self) -> String {
        let names: Vec<String> = self.list().into_iter().map(|s| s.name).collect();
        if names.is_empty() {
            return "nothing saved yet".to_string();
        }
        names.join(", ")
    }
}

/// Whether `name` can be a stream's name, and a sentence if it cannot.
///
/// The rule is "a name that is also a plain filename in one directory".
/// Path separators and `..` are refused because they would write outside
/// the library; the rest are the characters that break on one filesystem
/// or another (Windows is a target this project intends to reach), and it
/// is better to say so when the name is typed than to write a file the
/// operator cannot later see.
pub fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("A saved stream needs a name to be found by.".to_string());
    }
    if name.chars().count() > MAX_NAME {
        return Err(format!(
            "\"{name}\" is longer than {MAX_NAME} characters — a name has to fit in a list."
        ));
    }
    if name == "." || name == ".." || name.starts_with('.') {
        return Err(format!(
            "\"{name}\" cannot be a stream's name — names starting with a dot are hidden files."
        ));
    }
    if let Some(bad) = name.chars().find(|ch| {
        matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || ch.is_control()
    }) {
        return Err(format!(
            "\"{name}\" cannot be a stream's name: it has to be usable as a filename, and \
             {} is not.",
            describe_char(bad)
        ));
    }
    Ok(())
}

fn describe_char(ch: char) -> String {
    if ch.is_control() {
        return "a control character".to_string();
    }
    format!("`{ch}`")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_library(name: &str) -> StreamLibrary {
        let dir = std::env::temp_dir().join(format!(
            "lunalux-streams-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        StreamLibrary::new(dir)
    }

    const SDP: &str = "v=0\r\no=- 1 1 IN IP4 10.0.0.2\r\ns=SDI 1\r\nt=0 0\r\n\
                       m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.21.10.1/64\r\n";

    #[test]
    fn a_library_over_a_directory_that_does_not_exist_yet_is_simply_empty() {
        let library = temp_library("absent");
        assert!(library.list().is_empty());
        assert!(!library.directory().exists(), "listing must not create it");
    }

    #[test]
    fn a_saved_stream_comes_back_by_name_and_is_the_same_text() {
        let library = temp_library("roundtrip");
        library.save("Camera 1", SDP).unwrap();
        let loaded = library.load("Camera 1").unwrap();
        assert_eq!(loaded.sdp, SDP);
        assert_eq!(loaded.name, "Camera 1");
        assert_eq!(library.list().len(), 1);
        std::fs::remove_dir_all(library.directory()).ok();
    }

    #[test]
    fn saving_the_same_name_again_replaces_it_rather_than_refusing() {
        let library = temp_library("replace");
        library.save("feed", SDP).unwrap();
        let moved = SDP.replace("239.21.10.1", "239.21.10.9");
        library.save("feed", &moved).unwrap();
        assert_eq!(library.load("feed").unwrap().sdp, moved);
        assert_eq!(library.list().len(), 1, "not two entries under one name");
        std::fs::remove_dir_all(library.directory()).ok();
    }

    #[test]
    fn the_list_is_alphabetical_so_it_reads_the_same_way_twice() {
        let library = temp_library("order");
        for name in ["zulu", "Alpha", "mike"] {
            library.save(name, SDP).unwrap();
        }
        let names: Vec<String> = library.list().into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["Alpha", "mike", "zulu"]);
        std::fs::remove_dir_all(library.directory()).ok();
    }

    #[test]
    fn a_stream_dropped_in_by_hand_is_found_without_a_restart() {
        let library = temp_library("byhand");
        library.save("first", SDP).unwrap();
        std::fs::write(library.directory().join("second.sdp"), SDP).unwrap();
        // And something that is not an SDP at all is ignored, not fatal.
        std::fs::write(library.directory().join("notes.txt"), "hello").unwrap();
        let names: Vec<String> = library.list().into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["first", "second"]);
        std::fs::remove_dir_all(library.directory()).ok();
    }

    #[test]
    fn asking_for_a_stream_that_is_not_there_says_what_is() {
        let library = temp_library("missing");
        library.save("kept", SDP).unwrap();
        let error = library.load("gone").unwrap_err();
        assert!(error.contains("gone"), "{error}");
        assert!(error.contains("kept"), "{error}");
        std::fs::remove_dir_all(library.directory()).ok();
    }

    #[test]
    fn a_name_that_would_write_outside_the_library_is_refused_by_name() {
        for bad in ["../escape", "a/b", "..", ".hidden", ""] {
            let error = check_name(bad).unwrap_err();
            assert!(!error.is_empty(), "{bad:?} should have been refused");
        }
        assert!(check_name("SDI 1 — camera").is_ok());
        assert!(check_name("cam_2-b").is_ok());
    }

    #[test]
    fn forgetting_a_stream_that_was_never_saved_is_not_an_error() {
        let library = temp_library("forget");
        library.remove("never-existed").unwrap();
        library.save("real", SDP).unwrap();
        library.remove("real").unwrap();
        assert!(library.list().is_empty());
        std::fs::remove_dir_all(library.directory()).ok();
    }
}
