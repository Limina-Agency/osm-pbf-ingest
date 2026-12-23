# osm-pbf-ingest

Reads OpenStreetMap `.osm.pbf` files for map and routing compilers, in two
passes:

1. **Pass 1** (`prepare_ingest_index_with_options`) builds a compact
   node-location store and the relation indexes, and can keep the tagged nodes
   a filter accepts.
2. **Pass 2** (`run_pass2_with_options`) hands nodes, ways and relations to
   your `Pass2Sink` as normalized batches, in file order. It can skip the node
   blobs and filter ways.

Both passes decode blocks on a pool of worker threads. On a file sorted by
type, each pass reads only the blobs that hold what it needs, found from the
file's block framing without decompressing anything.

## Example

```rust,no_run
use osm_pbf_ingest::{
    IngestBuildProfile, NodeBatch, Pass2Options, Pass2Sink, PrepareOptions, RelationBatch,
    WayBatch, prepare_ingest_index_with_options, run_pass2_with_options,
};
use std::path::Path;

#[derive(Default)]
struct Roads {
    ways: usize,
}

impl Pass2Sink for Roads {
    fn on_relation_batch(&mut self, _batch: RelationBatch) -> Result<(), String> {
        Ok(())
    }
    fn on_way_batch(&mut self, batch: WayBatch) -> Result<(), String> {
        self.ways += batch.ways.len();
        Ok(())
    }
    fn on_node_batch(&mut self, _batch: NodeBatch) -> Result<(), String> {
        Ok(())
    }
}

fn main() -> Result<(), String> {
    let pbf = Path::new("monaco.osm.pbf");
    let profile = IngestBuildProfile::DesktopFull;
    // Pass 1: node locations and relations, keeping the barrier nodes.
    let index = prepare_ingest_index_with_options(
        pbf,
        profile,
        Path::new("/tmp/ingest"),
        PrepareOptions::new().keep_nodes(|tags| tags.contains_key("barrier")),
        |_progress| {},
        || false, // return true to cancel
    )?;
    // Pass 2: the roads, without reading the node blobs again.
    let mut roads = Roads::default();
    run_pass2_with_options(
        pbf,
        profile,
        Pass2Options::new()
            .skip_nodes()
            .keep_ways(|tags| tags.contains_key("highway")),
        &mut roads,
        |_progress| {},
        || false,
    )?;
    println!("{} barriers, {} roads", index.tagged_nodes.len(), roads.ways);
    Ok(())
}
```

`blob_index::PbfBlobIndex::scan` reads just the file header and blob layout,
which is enough to read a PBF's header (bounds, feature flags) without
decompressing any data. See
`examples/` for more.

### Recovering a streamed index refresh

If `index_pbf --stdin` stops during publication, the PBF may be the previous
or the new version and the index may be absent. Before the next indexed split,
run `index_pbf <pbf> --index <idx>` with the original histogram options.
This rebuilds the index from the PBF in one scan. Use distinct regular-file
destinations in trusted local directories, with one writer per pair. Coordinate
readers with the writer if they require a consistent pair during refresh.
Directory entries are synced on Unix where supported. Power-loss recovery on
other platforms depends on the filesystem.

## Applying change files

The `changes` module keeps an extract fresh without a database. It reads OSM
change files (`.osc`, `.osc.gz`) from a replication server into a
`ChangeSet` and writes an updated PBF with `apply_changes`. Only the blocks a
change touches are decoded and written again; the rest are copied byte for
byte, so applying 13 hours of planet diffs to the Małopolskie extract takes
about 13 seconds on 4 threads, most of it reading the diffs. The result holds
the same objects as `osmium apply-changes` writes.

Planet diffs hold the whole world's edits; a `Clip` keeps the ones that touch
the extract: changes to objects it holds, nodes created inside its header box,
ways and relations that reach into it, and the nodes of every kept way.
`examples/apply_osc.rs` runs the whole flow.

`changed_area` says where a change set changes the map, for a renderer that
regenerates only those tiles: the box of every changed object before and
after, of every way whose node moved, and of every multipolygon whose member
changed. `changed_area_with` also covers the ways whose relations a renderer
may reorder when a relation changes. It reads the base file's way and relation blocks and only
the node blocks holding a node it needs.

