//! Benchmark for the 24h-aggregation [`Histogram`] hot path (spec §4.1/§4.2).
//!
//! `Histogram::record` runs on every sampled client operation (sync duration,
//! Argon2 duration, AEAD decrypt duration), so it must be O(1) amortized.
//! This bench drives a realistic stream of 10k observations into one window
//! histogram and reads the percentile estimates once — the shape of a 24-hour
//! recording session ending in a heartbeat flush.

use criterion::{black_box, criterion_group, criterion_main, Criterion};
use vautr_telemetry::aggregate::Histogram;

const SAMPLES: u64 = 10_000;

fn record_stream(c: &mut Criterion) {
    c.bench_function("histogram_record_10k", |b| {
        b.iter(|| {
            let mut h = Histogram::default();
            // Mixed latency distribution (µs-scale timings, reservoir churns
            // past its 4096 cap mid-stream).
            for i in 0..SAMPLES {
                h.record(black_box((i * 37 + (i % 251)) % 50_000));
            }
            black_box(h.count());
        })
    });
}

fn percentiles_read(c: &mut Criterion) {
    let mut h = Histogram::default();
    for i in 0..SAMPLES {
        h.record((i * 37 + (i % 251)) % 50_000);
    }
    c.bench_function("histogram_percentiles_read", |b| {
        b.iter(|| {
            black_box(h.p50());
            black_box(h.p95());
            black_box(h.p99());
        })
    });
}

criterion_group!(benches, record_stream, percentiles_read);
criterion_main!(benches);
