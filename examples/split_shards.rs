//! Experiment: split a PBF into spatial shards for a sharded compile.
//!
//! Usage:
//!   cargo run --release --example split_shards -- <in.osm.pbf> <out_dir>
//!       (--grid <lng,lng,...>/<lat,lat,...> | --balanced <shards> [--stride <n>])
//!       [--raw | --zlib <level>] [--threads <n>]
//!
//! Writes `shard-NN.osm.pbf`, `relations.osm.pbf` and `shards.spec` (the
//! `OTC_SHARDS` value for the sharded compile experiment) into `out_dir`, and
//! prints a JSON report with each pass's time and the process's peak memory.

use osm_pbf_ingest::changes::{
    ShardLayout, SplitCompression, SplitOptions, node_histogram, split_pbf,
};
use std::path::PathBuf;
use std::time::Instant;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn hwm_kib() -> Option<u64> {
    std::fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|rest| rest.trim().trim_end_matches("kB").trim().parse().ok())
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let input = PathBuf::from(&args[0]);
    let dir = PathBuf::from(&args[1]);
    let mut layout = None;
    let mut compression = SplitCompression::Zlib(6);
    let mut stride = 8usize;
    let mut balanced = None;
    let mut threads = None;
    let mut dry_run = false;
    let mut rest = args[2..].iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--grid" => {
                let spec = rest.next().ok_or("--grid needs lngs/lats")?;
                let (xs, ys) = spec.split_once('/').ok_or("--grid lngs/lats")?;
                let cuts = |s: &str| -> Vec<i32> {
                    s.split(',')
                        .filter(|v| !v.is_empty())
                        .map(|v| (v.parse::<f64>().expect("number") * 1e7).round() as i32)
                        .collect()
                };
                layout = Some(ShardLayout::Grid {
                    xs: cuts(xs),
                    ys: cuts(ys),
                });
            }
            "--balanced" => balanced = Some(rest.next().ok_or("--balanced n")?.parse().unwrap()),
            "--stride" => stride = rest.next().ok_or("--stride n")?.parse().unwrap(),
            "--dry-run" => dry_run = true,
            "--raw" => compression = SplitCompression::Raw,
            "--zlib" => {
                compression =
                    SplitCompression::Zlib(rest.next().ok_or("--zlib n")?.parse().unwrap())
            }
            "--threads" => threads = Some(rest.next().ok_or("--threads n")?.parse().unwrap()),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if let Some(threads) = threads {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build_global()
            .map_err(|e| e.to_string())?;
    }
    let start = Instant::now();
    let mut histogram_seconds = None;
    if let Some(shards) = balanced {
        let t = Instant::now();
        let histogram = node_histogram(&input, stride)?;
        histogram_seconds = Some(t.elapsed().as_secs_f64());
        layout = Some(ShardLayout::balanced(&histogram, shards));
    }
    let layout = layout.ok_or("give --grid or --balanced")?;
    let options = SplitOptions {
        layout,
        compression,
        relations_file: !dry_run,
        dry_run,
    };
    let report = split_pbf(&input, &dir, &options, |stage| {
        eprintln!("[{:7.1}s] {stage}", start.elapsed().as_secs_f64())
    })?;
    let spec = report
        .paths
        .iter()
        .zip(&report.boxes)
        .map(|(path, b)| format!("{}|{},{},{},{}", path.display(), b[0], b[1], b[2], b[3]))
        .collect::<Vec<_>>()
        .join(";");
    if !dry_run {
        std::fs::write(dir.join("shards.spec"), spec).map_err(|e| e.to_string())?;
    }

    let out = serde_json::json!({
        "seconds": start.elapsed().as_secs_f64(),
        "boxes": options.layout.boxes().iter().map(|b| b.map(|v| f64::from(v) * 1e-7)).collect::<Vec<_>>(),
        "histogram_seconds": histogram_seconds,
        "peak_rss_mib": hwm_kib().map(|k| k / 1024),
        "compression": format!("{:?}", options.compression),
        "report": report,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
    );
    Ok(())
}
