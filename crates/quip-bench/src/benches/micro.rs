//! Quip's microbenchmarks (performance design 4.9), on criterion.
//!
//! `cargo bench -p quip-bench --bench micro` measures every group on the full
//! fixtures; `cargo test` runs each case once on the `tail` fixture. The
//! groups live in `quip_bench::micro`; this target only hands them to
//! criterion.

use criterion::{Criterion, Throughput};
use quip_bench::micro::{self, Context, GROUPS, Scale};

fn main() {
    let scale = Scale::from_args(std::env::args_os());
    let context = Context::new(scale)
        .unwrap_or_else(|error| panic!("benchmark setup: {error}"))
        .with_quip_perf(env!("CARGO_BIN_EXE_quip-perf"));
    let mut criterion = Criterion::default().configure_from_args();
    for name in GROUPS {
        let cases =
            micro::cases(name, &context).unwrap_or_else(|error| panic!("{name} setup: {error}"));
        let mut group = criterion.benchmark_group(name);
        for mut case in cases {
            if let Some(throughput) = case.throughput {
                group.throughput(match throughput {
                    micro::Throughput::Bytes(bytes) => Throughput::Bytes(bytes),
                    micro::Throughput::Elements(elements) => Throughput::Elements(elements),
                });
            }
            group.bench_function(&case.id, |bencher| {
                bencher.iter_custom(|iterations| case.routine.run(iterations))
            });
        }
        group.finish();
    }
    criterion.final_summary();
}
