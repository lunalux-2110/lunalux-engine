//! What `viewer-dev` shows when launched with no source at all — the shape
//! a double-clicked `LunaLux Viewer.app` produces (R-02: "launching with no
//! arguments opens on the configured source, or a picker if there is
//! none").
//!
//! Kept generic over `HttpTransport` so the NMOS half is testable against a
//! stub device instead of real hardware — the same seam `lunalux-bench`'s
//! `status::poll` uses. This module only looks and reports; it knows
//! nothing about dialogs, terminals or `--sdp` flags, which stay `main.rs`'s
//! job.

use lunalux_nmos::{HttpTransport, NmosClient, Sender};

/// What looking at the configured device's video outputs found.
pub enum AutoSource {
    /// Exactly one output is transmitting — this is unambiguously "the
    /// configured source": its transport file, ready to join.
    Found { sdp: String, label: String },
    /// The device answered, but nothing is transmitting right now.
    NothingLive,
    /// More than one output is transmitting, so there is no single "the"
    /// source — the caller has to ask which.
    Ambiguous(Vec<Sender>),
    /// The device could not be reached, or did not answer like an NMOS
    /// device at all.
    Unreachable(String),
}

/// Looks at `device`'s video outputs and says what "the configured source"
/// resolves to right now.
pub fn discover<T: HttpTransport>(device: &NmosClient<T>) -> AutoSource {
    let senders = match device.video_senders() {
        Ok(senders) => senders,
        Err(e) => return AutoSource::Unreachable(format!("{e} {}", e.what_to_do())),
    };

    let live: Vec<Sender> = senders
        .into_iter()
        .filter(|sender| {
            device
                .active(sender)
                .map(|state| state.transmitting)
                .unwrap_or(false)
        })
        .collect();

    match live.as_slice() {
        [] => AutoSource::NothingLive,
        [one] => match device.transport_file(one) {
            Ok(sdp) => AutoSource::Found {
                sdp,
                label: one.display_name().to_string(),
            },
            Err(e) => AutoSource::Unreachable(format!("{e} {}", e.what_to_do())),
        },
        _many => AutoSource::Ambiguous(live),
    }
}

/// Writes `sdp` somewhere `SourceSpec::Live`'s `sdp` field can point at —
/// the same shape a saved `lunalux-pattern --sdp-out` file has, just
/// generated instead of handed in on the command line.
pub fn write_sdp_to_temp(sdp: &str, label: &str) -> Result<std::path::PathBuf, String> {
    let safe_label = label.replace(['/', ' '], "-");
    let path = std::env::temp_dir().join(format!(
        "lunalux-viewer-autopick-{safe_label}-{}.sdp",
        std::process::id()
    ));
    std::fs::write(&path, sdp).map_err(|e| format!("writing {}: {e}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_nmos::TcpTransport;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// A stub NMOS device answering exactly the endpoints `discover` reads,
    /// with each video sender's transmitting state under the caller's
    /// control — the same technique `lunalux-bench`'s `tests/smoke.rs`
    /// StubDevice uses.
    struct StubDevice {
        port: u16,
        running: Arc<AtomicBool>,
    }

    impl StubDevice {
        /// `transmitting` says, per sender in `senders` order, whether it
        /// is on. `senders` are `(description, sdp_label)` pairs.
        fn start(senders: Vec<(&'static str, &'static str)>, transmitting: Vec<bool>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let running = Arc::new(AtomicBool::new(true));
            let thread_running = Arc::clone(&running);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if !thread_running.load(Ordering::Relaxed) {
                        return;
                    }
                    let Ok(mut stream) = stream else { continue };
                    let mut buf = [0u8; 2048];
                    let Ok(n) = stream.read(&mut buf) else {
                        continue;
                    };
                    let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let (kind, body) = answer(&path, &senders, &transmitting);
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                             Connection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    );
                }
            });
            Self { port, running }
        }

        fn client(&self) -> NmosClient<TcpTransport> {
            NmosClient::connect("127.0.0.1", self.port)
        }
    }

    impl Drop for StubDevice {
        fn drop(&mut self) {
            self.running.store(false, Ordering::Relaxed);
            let _ = TcpStream::connect(("127.0.0.1", self.port));
        }
    }

    fn answer(
        path: &str,
        senders: &[(&'static str, &'static str)],
        transmitting: &[bool],
    ) -> (&'static str, String) {
        if path.ends_with("/senders") {
            let list = senders
                .iter()
                .enumerate()
                .map(|(i, (name, _))| format!(r#"{{"id":"sender-{i}","description":"{name}"}}"#))
                .collect::<Vec<_>>()
                .join(",");
            return ("application/json", format!("[{list}]"));
        }
        if let Some(rest) = path.strip_prefix("/x-nmos/connection/v1.1/single/senders/sender-") {
            let index: usize = rest
                .split('/')
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(usize::MAX);
            if rest.ends_with("/active") {
                let on = transmitting.get(index).copied().unwrap_or(false);
                return (
                    "application/json",
                    format!(r#"{{"master_enable":{on},"transport_params":[{{}}]}}"#),
                );
            }
            if rest.ends_with("/transportfile") {
                let label = senders.get(index).map(|(_, l)| *l).unwrap_or("unknown");
                return (
                    "application/sdp",
                    format!(
                        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns={label}\r\nt=0 0\r\n\
                         m=video 6000 RTP/AVP 96\r\nc=IN IP4 239.1.1.1\r\n\
                         a=rtpmap:96 raw/90000\r\n\
                         a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
                         exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; \
                         TP=2110TPN;\r\n\
                         a=mediaclk:direct=0\r\n"
                    ),
                );
            }
        }
        ("application/json", "{}".to_string())
    }

    #[test]
    fn one_live_channel_is_the_configured_source() {
        let device = StubDevice::start(
            vec![("SDI 1", "SDI 1"), ("SDI 2", "SDI 2")],
            vec![true, false],
        );
        match discover(&device.client()) {
            AutoSource::Found { label, sdp } => {
                assert_eq!(label, "SDI 1");
                assert!(sdp.contains("s=SDI 1"));
            }
            _ => panic!("expected a single found source"),
        }
    }

    #[test]
    fn nothing_transmitting_is_reported_plainly() {
        let device = StubDevice::start(vec![("SDI 1", "SDI 1")], vec![false]);
        assert!(matches!(
            discover(&device.client()),
            AutoSource::NothingLive
        ));
    }

    #[test]
    fn two_live_channels_is_ambiguous_not_a_guess() {
        let device = StubDevice::start(
            vec![("SDI 1", "SDI 1"), ("SDI 2", "SDI 2")],
            vec![true, true],
        );
        match discover(&device.client()) {
            AutoSource::Ambiguous(candidates) => assert_eq!(candidates.len(), 2),
            _ => panic!("expected two candidates"),
        }
    }

    #[test]
    fn an_unreachable_device_says_so() {
        let unreachable_port = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        // Nothing is listening any more — connecting should fail cleanly.
        let device: NmosClient<TcpTransport> = NmosClient::connect("127.0.0.1", unreachable_port);
        assert!(matches!(discover(&device), AutoSource::Unreachable(_)));
    }

    #[test]
    fn the_sdp_lands_in_a_file_the_caller_can_hand_to_a_source_spec() {
        let path = write_sdp_to_temp("v=0\r\ns=test\r\n", "SDI 1").unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("s=test"));
        std::fs::remove_file(&path).ok();
    }
}
