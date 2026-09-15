//! Self-generated fixture test: the self-interop loop until M1-HW-01
//! (Blackmagic pcap) fixtures land as ground truth.
//!
//! Builds a small synthetic ST 2110-20 stream (64x36 grayscale gradient, 3
//! frames) with `st2110-core`'s own rtp/srd/scanline builders, wraps it in
//! hand-built Ethernet/IPv4/UDP frames, writes a classic pcap, and runs the
//! actual `lunalux-probe` binary against it — the same code path a real
//! user or CI invokes — diffing `info`/`stats --json` text output against
//! committed golden files and `dump --png` output against independently
//! computed expected pixels (not just "the code agrees with itself").

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Command;

use st2110_core::convert::{self, Rgb8};
use st2110_core::pgroup::{self, PixelGroup, PGROUP_BYTES};
use st2110_core::rtp::{self, RtpHeader, MAX_CSRC};
use st2110_core::scanline::Packetizer;

const WIDTH: u32 = 64;
const HEIGHT: u32 = 36;
const FRAME_COUNT: u32 = 3;
const SSRC: u32 = 0x1234_5678;
const PAYLOAD_TYPE: u8 = 96;
const DST_IP: [u8; 4] = [239, 1, 1, 1];
const DST_PORT: u16 = 20000;
const SRC_IP: [u8; 4] = [192, 0, 2, 10];
const SRC_PORT: u16 = 5004;
const RTP_TS_STEP: u32 = 3600; // 90kHz / 25fps
const PAYLOAD_BUDGET: usize = 1200;
const BASE_EPOCH_SEC: u64 = 1_700_000_000;
const PACKET_SPACING_NS: u64 = 500_000; // 0.5ms, arbitrary but deterministic

fn row_bytes() -> usize {
    WIDTH as usize / 2 * PGROUP_BYTES
}

/// A horizontal luma gradient (black at x=0 to white at x=width-1),
/// grayscale (Cb=Cr=512/neutral), narrow-range BT.709 10-bit.
fn gradient_frame() -> Vec<u8> {
    let rb = row_bytes();
    let mut frame = vec![0u8; rb * HEIGHT as usize];
    let pgroups_per_row = WIDTH as usize / 2;
    for row in 0..HEIGHT as usize {
        let mut pgroups = Vec::with_capacity(pgroups_per_row);
        for pg_idx in 0..pgroups_per_row {
            let x0 = pg_idx * 2;
            let x1 = x0 + 1;
            pgroups.push(PixelGroup {
                cb: 512,
                y0: gradient_luma(x0),
                cr: 512,
                y1: gradient_luma(x1),
            });
        }
        let mut row_buf = vec![0u8; rb];
        pgroup::pack(&pgroups, &mut row_buf).unwrap();
        frame[row * rb..(row + 1) * rb].copy_from_slice(&row_buf);
    }
    frame
}

fn gradient_luma(x: usize) -> u16 {
    const BLACK: u32 = 64;
    const SPAN: u32 = 876; // 940 - 64
    (BLACK + SPAN * x as u32 / (WIDTH - 1)) as u16
}

/// Expected RGB8 pixels for the gradient frame, computed independently of
/// `lunalux-probe`'s dump pipeline (straight from the synthetic pixel
/// buffer via `st2110_core::convert`), for comparing against decoded PNGs.
fn expected_rgb_frame() -> Vec<Rgb8> {
    let frame = gradient_frame();
    let rb = row_bytes();
    let pgroups_per_row = WIDTH as usize / 2;
    let mut out = Vec::with_capacity(WIDTH as usize * HEIGHT as usize);
    let mut pgroups = vec![PixelGroup::default(); pgroups_per_row];
    let mut pixels = vec![Rgb8::default(); WIDTH as usize];
    for row in 0..HEIGHT as usize {
        pgroup::unpack(&frame[row * rb..(row + 1) * rb], &mut pgroups).unwrap();
        convert::pgroups_to_rgb8(&pgroups, &mut pixels);
        out.extend_from_slice(&pixels);
    }
    out
}

