//! `--codec`: the same frames, also sent compressed (LAT-01).
//!
//! The question this answers is "what does the compressed path cost, in
//! frames?", and the only honest way to ask it is to compare a compressed
//! stream with an uncompressed one **of the same frames**. So this is not
//! a second generator: the frame loop in `main.rs` renders each frame
//! once, hands it to the raw ST 2110-20 sender, and copies the same bytes
//! into an ST 2110-22 sender here. Both senders run on one engine and one
//! timebase, so both put frame `N` in grid slot `N` — and, free-running,
//! both stamp it with the same RTP timestamp. Any offset a wall then shows
//! between the two tiles is the compressed path's, not this generator's.
//!
//! # One process, not two
//!
//! The brief allowed two processes on one PTP clock if one could not pace
//! both honestly. One can: each sender paces itself on its own session
//! thread, the encoder runs on the compressed session's thread (not in the
//! frame loop), and the frame loop only renders and copies. What one
//! process buys that two cannot is that a frame's *content* and its *slot*
//! are the same on both streams by construction rather than by two clocks
//! agreeing.
//!
//! # What this does not measure
//!
//! The encoder runs inside the sender's lookahead: frame `N` is encoded
//! while frame `N-1` is still on the wire, and both streams put `N` on the
//! wire in the same slot. So **the encode is absorbed at the source** and
//! the offset a wall shows is the *receive* side's cost — reassembly to a
//! whole coded frame, decode, and display. An encode slower than a frame
//! period cannot hide: its frame misses the slot, `slots_skipped` counts
//! it, and the run says it is no longer a valid reference.
//!
//! The codec is found the way every other LunaLux tool finds one
//! (ADR 0015): a plugin in the codec directory, resolved by id or media
//! subtype, refused by name when it is not there.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;

use lunalux_codec_host::{CodecPlugin, CodecRegistry};
use lunalux_net::InterfaceSelector;
use lunalux_sdp::model::Rational;
use lunalux_stream::{CodedSender, CodedSenderConfig, CodedSenderStatsSnapshot, Engine};
use st2110_core::format::VideoFormat;

/// What the command line asked the compressed stream to be.
pub struct CompressedOpts<'a> {
    /// The codec, by id or by media subtype (`pyrowave`).
    pub codec: &'a str,
    pub codec_dir: Option<&'a Path>,
    pub destination: SocketAddrV4,
    pub interface: Option<&'a str>,
    pub ttl: u32,
    pub multicast_loop: bool,
    pub bpp: f64,
    pub name: &'a str,
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    pub rate: u32,
}

/// The compressed sender, and the plugin library it encodes with.
pub struct Compressed {
    pub sender: CodedSender,
    /// Held so the plugin's library stays loaded for as long as the
    /// sender encodes with it.
    _registry: CodecRegistry,
    /// The media subtype on the wire, for the banner and the stats line.
    pub subtype: String,
}

impl Compressed {
    /// Find the codec and start its sender on `engine`.
    ///
    /// Everything a person can fix comes back here, before a frame is
    /// rendered: no codec by that name, a codec that cannot encode, a
    /// codec that refuses this raster, a socket that will not open.
    pub fn start(engine: &mut Engine, opts: &CompressedOpts) -> Result<Self, String> {
        if !(opts.bpp > 0.0 && opts.bpp.is_finite()) {
            return Err(format!(
                "--codec-bpp {} is not a bit rate; C-01 measured generator content transparent at \
                 0.4–1.1 and camera content usable at 4–6",
                opts.bpp
            ));
        }
        let (registry, plugin) = load_codec(opts.codec, opts.codec_dir)?;
        let config = sender_config(opts, &plugin)?;
        let sender = engine
            .add_coded_sender(config, &plugin)
            .map_err(|e| format!("--codec {}: {e}", opts.codec))?;
        Ok(Self {
            sender,
            _registry: registry,
            subtype: plugin.info().media_subtype.clone(),
        })
    }
}

