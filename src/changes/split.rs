//! Experiment: splitting a PBF into spatial shards for a sharded compile,
//! without osmium.
//!
//! Each shard file holds what `osmium extract --strategy smart -S
//! types=multipolygon,boundary,land_area` would put in it: the nodes inside
//! the shard's box; every way with a node inside it, with all its nodes;
//! every multipolygon, boundary and land_area relation with a member way
//! inside it, with all its member ways and their nodes; and every other
//! relation with a member in the shard (relations of relations included).
//!
//! The split never builds a node store. It reads the file in these passes,
//! each over only the blobs holding the object type it needs:
//!
//! 1. relations: which ways and nodes complete an area relation;
//! 2. nodes: a run-length map from node id to shard (consecutive ids mostly
//!    sit in one place, so the runs are few);
//! 3. ways: the shards each way touches, and so each area relation's shards;
//! 4. ways again: each way written to its shards, recording the nodes a
//!    shard needs from outside its box;
//! 5. nodes again: each node written to its own shard and the shards that
//!    need it;
//! 6. relations again: each relation written to the shards of its members.
//!
//! Sections are written to temporary files per shard and joined at the end,
//! so every shard file is sorted by type then id.

use super::OsmObject;
use super::apply::decode_objects;
use super::base::read_block;
use crate::RelationMemberType;
use crate::blob_index::{Blob, BlobData, BlobLocation, ObjectKind, PbfBlobIndex};
use crate::osm_block::{Block, Group, for_each_node};
use crate::pbf_writer::{
    BLOB_TYPE_DATA, BLOB_TYPE_HEADER, Header, OBJECTS_PER_BLOCK, encode_block, encode_header,
    frame_blob,
};
use buffa::Message as _;
use flate2::write::ZlibEncoder;
use memmap2::Mmap;
use rayon::prelude::*;
use serde::Serialize;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Node or way blobs one task decodes together: about a block's worth of
/// objects for each of 16 shards.
const WINDOW: usize = 16;
/// Relation blobs one task decodes together: relations are big.
const RELATION_WINDOW: usize = 2;
/// The most shards a split makes: a shard set is a `u64`.
pub const MAX_SHARDS: usize = 64;
/// One histogram cell, in 1e-7 degrees (0.05 degrees).
const CELL: i64 = 500_000;

/// How shard blocks are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SplitCompression {
    /// Uncompressed: no deflate on write, none on read.
    Raw,
    /// zlib at this level (1 fast to 9 small; 6 is what osmium writes).
    Zlib(u32),
}

/// Where the shards are, in 1e-7 degrees.
#[derive(Debug, Clone, Serialize)]
pub enum ShardLayout {
    /// A grid: shard `i * (ys.len() + 1) + j` lies between longitudes
    /// `xs[i - 1]` and `xs[i]` and latitudes `ys[j - 1]` and `ys[j]`, the
    /// outer ones reaching the poles and the antimeridian.
    Grid { xs: Vec<i32>, ys: Vec<i32> },
    /// A k-d tree whose leaves hold about equal numbers of nodes.
    Tree { root: KdNode },
}

/// A k-d tree node: west and south of `at` go `low`, the rest `high`.
#[derive(Debug, Clone, Serialize)]
pub enum KdNode {
    Leaf(u16),
    Split {
        vertical: bool,
        at: i32,
        low: Box<KdNode>,
        high: Box<KdNode>,
    },
}

impl ShardLayout {
    pub fn shards(&self) -> usize {
        match self {
            Self::Grid { xs, ys } => (xs.len() + 1) * (ys.len() + 1),
            Self::Tree { root } => {
                fn leaves(node: &KdNode) -> usize {
                    match node {
                        KdNode::Leaf(_) => 1,
                        KdNode::Split { low, high, .. } => leaves(low) + leaves(high),
                    }
                }
                leaves(root)
            }
        }
    }

    /// The shard holding a location; west and south edges are inclusive.
    pub fn shard(&self, lat: i32, lon: i32) -> u16 {
        match self {
            Self::Grid { xs, ys } => {
                let i = xs.partition_point(|x| *x <= lon);
                let j = ys.partition_point(|y| *y <= lat);
                (i * (ys.len() + 1) + j) as u16
            }
            Self::Tree { root } => {
                let mut node = root;
                loop {
                    match node {
                        KdNode::Leaf(shard) => return *shard,
                        KdNode::Split {
                            vertical,
                            at,
                            low,
                            high,
                        } => {
                            let value = if *vertical { lon } else { lat };
                            node = if value < *at { low } else { high };
                        }
                    }
                }
            }
        }
    }

    /// Each shard's box: west, south, east, north, in 1e-7 degrees.
    pub fn boxes(&self) -> Vec<[i32; 4]> {
        const WORLD: [i32; 4] = [-1_800_000_000, -900_000_000, 1_800_000_000, 900_000_000];
        match self {
            Self::Grid { xs, ys } => {
                let edges = |cuts: &[i32], low: i32, high: i32| {
                    let mut edges = vec![low];
                    edges.extend_from_slice(cuts);
                    edges.push(high);
                    edges
                };
                let xe = edges(xs, WORLD[0], WORLD[2]);
                let ye = edges(ys, WORLD[1], WORLD[3]);
                let mut boxes = Vec::new();
                for i in 0..xe.len() - 1 {
                    for j in 0..ye.len() - 1 {
                        boxes.push([xe[i], ye[j], xe[i + 1], ye[j + 1]]);
                    }
                }
                boxes
            }
            Self::Tree { root } => {
                let mut boxes = vec![WORLD; self.shards()];
                fn walk(node: &KdNode, area: [i32; 4], boxes: &mut [[i32; 4]]) {
                    match node {
                        KdNode::Leaf(shard) => boxes[usize::from(*shard)] = area,
                        KdNode::Split {
                            vertical,
                            at,
                            low,
                            high,
                        } => {
                            let (mut a, mut b) = (area, area);
                            if *vertical {
                                a[2] = *at;
                                b[0] = *at;
                            } else {
                                a[3] = *at;
                                b[1] = *at;
                            }
                            walk(low, a, boxes);
                            walk(high, b, boxes);
                        }
                    }
                }
                walk(root, WORLD, &mut boxes);
                boxes
            }
        }
    }

