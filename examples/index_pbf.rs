//! Index a PBF for the passes that come after: its blob index, what each blob
//! holds with its id ranges, and the node histogram of a balanced split.
//!
//! Usage:
//!   cargo run --release --example index_pbf -- <in.osm.pbf> [--index <out.idx>]
//!       [--stride <n> | --no-histogram] [--threads <n>]
//!   curl -sSf <url> | index_pbf --stdin <out.osm.pbf> [--index <out.idx>] ...
//!
//! With `--stdin`, the PBF is read from standard input and written to the
//! given path on the way, so a download is indexed as it arrives and never
//! read back for it. The index goes to `<pbf>.idx` unless `--index` says
//! otherwise; `split_shards --index` takes it. The stride is the one the
//! balanced split will use (`split_shards --stride`, 8 by default).

use osm_pbf_ingest::index_file::PreparedIndex;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::time::Instant;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let mut pbf = None;
    let mut stdin = false;
    let mut index = None;
    let mut stride = Some(8usize);
    let mut threads = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--stdin" => {
                stdin = true;
                pbf = Some(PathBuf::from(args.next().ok_or("--stdin <out.osm.pbf>")?));
            }
            "--index" => index = Some(PathBuf::from(args.next().ok_or("--index path")?)),
            "--stride" => {
                stride = Some(
                    args.next()
                        .ok_or("--stride n")?
                        .parse()
                        .map_err(|_| "--stride n")?,
                )
            }
            "--no-histogram" => stride = None,
            "--threads" => {
                threads = Some(
                    args.next()
                        .ok_or("--threads n")?
                        .parse::<usize>()
                        .map_err(|_| "--threads n")?,
                )
            }
            other if !other.starts_with("--") && pbf.is_none() => pbf = Some(PathBuf::from(other)),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let pbf = pbf.ok_or("give a PBF, or --stdin <out.osm.pbf>")?;
    if let Some(threads) = threads {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build_global()
            .map_err(|e| e.to_string())?;
    }
    let start = Instant::now();
    let prepared = if stdin {
        let file = std::fs::File::create(&pbf).map_err(|e| format!("{}: {e}", pbf.display()))?;
        let mut out = BufWriter::with_capacity(8 << 20, file);
        let prepared = PreparedIndex::build(
            std::io::stdin().lock(),
            Some(&mut out as &mut dyn Write),
            stride,
        )?;
        out.into_inner()
            .map_err(|e| e.to_string())?
            .sync_all()
            .map_err(|e| e.to_string())?;
        prepared
    } else {
        PreparedIndex::build_file(&pbf, stride)?
    };
    let index = index.unwrap_or_else(|| PreparedIndex::default_path(&pbf));
    prepared.write(&index)?;
    let bytes = std::fs::metadata(&index).map(|m| m.len()).unwrap_or(0);
    eprintln!(
        "indexed {} blobs of {} in {:.1}s: {} ({bytes} bytes, {:?})",
        prepared.index().data_blobs().len(),
        pbf.display(),
        start.elapsed().as_secs_f64(),
        index.display(),
        prepared.summary().method,
    );
    Ok(())
}