fn build_udp_frame(payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::new();
    f.extend_from_slice(&[0x02, 0x00, 0x00, 0x00, 0x00, 0x01]); // dst mac
    f.extend_from_slice(&[0x02, 0x00, 0x00, 0x00, 0x00, 0x02]); // src mac
    f.extend_from_slice(&0x0800u16.to_be_bytes());

    let udp_len = 8 + payload.len();
    let total_len = 20 + udp_len;
    f.push(0x45);
    f.push(0x00);
    f.extend_from_slice(&(total_len as u16).to_be_bytes());
    f.extend_from_slice(&[0x00, 0x00]);
    f.extend_from_slice(&[0x00, 0x00]);
    f.push(64);
    f.push(17); // UDP
    f.extend_from_slice(&[0x00, 0x00]);
    f.extend_from_slice(&SRC_IP);
    f.extend_from_slice(&DST_IP);

    f.extend_from_slice(&SRC_PORT.to_be_bytes());
    f.extend_from_slice(&DST_PORT.to_be_bytes());
    f.extend_from_slice(&(udp_len as u16).to_be_bytes());
    f.extend_from_slice(&[0x00, 0x00]);
    f.extend_from_slice(payload);
    f
}

/// Builds the full synthetic capture: 3 identical gradient frames,
/// packetized with `st2110-core::scanline::Packetizer`, each payload
/// wrapped in a real RTP header and a hand-built Ethernet/IPv4/UDP frame.
fn build_records() -> Vec<(u64, Vec<u8>)> {
    let frame = gradient_frame();
    let mut records = Vec::new();
    let mut rtp_seq: u32 = 0;
    let mut capture_ns: u64 = 0;

    for frame_idx in 0..FRAME_COUNT {
        let rtp_ts = frame_idx * RTP_TS_STEP;
        let mut packetizer = Packetizer::new(WIDTH, HEIGHT, false, &frame, PAYLOAD_BUDGET).unwrap();
        let mut payload_buf = vec![0u8; PAYLOAD_BUDGET];
        // One counter for both halves: the packetizer takes the 32-bit
        // number and writes the payload header's ext_seq_num from its high
        // word, which this capture is far too small to ever carry off zero.
        while let Some(p) = packetizer.next_into(rtp_seq, &mut payload_buf).unwrap() {
            let header = RtpHeader {
                marker: p.is_last,
                payload_type: PAYLOAD_TYPE,
                sequence_number: rtp_seq as u16,
                timestamp: rtp_ts,
                ssrc: SSRC,
                csrc: [0; MAX_CSRC],
                csrc_count: 0,
                extension: None,
                padding_len: None,
            };
            let mut rtp_buf = vec![0u8; 12 + p.len];
            let n = rtp::build_into(&mut rtp_buf, &header, None, &payload_buf[..p.len]).unwrap();
            records.push((capture_ns, build_udp_frame(&rtp_buf[..n])));
            rtp_seq = rtp_seq.wrapping_add(1);
            capture_ns += PACKET_SPACING_NS;
        }
    }
    records
}

fn write_pcap(path: &Path, records: &[(u64, Vec<u8>)]) {
    let mut buf = Vec::new();
    buf.extend_from_slice(&0xA1B2C3D4u32.to_be_bytes());
    buf.extend_from_slice(&2u16.to_be_bytes());
    buf.extend_from_slice(&4u16.to_be_bytes());
    buf.extend_from_slice(&0i32.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.extend_from_slice(&262_144u32.to_be_bytes());
    buf.extend_from_slice(&1u32.to_be_bytes()); // LINKTYPE_ETHERNET

    for (offset_ns, frame) in records {
        let total_ns = BASE_EPOCH_SEC * 1_000_000_000 + offset_ns;
        let sec = (total_ns / 1_000_000_000) as u32;
        let usec = ((total_ns % 1_000_000_000) / 1_000) as u32;
        buf.extend_from_slice(&sec.to_be_bytes());
        buf.extend_from_slice(&usec.to_be_bytes());
        buf.extend_from_slice(&(frame.len() as u32).to_be_bytes());
        buf.extend_from_slice(&(frame.len() as u32).to_be_bytes());
        buf.extend_from_slice(frame);
    }
    std::fs::write(path, buf).unwrap();
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn probe_bin() -> &'static str {
    env!("CARGO_BIN_EXE_lunalux-probe")
}

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name)
}

fn assert_matches_golden(actual: &str, golden_name: &str) {
    let path = golden_path(golden_name);
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("reading golden file {}: {e}", path.display()));
    assert_eq!(
        actual,
        expected,
        "output does not match golden file {}",
        path.display()
    );
}