    /// A k-d tree of `shards` leaves over a node histogram (cell centre and
    /// count), each split putting the nodes on either side in proportion to
    /// the leaves there, across the longer side of the cells it splits.
    pub fn balanced(histogram: &[(i32, i32, u64)], shards: usize) -> Self {
        fn build(cells: &mut [(i32, i32, u64)], shards: usize, next: &mut u16) -> KdNode {
            if shards <= 1 || cells.len() <= 1 {
                // Leftover leaves still get numbers, so the count is exact.
                let leaf = KdNode::Leaf(*next);
                *next += 1;
                let mut node = leaf;
                for _ in 1..shards {
                    let extra = KdNode::Leaf(*next);
                    *next += 1;
                    node = KdNode::Split {
                        vertical: true,
                        at: i32::MAX,
                        low: Box::new(node),
                        high: Box::new(extra),
                    };
                }
                return node;
            }
            let (lon_min, lon_max) = cells
                .iter()
                .fold((i32::MAX, i32::MIN), |(a, b), c| (a.min(c.1), b.max(c.1)));
            let (lat_min, lat_max) = cells
                .iter()
                .fold((i32::MAX, i32::MIN), |(a, b), c| (a.min(c.0), b.max(c.0)));
            // Longitude degrees shrink with latitude; compare like for like.
            let mid_lat = f64::from(lat_min / 2 + lat_max / 2) * 1e-7;
            let width = f64::from(lon_max - lon_min) * mid_lat.to_radians().cos();
            let vertical = width >= f64::from(lat_max - lat_min);
            if vertical {
                cells.sort_unstable_by_key(|c| c.1);
            } else {
                cells.sort_unstable_by_key(|c| c.0);
            }
            let low_shards = shards / 2;
            let total: u64 = cells.iter().map(|c| c.2).sum();
            let target = total as f64 * low_shards as f64 / shards as f64;
            let key = |c: &(i32, i32, u64)| if vertical { c.1 } else { c.0 };
            let mut sum = 0u64;
            let mut cut = 1;
            for (index, cell) in cells.iter().enumerate() {
                sum += cell.2;
                if sum as f64 >= target {
                    cut = index + 1;
                    break;
                }
            }
            // Never split a column or row of cells.
            while cut < cells.len() && key(&cells[cut]) == key(&cells[cut - 1]) {
                cut += 1;
            }
            if cut >= cells.len() {
                cut = cells.len() - 1;
                while cut > 1 && key(&cells[cut]) == key(&cells[cut - 1]) {
                    cut -= 1;
                }
            }
            // Cells are centred; the edge between two lies half a cell away.
            let at = key(&cells[cut]) - (CELL / 2) as i32;
            let (low, high) = cells.split_at_mut(cut);
            let low = build(low, low_shards, next);
            let high = build(high, shards - low_shards, next);
            KdNode::Split {
                vertical,
                at,
                low: Box::new(low),
                high: Box::new(high),
            }
        }
        let mut cells = histogram.to_vec();
        let mut next = 0;
        let root = build(&mut cells, shards.max(1), &mut next);
        Self::Tree { root }
    }
}

/// How to split.
#[derive(Debug, Clone)]
pub struct SplitOptions {
    pub layout: ShardLayout,
    pub compression: SplitCompression,
    /// Also write every relation into `relations.osm.pbf`, which a sharded
    /// compile reads for the global membership order.
    pub relations_file: bool,
    /// Count what the split would copy without writing anything: stops after
    /// the second way pass.
    pub dry_run: bool,
}

/// What a split did.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SplitReport {
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub passes: Vec<(String, f64)>,
    pub node_runs: usize,
    pub nodes: u64,
    pub ways: u64,
    /// Ways touching more than one shard.
    pub ways_crossing: u64,
    /// Way copies beyond one per way: crossing ways, and member ways copied
    /// to complete an area relation.
    pub way_copies_extra: u64,
    /// Of those, the copies that only complete an area relation.
    pub way_copies_for_relations: u64,
    /// Node copies beyond one per node.
    pub node_copies_extra: u64,
    pub relations: u64,
    pub area_relations: u64,
    pub area_relations_crossing: u64,
    pub relation_copies_extra: u64,
    pub shards: Vec<ShardReport>,
    /// The bytes each structure the split keeps across passes held at its
    /// largest, for working out what a planet split needs.
    pub held: Vec<(String, u64)>,
    pub paths: Vec<PathBuf>,
    pub boxes: Vec<[f64; 4]>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ShardReport {
    pub nodes_own: u64,
    pub nodes_foreign: u64,
    pub ways: u64,
    pub relations: u64,
    pub bytes: u64,
}

