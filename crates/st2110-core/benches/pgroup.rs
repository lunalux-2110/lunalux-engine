//! Baseline throughput for pgroup unpack (byte->pixel), the hot-path
//! direction for RX depacketization. Result recorded in this brief's
//! SESSION-NOTES as the M1-01 baseline; no target number is set here.

use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use st2110_core::pgroup::{unpack, PixelGroup, PGROUP_BYTES};

fn bench_unpack(c: &mut Criterion) {
    let mut group = c.benchmark_group("pgroup_unpack");

    // One 1920-wide row of 4:2:2 10-bit: 960 pixel groups.
    let pgroup_count = 960usize;
    let bytes: Vec<u8> = (0..pgroup_count * PGROUP_BYTES)
        .map(|i| (i % 256) as u8)
        .collect();

    group.throughput(Throughput::Bytes(bytes.len() as u64));
    group.bench_with_input(
        BenchmarkId::new("row_1920px", pgroup_count),
        &bytes,
        |b, bytes| {
            let mut out = vec![PixelGroup::default(); pgroup_count];
            b.iter(|| {
                unpack(black_box(bytes), &mut out).unwrap();
                black_box(&out);
            });
        },
    );

    group.finish();
}

criterion_group!(benches, bench_unpack);
criterion_main!(benches);