#[test]
fn info_matches_golden() {
    let dir = scratch_dir("info");
    let pcap_path = dir.join("synthetic.pcap");
    write_pcap(&pcap_path, &build_records());

    let output = Command::new(probe_bin())
        .args(["info", pcap_path.to_str().unwrap()])
        .output()
        .expect("running probe info");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_matches_golden(&stdout, "info.txt");
}

#[test]
fn info_json_matches_golden() {
    let dir = scratch_dir("info_json");
    let pcap_path = dir.join("synthetic.pcap");
    write_pcap(&pcap_path, &build_records());

    let output = Command::new(probe_bin())
        .args(["info", "--json", pcap_path.to_str().unwrap()])
        .output()
        .expect("running probe info --json");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_matches_golden(&stdout, "info.json");
}

#[test]
fn stats_json_matches_golden() {
    let dir = scratch_dir("stats_json");
    let pcap_path = dir.join("synthetic.pcap");
    write_pcap(&pcap_path, &build_records());

    let output = Command::new(probe_bin())
        .args(["stats", "--json", pcap_path.to_str().unwrap()])
        .output()
        .expect("running probe stats --json");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_matches_golden(&stdout, "stats.json");
}

#[test]
fn dump_png_is_pixel_correct() {
    let dir = scratch_dir("dump");
    let pcap_path = dir.join("synthetic.pcap");
    write_pcap(&pcap_path, &build_records());
    let png_dir = dir.join("png");

    let output = Command::new(probe_bin())
        .args([
            "dump",
            pcap_path.to_str().unwrap(),
            "--png",
            png_dir.to_str().unwrap(),
        ])
        .output()
        .expect("running probe dump");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let expected_pixels = expected_rgb_frame();
    let mut entries: Vec<_> = std::fs::read_dir(&png_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    assert_eq!(
        entries.len(),
        FRAME_COUNT as usize,
        "expected one PNG per frame: {entries:?}"
    );

    for path in &entries {
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(
            !name.contains("incomplete"),
            "unexpected incomplete frame: {name}"
        );
        assert!(
            name.starts_with(&format!(
                "{}-{}-ssrc{:08x}_frame",
                Ipv4Addr::from(DST_IP),
                DST_PORT,
                SSRC
            )),
            "unexpected filename: {name}"
        );

        let file = std::io::BufReader::new(std::fs::File::open(path).unwrap());
        let decoder = png::Decoder::new(file);
        let mut reader = decoder.read_info().unwrap();
        assert_eq!(reader.info().width, WIDTH);
        assert_eq!(reader.info().height, HEIGHT);
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut buf).unwrap();

        let mut actual_pixels = Vec::with_capacity((WIDTH * HEIGHT) as usize);
        for chunk in buf.chunks_exact(3) {
            actual_pixels.push(Rgb8 {
                r: chunk[0],
                g: chunk[1],
                b: chunk[2],
            });
        }
        assert_eq!(actual_pixels, expected_pixels, "pixel mismatch in {name}");
    }
}

#[test]
fn corrupted_pcap_truncated_mid_record_is_typed_error_not_panic() {
    let dir = scratch_dir("corrupt");
    let pcap_path = dir.join("truncated.pcap");
    let records = build_records();

    // A normally-written pcap with one good record, then hand-appended
    // trailing bytes: a record header claiming 100 bytes of data with only
    // 3 actually present (truncated mid-record).
    write_pcap(&pcap_path, &records[..1]);
    let mut buf = std::fs::read(&pcap_path).unwrap();
    buf.extend_from_slice(&0u32.to_be_bytes()); // ts_sec
    buf.extend_from_slice(&0u32.to_be_bytes()); // ts_usec
    buf.extend_from_slice(&100u32.to_be_bytes()); // incl_len=100
    buf.extend_from_slice(&100u32.to_be_bytes()); // orig_len=100
    buf.extend_from_slice(&[0xAA, 0xBB, 0xCC]); // only 3 bytes actually present
    std::fs::write(&pcap_path, &buf).unwrap();

    let output = Command::new(probe_bin())
        .args(["info", pcap_path.to_str().unwrap()])
        .output()
        .expect("running probe info on corrupted pcap");
    assert!(
        !output.status.success(),
        "corrupted pcap should exit non-zero"
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        !stderr.contains("panicked"),
        "should be a typed error, not a panic: {stderr}"
    );
    assert!(
        stderr.contains("truncated record data"),
        "expected a typed pcap error, got: {stderr}"
    );
}
