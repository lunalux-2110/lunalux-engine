//! What can go wrong reading or writing the configuration file.

use std::path::PathBuf;

use crate::toml::TomlError;

/// A configuration failure, phrased so a tool can print it and an operator
/// can act on it: every variant names the file it is about.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The file exists but could not be read.
    #[error("cannot read the settings file {}: {source}", path.display())]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },

    /// The file could not be written — a read-only home directory, a full
    /// disk, or a path whose parent could not be created.
    #[error("cannot write the settings file {}: {source}", path.display())]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },

    /// The file is not in the small TOML subset LunaLux writes.
    #[error("{} is not readable as settings — {source}", path.display())]
    Syntax { path: PathBuf, source: TomlError },

    /// A setting parsed as TOML but is not a value LunaLux can use: a
    /// malformed address, a port of zero, a group outside the multicast
    /// range.
    #[error("the setting `{setting}` is not usable: {message}")]
    Setting { setting: String, message: String },

    /// There is no home directory to put a settings file in, and none was
    /// named explicitly.
    #[error(
        "this machine reports no home directory, so LunaLux does not know where its settings \
         live — pass --config with a path, or set LUNALUX_CONFIG"
    )]
    NoHome,
}

impl ConfigError {
    pub(crate) fn setting(setting: impl Into<String>, message: impl Into<String>) -> Self {
        ConfigError::Setting {
            setting: setting.into(),
            message: message.into(),
        }
    }
}
