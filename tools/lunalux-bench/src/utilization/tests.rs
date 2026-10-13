use std::time::{Duration, Instant};

use super::*;

const GB: u64 = 1_000_000_000;

fn context() -> Context {
    Context {
        host: "prawnstar".to_string(),
        media_interface: Some("en5".to_string()),
        node_interface: Some("en0".to_string()),
        bpf_devices_usable: Some(5),
        bpf_max_buffer_bytes: Some(32 * 1024 * 1024),
    }
}

fn nic(name: &str, rx_bytes: u64, tx_bytes: u64, link_bps: Option<u64>) -> NicCounters {
    NicCounters {
        name: name.to_string(),
        rx_bytes,
        tx_bytes,
        link_bps,
    }
}

fn process(pid: u32, name: &str, cpu_ns: u64) -> ProcessTime {
    ProcessTime {
        pid,
        name: name.to_string(),
        cpu_ns,
    }
}

/// Two readings exactly one second apart.
fn interval(before: Counters, after: Counters, sessions: [&[SessionTraffic]; 2]) -> Utilization {
    let mut sampler = Sampler::new();
    let start = Instant::now();
    assert!(sampler
        .advance(start, 0, before, sessions[0], &context())
        .is_none());
    sampler
        .advance(
            start + Duration::from_secs(1),
            1000,
            after,
            sessions[1],
            &context(),
        )
        .expect("the second reading makes an interval")
}

/// The brief's acceptance line, as the owner settled it: 3 Gb/s in and
/// 3 Gb/s out on a 10 Gb/s link is 30 % each way — full duplex — and not
/// red. 9.5 Gb/s in one direction is red whatever the other does.
#[test]
fn three_in_and_three_out_on_ten_gig_is_thirty_percent_each_way() {
    let link = Some(10 * GB);
    let before = Counters {
        nics: vec![nic("en5", 0, 0, link), nic("en0", 0, 0, None)],
        ..Counters::default()
    };
    let after = Counters {
        nics: vec![
            nic("en5", 3 * GB / 8, 3 * GB / 8, link),
            nic("en0", 9_500_000_000 / 8, 0, None),
        ],
        ..Counters::default()
    };
    let u = interval(before, after, [&[], &[]]);
    let en5 = &u.nics[0];
    assert_eq!(en5.name, "en5", "the media interface is the top row");
    assert_eq!(en5.rx_bps, 3e9);
    assert_eq!(en5.tx_bps, 3e9);
    assert_eq!(en5.rx_fraction(), Some(0.3));
    assert_eq!(en5.tx_fraction(), Some(0.3));
    assert_eq!(en5.fraction(), Some(0.3));
    assert!(!u.hot());
    // A link with no known speed has rates but no fraction, and so can
    // never be called red on a guess.
    assert_eq!(u.nics[1].rx_bps, 9.5e9);
    assert_eq!(u.nics[1].fraction(), None);

    let json = u.to_json();
    assert_eq!(json["nics"][0]["role"], "media");
    assert_eq!(json["nics"][0]["link_bps"], 10 * GB);
    assert_eq!(json["nics"][0]["fraction"], 0.3);
    assert_eq!(json["nics"][0]["hot"], false);
    assert_eq!(json["nics"][1]["role"], "node");
    assert!(json["nics"][1]["fraction"].is_null());
}

#[test]
fn one_direction_past_ninety_percent_is_red() {
    let link = Some(10 * GB);
    let u = interval(
        Counters {
            nics: vec![nic("en5", 0, 0, link)],
            ..Counters::default()
        },
        Counters {
            nics: vec![nic("en5", 9_500_000_000 / 8, 0, link)],
            ..Counters::default()
        },
        [&[], &[]],
    );
    assert_eq!(u.nics[0].fraction(), Some(0.95));
    assert!(u.hot());
    assert_eq!(u.to_json()["nics"][0]["hot"], true);
    assert_eq!(u.to_json()["hot"], true);
}