/// The codec a run asked for, out of the directory it named or this
/// user's own — or a sentence naming it, where it looked, and what was
/// there instead.
fn load_codec(codec: &str, dir: Option<&Path>) -> Result<(CodecRegistry, CodecPlugin), String> {
    let registry =
        CodecRegistry::load(dir).map_err(|e| format!("looking for codec plugins: {e}"))?;
    for note in registry.notes() {
        lunalux_log::say!("pattern: {note}");
    }
    let plugin = registry
        .find_by_id(codec)
        .or_else(|| registry.find_by_subtype(codec))
        .ok_or_else(|| no_such_codec(codec, &registry))?;
    if !plugin.info().can_encode() {
        return Err(format!(
            "--codec {codec}: the plugin `{}` decodes only, so it cannot send. \
             Install one that encodes, or drop --codec.",
            plugin.info().codec_id
        ));
    }
    let plugin = plugin.clone();
    Ok((registry, plugin))
}

fn no_such_codec(codec: &str, registry: &CodecRegistry) -> String {
    let loaded = match registry.plugins() {
        [] => "nothing".to_string(),
        plugins => plugins
            .iter()
            .map(|p| p.info().codec_id.clone())
            .collect::<Vec<_>>()
            .join(", "),
    };
    let place = match registry.directory() {
        Some(dir) => dir.display().to_string(),
        None => {
            "nowhere — this user has no home directory and no --codec-dir was given".to_string()
        }
    };
    format!(
        "--codec {codec}: no codec `{codec}` could be loaded.\n\
         Looked in: {place}\n\
         Loaded: {loaded}\n\
         A codec is a plugin file in that directory; --codec-dir points at another one.\n\
         Drop --codec to send the uncompressed stream alone."
    )
}

fn sender_config(opts: &CompressedOpts, plugin: &CodecPlugin) -> Result<CodedSenderConfig, String> {
    // The raster underneath the compression is the raw stream's, exactly:
    // the frames handed over are the raw sender's bytes, so a decoder at
    // the far end reproduces the same picture at the same size.
    let mut config = CodedSenderConfig::new(
        opts.destination,
        plugin.info().media_subtype.clone(),
        opts.format,
        opts.width,
        opts.height,
        Rational::new(opts.rate, 1),
    )
    .map_err(|e| format!("--codec {}: {e}", opts.codec))?;
    config.name = format!("{} ({})", opts.name, plugin.info().media_subtype);
    if let Some(iface) = opts.interface {
        config.interface = InterfaceSelector::Name(iface.to_string());
    }
    config.ttl = opts.ttl;
    // The flag forces the loop on; without it the platform's default
    // stands (on for Linux, LX-13).
    config.multicast_loop |= opts.multicast_loop;
    config.bpp_x1000 = (opts.bpp * 1000.0).round() as u32;
    // Packed frames, codec configured 4:4:4 — the defaults, and ADR 0026
    // decision 4. The session unpacks each frame before the encoder sees
    // it (ruling 8) and reports that pass apart from the encode.
    Ok(config)
}

/// Where the compressed stream goes when `--codec-dest` does not say.
///
/// A multicast raw stream's compressed twin takes **the next group, same
/// port**: its own group, so a receiver joining one does not have the
/// other's packets delivered to it too. A unicast one goes to the same
/// host, **four ports along** — the raw flow owns its port and the RTCP
/// port after it, and `--with-tone` takes the two after that.
pub fn default_destination(raw: SocketAddrV4) -> SocketAddrV4 {
    if raw.ip().is_multicast() {
        let next = u32::from(*raw.ip()).wrapping_add(1);
        SocketAddrV4::new(Ipv4Addr::from(next), raw.port())
    } else {
        SocketAddrV4::new(*raw.ip(), raw.port().wrapping_add(4))
    }
}

/// Where the compressed SDP is written when `--codec-sdp-out` does not
/// say: beside the raw one, named for the codec, when the raw one went to
/// a file — or on stdout after it, when that is where the raw one went.
pub fn default_sdp_out(raw_sdp_out: Option<&str>, subtype: &str) -> String {
    match raw_sdp_out {
        Some(path) if path != "-" => {
            let stem = path.strip_suffix(".sdp").unwrap_or(path);
            format!("{stem}-{subtype}.sdp")
        }
        _ => "-".to_string(),
    }
}

