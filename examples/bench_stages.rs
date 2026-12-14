//! Time each decoding stage of a PBF on its own: inflate, frame, walk, tags,
//! and the splitter's encode and deflate.
//!
//! Usage:
//!   cargo run --release --example bench_stages -- <file.osm.pbf> [--threads <n>] [--no-encode] [--json]
//!
//! Prints a table per object kind: CPU seconds per stage summed over the
//! threads, throughput against the inflated bytes, and nanoseconds per
//! object. `--json` prints the raw report instead.

use osm_pbf_ingest::stage_bench::{self, KindStages, STAGES};
use std::path::PathBuf;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let path = PathBuf::from(args.next().ok_or("usage: bench_stages <file.osm.pbf>")?);
    let (mut threads, mut encode, mut json) = (None, true, false);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--threads" => {
                threads = Some(
                    args.next()
                        .ok_or("--threads n")?
                        .parse::<usize>()
                        .map_err(|e| e.to_string())?,
                )
            }
            "--no-encode" => encode = false,
            "--json" => json = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if let Some(threads) = threads {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build_global()
            .map_err(|e| e.to_string())?;
    }
    let report = stage_bench::run(&path, encode)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    println!(
        "{}: {:.0} MB, {} threads, scan {:.2} s, stages {:.2} s wall",
        path.display(),
        report.file_bytes as f64 / 1e6,
        report.threads,
        report.scan_seconds,
        report.wall_seconds
    );
    for (name, kind) in [
        ("nodes", &report.nodes),
        ("ways", &report.ways),
        ("relations", &report.relations),
    ] {
        print_kind(name, kind, encode);
    }
    Ok(())
}

fn print_kind(name: &str, kind: &KindStages, encode: bool) {
    if kind.blobs == 0 {
        return;
    }
    println!();
    println!(
        "{name}: {} blobs, {} objects, {:.0} MB compressed, {:.0} MB inflated",
        kind.blobs,
        kind.objects,
        kind.compressed_bytes as f64 / 1e6,
        kind.inflated_bytes as f64 / 1e6
    );
    println!(
        "  {:<22} {:>9} {:>9} {:>9}",
        "stage", "cpu s", "MB/s", "ns/obj"
    );
    let stages = if encode { STAGES.len() } else { 4 };
    for (stage, seconds) in STAGES.iter().zip(kind.seconds).take(stages) {
        println!(
            "  {:<22} {:>9.2} {:>9.0} {:>9.1}",
            stage,
            seconds,
            kind.inflated_bytes as f64 / 1e6 / seconds.max(1e-9),
            seconds * 1e9 / kind.objects.max(1) as f64
        );
    }
    if encode {
        println!(
            "  encoded {:.0} MB; deflated: zlib-rs 1 {:.0} MB, libdeflate 1 {:.0} MB, libdeflate 6 {:.0} MB",
            kind.encoded_bytes as f64 / 1e6,
            kind.deflated_bytes[0] as f64 / 1e6,
            kind.deflated_bytes[1] as f64 / 1e6,
            kind.deflated_bytes[2] as f64 / 1e6
        );
    }
}
