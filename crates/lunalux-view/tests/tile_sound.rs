//! MV-11: a tile's sound, received on the wall's engine beside its
//! pictures — here with no picture at all, the case a sound routed before
//! its picture is — metered, and (MV-31) mixed into the wall's sound the
//! way the sound output takes it.
//!
//! A real ST 2110-30 sender on loopback, a real receive session, and the
//! pump the speakers use; the sound is never made audible, so nothing here
//! opens a sound device.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_stream::{AudioConfig, AudioSource, Engine, SenderConfig};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use lunalux_view::audio::{MixFeed, SoundMix};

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
fn a_sound_with_no_picture_is_received_metered_and_mixed() {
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

    // Its pair alone, at unity, in lane 5 of a mix.
    let mix = SoundMix::new(48_000);
    sound.monitor().set_mix(Some(MixFeed {
        lane: 5,
        gains: vec![(1.0, 0.0), (0.0, 1.0)],
        mixes: vec![Arc::clone(&mix)],
    }));
    assert!(sound.monitor().mixed());

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let levels = sound.monitor().levels();
        let metered = levels.len() == 2 && (levels[0] - 0.5).abs() < 1e-3;
        if metered && mix.stats().buffered_ms >= 10.0 {
            assert!((levels[1] - 0.25).abs() < 1e-3, "{levels:?}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no sound within 5 s: levels {levels:?}, mix {:?}",
            mix.stats()
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let mut out = vec![0i32; 2 * 48];
    mix.take_into(&mut out, 2, FULL, &mut Vec::new());
    for frame in out.chunks_exact(2) {
        assert_eq!(frame, [FULL / 2, -FULL / 4], "carried as it was sent");
    }

    // Taken out of the mix, it is still received and metered; and dropping
    // the sound stops its sessions and its pump. The mix hears no more.
    sound.monitor().set_mix(None);
    assert!(!sound.monitor().mixed());
    drop(sound);
    let before = mix.stats().buffered_ms;
    std::thread::sleep(Duration::from_millis(100));
    assert!(mix.stats().buffered_ms <= before);
    drop(sender);
}