/// One stats line for the compressed stream, printed under the raw one.
pub fn print_stats(json: bool, elapsed_s: f64, name: &str, stats: &CodedSenderStatsSnapshot) {
    let mbps = if elapsed_s > 0.0 {
        stats.coded_bytes as f64 * 8.0 / elapsed_s / 1e6
    } else {
        0.0
    };
    if json {
        println!(
            "{{\"elapsed_s\":{elapsed_s:.3},\"name\":\"{name}\",\"coded\":true,\
             \"frames_sent\":{},\"frames_dropped_encode\":{},\"frames_dropped_queue_full\":{},\
             \"slots_skipped\":{},\"slots_deferred\":{},\"packets_queued\":{},\"coded_bytes\":{},\"mbps\":{mbps:.1},\
             \"unpack_mean_ms\":{:.3},\"encode_mean_ms\":{:.3},\"encode_worst_ms\":{:.3},\
             \"unexplained_drops\":{}}}",
            stats.frames_sent,
            stats.frames_dropped_encode,
            stats.frames_dropped_queue_full,
            stats.slots_skipped,
            stats.slots_deferred,
            stats.packets_queued,
            stats.coded_bytes,
            stats.unpack.mean_ms(),
            stats.encode.mean_ms(),
            stats.encode.worst_ms(),
            stats.has_unexplained_drops(),
        );
    } else {
        println!(
            "[{elapsed_s:>8.2}s] {name}: frames {} sent / {} refused / {} dropped / {} skipped / \
             {} deferred | \
             {:.1} Mbps, {} packets/frame | unpack {:.2} ms, encode {:.2} ms (worst {:.2}){}",
            stats.frames_sent,
            stats.frames_dropped_encode,
            stats.frames_dropped_queue_full,
            stats.slots_skipped,
            stats.slots_deferred,
            mbps,
            stats.packets_per_frame(),
            stats.unpack.mean_ms(),
            stats.encode.mean_ms(),
            stats.encode.worst_ms(),
            if stats.has_unexplained_drops() {
                " [unexplained drops]"
            } else {
                ""
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_compressed_twin_gets_its_own_group_or_its_own_ports() {
        let group: SocketAddrV4 = "239.100.0.1:5004".parse().unwrap();
        assert_eq!(
            default_destination(group),
            "239.100.0.2:5004".parse::<SocketAddrV4>().unwrap()
        );
        let host: SocketAddrV4 = "127.0.0.1:5004".parse().unwrap();
        assert_eq!(
            default_destination(host),
            "127.0.0.1:5008".parse::<SocketAddrV4>().unwrap()
        );
    }

    #[test]
    fn the_compressed_sdp_lands_beside_the_raw_one() {
        assert_eq!(
            default_sdp_out(Some("/tmp/raw.sdp"), "pyrowave"),
            "/tmp/raw-pyrowave.sdp"
        );
        assert_eq!(default_sdp_out(Some("raw"), "pyrowave"), "raw-pyrowave.sdp");
        assert_eq!(default_sdp_out(Some("-"), "pyrowave"), "-");
        assert_eq!(default_sdp_out(None, "pyrowave"), "-");
    }

    /// The refusal the brief asks for: named, with where it looked and
    /// what it found, and how to get the raw stream anyway.
    #[test]
    fn a_codec_that_is_not_there_is_refused_by_name() {
        let empty =
            std::env::temp_dir().join(format!("lunalux-pattern-no-codecs-{}", std::process::id()));
        std::fs::create_dir_all(&empty).unwrap();
        let err = match load_codec("pyrowave", Some(&empty)) {
            Err(err) => err,
            Ok(_) => panic!("an empty directory yielded a codec"),
        };
        let _ = std::fs::remove_dir_all(&empty);
        assert!(err.contains("`pyrowave`"), "{err}");
        assert!(err.contains("Loaded: nothing"), "{err}");
        assert!(err.contains(&empty.display().to_string()), "{err}");
        assert!(err.contains("Drop --codec"), "{err}");
    }
}