/// A counter that went backwards (an interface reset, a driver reload) is
/// no reading at all, not a gigantic one.
#[test]
fn a_counter_that_went_backwards_is_skipped_not_wrapped() {
    let u = interval(
        Counters {
            nics: vec![nic("en5", 1_000, 1_000, None)],
            ..Counters::default()
        },
        Counters {
            nics: vec![nic("en5", 10, 2_000, None)],
            ..Counters::default()
        },
        [&[], &[]],
    );
    assert!(u.nics.is_empty());
}

/// R-47, lab-brat: the media NIC was missing from a quarter of the
/// readings, its row vanished, and en1 moved to the top at 0 Gb/s. A NIC
/// once measured stays, in its place; a missed reading keeps its last
/// rates, marked stale; and the next reading is measured against the last
/// good one, not lost.
#[test]
fn a_nic_missing_from_one_reading_keeps_its_row_and_its_place() {
    let link = Some(10 * GB);
    let mut sampler = Sampler::new();
    let start = Instant::now();
    let at = |s: u64| start + Duration::from_secs(s);
    let reading = |nics: Vec<NicCounters>| Counters {
        nics,
        ..Counters::default()
    };
    let first = reading(vec![nic("en1", 0, 0, None), nic("en5", 0, 0, link)]);
    assert!(sampler.advance(at(0), 0, first, &[], &context()).is_none());
    let second = reading(vec![
        nic("en1", 0, 0, None),
        nic("en5", 3 * GB / 8, 0, link),
    ]);
    let u = sampler
        .advance(at(1), 1000, second, &[], &context())
        .unwrap();
    assert_eq!(u.nics[0].name, "en5");
    assert!(!u.nics[0].stale);

    // en5 is absent from this reading altogether.
    let third = reading(vec![nic("en1", 0, 0, None)]);
    let u = sampler
        .advance(at(2), 2000, third, &[], &context())
        .unwrap();
    let names: Vec<&str> = u.nics.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(names, ["en5", "en1"], "the media NIC stays the top row");
    assert!(u.nics[0].stale);
    assert_eq!(
        u.nics[0].rx_bps, 3e9,
        "a missed reading keeps the last value"
    );
    assert_eq!(u.to_json()["nics"][0]["stale"], true);

    // It comes back without its link speed: 6 Gb over the two seconds
    // since its last good reading, on the link speed it had.
    let fourth = reading(vec![
        nic("en1", 0, 0, None),
        nic("en5", 9 * GB / 8, 0, None),
    ]);
    let u = sampler
        .advance(at(3), 3000, fourth, &[], &context())
        .unwrap();
    assert_eq!(u.nics[0].name, "en5");
    assert!(!u.nics[0].stale);
    assert_eq!(u.nics[0].rx_bps, 3e9);
    assert_eq!(u.nics[0].link_bps, link);
}

/// A counter that reads lower than before (an interface reset) keeps the
/// row, stale, and measures from the new count next time.
#[test]
fn a_counter_that_went_backwards_after_a_rate_keeps_the_row() {
    let mut sampler = Sampler::new();
    let start = Instant::now();
    let at = |s: u64| start + Duration::from_secs(s);
    let reading = |rx: u64| Counters {
        nics: vec![nic("en5", rx, 0, None)],
        ..Counters::default()
    };
    sampler.advance(at(0), 0, reading(1_000), &[], &context());
    sampler.advance(at(1), 1000, reading(2_000), &[], &context());
    let u = sampler
        .advance(at(2), 2000, reading(10), &[], &context())
        .unwrap();
    assert!(u.nics[0].stale);
    assert_eq!(u.nics[0].rx_bps, 8_000.0);
    let u = sampler
        .advance(at(3), 3000, reading(510), &[], &context())
        .unwrap();
    assert!(!u.nics[0].stale);
    assert_eq!(u.nics[0].rx_bps, 4_000.0);
}

