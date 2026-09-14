//! Why a registration was refused.

/// What can go wrong when a host offers this crate a resource to serve.
///
/// Deliberately small. Reading the Node API cannot fail — it answers from
/// what is registered — so every error here is about *registering*, and
/// every one of them names the parameter that was missing or unusable.
/// Library crates never panic on bad input (`conventions.md`): an SDP that
/// arrives from a generator we did not write is expected input, not a bug.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NodeError {
    /// The transport file did not parse as SDP at all.
    #[error("{name}'s stream description could not be read: {detail}")]
    BadTransportFile { name: String, detail: String },

    /// The transport file parsed but has no video media section, so there
    /// is no flow to describe. On this project's own senders that means
    /// something upstream wrote an empty file.
    #[error("{name}'s stream description contains no video")]
    NoVideo { name: String },

    /// The transport file parsed but has no audio media section, and the
    /// caller asked for the audio essence. The audio twin of
    /// [`NodeError::NoVideo`], and what a host gets when it registers a
    /// video-only description as a sound sender.
    #[error("{name}'s stream description contains no audio")]
    NoAudio { name: String },

    /// The video is there but a parameter IS-04 requires of a flow is not,
    /// or is one this crate cannot map to the IS-04 model. Naming the
    /// parameter is the point: the alternative is inventing a plausible
    /// value and publishing it as fact.
    #[error("{name} cannot be described as an IS-04 flow: {detail}")]
    UnusableFormat { name: String, detail: String },

    /// A registration key was empty, or held a character that would make
    /// the state file unreadable.
    #[error("{detail}")]
    BadKey { detail: String },
}

impl NodeError {
    /// What an operator can do about it, in one sentence — the same
    /// convention `lunalux-nmos`'s client-side errors follow, so a host can
    /// put either in front of a person without knowing which it has.
    pub fn what_to_do(&self) -> &'static str {
        match self {
            NodeError::BadTransportFile { .. } => {
                "Check the SDP the sender wrote — LunaLux Probe will say which line it stopped on."
            }
            NodeError::NoVideo { .. } => {
                "The sender wrote a transport file with no video in it; check that it actually \
                 started."
            }
            NodeError::NoAudio { .. } => {
                "The sender wrote a transport file with no audio in it; check that its audio \
                 essence is switched on."
            }
            NodeError::UnusableFormat { .. } => {
                "This stream can still be sent and received — it just cannot be advertised over \
                 NMOS until the named parameter is present."
            }
            NodeError::BadKey { .. } => {
                "This is a fault in the program hosting the node rather than anything you set."
            }
        }
    }
}