## Merging extracts

`changes::merge_files` writes several sorted extracts as one sorted PBF, as
`osmium merge` does, so an area that crosses the edge of an extract can be
read from one file. Each object is written once; where extracts overlap, the
first input that holds it wins. A block whose id range no other input
reaches is copied as it is; the rest are decoded, merged and written again.
Memory stays at one decoded block per input plus the blocks being encoded.
Małopolskie and Pomorskie (307 MB together) merge in 16 s on 4 threads after
a 9 s scan, and compiling the result gives the same tiles as compiling the
file `osmium merge` writes. `examples/merge_pbf.rs` runs it.

## Cutting a region or filtering by tags

`extract::extract_pbf` writes the objects of a box or polygon, or those a tag
filter keeps, as a new PBF sorted by type then id, as `osmium extract
--strategy complete_ways` and `osmium tags-filter` do: the nodes inside the
region, the ways that reach into it and the relations with a member there
(and their parent relations), each only when the filter accepts its tags.
`References` adds what the kept objects refer to: by default every node of
every kept way, optionally every member way of a kept multipolygon with its
nodes. The filter sees each object's `TagsRef` and kind. The header's box is
the region's; the replication timestamp, sequence number and server are
copied from the input. Blocks whose objects are all kept are copied as they
are.

```rust,no_run
use osm_pbf_ingest::blob_index::PbfHeaderBounds;
use osm_pbf_ingest::extract::{ExtractOptions, Region, extract_pbf};
use std::path::Path;

let options = ExtractOptions::new()
    .region(Region::Bounds(PbfHeaderBounds { west: 19.80, south: 49.97, east: 20.08, north: 50.15 }))
    .keep(|_kind, tags| tags.contains_key("highway"));
extract_pbf(
    Path::new("malopolskie.osm.pbf"),
    Path::new("krakow-roads.osm.pbf"),
    &options,
    |_progress| {},
    || false,
)?;
# Ok::<(), String>(())
```

Cutting a 20 by 20 km box around Kraków out of the Małopolskie extract
(3.3 million nodes, 547,000 ways and 8,066 relations kept) takes 3.4 s on
4 threads, where `osmium extract --strategy complete_ways` takes 5.8 s (best
of three runs each, osmium 1.16); the two files hold the same objects, and
with `References::Multipolygons` the same as `--strategy smart`. `examples/clip_pbf.rs` runs it.

## Exporting a routing graph

`graph::build_graph` turns the ways a `GraphProfile` (`Walk`, `Bike` or
`Drive`) may use into a graph: nodes where ways meet or end, and edges with a
length, `highway` class, direction, speed, access value and geometry, plus the
way tags you ask for (`name`, `ref` and `surface` by default). It reads the
ways first and then locates only their nodes, so it needs no database, node
store or temporary files.

```sh
cargo run --release --example export_graph -- berlin.osm.pbf berlin-walk --profile walk
cargo run --release --example export_graph -- berlin.osm.pbf berlin.graphml --profile drive
```

The first writes `nodes.csv` and `edges.csv`, with geometries as WKT and the
`id`, `source`, `target`, `x` and `y` columns pgRouting expects. A street open
both ways is one row with `oneway` false. The second writes GraphML for
NetworkX or igraph, where it is two directed edges. The drivable network of
Małopolskie (585,581 nodes, 622,493 edges) builds in 1.5 s on 4 threads and is
written as CSV in 1.3 s, holding 300 MiB at most.

Barriers cut the edges, and a node whose barrier the profile cannot pass is
marked `blocked`: take those nodes out before routing through the graph. Turn
restrictions and conditional access are not read. The `graph` module's docs
list the rules.

## Public API and buffa