#[test]
fn cpu_is_busy_over_busy_plus_idle_and_lunalux_is_a_share_of_the_machine() {
    let before = Counters {
        cores: 8,
        cpu: Some(CpuTicks { busy: 0, idle: 0 }),
        processes: vec![
            process(10, "lunalux-pattern", 0),
            process(11, "obs", 0),
            process(12, "lunalux-bench-ap", 0),
            process(13, "idle-thing", 0),
        ],
        ..Counters::default()
    };
    let after = Counters {
        cores: 8,
        cpu: Some(CpuTicks {
            busy: 300,
            idle: 500,
        }),
        processes: vec![
            // 1.2 cores' worth in one second.
            process(10, "lunalux-pattern", 1_200_000_000),
            process(11, "obs", 2_500_000_000),
            process(12, "lunalux-bench-ap", 400_000_000),
            process(13, "idle-thing", 0),
            // Started during the interval: no baseline, no rate.
            process(14, "new", 900_000_000),
        ],
        ..Counters::default()
    };
    let u = interval(before, after, [&[], &[]]);
    assert_eq!(u.cpu, Some(300.0 / 800.0));
    let names: Vec<_> = u
        .processes
        .iter()
        .map(|p| (p.name.as_str(), p.lunalux))
        .collect();
    assert_eq!(
        names,
        [
            ("lunalux-pattern", true),
            ("lunalux-bench-ap", true),
            ("obs", false),
        ],
        "LunaLux first, busiest first; a quiet other process is not named"
    );
    assert!((u.processes[0].percent - 120.0).abs() < 1e-9);
    assert!((u.processes[2].percent - 250.0).abs() < 1e-9);
    // (1.2 + 0.4) cores of 8.
    assert!((u.lunalux_cpu.unwrap() - 0.2).abs() < 1e-9);
}

/// A pid the kernel handed to a different program between two readings is
/// a new process, not the old one with a negative CPU time.
#[test]
fn a_reused_pid_is_a_new_process() {
    let u = interval(
        Counters {
            processes: vec![process(10, "lunalux-pattern", 5_000_000_000)],
            ..Counters::default()
        },
        Counters {
            processes: vec![process(10, "lunalux-viewer", 100_000_000)],
            ..Counters::default()
        },
        [&[], &[]],
    );
    assert!(u.processes.is_empty());
}

fn sender(bytes: u64) -> SessionTraffic {
    SessionTraffic {
        key: "sender:bars".to_string(),
        label: "prawnstar.Bars".to_string(),
        kind: "sender",
        direction: Direction::Out,
        amount: Amount::WireBytes(bytes),
        id: None,
    }
}

fn receiver(bps: Option<f64>) -> SessionTraffic {
    SessionTraffic {
        key: "receiver:Slot 1".to_string(),
        label: "Slot 1".to_string(),
        kind: "receiver",
        direction: Direction::In,
        amount: Amount::Format(bps),
        id: None,
    }
}

/// A sender row is measured from its own byte count; a receiver row is
/// its format's rate, marked estimated; and what the media interface
/// moved beyond both is "other" — the OBS output nobody here started.
#[test]
fn lunalux_rows_are_measured_or_marked_estimated_and_the_rest_is_other() {
    let link = Some(10 * GB);
    let u = interval(
        Counters {
            nics: vec![nic("en5", 0, 0, link)],
            ..Counters::default()
        },
        Counters {
            nics: vec![nic("en5", 3 * GB / 8, 4 * GB / 8, link)],
            ..Counters::default()
        },
        [
            &[sender(1_000), receiver(Some(2.6e9))],
            &[sender(1_000 + 3 * GB / 8), receiver(Some(2.6e9))],
        ],
    );
    assert_eq!(u.sessions[0].bps, Some(3e9));
    assert!(!u.sessions[0].estimated);
    assert_eq!(u.sessions[1].bps, Some(2.6e9));
    assert!(u.sessions[1].estimated);
    assert_eq!(u.lunalux_bps(), (2.6e9, 3e9));

    let json = u.to_json();
    assert_eq!(json["lunalux"]["tx_bps"], 3e9);
    assert_eq!(json["lunalux"]["rx_bps"], 2.6e9);
    assert_eq!(json["lunalux"]["other_tx_bps"], 1e9);
    assert_eq!(json["lunalux"]["other_rx_bps"], 4e8);
    assert_eq!(json["lunalux"]["sessions"][0]["direction"], "out");
    assert_eq!(json["lunalux"]["sessions"][1]["estimated"], true);
}

