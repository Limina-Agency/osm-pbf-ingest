//! Cut a box out of a PBF, as `osmium extract --strategy complete_ways`
//! does, optionally keeping only the objects with one of the given tag keys
//! (and the nodes of their ways), as `osmium tags-filter` does.
//!
//! Usage:
//!   cargo run --release --example clip_pbf -- \
//!       <in.osm.pbf> <out.osm.pbf> <west> <south> <east> <north> [key...]

use osm_pbf_ingest::blob_index::PbfHeaderBounds;
use osm_pbf_ingest::extract::{ExtractOptions, Region, extract_pbf};
use std::path::Path;
use std::time::Instant;

fn main() -> Result<(), String> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments.len() < 6 {
        eprintln!(
            "usage: clip_pbf <in.osm.pbf> <out.osm.pbf> <west> <south> <east> <north> [key...]"
        );
        std::process::exit(2);
    }
    let number = |index: usize| {
        arguments[index]
            .parse::<f64>()
            .map_err(|error| format!("{}: {error}", arguments[index]))
    };
    let mut options = ExtractOptions::new().region(Region::Bounds(PbfHeaderBounds {
        west: number(2)?,
        south: number(3)?,
        east: number(4)?,
        north: number(5)?,
    }));
    let keys: Vec<String> = arguments[6..].to_vec();
    if !keys.is_empty() {
        options = options.keep(move |_, tags| keys.iter().any(|key| tags.contains_key(key)));
    }
    let started = Instant::now();
    let report = extract_pbf(
        Path::new(&arguments[0]),
        Path::new(&arguments[1]),
        &options,
        |progress| {
            if progress.blobs_read == progress.blobs_total {
                eprintln!(
                    "{} done after {:.2?}",
                    progress.stage.as_str(),
                    started.elapsed()
                );
            }
        },
        || false,
    )?;
    println!("extracted in {:.2?}: {report:#?}", started.elapsed());
    Ok(())
}