`blob_index::read_blob_at` returns `blob_index::Blob`, a message generated by
[buffa](https://github.com/anthropics/buffa) from `proto/fileformat.proto`. A
buffa release that changes generated messages is therefore a breaking change
for this crate and needs a new minor release while the version is 0.x.

## The node store

Pass 1 keeps every node's location for pass 2's sinks to look up. On a file
sorted by ID, as Geofabrik extracts and the planet are, it packs the
locations in ID order, about 6 bytes per node: 146 MiB for the 24 million
nodes of the Małopolskie extract, which the sharded store of 0.2 held in
370 MiB. Each decode worker packs its own block's nodes, so nothing is sorted
or spilled. Inputs over 32 MiB (24 MiB on mobile) keep the store in a mapped
file under `temp_dir/node_store`, removed when the store is dropped. Files
not sorted by ID fall back to the sharded stores of 0.2.

`NodeLocationStore::cursor` looks up runs of nearby IDs, such as a way's
nodes, faster than `get`. For a caller that reads one area of a large file,
`NodeLocationStore::may_touch` rules out most ways outside it from the boxes
of the packed blocks, without looking their nodes up;
`PrepareOptions::keep_nodes_within` keeps only the tagged nodes inside it, and
`Pass2Options::keep_ways_where` drops the ways outside it on the decode
workers, before they get owned tags.

## Ways first: no node store

A caller that needs only some nodes, such as a routing compiler that needs
the nodes of its road ways, can skip pass 1. Read the ways first with pass 2
and `Pass2Options::skip_nodes`, collect their node IDs, then call
`locate_nodes`: it reads the node blobs once and keeps the locations of
exactly those nodes, in memory and in ID order (16 bytes per node asked for),
plus the tagged nodes `LocateOptions::keep_nodes` accepts. Each decode worker
merges its block's nodes against the sorted IDs, so no lookup is random and
nothing goes to disk; the file need not be sorted. `NodeLocations::get` and
`cursor` answer as the node store's would for the same file.

When the nodes wanted don't fit in memory that way (a continent's road nodes
run to hundreds of millions), `stream_node_locations` reads the node blobs
once and hands a callback every node's location a block at a time, in file
order and sorted by ID within the block, with the tagged nodes
`LocateOptions::keep_nodes` accepts. It keeps nothing: the caller merges each
block against its own record of the IDs, which can be far more compact than
a list of them, and stores the matches where it likes, such as a file the
system can page out.

## Filtering by tags

`PrepareOptions::keep_nodes` (pass 1) and `Pass2Options::keep_ways` (pass 2)
take filters over `TagsRef`, the object's tags borrowed from the block, so an
object the filter rejects never gets owned `Tags`. `TagLookup` is implemented
by both `TagsRef` and `Tags`, so one helper can serve a filter and the code
that later reads the kept objects:

```rust
use osm_pbf_ingest::{Pass2Options, TagLookup};

fn is_road(tags: &(impl TagLookup + ?Sized)) -> bool {
    tags.has_tag("highway") || tags.tag("route") == Some("ferry")
}

let options = Pass2Options::new().skip_nodes().keep_ways(|tags| is_road(tags));
```

## How blocks are decoded

`PrimitiveBlock`s are decoded with buffa views over `proto/osmformat.proto`,
a copy of the OSM schema trimmed to the fields this crate reads: object
metadata (`Info`, `DenseInfo`) and changesets are skipped without being
parsed, and string tables are read in place.

A view decodes every packed array of every object into its own vector up
front, which for a block of ways takes longer than inflating it. Pass 2 reads
each way once, mostly to drop it, so it reads the groups of ways straight
from the wire instead, one value at a time as it uses them (`wire`,
`osm_block::PlainWay`); everything else, and ways not in the plain encoding
every writer produces (an unpacked or split list, a group mixing kinds),
still goes through a view, with the same results. Single-threaded, that
takes inflating and reading the way blocks of the Małopolskie extract from
1.25 s to 0.8 s, about half of it zlib. Pass 1 skips the groups of ways
undecoded, which matters on files not sorted by type.

The generated code is checked in under `src/proto/`; after editing
the schema, regenerate it with `scripts/gen-proto.sh` (needs `protoc`). Blob
framing and the file header use the same generated code, from
`proto/fileformat.proto` and `proto/osmformat.proto`. `osmpbfreader` is only a
dev-dependency: the tests check the decoder against it.

## Status

Version 0.x: the API may change between minor releases. It currently serves the
Meridian map and route compilers.

## Development

```sh
scripts/check.sh
```

runs what CI runs: formatting, clippy (warnings are errors) and the tests.

The crate docs in `src/lib.rs` map which module holds what.

## License

Licensed under the Apache License, Version 2.0. OpenStreetMap data is under
the ODbL; see <https://www.openstreetmap.org/copyright>.
