//! Experiment: split a PBF into spatial shards for a sharded compile.
//!
//! Usage:
//!   cargo run --release --example split_shards -- <in.osm.pbf> <out_dir>
//!       (--grid <lng,lng,...>/<lat,lat,...> | --balanced <shards> [--stride <n>])
//!       [--raw | --zlib <level>] [--threads <n>] [--index <in.osm.pbf.idx>] [--consume-input]
//!
//! With `--index`, the split takes the blob index (and, when its stride
//! matches, the node histogram) from a file `index_pbf` wrote, rather than
//! reading the input once more for them.
//!
//! Writes `shard-NN.osm.pbf`, `relations.osm.pbf` and `shards.spec` (the
//! `OTC_SHARDS` value for the sharded compile experiment) into `out_dir`, and
//! prints a JSON report with each pass's time and the process's peak memory.
//!
//! `--consume-input` gives the input's disk back as the split goes
//! (`split_pbf_consuming`, or `split_pbf_consuming_with_index` with
//! `--index`): the shards take the room the input frees, and the
//! input is left as zeros past its header, so only use it on a copy that is
//! deleted afterwards.

use osm_pbf_ingest::changes::{
    ShardLayout, SplitCompression, SplitLayout, SplitOptions, split_pbf, split_pbf_consuming,
    split_pbf_consuming_with_index, split_pbf_with_index,
};
use osm_pbf_ingest::index_file::PreparedIndex;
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
    let mut consume_input = false;
    let mut index = None;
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
                layout = Some(SplitLayout::Given(ShardLayout::Grid {
                    xs: cuts(xs),
                    ys: cuts(ys),
                }));
            }
            "--balanced" => balanced = Some(rest.next().ok_or("--balanced n")?.parse().unwrap()),
            "--stride" => stride = rest.next().ok_or("--stride n")?.parse().unwrap(),
            "--dry-run" => dry_run = true,
            "--consume-input" => consume_input = true,
            "--index" => index = Some(PathBuf::from(rest.next().ok_or("--index path")?)),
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
    if let Some(shards) = balanced {
        // The histogram is taken while the file is indexed.
        layout = Some(SplitLayout::Balanced { shards, stride });
    }
    let layout = layout.ok_or("give --grid or --balanced")?;
    let options = SplitOptions {
        layout,
        compression,
        relations_file: !dry_run,
        dry_run,
    };
    let progress = |stage: &str| eprintln!("[{:7.1}s] {stage}", start.elapsed().as_secs_f64());
    let prepared = index
        .map(|path| PreparedIndex::read(&path, &input))
        .transpose()?;
    let report = match (&prepared, consume_input) {
        (Some(prepared), true) => {
            split_pbf_consuming_with_index(&input, &dir, &options, prepared, progress)?
        }
        (Some(prepared), false) => {
            split_pbf_with_index(&input, &dir, &options, prepared, progress)?
        }
        (None, true) => split_pbf_consuming(&input, &dir, &options, progress)?,
        (None, false) => split_pbf(&input, &dir, &options, progress)?,
    };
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
        "boxes": report.boxes,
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