/// N-13: a receiver that reports what it gets is a measured row — its own
/// rate, not its format's — and carries the rest of its report, so a
/// network view reading this document can say "no signal" for it without
/// asking anything else. The document also says what the machine can
/// receive with.
#[test]
fn a_receiver_that_reports_is_measured_and_carries_its_report() {
    let report = lunalux_node_service::ReceiverReport {
        listening: Some(Duration::from_secs(30)),
        bytes_per_s: 327e6,
        frames_per_s: 59.94,
        packets_lost: 12,
        frames_damaged: 1,
        last_frame_age: Some(Duration::from_secs(3)),
        raster_mismatch: None,
        nothing_arrived: false,
        two_senders: None,
        picture: None,
    };
    let reported = SessionTraffic {
        amount: Amount::Reported(report),
        id: Some("7c1e0d6a-0000-4000-8000-000000000001".to_string()),
        ..receiver(None)
    };
    let u = interval(Counters::default(), Counters::default(), [&[], &[reported]]);
    assert_eq!(u.sessions[0].bps, Some(327e6 * 8.0));
    assert!(!u.sessions[0].estimated, "measured: no ≈");
    let json = u.to_json();
    let row = &json["lunalux"]["sessions"][0];
    assert_eq!(row["estimated"], false);
    assert_eq!(
        row["id"], "7c1e0d6a-0000-4000-8000-000000000001",
        "a network view lines the row up with the destination by id"
    );
    assert_eq!(row["report"]["frames_per_s"], 59.94);
    assert_eq!(row["report"]["packets_lost"], 12);
    assert_eq!(row["report"]["last_frame_age_ms"], 3000);
    assert_eq!(
        row["report"]["signal"], false,
        "three seconds since a frame"
    );
    assert_eq!(json["receive"]["bpf_devices_usable"], 5);
    assert_eq!(json["receive"]["max_buffer_bytes"], 32 * 1024 * 1024);
    assert_eq!(json["receive"]["bpf_devices_wanted"], BPF_DEVICES_WANTED);
    // An estimated row has no report to carry.
    let estimated = interval(
        Counters::default(),
        Counters::default(),
        [&[], &[receiver(Some(1e9))]],
    );
    assert!(estimated.to_json()["lunalux"]["sessions"][0]["report"].is_null());
}

#[test]
fn a_sender_seen_for_the_first_time_has_no_rate_yet() {
    let u = interval(
        Counters::default(),
        Counters::default(),
        [&[], &[sender(5_000)]],
    );
    assert_eq!(u.sessions[0].bps, None);
    assert!(!u.sessions[0].estimated);
    assert!(u.to_json()["lunalux"]["sessions"][0]["bps"].is_null());
}

/// Unknown is `null`, never zero: a machine with no GPU counters and no
/// memory figure says so rather than claiming an idle GPU.
#[test]
fn what_a_machine_cannot_say_is_null() {
    let u = interval(Counters::default(), Counters::default(), [&[], &[]]);
    let json = u.to_json();
    assert!(json["cpu"]["fraction"].is_null());
    assert!(json["cpu"]["lunalux_fraction"].is_null());
    assert!(json["memory"].is_null());
    assert_eq!(json["gpus"], serde_json::json!([]));
    assert_eq!(json["hot_above"], HOT);
    assert_eq!(json["host"], "prawnstar");
}

#[test]
fn a_gpu_reading_is_a_fraction_with_its_clock_or_null() {
    let gpus = vec![
        GpuReading {
            name: "NVIDIA RTX A6000".to_string(),
            percent: Some(95.0),
            clock_mhz: Some(1800),
        },
        GpuReading {
            name: "Apple M2".to_string(),
            percent: Some(18.0),
            clock_mhz: None,
        },
    ];
    let u = interval(
        Counters::default(),
        Counters {
            gpus,
            ..Counters::default()
        },
        [&[], &[]],
    );
    let json = u.to_json();
    assert_eq!(json["gpus"][0]["fraction"], 0.95);
    assert_eq!(json["gpus"][0]["clock_mhz"], 1800);
    assert!(json["gpus"][1]["clock_mhz"].is_null());
    assert!(u.hot(), "a GPU past 90 % is red");
}

