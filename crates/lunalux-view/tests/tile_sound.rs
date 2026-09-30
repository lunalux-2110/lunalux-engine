//! MV-11: a tile's sound, received on the wall's engine beside its
//! pictures — here with no picture at all, the case a sound routed before
//! its picture is — metered, and carried on to a tap the way the wall's
//! sound output takes it.
//!
//! A real ST 2110-30 sender on loopback, a real receive session, and the
//! pump the speakers use; the sound is never made audible, so nothing here
//! opens a sound device.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_stream::{AudioConfig, AudioSource, Engine, SenderConfig};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use lunalux_view::audio::{Carve, SoundTap};

/// L24's full scale.
const FULL: i32 = 1 << 23;

/// Channel 1 at half scale, channel 2 at a quarter, negative: a sound
/// whose meter and whose carried samples can each be checked by value.
struct Steady;

impl AudioSource for Steady {
    fn fill(&mut self, _at: u64, samples: &mut [i32]) {
        for frame in samples.chunks_exact_mut(2) {
            frame[0] = FULL / 2;
            frame[1] = -FULL / 4;
        }
    }
}

#[test]
fn a_sound_with_no_picture_is_received_metered_and_tapped() {
    let port = lunalux_ports::free_ports(4);
    let config = SenderConfig::audio_only(AudioConfig::new(SocketAddrV4::new(
        Ipv4Addr::LOCALHOST,
        port,
    )))
    .expect("a sendable essence")
    .with_name("tile-sound");
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut sending = Engine::new(timebase);
    let sender = sending
        .add_sender_with_audio(config, Box::new(Steady))
        .expect("the sender starts");
    let sdp = sender.sdp();

    // An empty wall, and a sound on its engine with no picture beside it.
    let wall = lunalux_view::source::start_growable(&[], 4, None).expect("an empty wall");
    let sound = wall
        .open_sound(&sdp, None, "Tile 1".to_string(), false, None)
        .expect("a sound with no picture is received all the same");
    assert!(!sound.monitor().audible(), "not on the speakers");
    assert_eq!(sound.monitor().essence_channels(), 2);

    let tap = SoundTap::new(48_000, 2, FULL, Carve::Straight);
    sound.monitor().set_tap(Some(Arc::clone(&tap)));
    assert!(sound.monitor().tapped());

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let levels = sound.monitor().levels();
        let metered = levels.len() == 2 && (levels[0] - 0.5).abs() < 1e-3;
        if metered && tap.stats().buffered_ms >= 10.0 {
            assert!((levels[1] - 0.25).abs() < 1e-3, "{levels:?}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no sound within 5 s: levels {levels:?}, tap {:?}",
            tap.stats()
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let mut out = vec![0i32; 2 * 48];
    assert_eq!(tap.take(&mut out), out.len());
    for frame in out.chunks_exact(2) {
        assert_eq!(frame, [FULL / 2, -FULL / 4], "carried as it was sent");
    }

    // Dropping the sound stops its sessions and its pump; the tap hears no
    // more.
    drop(sound);
    let before = tap.stats().buffered_ms;
    std::thread::sleep(Duration::from_millis(100));
    assert!(tap.stats().buffered_ms <= before);
    drop(sender);
}