/// A node-id to shard map: runs of consecutive (present) ids in one shard.
struct NodeMap {
    starts: Vec<i64>,
    shards: Vec<u16>,
    /// For each block of `1 << BUCKET_BITS` ids, the first run starting at
    /// or after it, so a lookup searches a few runs instead of all of them.
    buckets: Vec<u32>,
}

const BUCKET_BITS: u32 = 12;

impl NodeMap {
    fn new(starts: Vec<i64>, shards: Vec<u16>) -> Self {
        let last = starts.last().map_or(0, |id| (*id).max(0) >> BUCKET_BITS) as usize;
        let mut buckets = Vec::with_capacity(last + 2);
        let mut run = 0usize;
        for bucket in 0..=last + 1 {
            let from = (bucket as i64) << BUCKET_BITS;
            while run < starts.len() && starts[run] < from {
                run += 1;
            }
            buckets.push(run as u32);
        }
        Self {
            starts,
            shards,
            buckets,
        }
    }

    fn cursor(&self) -> MapCursor<'_> {
        MapCursor { map: self, at: 0 }
    }
}

struct MapCursor<'a> {
    map: &'a NodeMap,
    at: usize,
}

impl MapCursor<'_> {
    fn get(&mut self, id: i64) -> Option<u16> {
        let starts = &self.map.starts;
        let at = self.at;
        if at < starts.len() && starts[at] <= id && starts.get(at + 1).is_none_or(|next| id < *next)
        {
            return Some(self.map.shards[at]);
        }
        if at + 1 < starts.len()
            && starts[at + 1] <= id
            && starts.get(at + 2).is_none_or(|next| id < *next)
        {
            self.at = at + 1;
            return Some(self.map.shards[at + 1]);
        }
        let buckets = &self.map.buckets;
        let bucket = (id.max(0) >> BUCKET_BITS) as usize;
        let index = if bucket + 1 < buckets.len() {
            // Runs starting in this bucket, and the one before it that may
            // cover its first ids.
            let low = buckets[bucket] as usize;
            let high = buckets[bucket + 1] as usize;
            low + starts[low..high].partition_point(|start| *start <= id)
        } else {
            starts.partition_point(|start| *start <= id)
        };
        if index == 0 {
            return None;
        }
        self.at = index - 1;
        Some(self.map.shards[index - 1])
    }
}

/// Shards in a set.
fn each(mut mask: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let shard = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        Some(shard)
    })
}

fn bit(shard: u16) -> u64 {
    1u64 << shard
}

fn is_area_relation(tags: &crate::Tags) -> bool {
    matches!(
        tags.get("type"),
        Some("multipolygon" | "boundary" | "land_area")
    )
}

/// Decodes `windows` of blobs in parallel, a few at a time, handing their
/// results to `sink` in file order.
fn for_windows<T: Send>(
    blobs: &[BlobLocation],
    size: usize,
    work: impl Fn(&[BlobLocation]) -> Result<T, String> + Sync,
    mut sink: impl FnMut(T) -> Result<(), String>,
) -> Result<(), String> {
    let windows: Vec<&[BlobLocation]> = blobs.chunks(size).collect();
    let batch = rayon::current_num_threads();
    for windows in windows.chunks(batch) {
        let results: Vec<Result<T, String>> = windows.par_iter().map(|w| work(w)).collect();
        for result in results {
            sink(result?)?;
        }
    }
    Ok(())
}

fn frame(payload: &[u8], compression: SplitCompression) -> Result<Vec<u8>, String> {
    let raw_size = i32::try_from(payload.len()).map_err(|_| "block too large".to_string())?;
    let data = match compression {
        SplitCompression::Raw => BlobData::Raw(payload.to_vec()),
        SplitCompression::Zlib(level) => {
            let mut encoder = ZlibEncoder::new(
                Vec::with_capacity(payload.len() / 2),
                flate2::Compression::new(level),
            );
            encoder
                .write_all(payload)
                .map_err(|error| error.to_string())?;
            BlobData::ZlibData(encoder.finish().map_err(|error| error.to_string())?)
        }
    };
    let blob = Blob {
        raw_size: Some(raw_size),
        data: Some(data),
    };
    Ok(frame_blob(BLOB_TYPE_DATA, &blob.encode_to_vec()))
}

/// Frames of at most [`OBJECTS_PER_BLOCK`] objects each.
fn frames(objects: &[&OsmObject], compression: SplitCompression) -> Result<Vec<Vec<u8>>, String> {
    objects
        .chunks(OBJECTS_PER_BLOCK)
        .map(|chunk| frame(&encode_block(chunk), compression))
        .collect()
}

/// Per shard: the frames a window wrote.
type ShardFrames = Vec<Vec<Vec<u8>>>;
/// A relation window's frames per shard, its frames for the relations file,
/// relations written per shard and the copies beyond one.
type RelationFrames = (ShardFrames, Vec<Vec<u8>>, Vec<u64>, u64);

struct Section {
    files: Vec<BufWriter<File>>,
    paths: Vec<PathBuf>,
}

impl Section {
    fn create(dir: &Path, shards: usize, name: &str) -> Result<Self, String> {
        let mut files = Vec::new();
        let mut paths = Vec::new();
        for shard in 0..shards {
            let path = dir.join(format!(".shard-{shard:02}.{name}"));
            let file =
                File::create(&path).map_err(|error| format!("{}: {error}", path.display()))?;
            files.push(BufWriter::with_capacity(1 << 20, file));
            paths.push(path);
        }
        Ok(Self { files, paths })
    }