const RAW_1080P60: &str = "v=0\r\no=- 1 1 IN IP4 10.0.0.1\r\ns=Bars\r\nt=0 0\r\n\
m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.1.1.1/64\r\na=rtpmap:96 raw/90000\r\n\
a=fmtp:96 sampling=YCbCr-4:2:2; width=1920; height=1080; exactframerate=60; depth=10; \
TCS=SDR; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN\r\n\
a=mediaclk:direct=0\r\n";

/// 1080p60 4:2:2 10-bit: 5,184,000 bytes of picture a frame, 4,320
/// packets of it, each with 62 bytes of headers — 2.617 Gb/s on the wire.
#[test]
fn uncompressed_video_has_the_rate_its_format_fixes() {
    let bps = format_bps(RAW_1080P60).expect("a raw stream has a rate");
    let expected = (5_184_000.0 + 4_320.0 * 62.0) * 8.0 * 60.0;
    assert!((bps - expected).abs() < 1.0, "{bps} vs {expected}");
    assert!((2.6e9..2.65e9).contains(&bps));
}

#[test]
fn audio_adds_its_pcm_rate_and_compressed_video_has_none() {
    let with_audio = format!(
        "{RAW_1080P60}m=audio 5006 RTP/AVP 97\r\nc=IN IP4 239.1.1.2/64\r\n\
         a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\na=mediaclk:direct=0\r\n"
    );
    let video = format_bps(RAW_1080P60).unwrap();
    let both = format_bps(&with_audio).unwrap();
    // 48 kHz x 2 channels x 3 bytes, plus 1,000 packets of 54 bytes.
    assert!((both - video - (288_000.0 + 54_000.0) * 8.0).abs() < 1.0);

    let pyrowave = RAW_1080P60.replace("raw/90000", "pyrowave/90000");
    assert_eq!(format_bps(&pyrowave), None);
    assert_eq!(format_bps("not an sdp"), None);
}

/// The live probe on the machine running the test. Loose on purpose — a
/// gate machine's load is not ours to predict — except for the one thing
/// that is easy to get badly wrong: this process's own CPU time, which on
/// Apple Silicon is in mach ticks (125/3 ns each) and reads 24x too high
/// if the timebase is skipped. It is checked against `getrusage` for the
/// same process over a window that contains both readings, so a busy
/// machine giving the spin less CPU changes both figures alike.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn the_probe_reads_this_machine() {
    fn rusage_ns() -> u64 {
        // SAFETY: an all-zero `rusage` is a valid value, and `usage` is a
        // valid out-pointer for the call.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
        let ns = |t: libc::timeval| t.tv_sec as u64 * 1_000_000_000 + t.tv_usec as u64 * 1_000;
        ns(usage.ru_utime) + ns(usage.ru_stime)
    }
    let mut probe = Probe::new();
    let me = std::process::id();
    let own = |c: &Counters| c.processes.iter().find(|p| p.pid == me).map(|p| p.cpu_ns);

    let before = rusage_ns();
    let first = probe.read();
    let spin = Instant::now();
    let mut x = 0u64;
    while spin.elapsed() < Duration::from_millis(300) {
        x = std::hint::black_box(x.wrapping_add(1));
    }
    let second = probe.read();
    let reference = rusage_ns() - before;

    assert!(second.cores >= 1);
    assert!(second.cpu.is_some(), "machine CPU ticks");
    assert!(second
        .memory
        .is_some_and(|m| m.total_bytes > 0 && m.used_bytes <= m.total_bytes));
    let used = own(&second).unwrap() - own(&first).expect("this process is listed");
    // Linux counts in 10 ms ticks; allow two of them either way.
    let slack = 20_000_000;
    assert!(
        used <= reference + slack && used + slack >= reference / 2,
        "the probe says this process used {used} ns; getrusage says {reference} ns"
    );
    for nic in &second.nics {
        assert!(
            !nic.name.starts_with("lo"),
            "loopback is not a network port: {}",
            nic.name
        );
    }
}
