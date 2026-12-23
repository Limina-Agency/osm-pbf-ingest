//! Export the walkable, cyclable or drivable network of a PBF as a graph.
//!
//! Usage:
//!   cargo run --release --example export_graph -- <in.osm.pbf> <out>
//!       [--profile walk|bike|drive] [--tags <key,key,...>] [--threads <n>]
//!
//! An `<out>` that ends in `.graphml` is written as GraphML, for NetworkX and
//! igraph. Any other is a directory for `nodes.csv` and `edges.csv`. The
//! profile defaults to `drive`, and `--tags` to `name,ref,surface`: the way
//! tags each edge carries besides its class, direction, length and speed.
//!
//! For a part of a file, cut it out first with `clip_pbf`.

use osm_pbf_ingest::IngestBuildProfile;
use osm_pbf_ingest::graph::{GraphOptions, GraphProfile, build_graph};
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;
use std::time::Instant;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const USAGE: &str = "usage: export_graph <in.osm.pbf> <out.graphml | out_dir> \
                     [--profile walk|bike|drive] [--tags key,key,...] [--threads n]";

fn create(path: &Path) -> Result<BufWriter<File>, String> {
    File::create(path)
        .map(|file| BufWriter::with_capacity(1 << 20, file))
        .map_err(|error| format!("{}: {error}", path.display()))
}

fn main() -> Result<(), String> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments.len() < 2 {
        eprintln!("{USAGE}");
        std::process::exit(2);
    }
    let (input, output) = (Path::new(&arguments[0]), Path::new(&arguments[1]));
    let mut options = GraphOptions::new(GraphProfile::Drive);
    let mut rest = arguments[2..].iter();
    while let Some(argument) = rest.next() {
        let value = rest
            .next()
            .ok_or_else(|| format!("{argument} needs a value\n{USAGE}"))?;
        match argument.as_str() {
            "--profile" => options.profile = value.parse()?,
            "--tags" => {
                options = options.edge_tags(value.split(',').filter(|key| !key.is_empty()));
            }
            "--threads" => {
                let threads = value
                    .parse()
                    .map_err(|error| format!("--threads {value}: {error}"))?;
                options = options.worker_threads(threads);
            }
            _ => return Err(format!("unknown argument {argument}\n{USAGE}")),
        }
    }

    let started = Instant::now();
    let graph = build_graph(
        input,
        IngestBuildProfile::DesktopFull,
        options,
        |_progress| {},
        || false,
    )?;
    eprintln!("built in {:.2?}: {:?}", started.elapsed(), graph.metrics());

    let writing = Instant::now();
    if output
        .extension()
        .is_some_and(|extension| extension == "graphml")
    {
        graph.write_graphml(create(output)?)?;
    } else {
        std::fs::create_dir_all(output)
            .map_err(|error| format!("{}: {error}", output.display()))?;
        graph.write_csv(
            create(&output.join("nodes.csv"))?,
            create(&output.join("edges.csv"))?,
        )?;
    }
    eprintln!("written in {:.2?}", writing.elapsed());
    println!(
        "{} nodes, {} edges, {:.1} km",
        graph.node_count(),
        graph.edge_count(),
        graph.edges().map(|edge| edge.length_m).sum::<f64>() / 1000.0
    );
    Ok(())
}