    fn write(&mut self, frames: ShardFrames) -> Result<(), String> {
        for (shard, frames) in frames.into_iter().enumerate() {
            for frame in frames {
                self.files[shard]
                    .write_all(&frame)
                    .map_err(|error| error.to_string())?;
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Vec<PathBuf>, String> {
        for file in self.files {
            file.into_inner()
                .map_err(|error| error.to_string())?
                .flush()
                .map_err(|error| error.to_string())?;
        }
        Ok(self.paths)
    }
}

/// Splits `input` into one file per shard in `dir`, named
/// `shard-NN.osm.pbf`.
pub fn split_pbf(
    input: &Path,
    dir: &Path,
    options: &SplitOptions,
    mut progress: impl FnMut(&str),
) -> Result<SplitReport, String> {
    let shards = options.layout.shards();
    if shards == 0 || shards > MAX_SHARDS {
        return Err(format!("{shards} shards: a split makes 1 to {MAX_SHARDS}"));
    }
    let layout = &options.layout;
    let compression = options.compression;
    let start = Instant::now();
    std::fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let file = File::open(input).map_err(|error| format!("{}: {error}", input.display()))?;
    // SAFETY: read only, for the duration of this call.
    let map =
        unsafe { Mmap::map(&file) }.map_err(|error| format!("{}: {error}", input.display()))?;
    // The index scan hops from blob header to blob header, which defeats
    // the kernel's readahead on a cold file (Poland: 36 s instead of 2 s);
    // every pass reads the whole file anyway, so ask for all of it now.
    let _ = map.advise(memmap2::Advice::WillNeed);
    let mut index = PbfBlobIndex::scan(input).map_err(|error| error.to_string())?;
    let summary = index.classify(input).map_err(|error| error.to_string())?;
    let map = &map[..];
    // A file not declared sorted (openstreetmap.fr extracts) has every blob
    // looked at in the first pass; a sorted one only its node and relation
    // blobs.
    let classified = summary.method != crate::blob_index::ClassifyMethod::Assumed;
    let first_blobs: Vec<BlobLocation> = if classified {
        index
            .blobs_containing_any(&[ObjectKind::Node, ObjectKind::Relation])
            .copied()
            .collect()
    } else {
        index.data_blobs().to_vec()
    };

    let mut report = SplitReport {
        input_bytes: index.file_len(),
        shards: vec![ShardReport::default(); shards],
        ..SplitReport::default()
    };
    report
        .passes
        .push(("index".to_string(), start.elapsed().as_secs_f64()));
    let mut clock = Instant::now();
    let mut lap = |report: &mut SplitReport, name: &str| {
        report
            .passes
            .push((name.to_string(), clock.elapsed().as_secs_f64()));
        clock = Instant::now();
    };

    // Pass 1: nodes and relations together. The run-length map from node id
    // to shard; which ways and nodes complete each area relation, and which
    // ways are members of any relation.
    progress("nodes and relations: map");
    #[derive(Default)]
    struct FirstWindow {
        kinds: Vec<[bool; 3]>,
        runs: Vec<(i64, u16)>,
        nodes: u64,
        area: Vec<bool>,
        ids: Vec<i64>,
        area_ways: Vec<(i64, u32)>,
        area_nodes: Vec<(i64, u32)>,
        member_ways: Vec<i64>,
    }
    let mut relation_ids: Vec<i64> = Vec::new();
    let mut relation_area: Vec<bool> = Vec::new();
    let mut area_ways: Vec<(i64, u32)> = Vec::new();
    let mut area_nodes: Vec<(i64, u32)> = Vec::new();
    let mut member_ways: Vec<i64> = Vec::new();
    let mut starts: Vec<i64> = Vec::new();
    let mut run_shards: Vec<u16> = Vec::new();
    let mut lists: [Vec<BlobLocation>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for_windows(
        &first_blobs,
        WINDOW,
        |window| {
            let mut out = FirstWindow::default();
            for location in window {
                let bytes = read_block(map, location)?;
                let block = Block::decode(&bytes)?;
                let mut pairs = Vec::new();
                let mut kinds = [false; 3];
                for group in block.groups() {
                    kinds[1] |= !group.ways.is_empty();
                    for_each_node(
                        &block,
                        Group::View(group),
                        false,
                        &mut pairs,
                        |node, _, _| {
                            kinds[0] = true;
                            out.nodes += 1;
                            let shard = layout.shard(node.decimicro_lat, node.decimicro_lon);
                            if out.runs.last().is_none_or(|last| last.1 != shard) {
                                out.runs.push((node.id, shard));
                            }
                            Ok(())
                        },
                    )?;
                    for relation in group.relations.iter() {
                        kinds[2] = true;
                        let relation = block.normalized_relation(relation, &mut pairs)?;
                        let local = out.ids.len() as u32;
                        let area = is_area_relation(&relation.tags);
                        out.ids.push(relation.relation_id);
                        out.area.push(area);
                        for member in &relation.members {
                            match member.member_type {
                                RelationMemberType::Way => {
                                    out.member_ways.push(member.member_id);
                                    if area {
                                        out.area_ways.push((member.member_id, local));
                                    }
                                }
                                RelationMemberType::Node if area => {
                                    out.area_nodes.push((member.member_id, local));
                                }
                                _ => {}
                            }
                        }
                    }
                }
                out.kinds.push(kinds);
            }
            Ok((window.to_vec(), out))
        },
        |(window, out)| {
            for (location, kinds) in window.iter().zip(&out.kinds) {
                for kind in 0..3 {
                    if kinds[kind] {
                        lists[kind].push(*location);
                    }
                }
            }
            report.nodes += out.nodes;
            for (start, shard) in out.runs {
                if run_shards.last() != Some(&shard) {
                    starts.push(start);
                    run_shards.push(shard);
                }
            }
            let base = relation_ids.len() as u32;
            relation_ids.extend(out.ids);
            relation_area.extend(out.area);
            area_ways.extend(out.area_ways.into_iter().map(|(w, r)| (w, r + base)));
            area_nodes.extend(out.area_nodes.into_iter().map(|(n, r)| (n, r + base)));
            member_ways.extend(out.member_ways);
            Ok(())
        },
    )?;
    let [node_blobs, mut way_blobs, relation_blobs] = lists;
    if classified {
        way_blobs = index.blobs_containing(ObjectKind::Way).copied().collect();
    }
    area_ways.sort_unstable();
    area_nodes.sort_unstable();
    member_ways.sort_unstable();
    member_ways.dedup();
    let relation_index: HashMap<i64, u32> = relation_ids
        .iter()
        .enumerate()
        .map(|(index, id)| (*id, index as u32))
        .collect();
    report.relations = relation_ids.len() as u64;
    report.area_relations = relation_area.iter().filter(|a| **a).count() as u64;
    let node_map = NodeMap::new(starts, run_shards);
    report.node_runs = node_map.starts.len();
    lap(&mut report, "nodes and relations: map");

    // Pass 3: ways. Each area relation's shards, from its member ways'.
    progress("ways: shards");
    let mut relation_masks = vec![0u64; relation_ids.len()];
    let area_ways = &area_ways;
    let node_map = &node_map;
    for_windows(
        &way_blobs,
        WINDOW,
        |window| {
            let mut out: Vec<(u32, u64)> = Vec::new();
            let mut ways = 0u64;
            let mut node_ids = Vec::new();
            let mut cursor = node_map.cursor();
            for location in window {
                let bytes = read_block(map, location)?;
                let block = Block::decode(&bytes)?;
                for group in block.groups() {
                    for way in group.ways.iter() {
                        ways += 1;
                        // Only area relation member ways matter here; the
                        // write pass counts the ways that cross.
                        let first = area_ways.partition_point(|(w, _)| *w < way.id);
                        if area_ways.get(first).is_none_or(|(w, _)| *w != way.id) {
                            continue;
                        }
                        block.way_node_ids(way, &mut node_ids);
                        let mut mask = 0u64;
                        for id in &node_ids {
                            if let Some(shard) = cursor.get(*id) {
                                mask |= bit(shard);
                            }
                        }
                        for (_, relation) in
                            area_ways[first..].iter().take_while(|(w, _)| *w == way.id)
                        {
                            out.push((*relation, mask));
                        }
                    }
                }
            }
            Ok((out, ways))
        },
        |(out, ways)| {
            report.ways += ways;
            for (relation, mask) in out {
                relation_masks[relation as usize] |= mask;
            }
            Ok(())
        },
    )?;
    report.area_relations_crossing = relation_masks
        .iter()
        .zip(&relation_area)
        .filter(|(mask, area)| **area && mask.count_ones() > 1)
        .count() as u64;
    lap(&mut report, "ways: shards");

    // Pass 4: ways again, written. Records the nodes each shard needs from
    // other shards and the shards of every relation member way.
    progress("ways: write");
    let mut ways_section = Section::create(dir, shards, "ways")?;
    let mut needs: Vec<(i64, u64)> = Vec::new();
    let mut member_way_masks: Vec<(i64, u64)> = Vec::new();
    let relation_masks_ref = &relation_masks;
    let member_ways_ref = &member_ways;
    struct WaysWindow {
        frames: ShardFrames,
        needs: Vec<(i64, u64)>,
        member_masks: Vec<(i64, u64)>,
        written: Vec<u64>,
        extra: u64,
        for_relations: u64,
        crossing: u64,
    }
    for_windows(
        &way_blobs,
        WINDOW,
        |window| {
            let mut buffers: Vec<Vec<OsmObject>> = vec![Vec::new(); shards];
            let mut out = WaysWindow {
                frames: Vec::new(),
                needs: Vec::new(),
                member_masks: Vec::new(),
                written: vec![0; shards],
                extra: 0,
                for_relations: 0,
                crossing: 0,
            };
            let mut cursor = node_map.cursor();
            let mut node_shards: Vec<Option<u16>> = Vec::new();
            for location in window {
                for object in decode_objects(&read_block(map, location)?)? {
                    let OsmObject::Way(way) = &object else {
                        continue;
                    };
                    node_shards.clear();
                    let mut touched = 0u64;
                    for id in &way.node_ids {
                        let shard = cursor.get(*id);
                        if let Some(shard) = shard {
                            touched |= bit(shard);
                        }
                        node_shards.push(shard);
                    }
                    let first = area_ways.partition_point(|(w, _)| *w < way.id);
                    let completes = area_ways[first..]
                        .iter()
                        .take_while(|(w, _)| *w == way.id)
                        .fold(0u64, |mask, (_, r)| mask | relation_masks_ref[*r as usize]);
                    if touched.count_ones() > 1 {
                        out.crossing += 1;
                    }
                    let mask = touched | completes;
                    if mask == 0 {
                        continue;
                    }
                    out.extra += u64::from(mask.count_ones() - 1);
                    out.for_relations += u64::from((completes & !touched).count_ones());
                    for (id, shard) in way.node_ids.iter().zip(&node_shards) {
                        let foreign = match shard {
                            Some(shard) => mask & !bit(*shard),
                            None => 0,
                        };
                        if foreign != 0 {
                            out.needs.push((*id, foreign));
                        }
                    }
                    if member_ways_ref.binary_search(&way.id).is_ok() {
                        out.member_masks.push((way.id, mask));
                    }
                    let last = 63 - mask.leading_zeros() as usize;
                    for shard in each(mask & !(1u64 << last)) {
                        out.written[shard] += 1;
                        buffers[shard].push(object.clone());
                    }
                    out.written[last] += 1;
                    buffers[last].push(object);
                }
            }
            out.frames = if options.dry_run {
                vec![Vec::new(); shards]
            } else {
                buffers
                    .iter()
                    .map(|objects| frames(&objects.iter().collect::<Vec<_>>(), compression))
                    .collect::<Result<_, _>>()?
            };
            Ok(out)
        },
        |out| {
            ways_section.write(out.frames)?;
            needs.extend(out.needs);
            member_way_masks.extend(out.member_masks);
            for (shard, written) in out.written.iter().enumerate() {
                report.shards[shard].ways += written;
            }
            report.way_copies_extra += out.extra;
            report.way_copies_for_relations += out.for_relations;
            report.ways_crossing += out.crossing;
            Ok(())
        },
    )?;
    let ways_paths = ways_section.finish()?;
    // Area relation member nodes go to every shard of the relation.
    for (node, relation) in &area_nodes {
        let mask = relation_masks[*relation as usize];
        if mask != 0 {
            needs.push((*node, mask));
        }
    }
    needs.sort_unstable_by_key(|(id, _)| *id);
    needs.dedup_by(|later, earlier| {
        if later.0 == earlier.0 {
            earlier.1 |= later.1;
            true
        } else {
            false
        }
    });
    lap(&mut report, "ways: write");
    {
        let size = |len: usize, each: usize| (len * each) as u64;
        report.held = vec![
            (
                "node map".into(),
                size(node_map.starts.len(), 8)
                    + size(node_map.shards.len(), 2)
                    + size(node_map.buckets.len(), 4),
            ),
            ("foreign node needs".into(), size(needs.len(), 16)),
            (
                "area relation member ways".into(),
                size(area_ways.len(), 16),
            ),
            (
                "area relation member nodes".into(),
                size(area_nodes.len(), 16),
            ),
            ("relation member ways".into(), size(member_ways.len(), 8)),
            (
                "relation member way shards".into(),
                size(member_way_masks.len(), 16),
            ),
            (
                "relation ids, index and shards".into(),
                size(relation_ids.len(), 8 + 1 + 8 + 16),
            ),
        ];
    }
    if options.dry_run {
        report.node_copies_extra = needs.iter().map(|(_, m)| u64::from(m.count_ones())).sum();
        for path in ways_paths {
            let _ = std::fs::remove_file(path);
        }
        return Ok(report);
    }

    // Pass 5: nodes again, written to their shard and the shards needing them.
    progress("nodes: write");
    let mut nodes_section = Section::create(dir, shards, "nodes")?;
    let needs_ref = &needs;
    for_windows(
        &node_blobs,
        WINDOW,
        |window| {
            let mut buffers: Vec<Vec<OsmObject>> = vec![Vec::new(); shards];
            let mut own = vec![0u64; shards];
            let mut foreign = vec![0u64; shards];
            let mut at: Option<usize> = None;
            for location in window {
                for object in decode_objects(&read_block(map, location)?)? {
                    let OsmObject::Node(node) = &object else {
                        continue;
                    };
                    let shard = layout.shard(node.decimicro_lat, node.decimicro_lon);
                    let mut position = *at
                        .get_or_insert_with(|| needs_ref.partition_point(|(id, _)| *id < node.id));
                    while position < needs_ref.len() && needs_ref[position].0 < node.id {
                        position += 1;
                    }
                    at = Some(position);
                    let need = match needs_ref.get(position) {
                        Some((id, mask)) if *id == node.id => *mask & !bit(shard),
                        _ => 0,
                    };
                    own[usize::from(shard)] += 1;
                    for other in each(need) {
                        foreign[other] += 1;
                        buffers[other].push(object.clone());
                    }
                    buffers[usize::from(shard)].push(object);
                }
            }
            let frames = buffers
                .iter()
                .map(|objects| frames(&objects.iter().collect::<Vec<_>>(), compression))
                .collect::<Result<ShardFrames, _>>()?;
            Ok((frames, own, foreign))
        },
        |(frames, own, foreign)| {
            nodes_section.write(frames)?;
            for shard in 0..shards {
                report.shards[shard].nodes_own += own[shard];
                report.shards[shard].nodes_foreign += foreign[shard];
                report.node_copies_extra += foreign[shard];
            }
            Ok(())
        },
    )?;
    let nodes_paths = nodes_section.finish()?;
    lap(&mut report, "nodes: write");

    // Pass 6: relations again, written to the shards of their members.
    progress("relations: write");
    member_way_masks.sort_unstable_by_key(|(id, _)| *id);
    let needs_ref = &needs;
    let member_way_masks_ref = &member_way_masks;
    let relation_area_ref = &relation_area;
    let relation_index_ref = &relation_index;
    let node_mask = |cursor: &mut MapCursor<'_>, id: i64| -> u64 {
        let own = cursor.get(id).map_or(0, bit);
        let need = needs_ref
            .binary_search_by_key(&id, |(n, _)| *n)
            .map_or(0, |at| needs_ref[at].1);
        own | need
    };
    // Every relation's own shards first, then its parents', a few rounds.
    // Relations are numbered in file order, so a window's first number is
    // the count before it.
    let mut window_firsts = vec![0usize; relation_blobs.chunks(RELATION_WINDOW).count()];
    let mut masks: Vec<u64> = Vec::with_capacity(relation_ids.len());
    let mut children: Vec<(u32, u32)> = Vec::new();
    let mut first = 0usize;
    let mut window_number = 0usize;
    for_windows(
        &relation_blobs,
        RELATION_WINDOW,
        |window| {
            let mut cursor = node_map.cursor();
            let mut out: Vec<(u64, Vec<i64>)> = Vec::new();
            for location in window {
                for object in decode_objects(&read_block(map, location)?)? {
                    let OsmObject::Relation(relation) = object else {
                        continue;
                    };
                    let mut mask = 0u64;
                    let mut parents_of = Vec::new();
                    for member in &relation.members {
                        mask |= match member.member_type {
                            RelationMemberType::Node => node_mask(&mut cursor, member.member_id),
                            RelationMemberType::Way => member_way_masks_ref
                                .binary_search_by_key(&member.member_id, |(w, _)| *w)
                                .map_or(0, |at| member_way_masks_ref[at].1),
                            RelationMemberType::Relation => {
                                parents_of.push(member.member_id);
                                0
                            }
                        };
                    }
                    out.push((mask, parents_of));
                }
            }
            Ok(out)
        },
        |out| {
            window_firsts[window_number] = first;
            window_number += 1;
            for (mask, members) in out {
                let index = first;
                first += 1;
                let mask = if relation_area_ref[index] && relation_masks[index] != 0 {
                    relation_masks[index]
                } else {
                    mask
                };
                masks.push(mask);
                for member in members {
                    if let Some(child) = relation_index_ref.get(&member) {
                        children.push((index as u32, *child));
                    }
                }
            }
            Ok(())
        },
    )?;
    for _ in 0..3 {
        for (parent, child) in &children {
            masks[*parent as usize] |= masks[*child as usize];
        }
    }
    let mut relations_section = Section::create(dir, shards, "relations")?;
    let mut global = options
        .relations_file
        .then(|| -> Result<BufWriter<File>, String> {
            let path = dir.join("relations.osm.pbf");
            let mut file = BufWriter::new(
                File::create(&path).map_err(|error| format!("{}: {error}", path.display()))?,
            );
            let header = frame_blob(
                BLOB_TYPE_HEADER,
                &Blob {
                    raw_size: None,
                    data: Some(BlobData::Raw(encode_header(&shard_header(
                        index.header(),
                        None,
                    )))),
                }
                .encode_to_vec(),
            );
            file.write_all(&header).map_err(|error| error.to_string())?;
            Ok(file)
        })
        .transpose()?;
    let masks_ref = &masks;
    let window_firsts_ref = &window_firsts;
    let want_global = global.is_some();
    let relation_windows: Vec<(usize, &[BlobLocation])> =
        relation_blobs.chunks(RELATION_WINDOW).enumerate().collect();
    for batch in relation_windows.chunks(rayon::current_num_threads()) {
        let results: Vec<Result<RelationFrames, String>> = batch
            .par_iter()
            .map(|(number, window)| {
                let mut next = window_firsts_ref[*number];
                let mut buffers: Vec<Vec<OsmObject>> = vec![Vec::new(); shards];
                let mut all: Vec<OsmObject> = Vec::new();
                let mut written = vec![0u64; shards];
                let mut extra = 0u64;
                for location in window.iter() {
                    for object in decode_objects(&read_block(map, location)?)? {
                        if !matches!(object, OsmObject::Relation(_)) {
                            continue;
                        }
                        let mask = masks_ref[next];
                        next += 1;
                        extra += u64::from(mask.count_ones().saturating_sub(1));
                        for shard in each(mask) {
                            written[shard] += 1;
                            buffers[shard].push(object.clone());
                        }
                        if want_global {
                            all.push(object);
                        }
                    }
                }
                let frames_out = buffers
                    .iter()
                    .map(|objects| frames(&objects.iter().collect::<Vec<_>>(), compression))
                    .collect::<Result<ShardFrames, _>>()?;
                let global_frames = frames(&all.iter().collect::<Vec<_>>(), compression)?;
                Ok((frames_out, global_frames, written, extra))
            })
            .collect();
        for result in results {
            let (frames_out, global_frames, written, extra) = result?;
            relations_section.write(frames_out)?;
            if let Some(file) = global.as_mut() {
                for frame in global_frames {
                    file.write_all(&frame).map_err(|error| error.to_string())?;
                }
            }
            for (shard, written) in written.iter().enumerate() {
                report.shards[shard].relations += written;
            }
            report.relation_copies_extra += extra;
        }
    }
    if let Some(mut file) = global.take() {
        file.flush().map_err(|error| error.to_string())?;
    }
    let relations_paths = relations_section.finish()?;
    lap(&mut report, "relations: write");

    // Join each shard's header and sections.
    progress("join");
    let boxes = layout.boxes();
    for shard in 0..shards {
        let path = dir.join(format!("shard-{shard:02}.osm.pbf"));
        let mut out =
            File::create(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        let header = shard_header(index.header(), Some(boxes[shard]));
        let blob = Blob {
            raw_size: None,
            data: Some(BlobData::Raw(encode_header(&header))),
        };
        out.write_all(&frame_blob(BLOB_TYPE_HEADER, &blob.encode_to_vec()))
            .map_err(|error| error.to_string())?;
        for part in [
            &nodes_paths[shard],
            &ways_paths[shard],
            &relations_paths[shard],
        ] {
            let mut source = File::open(part).map_err(|error| error.to_string())?;
            std::io::copy(&mut source, &mut out).map_err(|error| error.to_string())?;
            std::fs::remove_file(part).map_err(|error| error.to_string())?;
        }
        out.flush().map_err(|error| error.to_string())?;
        let bytes = out.metadata().map_err(|error| error.to_string())?.len();
        report.shards[shard].bytes = bytes;
        report.output_bytes += bytes;
        report.paths.push(path);
        let b = boxes[shard];
        report.boxes.push([
            f64::from(b[0]) * 1e-7,
            f64::from(b[1]) * 1e-7,
            f64::from(b[2]) * 1e-7,
            f64::from(b[3]) * 1e-7,
        ]);
    }
    lap(&mut report, "join");
    Ok(report)
}

/// A shard's header: the input's, with the shard's box cut to the input's.
fn shard_header(input: &crate::blob_index::PbfFileHeader, area: Option<[i32; 4]>) -> Header {
    let nano = |decimicro: i32| i64::from(decimicro) * 100;
    let bbox = match (area, input.bounds) {
        (Some(area), Some(bounds)) => {
            let deg = |v: f64| (v * 1e7).round() as i32;
            Some([
                nano(area[0].max(deg(bounds.west))),
                nano(area[1].max(deg(bounds.south))),
                nano(area[2].min(deg(bounds.east))),
                nano(area[3].min(deg(bounds.north))),
            ])
        }
        (Some(area), None) => Some([nano(area[0]), nano(area[1]), nano(area[2]), nano(area[3])]),
        (None, bounds) => bounds.map(|b| {
            let n = |v: f64| (v * 1e9).round() as i64;
            [n(b.west), n(b.south), n(b.east), n(b.north)]
        }),
    };
    Header {
        bbox,
        required_features: vec!["OsmSchema-V0.6".into(), "DenseNodes".into()],
        optional_features: vec!["Sort.Type_then_ID".into()],
        writing_program: Some("osm-pbf-ingest split (experiment)".into()),
        source: input.source.clone(),
        replication_timestamp: input.replication_timestamp,
        replication_sequence_number: input.replication_sequence_number,
        replication_base_url: input.replication_base_url.clone(),
    }
}

/// Experiment: a node histogram on 0.05 degree cells from every `stride`th
/// node blob, for [`ShardLayout::balanced`]. Returns the cells and the share
/// of node blobs read.
pub fn node_histogram(input: &Path, stride: usize) -> Result<Vec<(i32, i32, u64)>, String> {
    let mut index = PbfBlobIndex::scan(input).map_err(|error| error.to_string())?;
    let summary = index.classify(input).map_err(|error| error.to_string())?;
    let _ = summary;
    let file = File::open(input).map_err(|error| format!("{}: {error}", input.display()))?;
    // SAFETY: read only, for the duration of this call.
    let map =
        unsafe { Mmap::map(&file) }.map_err(|error| format!("{}: {error}", input.display()))?;
    let map = &map[..];
    let blobs: Vec<BlobLocation> = index
        .blobs_containing(ObjectKind::Node)
        .step_by(stride.max(1))
        .copied()
        .collect();
    let counts: Vec<HashMap<(i32, i32), u64>> = blobs
        .par_iter()
        .map(|location| -> Result<HashMap<(i32, i32), u64>, String> {
            let mut cells = HashMap::new();
            let bytes = read_block(map, location)?;
            let block = Block::decode(&bytes)?;
            let mut pairs = Vec::new();
            for group in block.groups() {
                for_each_node(
                    &block,
                    Group::View(group),
                    false,
                    &mut pairs,
                    |node, _, _| {
                        let cell = (
                            (i64::from(node.decimicro_lat).div_euclid(CELL)) as i32,
                            (i64::from(node.decimicro_lon).div_euclid(CELL)) as i32,
                        );
                        *cells.entry(cell).or_insert(0) += 1;
                        Ok(())
                    },
                )?;
            }
            Ok(cells)
        })
        .collect::<Result<_, _>>()?;
    let mut total: HashMap<(i32, i32), u64> = HashMap::new();
    for cells in counts {
        for (cell, count) in cells {
            *total.entry(cell).or_insert(0) += count;
        }
    }
    Ok(total
        .into_iter()
        .map(|((lat, lon), count)| {
            let centre = |c: i32| (i64::from(c) * CELL + CELL / 2) as i32;
            (centre(lat), centre(lon), count)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_map_lookups_match_a_plain_search() {
        // Runs spread over many buckets, some sharing one, some far apart.
        let mut starts = vec![1, 2, 4_000, 4_095, 4_096, 9_000, 1 << 20, (1 << 20) + 5];
        starts.extend((0..200).map(|i| (3 << 20) + i * 977));
        let shards: Vec<u16> = (0..starts.len()).map(|i| (i % 7) as u16).collect();
        let map = NodeMap::new(starts.clone(), shards.clone());
        let plain = |id: i64| {
            let index = starts.partition_point(|start| *start <= id);
            (index > 0).then(|| shards[index - 1])
        };
        let mut cursor = map.cursor();
        let mut ids: Vec<i64> = vec![0, 1, 3, 4_095, 4_096, 4_097, 8_191, 8_192, 1 << 21];
        ids.extend((0..5_000).map(|i| (i * 7_919) % ((4 << 20) + 50_000)));
        ids.extend((0..2_000).map(|i| (3 << 20) + i * 97));
        for id in ids {
            assert_eq!(cursor.get(id), plain(id), "id {id}");
        }
    }
}
