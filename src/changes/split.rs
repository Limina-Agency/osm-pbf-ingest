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
//! 1. nodes and relations: a run-length map from node id to shard
//!    (consecutive ids mostly sit in one place, so the runs are few); which
//!    ways and nodes complete an area relation;
//! 2. ways: the shards each way touches, and so each area relation's shards
//!    and the nodes a shard needs from outside its box;
//! 3. nodes again: each node written to its own shard and the shards that
//!    need it;
//! 4. ways again: each written to its shards;
//! 5. relations again: each written to the shards of its members.
//!
//! Every shard file is sorted by type then id, and since all that a pass
//! needs to know is known before the first write, the nodes, the ways and
//! the relations go straight into the shard files, one after the other.
//! Shard blocks are encoded straight from the input blocks
//! ([`split_encode`](super::split_encode)), never as owned objects.

use super::split_encode::{self, Framer, Kind, Member, Peeked, ShardEncoder};
use crate::RelationMemberType;
use crate::blob_index::{Blob, BlobData, BlobLocation, ObjectKind, PbfBlobIndex};
use crate::index_file::PreparedIndex;
use crate::node_cells::{self, CELL, NodeCells, read_at};
use crate::osm_block::proto::OSMPBF::__buffa::view::{RelationView, WayView};
use crate::osm_block::{
    Block, Decoding, Group, PlainWay, TagPair, append_refs, decode_refs, for_each_node,
};
use crate::pbf_writer::{BLOB_TYPE_HEADER, Header, encode_header, frame_blob};
use crate::tags::{Repeat, TagsRef};
use buffa::Message as _;
use memmap2::Mmap;
use rayon::prelude::*;
use rustc_hash::FxHashMap as HashMap;
use serde::Serialize;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU16, Ordering::Relaxed};
use std::time::Instant;

/// Node or way blobs one task decodes together: about a block's worth of
/// objects for each of 16 shards.
const WINDOW: usize = 16;
/// Relation blobs one task decodes together: relations are big.
const RELATION_WINDOW: usize = 2;
/// The most shards a split makes: a shard set is a `u64`.
pub const MAX_SHARDS: usize = 64;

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

    /// Whether every cut runs along the edges of the node cells, so that all
    /// of a cell lies in one shard. A balanced layout's do, as it is cut from
    /// the histogram on the same cells.
    fn cuts_between_cells(&self) -> bool {
        fn on_edge(at: i32) -> bool {
            i64::from(at).rem_euclid(CELL) == 0
        }
        fn tree(node: &KdNode) -> bool {
            match node {
                KdNode::Leaf(_) => true,
                KdNode::Split { at, low, high, .. } => on_edge(*at) && tree(low) && tree(high),
            }
        }
        match self {
            Self::Grid { xs, ys } => xs.iter().chain(ys).all(|at| on_edge(*at)),
            Self::Tree { root } => tree(root),
        }
    }

    /// [`shard`](Self::shard) for a hot loop: a k-d tree flattened into an
    /// array, each step picking a child by index rather than by a branch.
    fn locator(&self) -> Locator<'_> {
        let Self::Tree { root } = self else {
            return Locator::Layout(self);
        };
        fn flatten(node: &KdNode, nodes: &mut Vec<FlatSplit>) -> u32 {
            match node {
                KdNode::Leaf(shard) => FLAT_LEAF | u32::from(*shard),
                KdNode::Split {
                    vertical,
                    at,
                    low,
                    high,
                } => {
                    let index = nodes.len();
                    nodes.push(FlatSplit {
                        vertical: *vertical,
                        at: *at,
                        children: [0, 0],
                    });
                    let low = flatten(low, nodes);
                    let high = flatten(high, nodes);
                    nodes[index].children = [low, high];
                    index as u32
                }
            }
        }
        let mut nodes = Vec::new();
        match flatten(root, &mut nodes) {
            leaf if leaf & FLAT_LEAF != 0 => Locator::One((leaf & !FLAT_LEAF) as u16),
            _ => {
                let mut areas = vec![EMPTY_AREA; usize::from(nodes_max_shard(&nodes)) + 1];
                leaf_areas(&nodes, 0, FULL_AREA, &mut areas);
                Locator::Flat(nodes, areas)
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

const FLAT_LEAF: u32 = 1 << 31;

/// A leaf's area as the walk down the tree bounds it: south and west
/// inclusive, north and east exclusive, in 1e-7 degrees, as `i64` so that
/// the open sides can reach past every `i32`.
type Area = [i64; 4];
const FULL_AREA: Area = [
    i32::MIN as i64,
    i32::MAX as i64 + 1,
    i32::MIN as i64,
    i32::MAX as i64 + 1,
];
const EMPTY_AREA: Area = [0, 0, 0, 0];

fn nodes_max_shard(nodes: &[FlatSplit]) -> u16 {
    nodes
        .iter()
        .flat_map(|node| node.children)
        .filter(|child| child & FLAT_LEAF != 0)
        .map(|child| (child & !FLAT_LEAF) as u16)
        .max()
        .unwrap_or(0)
}

/// Each leaf's [`Area`], from split `index` whose area is `area`.
fn leaf_areas(nodes: &[FlatSplit], index: usize, area: Area, areas: &mut [Area]) {
    let node = &nodes[index];
    // `[south, north, west, east]`: a vertical split cuts the longitudes.
    let (low_side, high_side) = if node.vertical { (3, 2) } else { (1, 0) };
    for (side, child) in [(low_side, node.children[0]), (high_side, node.children[1])] {
        let mut part = area;
        part[side] = i64::from(node.at);
        if child & FLAT_LEAF != 0 {
            areas[(child & !FLAT_LEAF) as usize] = part;
        } else {
            leaf_areas(nodes, child as usize, part, areas);
        }
    }
}

struct FlatSplit {
    vertical: bool,
    at: i32,
    /// West or south of `at`, then the rest: a split's index, or a shard
    /// with [`FLAT_LEAF`] set.
    children: [u32; 2],
}

/// Finds the shard of a location, as [`ShardLayout::shard`] does.
enum Locator<'a> {
    Layout(&'a ShardLayout),
    One(u16),
    /// The splits, and each shard's [`Area`].
    Flat(Vec<FlatSplit>, Vec<Area>),
}

impl Locator<'_> {
    #[inline]
    fn shard(&self, lat: i32, lon: i32) -> u16 {
        match self {
            Self::Layout(layout) => layout.shard(lat, lon),
            Self::One(shard) => *shard,
            Self::Flat(nodes, _) => {
                let mut index = 0usize;
                loop {
                    let node = &nodes[index];
                    let value = if node.vertical { lon } else { lat };
                    let child = node.children[usize::from(value >= node.at)];
                    if child & FLAT_LEAF != 0 {
                        return (child & !FLAT_LEAF) as u16;
                    }
                    index = child as usize;
                }
            }
        }
    }
}

/// [`Locator::shard`] for locations in file order, remembering the last
/// shard's area: consecutive nodes mostly lie in one shard (Europe: 3.9
/// billion nodes in 335 million runs), and four comparisons that come out
/// as they did last time cost less than a walk down the tree, whose turns
/// the processor can't predict.
struct NearLocator<'l, 'a> {
    locator: &'l Locator<'a>,
    area: Area,
    shard: u16,
}

impl<'l, 'a> NearLocator<'l, 'a> {
    fn new(locator: &'l Locator<'a>) -> Self {
        Self {
            locator,
            area: EMPTY_AREA,
            shard: 0,
        }
    }

    #[inline]
    fn shard(&mut self, lat: i32, lon: i32) -> u16 {
        let (lat, lon) = (i64::from(lat), i64::from(lon));
        let area = &self.area;
        if lat >= area[0] && lat < area[1] && lon >= area[2] && lon < area[3] {
            return self.shard;
        }
        let shard = self.locator.shard(lat as i32, lon as i32);
        if let Locator::Flat(_, areas) = self.locator {
            self.area = areas[usize::from(shard)];
            self.shard = shard;
        }
        shard
    }
}

/// Where the shards go.
#[derive(Debug, Clone)]
pub enum SplitLayout {
    /// This layout.
    Given(ShardLayout),
    /// [`ShardLayout::balanced`] over a [`node_histogram`] of every
    /// `stride`th node blob, taken while the file is indexed rather than in a
    /// pass of its own.
    Balanced { shards: usize, stride: usize },
}

impl SplitLayout {
    fn shards(&self) -> usize {
        match self {
            Self::Given(layout) => layout.shards(),
            Self::Balanced { shards, .. } => *shards,
        }
    }
}

/// How to split.
#[derive(Debug, Clone)]
pub struct SplitOptions {
    pub layout: SplitLayout,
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
    /// Input bytes turned into holes by [`split_pbf_consuming`] or
    /// [`split_pbf_consuming_with_index`].
    pub input_bytes_released: u64,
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
    /// The layout the split used.
    pub layout: Option<ShardLayout>,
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

/// The node map from the index's node cells rather than from the nodes, and
/// how many nodes there are; the runs are the ones the nodes would give, a
/// node of another shard being one of another cell too.
fn node_map_from_cells(
    cells: &NodeCells,
    locator: &Locator<'_>,
) -> Result<(NodeMapBuilder, u64), String> {
    type Runs = (Vec<(i64, u16)>, u64);
    let decode = |stretch: &(u64, &[u32])| -> Result<Runs, String> {
        let bytes = cells.read(*stretch)?;
        let mut runs: Vec<(i64, u16)> = Vec::new();
        let mut nodes = 0u64;
        let mut at = 0usize;
        for len in stretch.1.iter().filter(|len| **len > 0) {
            let blob = &bytes[at..at + *len as usize];
            at += *len as usize;
            nodes += node_cells::decode(
                blob,
                |(row, column)| {
                    let edge = |cell: i32| (i64::from(cell) * CELL) as i32;
                    locator.shard(edge(row), edge(column))
                },
                |id, shard| {
                    if runs.last().is_none_or(|last| last.1 != shard) {
                        runs.push((id, shard));
                    }
                },
            )?;
        }
        Ok((runs, nodes))
    };
    // A few stretches are decoded while the ones before are added.
    let stretches = cells.stretches(512 << 10);
    let mut batches = stretches.chunks(2 * rayon::current_num_threads());
    let mut decoded: Vec<Result<Runs, String>> = Vec::new();
    let mut map = NodeMapBuilder::new();
    let mut nodes = 0u64;
    let mut last = None;
    loop {
        let batch = batches.next();
        let (added, next) = rayon::join(
            || -> Result<(), String> {
                for runs in std::mem::take(&mut decoded) {
                    let (runs, count) = runs?;
                    nodes += count;
                    for (start, shard) in runs {
                        if last != Some(shard) {
                            map.push(start, shard);
                            last = Some(shard);
                        }
                    }
                }
                Ok(())
            },
            || batch.map(|batch| batch.par_iter().map(decode).collect::<Vec<_>>()),
        );
        added?;
        match next {
            Some(next) => decoded = next,
            None => break,
        }
    }
    Ok((map, nodes))
}

/// A node-id to shard map: runs of consecutive (present) ids in one shard.
///
/// Stored per bucket of `1 << BUCKET_BITS` ids: the runs starting in the
/// bucket as packed `offset << SHARD_BITS | shard` entries, led by one at offset 0
/// for the run covering the bucket's first id. A lookup reads two adjacent
/// bucket heads and a few adjacent entries, about two cache misses, where a
/// search of the run starts took four or more, and the map is half the size.
struct NodeMap {
    heads: Vec<u32>,
    entries: Vec<Entry>,
    /// The first run's start: no run covers an id before it.
    first: i64,
    /// The shard of the last run, for ids past the last bucket.
    tail: Option<u16>,
    runs: usize,
    /// The plain run starts and shards, kept only for a map the buckets
    /// cannot hold (negative or unsorted ids), searched as they are.
    plain: Option<(Vec<i64>, Vec<u16>)>,
}

const BUCKET_BITS: u32 = 10;

/// A node map entry: `offset << SHARD_BITS | shard`. A 10-bit offset in
/// the bucket and a 6-bit shard fit two bytes, where 4096-id buckets took
/// four (Europe: about 0.75 GiB with the extra bucket heads, where four-byte
/// entries took 1.37; the heads of the 13 billion ids an extract's node ids
/// reach take 50 MiB, whatever its size).
type Entry = u16;
const SHARD_BITS: u32 = 6;
/// An entry's shard bits.
const SHARD_MASK: u32 = (1 << SHARD_BITS) - 1;
const _: () = assert!(MAX_SHARDS <= 1 << SHARD_BITS);

#[inline]
fn entry(offset: u32, shard: u32) -> Entry {
    (offset << SHARD_BITS | shard) as Entry
}

#[inline]
fn unpack(entry: Entry) -> u32 {
    u32::from(entry)
}

/// A list grown a chunk at a time and made one list at the end, so that
/// growing it never holds the old copy beside one twice its size, as a
/// doubling `Vec` does when it moves (Europe: the node map's last move held
/// 1 GiB more for a moment, the area relation member ways' 512 MiB).
struct Chunked<T> {
    chunks: Vec<Vec<T>>,
    len: usize,
}

/// The bytes of one [`Chunked`] chunk.
const CHUNK_BYTES: usize = 16 << 20;

impl<T: Copy> Chunked<T> {
    fn new() -> Self {
        Self {
            chunks: Vec::new(),
            len: 0,
        }
    }

    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn push(&mut self, value: T) {
        match self.chunks.last_mut() {
            Some(chunk) if chunk.len() < chunk.capacity() => chunk.push(value),
            _ => {
                let mut chunk = Vec::with_capacity((CHUNK_BYTES / size_of::<T>().max(1)).max(1));
                chunk.push(value);
                self.chunks.push(chunk);
            }
        }
        self.len += 1;
    }

    fn extend(&mut self, values: impl IntoIterator<Item = T>) {
        for value in values {
            self.push(value);
        }
    }

    /// One list, made a chunk at a time, each let go once copied.
    fn into_vec(self) -> Vec<T> {
        let mut all = Vec::with_capacity(self.len);
        in_huge_pages(all.spare_capacity_mut());
        for chunk in self.chunks {
            all.extend_from_slice(&chunk);
        }
        all
    }
}

/// Builds a [`NodeMap`] from runs in id order, one at a time, so that the
/// runs are never held as a list beside the map (Europe: 335 million runs,
/// 3.3 GB as starts and shards, before the map's own 1.3 GB).
///
/// A run that starts at a bucket's first id is an entry at offset 0 after
/// the bucket's leading entry, rather than replacing it, so that the runs
/// can be read back exactly if a later run is out of order or negative and
/// the map falls back to the plain search.
struct NodeMapBuilder {
    heads: Vec<u32>,
    entries: Chunked<Entry>,
    cover: u32,
    /// The first run's start: before it, no run covers a bucket's first id.
    first: Option<i64>,
    last: Option<i64>,
    last_shard: Option<u16>,
    runs: usize,
    plain: Option<(Vec<i64>, Vec<u16>)>,
}

impl NodeMapBuilder {
    fn new() -> Self {
        Self {
            heads: Vec::new(),
            entries: Chunked::new(),
            cover: 0,
            first: None,
            last: None,
            last_shard: None,
            runs: 0,
            plain: None,
        }
    }

    fn push(&mut self, start: i64, shard: u16) {
        self.runs += 1;
        self.last_shard = Some(shard);
        if self.plain.is_none()
            && (start < 0
                || self.last.is_some_and(|last| start <= last)
                || u32::from(shard) > SHARD_MASK)
        {
            self.plain = Some(self.read_back());
        }
        if let Some((starts, shards)) = &mut self.plain {
            starts.push(start);
            shards.push(shard);
            return;
        }
        let bucket = (start >> BUCKET_BITS) as usize;
        while self.heads.len() <= bucket {
            self.heads.push(self.entries.len() as u32);
            self.entries.push(entry(0, self.cover));
        }
        let offset = (start & ((1 << BUCKET_BITS) - 1)) as u32;
        self.cover = u32::from(shard);
        self.entries.push(entry(offset, self.cover));
        self.first.get_or_insert(start);
        self.last = Some(start);
    }

    /// The runs pushed so far, in order.
    fn read_back(&mut self) -> (Vec<i64>, Vec<u16>) {
        let mut starts = Vec::new();
        let mut shards = Vec::new();
        let heads = std::mem::take(&mut self.heads);
        let entries = std::mem::replace(&mut self.entries, Chunked::new()).into_vec();
        for (bucket, low) in heads.iter().enumerate() {
            let high = heads.get(bucket + 1).map_or(entries.len(), |h| *h as usize);
            let base = (bucket as i64) << BUCKET_BITS;
            for packed in &entries[*low as usize + 1..high] {
                let packed = unpack(*packed);
                starts.push(base + i64::from(packed >> SHARD_BITS));
                shards.push((packed & SHARD_MASK) as u16);
            }
        }
        (starts, shards)
    }

    fn finish(mut self) -> NodeMap {
        if let Some((starts, shards)) = self.plain {
            return NodeMap {
                heads: Vec::new(),
                entries: Vec::new(),
                first: i64::MAX,
                tail: None,
                runs: self.runs,
                plain: Some((starts, shards)),
            };
        }
        // No shrink_to_fit: capacity past the length was never written, so it
        // holds no memory, while shrinking can copy the whole map (Europe:
        // 1.3 GiB more for a moment at the end of the first pass).
        self.heads.push(self.entries.len() as u32);
        NodeMap {
            heads: self.heads,
            entries: self.entries.into_vec(),
            first: self.first.unwrap_or(i64::MAX),
            tail: self.last_shard,
            runs: self.runs,
            plain: None,
        }
    }
}

impl NodeMap {
    #[cfg(test)]
    fn new(starts: Vec<i64>, shards: Vec<u16>) -> Self {
        let mut builder = NodeMapBuilder::new();
        for (start, shard) in starts.into_iter().zip(shards) {
            builder.push(start, shard);
        }
        builder.finish()
    }

    /// The bytes it holds.
    fn bytes(&self) -> u64 {
        let plain = self
            .plain
            .as_ref()
            .map_or(0, |(starts, shards)| starts.len() * 8 + shards.len() * 2);
        (self.heads.len() * 4 + self.entries.len() * size_of::<Entry>() + plain) as u64
    }

    #[inline]
    fn get(&self, id: i64) -> Option<u16> {
        if let Some((starts, shards)) = &self.plain {
            let index = starts.partition_point(|start| *start <= id);
            return (index > 0).then(|| shards[index - 1]);
        }
        self.run_of(id).0
    }

    /// The shard of `id`, and ids around it that have the same: its run, as
    /// far as the bucket shows it. Not for a plain map.
    #[inline]
    fn run_of(&self, id: i64) -> (Option<u16>, Range<i64>) {
        if id < self.first {
            // Every run starts at or after the first.
            return (None, i64::MIN..self.first);
        }
        let bucket = (id >> BUCKET_BITS) as usize;
        if bucket + 1 >= self.heads.len() {
            return (self.tail, id..i64::MAX);
        }
        let low = self.heads[bucket] as usize;
        let high = self.heads[bucket + 1] as usize;
        let base = id >> BUCKET_BITS << BUCKET_BITS;
        // Past every entry that starts at or before the id.
        let until = entry((id - base) as u32, SHARD_MASK);
        let entries = &self.entries[low..high];
        // The first entry is at offset 0, so some entry covers the id: the
        // last at or before it. Entries are in offset order, so in a bucket
        // of few they are counted, without a branch per entry.
        let after = if entries.len() <= 64 {
            entries
                .iter()
                .map(|entry| Entry::from(*entry <= until))
                .sum::<Entry>() as usize
        } else {
            entries.partition_point(|entry| *entry <= until)
        };
        let end = entries.get(after).map_or(1 << BUCKET_BITS, |next| {
            i64::from(unpack(*next) >> SHARD_BITS)
        });
        let covering = unpack(entries[after - 1]);
        (
            Some((covering & SHARD_MASK) as u16),
            base + i64::from(covering >> SHARD_BITS)..base + end,
        )
    }

    /// [`get`](Self::get) for every id of `ids`, into `out`: best for the
    /// ids of many ways at once. The bucket heads are fetched some ids ahead
    /// and the entries fewer ahead, so that the cache misses of many ids
    /// overlap instead of following one another; and an id in the run of the
    /// id before it takes that one's shard.
    fn get_many(&self, ids: &[i64], out: &mut Vec<Option<u16>>) {
        /// How many ids ahead an id's entries are fetched, and its bucket
        /// head as many again.
        const AHEAD: usize = 24;
        out.clear();
        if self.plain.is_some() {
            out.extend(ids.iter().map(|id| self.get(*id)));
            return;
        }
        out.reserve(ids.len());
        let buckets = self.heads.len().saturating_sub(1);
        let bucket_of = |id: i64| {
            usize::try_from(id >> BUCKET_BITS)
                .ok()
                .filter(|bucket| *bucket < buckets)
        };
        let fetch_head = |id: i64| {
            if let Some(bucket) = bucket_of(id) {
                prefetch(&self.heads[bucket]);
            }
        };
        let fetch_entries = |id: i64| {
            if let Some(bucket) = bucket_of(id) {
                prefetch(&self.entries[self.heads[bucket] as usize]);
            }
        };
        ids.iter().take(2 * AHEAD).for_each(|id| fetch_head(*id));
        ids.iter().take(AHEAD).for_each(|id| fetch_entries(*id));
        let mut run = 0..0;
        let mut shard = None;
        for (at, id) in ids.iter().enumerate() {
            if let Some(ahead) = ids.get(at + 2 * AHEAD) {
                fetch_head(*ahead);
            }
            if let Some(ahead) = ids.get(at + AHEAD) {
                fetch_entries(*ahead);
            }
            if !run.contains(id) {
                (shard, run) = self.run_of(*id);
            }
            out.push(shard);
        }
    }

    fn cursor(&self) -> MapCursor<'_> {
        MapCursor { map: self }
    }
}

/// Asks the kernel to hold a list that is about to be filled in huge pages,
/// where it does so on request. A list of hundreds of MiB read at random
/// misses the CPU's address cache at nearly every read in pages of 4 KiB.
fn in_huge_pages<T>(room: &mut [std::mem::MaybeUninit<T>]) {
    #[cfg(target_os = "linux")]
    {
        const HUGE: usize = 2 << 20;
        let bytes = size_of_val(room);
        let start = room.as_mut_ptr() as usize;
        let (from, to) = (start.next_multiple_of(HUGE), (start + bytes) / HUGE * HUGE);
        if from < to {
            // SAFETY: the range lies inside `room`; the advice changes how
            // its memory is held, not what it holds. A kernel that refuses
            // leaves it as it was.
            unsafe {
                libc::madvise(from as *mut libc::c_void, to - from, libc::MADV_HUGEPAGE);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = room;
}

/// Asks the CPU to start loading `value`'s cache line.
#[inline(always)]
fn prefetch<T>(value: &T) {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: a prefetch is only a hint; it reads nothing and cannot fault.
    unsafe {
        std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(
            (value as *const T).cast::<i8>(),
        );
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = value;
}

struct MapCursor<'a> {
    map: &'a NodeMap,
}

impl MapCursor<'_> {
    #[inline]
    fn get(&mut self, id: i64) -> Option<u16> {
        self.map.get(id)
    }
}

/// The distinct shard sets of a split, numbered as they are first met.
/// They are few (sets of neighbouring shards), so an id and its set fit one
/// word ([`IdMasks`]). Shared by the window workers, each with a cache.
struct SetTable {
    sets: Mutex<(HashMap<u64, u16>, Vec<u64>)>,
}

impl SetTable {
    fn new() -> Self {
        Self {
            sets: Mutex::new((HashMap::default(), Vec::new())),
        }
    }

    fn number(&self, mask: u64) -> Result<u16, String> {
        let mut sets = self.sets.lock().expect("shard sets");
        let (numbers, masks) = &mut *sets;
        if let Some(number) = numbers.get(&mask) {
            return Ok(*number);
        }
        let number = u16::try_from(masks.len())
            .map_err(|_| "more than 65536 distinct shard sets".to_string())?;
        numbers.insert(mask, number);
        masks.push(mask);
        Ok(number)
    }

    /// [`number`](Self::number) through a worker's own cache.
    fn number_cached(&self, cache: &mut HashMap<u64, u16>, mask: u64) -> Result<u16, String> {
        if let Some(number) = cache.get(&mask) {
            return Ok(*number);
        }
        let number = self.number(mask)?;
        cache.insert(mask, number);
        Ok(number)
    }

    fn mask(&self, number: u16) -> u64 {
        self.sets.lock().expect("shard sets").1[usize::from(number)]
    }

    fn masks(&self) -> Vec<u64> {
        self.sets.lock().expect("shard sets").1.clone()
    }
}

/// Ids, each with a set of shards: one sorted word per id, the id over the
/// number of its set in a [`SetTable`]. 8 bytes an id, gathered and held
/// alike, where an id and a mask took 16 (at 64 shards a node another shard
/// needs goes to 2.6 shards on average, so a word per shard took 21).
struct IdMasks {
    words: Vec<u64>,
    masks: Vec<u64>,
    /// Where the words of each `1 << bucket_bits` ids from the first begin,
    /// about [`IDS_PER_BUCKET`] of them: an id is searched for among those.
    /// A search of all the words misses the cache at nearly every step, and
    /// the relations look up every member (Europe: 48 million ways).
    heads: Vec<u32>,
    bucket_bits: u32,
}

const IDS_PER_BUCKET: u64 = 8;

/// Ids from -2^47 to 2^47 fit a word over a 16-bit set number.
const ID_BIAS: i64 = 1 << 47;

impl IdMasks {
    fn word(id: i64, number: u16) -> Result<u64, String> {
        if !(-ID_BIAS..ID_BIAS).contains(&id) {
            return Err(format!("id {id} is too large to split"));
        }
        Ok(((id + ID_BIAS) as u64) << 16 | u64::from(number))
    }

    fn id(word: u64) -> i64 {
        (word >> 16) as i64 - ID_BIAS
    }

    /// From words sorted by id, each id once.
    fn new(words: Vec<u64>, masks: Vec<u64>) -> Self {
        let mut ids = Self {
            words,
            masks,
            heads: Vec::new(),
            bucket_bits: 0,
        };
        let (Some(first), Some(last)) = (ids.words.first(), ids.words.last()) else {
            return ids;
        };
        if u32::try_from(ids.words.len()).is_err() {
            return ids;
        }
        let (first, last) = (first >> 16, last >> 16);
        let spread = (last - first) / ids.words.len() as u64 * IDS_PER_BUCKET;
        ids.bucket_bits = 64 - (spread | 1).leading_zeros();
        let buckets = ((last - first) >> ids.bucket_bits) as usize + 1;
        ids.heads.reserve_exact(buckets + 1);
        for (at, word) in ids.words.iter().enumerate() {
            let bucket = (((word >> 16) - first) >> ids.bucket_bits) as usize;
            while ids.heads.len() <= bucket {
                ids.heads.push(at as u32);
            }
        }
        ids.heads.push(ids.words.len() as u32);
        ids
    }

    /// The words of every chunk, by id, with the sets of an id joined. The
    /// chunks are moved into a list of their exact total size one at a time,
    /// then sorted and joined in place, so the words are held about once.
    fn from_chunks(chunks: Vec<Vec<u64>>, table: &SetTable) -> Result<Self, String> {
        let mut words = Vec::with_capacity(chunks.iter().map(Vec::len).sum());
        for chunk in chunks {
            words.extend_from_slice(&chunk);
        }
        words.par_sort_unstable();
        let mut masks = table.masks();
        let mut kept = 0usize;
        for at in 0..words.len() {
            let word = words[at];
            if kept > 0 && Self::id(words[kept - 1]) == Self::id(word) {
                let last = words[kept - 1];
                let joined = masks[(last & 0xFFFF) as usize] | masks[(word & 0xFFFF) as usize];
                let number = table.number(joined)?;
                if usize::from(number) >= masks.len() {
                    masks = table.masks();
                }
                words[kept - 1] = Self::word(Self::id(word), number)?;
            } else {
                words[kept] = word;
                kept += 1;
            }
        }
        words.truncate(kept);
        Ok(Self::new(words, masks))
    }

    /// `ids`, in order and each once, with the sets `numbers`, made in the
    /// list's own room.
    fn in_place(ids: Vec<i64>, numbers: &[AtomicU16], table: &SetTable) -> Result<Self, String> {
        let words = ids
            .into_iter()
            .enumerate()
            .map(|(at, id)| Self::word(id, numbers[at].load(Relaxed)))
            .collect::<Result<_, _>>()?;
        Ok(Self::new(words, table.masks()))
    }

    fn len(&self) -> usize {
        self.words.len()
    }

    /// The bytes it holds.
    fn bytes(&self) -> u64 {
        (self.words.len() * 8 + self.masks.len() * 8 + self.heads.len() * 4) as u64
    }

    /// Every shard of every id.
    fn pairs(&self) -> u64 {
        self.words
            .iter()
            .map(|word| u64::from(self.masks[(word & 0xFFFF) as usize].count_ones()))
            .sum()
    }

    fn id_at(&self, at: usize) -> i64 {
        Self::id(self.words[at])
    }

    /// The first position whose id is `id` or more.
    fn position(&self, id: i64) -> usize {
        let (Some(first), true) = (self.words.first(), self.heads.len() > 1) else {
            return self.words.partition_point(|word| Self::id(*word) < id);
        };
        let Ok(offset) = u64::try_from(id - Self::id(*first)) else {
            return 0;
        };
        let bucket = usize::try_from(offset >> self.bucket_bits).unwrap_or(usize::MAX);
        if bucket >= self.heads.len() - 1 {
            return self.words.len();
        }
        let (low, high) = (self.heads[bucket] as usize, self.heads[bucket + 1] as usize);
        low + self.words[low..high].partition_point(|word| Self::id(*word) < id)
    }

    /// The shards of `id`, from its first position.
    fn mask_from(&self, position: usize, id: i64) -> u64 {
        match self.words.get(position) {
            Some(word) if Self::id(*word) == id => self.masks[(word & 0xFFFF) as usize],
            _ => 0,
        }
    }

    fn get(&self, id: i64) -> u64 {
        self.mask_from(self.position(id), id)
    }
}

/// Adds `mask` to the set numbered in `slot`.
fn join_set(
    slot: &AtomicU16,
    mask: u64,
    table: &SetTable,
    cache: &mut HashMap<u64, u16>,
) -> Result<(), String> {
    let number = table.number_cached(cache, mask)?;
    let empty = table.number_cached(cache, 0)?;
    let Err(mut current) = slot.compare_exchange(empty, number, Relaxed, Relaxed) else {
        return Ok(());
    };
    while current != number {
        let joined = table.mask(current) | mask;
        let joined = table.number_cached(cache, joined)?;
        match slot.compare_exchange(current, joined, Relaxed, Relaxed) {
            Ok(_) => break,
            Err(now) => current = now,
        }
    }
    Ok(())
}

/// Adds the nodes of a way that goes to the shards `mask` to `needs`: each
/// with those of the shards it is not in itself.
fn push_needs(
    node_ids: &[i64],
    node_shards: &[Option<u16>],
    mask: u64,
    table: &SetTable,
    cache: &mut HashMap<u64, u16>,
    needs: &mut Vec<u64>,
) -> Result<(), String> {
    for (id, shard) in node_ids.iter().zip(node_shards) {
        let foreign = shard.map_or(0, |shard| mask & !bit(shard));
        if foreign != 0 {
            needs.push(IdMasks::word(*id, table.number_cached(cache, foreign)?)?);
        }
    }
    Ok(())
}

/// The shard sets of a window's ways in file order, by number: runs of ways
/// in one set, as ways of nearby ids mostly lie in one shard.
#[derive(Default)]
struct SetRuns {
    runs: Vec<(u16, u16)>,
}

impl SetRuns {
    #[inline]
    fn push(&mut self, number: u16) {
        match self.runs.last_mut() {
            Some((last, count)) if *last == number && *count < u16::MAX => *count += 1,
            _ => self.runs.push((number, 1)),
        }
    }

    fn iter(&self) -> impl Iterator<Item = u16> + '_ {
        self.runs
            .iter()
            .flat_map(|(number, count)| std::iter::repeat_n(*number, usize::from(*count)))
    }

    fn bytes(&self) -> u64 {
        size_of_val(&self.runs[..]) as u64
    }
}

/// Area relation member ways kept with their refs from the first way pass:
/// each the id's difference from the one before, the number of the set of
/// shards it touches, and its refs as in the input.
#[derive(Default)]
struct KeptWays {
    bytes: Vec<u8>,
    last: i64,
}

impl KeptWays {
    fn push(&mut self, id: i64, set: u16, refs: &[u8]) {
        let out = &mut self.bytes;
        split_encode::put_varint(out, split_encode::zigzag(id.wrapping_sub(self.last)));
        split_encode::put_varint(out, u64::from(set));
        split_encode::put_varint(out, refs.len() as u64);
        out.extend_from_slice(refs);
        self.last = id;
    }

    /// Calls `each` with every way of `bytes`.
    fn read(
        bytes: &[u8],
        mut each: impl FnMut(i64, u16, &[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        let (mut at, mut id) = (0usize, 0i64);
        while at < bytes.len() {
            let mut next = || {
                crate::wire::varint(bytes, &mut at).ok_or("a member way kept on disk is damaged")
            };
            id = id.wrapping_add(crate::wire::zigzag(next()?));
            let (set, len) = (next()? as u16, next()? as usize);
            let refs = bytes
                .get(at..at + len)
                .ok_or("a member way kept on disk is damaged")?;
            at += len;
            each(id, set, refs)?;
        }
        Ok(())
    }
}

/// A file of what the windows of a pass keep for later, removed when
/// dropped.
struct Spill {
    file: BufWriter<File>,
    path: PathBuf,
    /// Each window's length.
    windows: Vec<usize>,
}

impl Spill {
    fn create(path: PathBuf) -> Result<Self, String> {
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(Self {
            file: BufWriter::with_capacity(SECTION_BUFFER, file),
            path,
            windows: Vec::new(),
        })
    }

    fn push(&mut self, window: &[u8]) -> Result<(), String> {
        self.windows.push(window.len());
        self.file
            .write_all(window)
            .map_err(|error| format!("{}: {error}", self.path.display()))
    }

    fn bytes(&self) -> u64 {
        self.windows.iter().map(|len| *len as u64).sum()
    }

    /// `work` on every window, on the rayon threads; the results in order.
    fn read<T: Send>(
        mut self,
        work: impl Fn(&[u8]) -> Result<T, String> + Sync,
    ) -> Result<Vec<T>, String> {
        let fail = |error: std::io::Error| format!("{}: {error}", self.path.display());
        self.file.flush().map_err(fail)?;
        let mut end = 0u64;
        let spans: Vec<(u64, usize)> = self
            .windows
            .iter()
            .map(|len| {
                let start = end;
                end += *len as u64;
                (start, *len)
            })
            .collect();
        let file = self.file.get_ref();
        spans
            .par_iter()
            .map_init(Vec::new, |buffer, (start, len)| {
                buffer.resize(*len, 0);
                let mut got = 0usize;
                while got < *len {
                    match read_at(file, &mut buffer[got..], start + got as u64).map_err(fail)? {
                        0 => return Err(format!("{}: cut short", self.path.display())),
                        read => got += read,
                    }
                }
                work(buffer)
            })
            .collect()
    }
}

impl Drop for Spill {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// An area relation's member way and the relation's number, in one word:
/// the way's id over the number, so that the words sort as the pairs would
/// (Europe: 44 million of them, 349 MiB, where pairs of an `i64` and a
/// `u32` took 697).
struct MemberOf;

/// Relation numbers below 2^26 (67 million; the planet has 14 million
/// relations), way ids from -2^37 to 2^37.
const MEMBER_RELATION_BITS: u32 = 26;
const MEMBER_WAY_BIAS: i64 = 1 << 37;

impl MemberOf {
    fn word(way: i64, relation: u32) -> Result<u64, String> {
        if !(-MEMBER_WAY_BIAS..MEMBER_WAY_BIAS).contains(&way) {
            return Err(format!("way {way} is too large to split"));
        }
        if relation >> MEMBER_RELATION_BITS != 0 {
            return Err(format!("{relation} relations are too many to split"));
        }
        Ok(((way + MEMBER_WAY_BIAS) as u64) << MEMBER_RELATION_BITS | u64::from(relation))
    }

    #[inline]
    fn way(word: u64) -> i64 {
        (word >> MEMBER_RELATION_BITS) as i64 - MEMBER_WAY_BIAS
    }

    #[inline]
    fn relation(word: u64) -> u32 {
        (word & ((1 << MEMBER_RELATION_BITS) - 1)) as u32
    }
}

/// A relation's number from its id: a search of the ids when they are in
/// order, as in a sorted file, which holds nothing more; a map otherwise.
enum RelationIndex<'a> {
    Sorted(&'a [i64]),
    Map(HashMap<i64, u32>),
}

impl<'a> RelationIndex<'a> {
    fn new(ids: &'a [i64]) -> Self {
        if ids.windows(2).all(|pair| pair[0] < pair[1]) {
            Self::Sorted(ids)
        } else {
            Self::Map(
                ids.iter()
                    .enumerate()
                    .map(|(index, id)| (*id, index as u32))
                    .collect(),
            )
        }
    }

    fn get(&self, id: i64) -> Option<u32> {
        match self {
            Self::Sorted(ids) => ids.binary_search(&id).ok().map(|at| at as u32),
            Self::Map(map) => map.get(&id).copied(),
        }
    }
}

/// The first position in `list`, sorted by `key`, whose key is `id` or
/// more, as `partition_point` finds it, for ids that mostly come in order:
/// it gallops on from the position found last (`at`), and searches the
/// whole list again only when an id goes back. A way pass's ways come in
/// id order, as the lists it looks them up in are, so most lookups take a
/// step or two where a search took twenty-odd (Germany: 1.8 million area
/// relation member ways, 5.6 million relation member ways).
fn seek<T>(list: &[T], at: &mut usize, id: i64, key: impl Fn(&T) -> i64) -> usize {
    let mut position = (*at).min(list.len());
    if position > 0 && key(&list[position - 1]) >= id {
        position = list.partition_point(|item| key(item) < id);
    } else {
        // Everything before `position` is below `id`.
        let mut step = 1;
        while position + step <= list.len() && key(&list[position + step - 1]) < id {
            position += step;
            step *= 2;
        }
        let end = (position + step).min(list.len());
        position += list[position..end].partition_point(|item| key(item) < id);
    }
    *at = position;
    position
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

fn is_area_relation(tags: &TagsRef<'_>) -> bool {
    matches!(
        tags.get("type"),
        Some("multipolygon" | "boundary" | "land_area")
    )
}

/// Decodes `windows` of blobs on the rayon threads, handing their results
/// to `sink` in file order on the calling thread. Each thread takes the next
/// window as soon as it is done with one, with at most a few windows decoded
/// ahead of the sink, so neither a slow window nor the writing holds the
/// other threads up.
fn for_windows<T: Send>(
    blobs: &[BlobLocation],
    size: usize,
    input: &Input<'_>,
    keep: u64,
    work: impl Fn(usize, &[BlobLocation]) -> Result<T, String> + Sync,
    mut sink: impl FnMut(T) -> Result<(), String>,
) -> Result<(), String> {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    let windows: Vec<&[BlobLocation]> = blobs.chunks(size).collect();
    if windows.is_empty() {
        return Ok(());
    }
    let threads = rayon::current_num_threads();
    let ahead = 3 * threads;
    let (tickets, ticket) = crossbeam_channel::bounded::<()>(ahead);
    for _ in 0..ahead {
        let _ = tickets.send(());
    }
    let (results, result) = crossbeam_channel::unbounded::<(usize, Result<T, String>)>();
    let next = AtomicUsize::new(0);
    // The first window not yet asked for, and each window's number with
    // the reader.
    let asked = Mutex::new(0usize);
    let numbers: Vec<AtomicU64> = windows.iter().map(|_| AtomicU64::new(0)).collect();
    // Has `number` and the windows before it read, and the next 64 MiB
    // asked for, then waits for `number`: a worker that went ahead of the
    // reader would read its window a page fault at a time, the requests
    // a capped disk counts, while those after it wait behind them.
    let ask_ahead = |number: usize| {
        let Ok(mut asked) = asked.lock() else {
            return;
        };
        while *asked <= number {
            let Some(read) = input.prefetch(windows[*asked], true) else {
                return;
            };
            numbers[*asked].store(read, Ordering::Relaxed);
            *asked += 1;
        }
        let from = windows[number][0].payload_offset;
        while *asked < windows.len()
            && windows[*asked][0].payload_offset.saturating_sub(from) < PREFETCH
        {
            let Some(read) = input.prefetch(windows[*asked], false) else {
                break;
            };
            numbers[*asked].store(read, Ordering::Relaxed);
            *asked += 1;
        }
        drop(asked);
        input.ahead.wait(numbers[number].load(Ordering::Relaxed));
    };
    let (windows, work, next, ask_ahead) = (&windows, &work, &next, &ask_ahead);
    std::thread::scope(|scope| {
        scope.spawn(move || {
            rayon::scope(|workers| {
                for _ in 0..threads {
                    let (ticket, results) = (ticket.clone(), results.clone());
                    workers.spawn(move |_| {
                        // A closed ticket channel: the sink stopped.
                        while ticket.recv().is_ok() {
                            let number = next.fetch_add(1, Ordering::Relaxed);
                            if number >= windows.len() {
                                break;
                            }
                            ask_ahead(number);
                            let outcome = work(number, windows[number]);
                            if results.send((number, outcome)).is_err() {
                                break;
                            }
                        }
                    });
                }
            });
        });
        // Dropping the tickets on the way out, error or not, stops the
        // workers after their current window.
        let tickets = tickets;
        let mut waiting = std::collections::BTreeMap::new();
        let mut release = Release::new(input, keep);
        let mut due = 0usize;
        while due < windows.len() {
            let (number, outcome) = result
                .recv()
                .map_err(|_| "a split worker stopped".to_string())?;
            waiting.insert(number, outcome);
            while let Some(outcome) = waiting.remove(&due) {
                release.window(windows[due]);
                due += 1;
                sink(outcome?)?;
                let _ = tickets.send(());
            }
        }
        Ok(())
    })
}

/// How many ways' nodes are looked up in the node map at a time: enough that
/// most lookups are fetched ahead ([`NodeMap::get_many`]), few enough that
/// their ids and shards stay in the CPU's own cache.
const LOOKUP_WAYS: usize = 512;

/// The ways of a block in file order, from views or from the wire.
#[derive(Clone, Copy)]
enum WayRef<'b, 'a> {
    View(&'b WayView<'a>),
    Plain(&'b PlainWay<'a>),
}

impl<'b, 'a> WayRef<'b, 'a> {
    fn id(&self) -> i64 {
        match self {
            Self::View(way) => way.id,
            Self::Plain(way) => way.id,
        }
    }

    fn node_ids(&self, block: &Block<'a>, node_ids: &mut Vec<i64>) -> Result<(), String> {
        node_ids.clear();
        self.append_node_ids(block, node_ids)
    }

    /// The way's node ids, after those already in `node_ids`.
    fn append_node_ids(&self, block: &Block<'a>, node_ids: &mut Vec<i64>) -> Result<(), String> {
        match self {
            Self::View(way) => {
                block.append_way_node_ids(way, node_ids);
                Ok(())
            }
            Self::Plain(way) => append_refs(way.refs(), node_ids),
        }
    }

    /// The way's node refs as a packed list, its `node_ids` being decoded.
    fn refs<'r>(&self, node_ids: &[i64], encoded: &'r mut Vec<u8>) -> &'r [u8]
    where
        'a: 'r,
    {
        match self {
            Self::View(_) => {
                split_encode::encode_refs(node_ids, encoded);
                encoded
            }
            Self::Plain(way) => way.refs(),
        }
    }

    /// The way's node refs as [`split_encode::encode_refs`] encodes them:
    /// the input's own bytes, unless a number in them takes more bytes than
    /// it needs.
    fn encoded_refs<'r>(
        &self,
        block: &Block<'a>,
        node_ids: &mut Vec<i64>,
        encoded: &'r mut Vec<u8>,
    ) -> Result<&'r [u8], String>
    where
        'a: 'r,
    {
        if let Self::Plain(way) = self
            && crate::wire::shortest_varints(way.refs())
        {
            return Ok(way.refs());
        }
        self.node_ids(block, node_ids)?;
        split_encode::encode_refs(node_ids, encoded);
        Ok(encoded)
    }

    fn tags<'s>(&self, block: &'s Block<'a>, pairs: &mut Vec<TagPair<'s>>) -> Result<(), String> {
        match self {
            Self::View(way) => block.tag_pairs(&way.keys, &way.vals, pairs),
            Self::Plain(way) => block.plain_tag_pairs(way, pairs),
        }
    }
}

fn ways_of<'b, 'a>(block: &'b Block<'a>) -> impl Iterator<Item = WayRef<'b, 'a>> {
    block.each_group().flat_map(|group| {
        let (views, plain): (&'b [WayView<'a>], &'b [PlainWay<'a>]) = match group {
            Group::View(group) => (&group.ways, &[]),
            Group::Ways(ways) => (&[], ways),
            Group::Dense(_) => (&[], &[]),
        };
        views
            .iter()
            .map(WayRef::View)
            .chain(plain.iter().map(WayRef::Plain))
    })
}

/// How far ahead of the windows being decoded [`for_windows`] reads the
/// input.
const PREFETCH: u64 = 64 << 20;

/// Reads stretches of the input on a thread of its own, into a buffer it
/// throws away, so that the pages are in the page cache by the time the
/// workers map them.
///
/// A cold file read a page fault at a time, as the workers come to it,
/// waits on the disk once per readaround (128 KiB); `madvise(WILLNEED)`
/// reads in requests of the same size. A plain read of several MiB goes
/// to the disk in requests of up to the device's limit, which on a disk
/// that caps the operations a second rather than the bytes is the
/// difference between reading at its bandwidth and a fraction of it
/// (Germany on a disk capped at 1000 operations a second: 433 against
/// 147 MB/s).
struct ReadAhead {
    ask: Option<crossbeam_channel::Sender<(u64, u64)>>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Stretches asked for so far, numbered from 0 in the order asked; the
    /// lock keeps the numbers in the order the reader gets them.
    asked: Mutex<u64>,
    /// Stretches read, in order, and a wake for those waiting on one.
    read: std::sync::Arc<(Mutex<u64>, std::sync::Condvar)>,
}

/// The most [`ReadAhead`] reads in one request.
const READ_AHEAD_CHUNK: u64 = 8 << 20;

impl ReadAhead {
    fn new(file: &File) -> Self {
        let read = std::sync::Arc::new((Mutex::new(0u64), std::sync::Condvar::new()));
        let mut ahead = Self {
            ask: None,
            thread: None,
            asked: Mutex::new(0),
            read: read.clone(),
        };
        let Ok(file) = file.try_clone() else {
            return ahead;
        };
        let (ask, asked) = crossbeam_channel::bounded::<(u64, u64)>(64);
        ahead.thread = std::thread::Builder::new()
            .name("split-read-ahead".into())
            .spawn(move || {
                let mut buffer = vec![0u8; READ_AHEAD_CHUNK as usize];
                for (mut start, end) in asked {
                    while start < end {
                        let len = (end - start).min(READ_AHEAD_CHUNK) as usize;
                        match read_at(&file, &mut buffer[..len], start) {
                            Ok(read) if read > 0 => start += read as u64,
                            _ => break,
                        }
                    }
                    let (count, wake) = &*read;
                    if let Ok(mut count) = count.lock() {
                        *count += 1;
                    }
                    wake.notify_all();
                }
            })
            .ok();
        if ahead.thread.is_some() {
            ahead.ask = Some(ask);
        }
        ahead
    }

    /// Asks for `start..end` to be read, and returns its number for
    /// [`wait`](Self::wait); `None` when the reader is behind with what it
    /// was asked for already and `block` is false.
    fn ask(&self, start: u64, end: u64, block: bool) -> Option<u64> {
        let Some(ask) = &self.ask else {
            return Some(0);
        };
        let mut asked = self.asked.lock().ok()?;
        let sent = if block {
            ask.send((start, end)).is_ok()
        } else {
            !matches!(
                ask.try_send((start, end)),
                Err(crossbeam_channel::TrySendError::Full(_))
            )
        };
        if !sent {
            return None;
        }
        *asked += 1;
        Some(*asked - 1)
    }

    /// Waits until stretch `number` has been read.
    fn wait(&self, number: u64) {
        if self.thread.is_none() {
            return;
        }
        let (count, wake) = &*self.read;
        let Ok(mut count) = count.lock() else {
            return;
        };
        while *count <= number {
            match wake.wait(count) {
                Ok(next) => count = next,
                Err(_) => return,
            }
        }
    }
}

impl Drop for ReadAhead {
    fn drop(&mut self) {
        self.ask = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The mapped input, read a window at a time.
struct Input<'m> {
    // Only `Release` reads these, and only on Unix.
    #[cfg_attr(not(unix), allow(dead_code))]
    map: &'m Mmap,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    file: &'m File,
    ahead: &'m ReadAhead,
}

impl Input<'_> {
    fn span(window: &[BlobLocation]) -> Option<(usize, usize)> {
        let (first, last) = (window.first()?, window.last()?);
        let start = first.payload_offset as usize;
        let end = last.payload_offset as usize + last.payload_len as usize;
        Some((start, end.saturating_sub(start)))
    }

    /// Has a window read ahead of the threads, and returns its number with
    /// the reader; `None` if the reader is busy and `block` is false.
    fn prefetch(&self, window: &[BlobLocation], block: bool) -> Option<u64> {
        let (start, len) = Self::span(window).unwrap_or((0, 0));
        self.ahead.ask(start as u64, (start + len) as u64, block)
    }
}

/// Lets the kernel drop the mapped pages of blobs already read, behind the
/// oldest window still being worked on. Under a cgroup memory limit smaller
/// than the extract, the pages a process still maps are reclaimed late,
/// while the page cache they turn back into goes first (Europe in 8 GiB:
/// killed with 4.8 GB anonymous and 3.3 GB of the input mapped).
///
/// A page fault maps the cached pages around it too, up to a whole large
/// folio. Dropping each window as its worker finished left behind what a
/// neighbour's faults mapped of it afterwards, some 50 KiB a window, for the
/// rest of the split (Europe: 0.9 to 1.3 GiB at the peak, which with an
/// index is in the first pass). So pages
/// go a stretch at a time once every window up to its end is done, and each
/// stretch starts [`RELEASE_OVERLAP`] before the last one's end.
struct Release<'i, 'm> {
    input: &'i Input<'m>,
    /// The bytes of the pass still to be left in the page cache.
    keep: u64,
    /// The bytes of finished windows not yet dropped.
    pending: Option<(usize, usize)>,
}

/// The input [`Release`] drops at a time.
const RELEASE_STEP: usize = 32 << 20;
/// How far before a fault the kernel may map: the largest folio, 2 MiB.
const RELEASE_OVERLAP: usize = 2 << 20;

impl<'i, 'm> Release<'i, 'm> {
    fn new(input: &'i Input<'m>, keep: u64) -> Self {
        Self {
            input,
            keep,
            pending: None,
        }
    }

    /// Takes a window that is done with, as are all those before it.
    fn window(&mut self, window: &[BlobLocation]) {
        let Some((start, len)) = Input::span(window) else {
            return;
        };
        let end = start + len;
        let from = match self.pending {
            // Windows follow each other in the file; a gap between them
            // holds blobs this pass does not read.
            Some((from, pending_end)) if start >= pending_end => from,
            Some(_) => {
                self.flush();
                start.saturating_sub(RELEASE_OVERLAP)
            }
            None => start.saturating_sub(RELEASE_OVERLAP),
        };
        self.pending = Some((from, end));
        if end - from >= RELEASE_STEP + RELEASE_OVERLAP {
            self.flush();
            self.pending = Some((end.saturating_sub(RELEASE_OVERLAP), end));
        }
    }

    fn flush(&mut self) {
        if let Some((start, end)) = self.pending.take() {
            #[cfg(unix)]
            {
                // SAFETY: the mapping is private and never written, so a
                // page dropped here is read back from the file if it is
                // touched again.
                let _ = unsafe {
                    self.input.map.unchecked_advise_range(
                        memmap2::UncheckedAdvice::DontNeed,
                        start,
                        end - start,
                    )
                };
            }
            #[cfg(not(unix))]
            let _ = (start, end, self.input);
            let len = (end - start) as u64;
            if self.keep >= len {
                self.keep -= len;
            } else {
                self.keep = 0;
                drop_cache(self.input.file, start as u64, len);
            }
        }
    }
}

impl Drop for Release<'_, '_> {
    /// Drops the rest when the pass ends.
    fn drop(&mut self) {
        self.flush();
    }
}

/// Gives the input's disk back behind the last pass that reads each blob,
/// for [`split_pbf_consuming`]: the blob's bytes become a hole in the file
/// (`fallocate(FALLOC_FL_PUNCH_HOLE)`), so the shards are written into the
/// room the input frees rather than beside a whole copy of it (Europe:
/// 33 GiB of input next to 36 GiB of shards).
///
/// A blob's bytes run from the end of the data blob before it (its length
/// prefix and `BlobHeader` included) to the end of its payload. Consecutive
/// freed blobs are joined, and only whole MiB are punched until the run is
/// broken or the pass ends, so a file-system block is never left half freed
/// at a window's edge. A thread of its own punches, so the writer never
/// waits on the file system's freeing (Germany: 3 to 5 s of 90 when the
/// writer punched).
struct Consume<'i> {
    /// Takes the ranges to punch; `None` when the input is kept.
    punch: Option<crossbeam_channel::Sender<(u64, u64)>>,
    /// The punching thread; returns the bytes it punched.
    thread: Option<std::thread::JoinHandle<u64>>,
    /// Every data blob of the input, by [`BlobLocation::index`].
    blobs: &'i [BlobLocation],
    /// Blobs a later pass still reads, by index.
    kept: Vec<bool>,
    /// Freed bytes not yet sent to be punched.
    pending: Option<(u64, u64)>,
}

/// [`Consume`] punches whole multiples of this, until a run of freed blobs ends.
const CONSUME_ALIGN: u64 = 1 << 20;

impl<'i> Consume<'i> {
    /// Punches into `file` if given, else keeps the input.
    fn new(file: Option<File>, blobs: &'i [BlobLocation]) -> Result<Self, String> {
        let mut consume = Self {
            punch: None,
            thread: None,
            blobs,
            kept: vec![false; blobs.len()],
            pending: None,
        };
        let Some(file) = file else {
            return Ok(consume);
        };
        let (punch, ranges) = crossbeam_channel::unbounded::<(u64, u64)>();
        let thread = std::thread::Builder::new()
            .name("split-consume".into())
            .spawn(move || {
                let mut released = 0u64;
                let mut failed = false;
                for (start, end) in ranges {
                    if failed {
                        continue;
                    }
                    match punch_hole(&file, start, end - start) {
                        Ok(()) => released += end - start,
                        Err(error) => {
                            tracing::warn!("split: the input's disk is not given back: {error}");
                            failed = true;
                        }
                    }
                }
                released
            })
            .map_err(|error| error.to_string())?;
        consume.punch = Some(punch);
        consume.thread = Some(thread);
        Ok(consume)
    }

    /// Starts a pass that is the last to read its blobs, but for those in
    /// `later`.
    fn keep(&mut self, later: &[&[BlobLocation]]) {
        self.kept.iter_mut().for_each(|kept| *kept = false);
        for location in later.iter().flat_map(|blobs| blobs.iter()) {
            if let Some(kept) = self.kept.get_mut(location.index) {
                *kept = true;
            }
        }
    }

    /// Frees a window the pass is done with.
    fn window(&mut self, window: &[BlobLocation]) {
        if self.punch.is_none() {
            return;
        }
        for location in window {
            let index = location.index;
            // Only a blob of this input, found where the index has it.
            if self.blobs.get(index) != Some(location) || self.kept[index] {
                continue;
            }
            let end = location.payload_offset + u64::from(location.payload_len);
            let start = match index.checked_sub(1).map(|before| &self.blobs[before]) {
                Some(before) => before.payload_offset + u64::from(before.payload_len),
                None => location.payload_offset,
            };
            match &mut self.pending {
                Some((_, pending_end)) if *pending_end == start => *pending_end = end,
                _ => {
                    self.flush();
                    self.pending = Some((start, end));
                }
            }
        }
        // Whole MiB now; the rest waits for the blobs after it.
        if let Some((start, end)) = self.pending {
            let cut = end & !(CONSUME_ALIGN - 1);
            if cut > start {
                self.send(start, cut);
                self.pending = (cut < end).then_some((cut, end));
            }
        }
    }

    /// Punches what is pending, whole or not.
    fn flush(&mut self) {
        if let Some((start, end)) = self.pending.take() {
            self.send(start, end);
        }
    }

    fn send(&self, start: u64, end: u64) {
        if let Some(punch) = &self.punch {
            let _ = punch.send((start, end));
        }
    }

    /// Punches what is pending and waits for the thread; the bytes punched.
    fn finish(mut self) -> u64 {
        self.flush();
        self.punch = None;
        self.thread
            .take()
            .map_or(0, |thread| thread.join().unwrap_or(0))
    }
}

impl Drop for Consume<'_> {
    fn drop(&mut self) {
        self.punch = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The page cache a split may count on, in bytes. The kernel keeps what was
/// used last, which over an input larger than memory is never what the next
/// pass starts with: it reads all of it again. So the splitter says what to
/// keep, the ways between the two passes over them as far as they fit, and
/// drops the rest behind it: the nodes and the shards it writes, which would
/// push the ways out.
///
/// `None` when the input and the shards fit in memory together, and on
/// systems other than Linux: the cache is left to the kernel.
fn cache_budget(input_len: u64) -> Option<u64> {
    let available = available_memory()?;
    (input_len.saturating_mul(2) > available).then(|| available.saturating_sub(CACHE_RESERVE))
}

/// The memory [`cache_budget`] leaves to the splitter's own structures and to
/// the shards on their way to the disk.
const CACHE_RESERVE: u64 = 5 << 29;

/// What the kernel could give to a program without swapping, in bytes.
fn available_memory() -> Option<u64> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let kib: u64 = std::fs::read_to_string("/proc/meminfo")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()?;
    Some(kib << 10)
}

/// Drops a stretch of a file from the page cache, but for pages not written
/// to the disk yet or still mapped.
fn drop_cache(file: &File, start: u64, len: u64) {
    #[cfg(target_os = "linux")]
    if let (Ok(start), Ok(len)) = (libc::off_t::try_from(start), libc::off_t::try_from(len)) {
        use std::os::fd::AsRawFd;
        // SAFETY: a plain system call on a descriptor this function borrows,
        // and only a hint to the kernel.
        unsafe { libc::posix_fadvise(file.as_raw_fd(), start, len, libc::POSIX_FADV_DONTNEED) };
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (file, start, len);
}

/// Has a stretch of a file written to the disk: starts that, or with `wait`
/// sees it done.
fn write_out(file: &File, start: u64, len: u64, wait: bool) {
    #[cfg(target_os = "linux")]
    if let (Ok(start), Ok(len)) = (libc::off64_t::try_from(start), libc::off64_t::try_from(len)) {
        use std::os::fd::AsRawFd;
        let flags = if wait {
            libc::SYNC_FILE_RANGE_WAIT_BEFORE
                | libc::SYNC_FILE_RANGE_WRITE
                | libc::SYNC_FILE_RANGE_WAIT_AFTER
        } else {
            libc::SYNC_FILE_RANGE_WRITE
        };
        // SAFETY: as in `drop_cache`; an error is met again by the write
        // that follows or the kernel's own writing.
        unsafe { libc::sync_file_range(file.as_raw_fd(), start, len, flags) };
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (file, start, len, wait);
}

/// Writes the shard files out behind the splitter and drops them from the
/// page cache, on a thread of its own ([`cache_budget`]).
struct WriteBehind {
    written: Option<crossbeam_channel::Sender<(usize, u64, u64)>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// How much of a shard file is written out at a time.
const WRITE_BEHIND_STEP: u64 = 4 << 20;
/// How much is on its way to the disk before the oldest is waited for.
const WRITE_BEHIND_DEPTH: u64 = 256 << 20;

impl WriteBehind {
    fn new(files: Vec<File>) -> Result<Self, String> {
        let (written, stretches) = crossbeam_channel::unbounded::<(usize, u64, u64)>();
        let thread = std::thread::Builder::new()
            .name("split-write-behind".into())
            .spawn(move || {
                let mut going = std::collections::VecDeque::new();
                let mut depth = 0u64;
                for (file, start, len) in stretches {
                    write_out(&files[file], start, len, false);
                    going.push_back((file, start, len));
                    depth += len;
                    while depth > WRITE_BEHIND_DEPTH
                        && let Some((file, start, len)) = going.pop_front()
                    {
                        write_out(&files[file], start, len, true);
                        drop_cache(&files[file], start, len);
                        depth -= len;
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(Self {
            written: Some(written),
            thread: Some(thread),
        })
    }
}

impl Drop for WriteBehind {
    fn drop(&mut self) {
        self.written = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(target_os = "linux")]
fn punch_hole(file: &File, offset: u64, len: u64) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let too_far = || std::io::Error::other("offset past i64");
    let offset = libc::off_t::try_from(offset).map_err(|_| too_far())?;
    let len = libc::off_t::try_from(len).map_err(|_| too_far())?;
    // SAFETY: a plain system call on a descriptor this function borrows.
    let result = unsafe {
        libc::fallocate(
            file.as_raw_fd(),
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            offset,
            len,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
fn punch_hole(_: &File, _: u64, _: u64) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "punching holes is only done on Linux",
    ))
}

/// The most block buffers a thread keeps: a window's.
const POOLED_BLOCKS: usize = WINDOW;

thread_local! {
    static BLOCKS: std::cell::RefCell<Vec<Vec<u8>>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A buffer to inflate blocks into, taken from this thread's pool and given
/// back to it when dropped: inflating every block into a buffer of its own,
/// zeroed first, cost a memset and fresh pages per block.
struct BlockBuffer {
    bytes: Vec<u8>,
    len: usize,
}

impl BlockBuffer {
    fn new() -> Self {
        Self {
            bytes: BLOCKS
                .with(|pool| pool.borrow_mut().pop())
                .unwrap_or_default(),
            len: 0,
        }
    }

    /// Inflates the block at `location` into the buffer; its bytes.
    fn read(
        &mut self,
        map: &[u8],
        location: &BlobLocation,
        inflater: &mut flate2::Decompress,
    ) -> Result<&[u8], String> {
        self.len = split_encode::read_block_into(map, location, inflater, &mut self.bytes)?;
        Ok(self.bytes())
    }

    fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl Drop for BlockBuffer {
    fn drop(&mut self) {
        let bytes = std::mem::take(&mut self.bytes);
        let _ = BLOCKS.try_with(|pool| {
            let mut pool = pool.borrow_mut();
            if pool.len() < POOLED_BLOCKS {
                pool.push(bytes);
            }
        });
    }
}

/// Every block of a window, inflated.
fn inflate_window(map: &[u8], window: &[BlobLocation]) -> Result<Vec<BlockBuffer>, String> {
    let mut inflater = flate2::Decompress::new(true);
    window
        .iter()
        .map(|location| {
            let mut buffer = BlockBuffer::new();
            buffer.read(map, location, &mut inflater)?;
            Ok(buffer)
        })
        .collect()
}

/// A relation's members, as `Block::normalized_relation` reads them:
/// `memids`, `types` and `roles_sid` zipped, the shortest list deciding the
/// count, a member of an unknown type dropped but its id delta counted.
fn relation_members<'s>(
    block: &'s Block<'_>,
    relation: &RelationView<'_>,
    with_roles: bool,
    members: &mut Vec<Member<'s>>,
) -> Result<(), String> {
    members.clear();
    let mut id = 0i64;
    for ((delta, member_type), role) in relation
        .memids
        .iter()
        .zip(relation.types.iter().copied())
        .zip(relation.roles_sid.iter().copied())
    {
        id += delta;
        let member_type = match member_type {
            0 => RelationMemberType::Node,
            1 => RelationMemberType::Way,
            2 => RelationMemberType::Relation,
            _ => continue,
        };
        let role = if with_roles {
            block.string(i64::from(role))?
        } else {
            ""
        };
        members.push(Member {
            member_type,
            id,
            role,
        });
    }
    Ok(())
}

/// Per shard: the frames a window wrote.
type ShardFrames = Vec<Vec<Vec<u8>>>;

/// Each shard file's write buffer. Frames are written whole, a block's
/// worth or less, so a small buffer costs no more writes.
const SECTION_BUFFER: usize = 256 << 10;

/// One file per shard, buffered.
struct Section {
    files: Vec<BufWriter<File>>,
    paths: Vec<PathBuf>,
    behind: Option<WriteBehind>,
    /// Each file's bytes given to its buffer, and to `behind`.
    sizes: Vec<(u64, u64)>,
}

impl Section {
    fn create(paths: Vec<PathBuf>, write_behind: bool) -> Result<Self, String> {
        let mut files = Vec::new();
        for path in &paths {
            let file =
                File::create(path).map_err(|error| format!("{}: {error}", path.display()))?;
            files.push(BufWriter::with_capacity(SECTION_BUFFER, file));
        }
        let behind = if write_behind {
            let files = files
                .iter()
                .map(|file| file.get_ref().try_clone())
                .collect::<Result<_, _>>()
                .map_err(|error| error.to_string())?;
            Some(WriteBehind::new(files)?)
        } else {
            None
        };
        Ok(Self {
            sizes: vec![(0, 0); files.len()],
            files,
            paths,
            behind,
        })
    }

    fn write(&mut self, frames: ShardFrames) -> Result<(), String> {
        for (shard, frames) in frames.into_iter().enumerate() {
            for frame in frames {
                self.write_frame(shard, &frame)?;
            }
            if let Some(written) = self.behind.as_ref().and_then(|b| b.written.as_ref()) {
                let (size, sent) = &mut self.sizes[shard];
                // What the buffer still holds is not in the file yet.
                let whole = (*size - self.files[shard].buffer().len() as u64) / WRITE_BEHIND_STEP
                    * WRITE_BEHIND_STEP;
                if whole > *sent {
                    let _ = written.send((shard, *sent, whole - *sent));
                    *sent = whole;
                }
            }
        }
        Ok(())
    }

    fn write_frame(&mut self, shard: usize, frame: &[u8]) -> Result<(), String> {
        self.sizes[shard].0 += frame.len() as u64;
        self.files[shard]
            .write_all(frame)
            .map_err(|error| error.to_string())
    }

    /// Flushes every file; returns their paths and sizes.
    fn finish(self) -> Result<Vec<(PathBuf, u64)>, String> {
        let mut done = Vec::new();
        for (file, path) in self.files.into_iter().zip(self.paths) {
            let file = file.into_inner().map_err(|error| error.to_string())?;
            let bytes = file.metadata().map_err(|error| error.to_string())?.len();
            done.push((path, bytes));
        }
        Ok(done)
    }
}

/// The frame of one block, as the splitter first wrote it: what
/// [`split_encode::Framer`] must match.
#[cfg(test)]
pub(super) fn frame(payload: &[u8], compression: SplitCompression) -> Result<Vec<u8>, String> {
    let raw_size = i32::try_from(payload.len()).map_err(|_| "block too large".to_string())?;
    let data = match compression {
        SplitCompression::Raw => BlobData::Raw(payload.to_vec()),
        SplitCompression::Zlib(level) => {
            let mut encoder = flate2::write::ZlibEncoder::new(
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
    Ok(frame_blob(
        crate::pbf_writer::BLOB_TYPE_DATA,
        &blob.encode_to_vec(),
    ))
}

/// Splits `input` into one file per shard in `dir`, named
/// `shard-NN.osm.pbf`.
pub fn split_pbf(
    input: &Path,
    dir: &Path,
    options: &SplitOptions,
    progress: impl FnMut(&str),
) -> Result<SplitReport, String> {
    split(input, dir, options, false, None, progress)
}

/// [`split_pbf`], giving the input's disk back as it goes: each blob's bytes
/// become a hole in `input` once the last pass that reads the blob is done
/// with it, so the shards take the room the input leaves rather than sitting
/// beside a whole copy of it. The shards are the same bytes [`split_pbf`]
/// writes.
///
/// **The input is destroyed**, also when the split fails: its length stays,
/// but past the header it reads as zeros. It must be writable. Only Linux
/// punches holes, and only on file systems that can (ext4, XFS, Btrfs,
/// tmpfs); elsewhere this is [`split_pbf`] with the input left whole.
/// [`SplitReport::input_bytes_released`] says how much was given back.
pub fn split_pbf_consuming(
    input: &Path,
    dir: &Path,
    options: &SplitOptions,
    progress: impl FnMut(&str),
) -> Result<SplitReport, String> {
    split(input, dir, options, !options.dry_run, None, progress)
}

/// [`split_pbf`] with the input's [`PreparedIndex`] at hand, so the input
/// is not read once more to index it; nor, when the index holds the
/// histogram of the layout's stride, to sample its nodes. The output is the
/// same, byte for byte.
pub fn split_pbf_with_index(
    input: &Path,
    dir: &Path,
    options: &SplitOptions,
    prepared: &PreparedIndex,
    progress: impl FnMut(&str),
) -> Result<SplitReport, String> {
    split(input, dir, options, false, Some(prepared), progress)
}

/// [`split_pbf_consuming`] with the input's [`PreparedIndex`] at hand: reads
/// the input no more than [`split_pbf_with_index`] does, and gives its disk
/// back as it goes. The output is the same, byte for byte.
///
/// **The input is destroyed**, as by [`split_pbf_consuming`], and the index
/// is of no use after it.
pub fn split_pbf_consuming_with_index(
    input: &Path,
    dir: &Path,
    options: &SplitOptions,
    prepared: &PreparedIndex,
    progress: impl FnMut(&str),
) -> Result<SplitReport, String> {
    let consume = !options.dry_run;
    split(input, dir, options, consume, Some(prepared), progress)
}

fn split(
    input: &Path,
    dir: &Path,
    options: &SplitOptions,
    consume: bool,
    prepared: Option<&PreparedIndex>,
    mut progress: impl FnMut(&str),
) -> Result<SplitReport, String> {
    let shards = options.layout.shards();
    if shards == 0 || shards > MAX_SHARDS {
        return Err(format!("{shards} shards: a split makes 1 to {MAX_SHARDS}"));
    }
    let compression = options.compression;
    let start = Instant::now();
    std::fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let file = File::open(input).map_err(|error| format!("{}: {error}", input.display()))?;
    let punch_file = if consume {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(input)
            .map_err(|error| {
                format!(
                    "{}: {error} (giving the input's disk back needs it writable)",
                    input.display()
                )
            })?;
        Some(file)
    } else {
        None
    };
    // SAFETY: read only, for the duration of this call. A consuming split
    // only punches out blobs no pass reads again.
    let map =
        unsafe { Mmap::map(&file) }.map_err(|error| format!("{}: {error}", input.display()))?;
    let stride = match &options.layout {
        SplitLayout::Given(_) => None,
        SplitLayout::Balanced { stride, .. } => Some((*stride).max(1)),
    };
    let ahead = ReadAhead::new(&file);
    let (index, summary, histogram) = match prepared {
        None => index_and_histogram(input, &map, &ahead, stride)?,
        Some(prepared) => from_prepared(input, &map, prepared, stride)?,
    };
    let balanced;
    let layout = match (&options.layout, histogram) {
        (SplitLayout::Given(layout), _) => layout,
        (SplitLayout::Balanced { shards, .. }, Some(histogram)) => {
            balanced = ShardLayout::balanced(&histogram, *shards);
            &balanced
        }
        (SplitLayout::Balanced { .. }, None) => unreachable!("a balanced split samples"),
    };
    if layout.shards() != shards {
        return Err(format!(
            "the layout has {} shards, not {shards}",
            layout.shards()
        ));
    }
    let locator = &layout.locator();
    let mut consume = Consume::new(punch_file, index.data_blobs())?;
    let input = Input {
        map: &map,
        file: &file,
        ahead: &ahead,
    };
    // Whether the page cache cannot hold the input and the shards.
    let tight = cache_budget(index.file_len()).is_some();
    let nothing = if tight { 0 } else { u64::MAX };
    let map = &map[..];
    // A file not declared sorted (openstreetmap.fr extracts) has every blob
    // looked at in the first pass; a sorted one only its node and relation
    // blobs.
    let classified = summary.method != crate::blob_index::ClassifyMethod::Assumed;
    let mut first_blobs: Vec<BlobLocation> = if classified {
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
        layout: Some(layout.clone()),
        ..SplitReport::default()
    };
    let boxes = layout.boxes();
    report.boxes = boxes
        .iter()
        .map(|b| b.map(|v| f64::from(v) * 1e-7))
        .collect();
    let first_pass = match (prepared, stride) {
        (Some(_), _) => "prepared index",
        (None, Some(_)) => "index and histogram",
        (None, None) => "index",
    };
    report
        .passes
        .push((first_pass.to_string(), start.elapsed().as_secs_f64()));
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
    let mut relation_ids: Chunked<i64> = Chunked::new();
    let mut relation_area: Chunked<bool> = Chunked::new();
    let mut area_ways: Chunked<u64> = Chunked::new();
    let mut area_nodes: Chunked<(i64, u32)> = Chunked::new();
    let mut member_ways: Chunked<i64> = Chunked::new();
    let mut node_map = NodeMapBuilder::new();
    let mut run_shard: Option<u16> = None;
    let mut lists: [Vec<BlobLocation>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    // With the nodes' cells in the index, only the relations are read, and
    // the index says what each blob holds.
    let cells = prepared.and_then(|prepared| {
        let cells = prepared.node_cells()?;
        layout
            .cuts_between_cells()
            .then_some((cells, prepared.facts()))
    });
    let read_nodes = cells.is_none();
    if let Some((cells, facts)) = cells {
        (node_map, report.nodes) = node_map_from_cells(cells, locator)?;
        for location in &first_blobs {
            let contents = facts[location.index].contents;
            let kinds = [
                contents.has_nodes,
                contents.has_ways,
                contents.has_relations,
            ];
            for (list, holds) in lists.iter_mut().zip(kinds) {
                if holds {
                    list.push(*location);
                }
            }
        }
        first_blobs = lists[2].clone();
    }
    for_windows(
        &first_blobs,
        WINDOW,
        &input,
        if read_nodes { nothing } else { u64::MAX },
        |_, window| {
            let mut out = FirstWindow::default();
            let mut inflater = flate2::Decompress::new(true);
            let mut near = NearLocator::new(locator);
            let mut buffer = BlockBuffer::new();
            let mut peeked;
            for location in window {
                // A file not declared sorted has its way blobs looked at
                // too, only to note that they hold ways.
                let bytes: &[u8] = if classified {
                    buffer.read(map, location, &mut inflater)?
                } else {
                    match split_encode::read_block_unless_only_ways(map, location, &mut inflater)? {
                        Peeked::OnlyWays => {
                            out.kinds.push([false, true, false]);
                            continue;
                        }
                        Peeked::Block(bytes) => {
                            peeked = bytes;
                            &peeked
                        }
                    }
                };
                // Way groups stay on the wire: this pass only notes them.
                let block = Block::decode_with(bytes, Decoding::Wire)?;
                let mut pairs = Vec::new();
                let mut members = Vec::new();
                let mut kinds = [false; 3];
                for group in block.each_group() {
                    let view = match group {
                        Group::View(view) => Some(view),
                        Group::Dense(_) => None,
                        Group::Ways(ways) => {
                            kinds[1] |= !ways.is_empty();
                            continue;
                        }
                    };
                    kinds[1] |= view.is_some_and(|view| !view.ways.is_empty());
                    if read_nodes {
                        for_each_node(&block, group, false, &mut pairs, |node, _, _| {
                            kinds[0] = true;
                            out.nodes += 1;
                            let shard = near.shard(node.decimicro_lat, node.decimicro_lon);
                            if out.runs.last().is_none_or(|last| last.1 != shard) {
                                out.runs.push((node.id, shard));
                            }
                            Ok(())
                        })?;
                    }
                    for relation in view.iter().flat_map(|view| view.relations.iter()) {
                        kinds[2] = true;
                        block.tag_pairs(&relation.keys, &relation.vals, &mut pairs)?;
                        let area = is_area_relation(&TagsRef::new(&pairs, Repeat::FirstWins));
                        relation_members(&block, relation, false, &mut members)?;
                        let local = out.ids.len() as u32;
                        out.ids.push(relation.id);
                        out.area.push(area);
                        for member in &members {
                            match member.member_type {
                                RelationMemberType::Way => {
                                    out.member_ways.push(member.id);
                                    if area {
                                        out.area_ways.push((member.id, local));
                                    }
                                }
                                RelationMemberType::Node if area => {
                                    out.area_nodes.push((member.id, local));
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
            for (location, kinds) in window.iter().zip(&out.kinds).filter(|_| read_nodes) {
                for kind in 0..3 {
                    if kinds[kind] {
                        lists[kind].push(*location);
                    }
                }
            }
            report.nodes += out.nodes;
            for (start, shard) in out.runs {
                if run_shard != Some(shard) {
                    node_map.push(start, shard);
                    run_shard = Some(shard);
                }
            }
            let base = relation_ids.len() as u32;
            relation_ids.extend(out.ids);
            relation_area.extend(out.area);
            for (way, relation) in out.area_ways {
                area_ways.push(MemberOf::word(way, relation + base)?);
            }
            area_nodes.extend(out.area_nodes.into_iter().map(|(n, r)| (n, r + base)));
            member_ways.extend(out.member_ways);
            Ok(())
        },
    )?;
    let [node_blobs, mut way_blobs, relation_blobs] = lists;
    if classified {
        way_blobs = index.blobs_containing(ObjectKind::Way).copied().collect();
    }
    let node_map = node_map.finish();
    let mut area_ways = area_ways.into_vec();
    area_ways.par_sort_unstable();
    let mut area_nodes = area_nodes.into_vec();
    area_nodes.sort_unstable();
    let mut member_ways = member_ways.into_vec();
    member_ways.par_sort_unstable();
    member_ways.dedup();
    let relation_ids = relation_ids.into_vec();
    let relation_area = relation_area.into_vec();
    let relation_index = RelationIndex::new(&relation_ids);
    report.relations = relation_ids.len() as u64;
    report.area_relations = relation_area.iter().filter(|a| **a).count() as u64;
    report.node_runs = node_map.runs;
    lap(&mut report, "nodes and relations: map");

    // Pass 2: ways. The shards each way touches, and so each area relation's
    // shards; and the nodes each shard needs from other shards for its ways.
    // The ways an area relation's shards must have to complete it are known
    // only once all the ways are seen, so the member ways' refs are kept in
    // a file for the needs of those.
    progress("ways: shards");
    let mut relation_masks = vec![0u64; relation_ids.len()];
    let set_table = SetTable::new();
    let empty_set = set_table.number(0)?;
    let node_map = &node_map;
    let mut need_chunks: Vec<Vec<u64>> = Vec::new();
    // Each relation member way's shards, as a set number by its place in
    // `member_ways`: written straight into place by the windows, rather
    // than gathered as words of their own (Europe: 96 MiB, not 384).
    let member_numbers: Vec<AtomicU16> = (0..member_ways.len())
        .map(|_| AtomicU16::new(empty_set))
        .collect();
    // The shards each window's ways touch, in file order.
    let mut way_sets: Vec<SetRuns> = Vec::new();
    let mut kept_refs = Spill::create(dir.join(".member-way-refs"))?;
    struct TouchedWindow {
        /// Area relations, and the shards of a member way of each.
        areas: Vec<(u32, u64)>,
        sets: SetRuns,
        needs: Vec<u64>,
        kept: KeptWays,
        ways: u64,
        crossing: u64,
    }
    let ways_kept = cache_budget(index.file_len()).map_or(u64::MAX, |budget| {
        let relations: u64 = relation_blobs
            .iter()
            .map(|b| u64::from(b.payload_len))
            .sum();
        budget.saturating_sub(relations)
    });
    for_windows(
        &way_blobs,
        WINDOW,
        &input,
        ways_kept,
        |_, window| {
            let mut out = TouchedWindow {
                areas: Vec::new(),
                sets: SetRuns::default(),
                needs: Vec::new(),
                kept: KeptWays::default(),
                ways: 0,
                crossing: 0,
            };
            let mut node_ids = Vec::new();
            let mut node_shards = Vec::new();
            let mut set_cache: HashMap<u64, u16> = HashMap::default();
            let mut inflater = flate2::Decompress::new(true);
            let (mut member_at, mut area_at) = (0usize, 0usize);
            let mut buffer = BlockBuffer::new();
            let mut refs = Vec::new();
            for location in window {
                let bytes = buffer.read(map, location, &mut inflater)?;
                let block = Block::decode_with(bytes, Decoding::Wire)?;
                let mut ways = ways_of(&block);
                let mut batch = Vec::with_capacity(LOOKUP_WAYS);
                loop {
                    batch.clear();
                    node_ids.clear();
                    for way in ways.by_ref().take(LOOKUP_WAYS) {
                        way.append_node_ids(&block, &mut node_ids)?;
                        batch.push((way, node_ids.len()));
                    }
                    if batch.is_empty() {
                        break;
                    }
                    node_map.get_many(&node_ids, &mut node_shards);
                    let mut start = 0;
                    for (way, end) in &batch {
                        let (node_ids, node_shards) =
                            (&node_ids[start..*end], &node_shards[start..*end]);
                        start = *end;
                        out.ways += 1;
                        let id = way.id();
                        let touched = node_shards
                            .iter()
                            .flatten()
                            .fold(0u64, |mask, shard| mask | bit(*shard));
                        let number = set_table.number_cached(&mut set_cache, touched)?;
                        out.sets.push(number);
                        if touched & touched.wrapping_sub(1) != 0 {
                            out.crossing += 1;
                            push_needs(
                                node_ids,
                                node_shards,
                                touched,
                                &set_table,
                                &mut set_cache,
                                &mut out.needs,
                            )?;
                        }
                        let position = seek(&member_ways, &mut member_at, id, |way| *way);
                        if member_ways.get(position) != Some(&id) {
                            continue;
                        }
                        join_set(
                            &member_numbers[position],
                            touched,
                            &set_table,
                            &mut set_cache,
                        )?;
                        let first = seek(&area_ways, &mut area_at, id, |w| MemberOf::way(*w));
                        let mut in_area = false;
                        for word in area_ways[first..]
                            .iter()
                            .take_while(|w| MemberOf::way(**w) == id)
                        {
                            in_area = true;
                            out.areas.push((MemberOf::relation(*word), touched));
                        }
                        if in_area {
                            out.kept.push(id, number, way.refs(node_ids, &mut refs));
                        }
                    }
                }
            }
            out.sets.runs.shrink_to_fit();
            Ok(out)
        },
        |out| {
            report.ways += out.ways;
            report.ways_crossing += out.crossing;
            for (relation, mask) in out.areas {
                relation_masks[relation as usize] |= mask;
            }
            way_sets.push(out.sets);
            need_chunks.push(out.needs);
            kept_refs.push(&out.kept.bytes)
        },
    )?;
    report.area_relations_crossing = relation_masks
        .iter()
        .zip(&relation_area)
        .filter(|(mask, area)| **area && mask.count_ones() > 1)
        .count() as u64;
    lap(&mut report, "ways: shards");

    // The member ways that go to more shards than they touch, to complete
    // an area relation: each a word with the shards of its area relations.
    // Their nodes are needed in all of them.
    progress("ways: relation needs");
    let kept_bytes = kept_refs.bytes();
    let touched_sets = set_table.masks();
    let completed = kept_refs.read(|kept| {
        let mut set_cache: HashMap<u64, u16> = HashMap::default();
        let (mut member_at, mut area_at) = (0usize, 0usize);
        let mut node_ids = Vec::new();
        let mut node_shards = Vec::new();
        let mut words = Vec::new();
        let mut needs = Vec::new();
        KeptWays::read(kept, |id, set, refs| {
            let touched = touched_sets[usize::from(set)];
            let first = seek(&area_ways, &mut area_at, id, |w| MemberOf::way(*w));
            let completes = area_ways[first..]
                .iter()
                .take_while(|w| MemberOf::way(**w) == id)
                .fold(0u64, |mask, word| {
                    mask | relation_masks[MemberOf::relation(*word) as usize]
                });
            if completes & !touched == 0 {
                return Ok(());
            }
            let number = set_table.number_cached(&mut set_cache, completes)?;
            words.push(IdMasks::word(id, number)?);
            let position = seek(&member_ways, &mut member_at, id, |way| *way);
            join_set(
                &member_numbers[position],
                completes,
                &set_table,
                &mut set_cache,
            )?;
            decode_refs(refs, &mut node_ids)?;
            node_map.get_many(&node_ids, &mut node_shards);
            push_needs(
                &node_ids,
                &node_shards,
                touched | completes,
                &set_table,
                &mut set_cache,
                &mut needs,
            )
        })?;
        Ok((words, needs))
    })?;
    let area_way_count = area_ways.len();
    drop(area_ways);
    let mut completed_words = Vec::new();
    for (words, needs) in completed {
        completed_words.extend(words);
        need_chunks.push(needs);
    }
    completed_words.sort_unstable();
    completed_words.dedup();
    let member_way_count = member_ways.len();
    let member_way_masks = IdMasks::in_place(member_ways, &member_numbers, &set_table)?;
    let member_numbers_bytes = (member_numbers.len() * 2) as u64;
    drop(member_numbers);
    // Area relation member nodes go to every shard of the relation.
    let mut area_node_needs = Vec::new();
    for (node, relation) in &area_nodes {
        let mask = relation_masks[*relation as usize];
        if mask != 0 {
            area_node_needs.push(IdMasks::word(*node, set_table.number(mask)?)?);
        }
    }
    need_chunks.push(area_node_needs);
    let needs = IdMasks::from_chunks(need_chunks, &set_table)?;
    let set_masks = set_table.masks();
    {
        let size = |len: usize, each: usize| (len * each) as u64;
        report.held = vec![
            ("node map".into(), node_map.bytes()),
            ("foreign node needs".into(), needs.bytes()),
            ("area relation member ways".into(), size(area_way_count, 8)),
            (
                "area relation member nodes".into(),
                size(area_nodes.len(), 16),
            ),
            ("relation member ways".into(), size(member_way_count, 8)),
            ("relation member way shards".into(), member_numbers_bytes),
            (
                "relation ids, index and shards".into(),
                size(relation_ids.len(), 8 + 1 + 8 + 16),
            ),
            (
                "way shards".into(),
                way_sets.iter().map(SetRuns::bytes).sum(),
            ),
            (
                "ways completing relations".into(),
                size(completed_words.len(), 8),
            ),
            ("area relation member way refs, on disk".into(), kept_bytes),
        ];
    }
    lap(&mut report, "ways: relation needs");

    // Pass 3: nodes again, written to their shard and the shards needing
    // them, after the shard files' headers. A dry run writes nothing.
    let mut shard_files = None;
    if !options.dry_run {
        progress("nodes: write");
        let mut files = Section::create(
            (0..shards)
                .map(|shard| dir.join(format!("shard-{shard:02}.osm.pbf")))
                .collect(),
            tight,
        )?;
        for (shard, area) in boxes.iter().enumerate() {
            let header = shard_header(index.header(), Some(*area));
            let blob = Blob {
                raw_size: None,
                data: Some(BlobData::Raw(encode_header(&header))),
            };
            files.write_frame(shard, &frame_blob(BLOB_TYPE_HEADER, &blob.encode_to_vec()))?;
        }
        let needs_ref = &needs;
        // The last pass over the node blobs.
        consume.keep(&[&way_blobs, &relation_blobs]);
        let mut consumed = node_blobs.chunks(WINDOW);
        for_windows(
            &node_blobs,
            WINDOW,
            &input,
            nothing,
            |_, window| {
                let bytes = inflate_window(map, window)?;
                // The nodes write wants no ways (an unsorted file's node blobs
                // may hold some).
                let blocks = bytes
                    .iter()
                    .map(|bytes| Block::decode_with(bytes.bytes(), Decoding::WireWithoutWays))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut framer = Framer::new(compression);
                let mut encoders: Vec<ShardEncoder<'_>> = (0..shards)
                    .map(|_| ShardEncoder::new(Kind::Nodes))
                    .collect();
                let mut own = vec![0u64; shards];
                let mut foreign = vec![0u64; shards];
                let mut at: Option<usize> = None;
                let mut pairs = Vec::new();
                let mut tags = Vec::new();
                let mut near = NearLocator::new(locator);
                for block in &blocks {
                    for group in block.each_group() {
                        for_each_node(block, group, true, &mut pairs, |node, pairs, repeat| {
                            let shard = near.shard(node.decimicro_lat, node.decimicro_lon);
                            let mut position =
                                *at.get_or_insert_with(|| needs_ref.position(node.id));
                            while position < needs_ref.len() && needs_ref.id_at(position) < node.id
                            {
                                position += 1;
                            }
                            at = Some(position);
                            let need = needs_ref.mask_from(position, node.id) & !bit(shard);
                            own[usize::from(shard)] += 1;
                            split_encode::normalize_tags(pairs, repeat, &mut tags);
                            let (id, lat, lon) = (node.id, node.decimicro_lat, node.decimicro_lon);
                            for other in each(need) {
                                foreign[other] += 1;
                                encoders[other].node(&mut framer, id, lat, lon, &tags)?;
                            }
                            encoders[usize::from(shard)].node(&mut framer, id, lat, lon, &tags)
                        })?;
                    }
                }
                let frames = encoders
                    .iter_mut()
                    .map(|encoder| encoder.finish(&mut framer))
                    .collect::<Result<ShardFrames, _>>()?;
                Ok((frames, own, foreign))
            },
            |(frames, own, foreign)| {
                files.write(frames)?;
                consume.window(consumed.next().unwrap_or_default());
                for shard in 0..shards {
                    report.shards[shard].nodes_own += own[shard];
                    report.shards[shard].nodes_foreign += foreign[shard];
                    report.node_copies_extra += foreign[shard];
                }
                Ok(())
            },
        )?;
        consume.flush();
        lap(&mut report, "nodes: write");
        shard_files = Some(files);
    }

    // Pass 4: ways again, written after the nodes.
    progress("ways: write");
    // The last pass over the way blobs.
    consume.keep(&[&relation_blobs]);
    let mut consumed = way_blobs.chunks(WINDOW);
    let (way_sets, completed_words, set_masks) = (&way_sets, &completed_words, &set_masks);
    struct WaysWindow {
        frames: ShardFrames,
        written: Vec<u64>,
        extra: u64,
        for_relations: u64,
    }
    for_windows(
        &way_blobs,
        WINDOW,
        &input,
        nothing,
        |number, window| {
            let bytes = inflate_window(map, window)?;
            let blocks = bytes
                .iter()
                .map(|bytes| Block::decode_with(bytes.bytes(), Decoding::Wire))
                .collect::<Result<Vec<_>, _>>()?;
            let mut framer = Framer::new(compression);
            let mut encoders: Vec<ShardEncoder<'_>> =
                (0..shards).map(|_| ShardEncoder::new(Kind::Ways)).collect();
            let mut out = WaysWindow {
                frames: Vec::new(),
                written: vec![0; shards],
                extra: 0,
                for_relations: 0,
            };
            let mut sets = way_sets[number].iter();
            let mut node_ids: Vec<i64> = Vec::new();
            let mut pairs = Vec::new();
            let mut tags = Vec::new();
            let mut refs = Vec::new();
            let mut completed_at = 0usize;
            for block in &blocks {
                for way in ways_of(block) {
                    let set = sets.next().ok_or("a way pass saw fewer ways")?;
                    let touched = set_masks[usize::from(set)];
                    let way_id = way.id();
                    let position = seek(completed_words, &mut completed_at, way_id, |w| {
                        IdMasks::id(*w)
                    });
                    let completes = completed_words
                        .get(position)
                        .filter(|word| IdMasks::id(**word) == way_id)
                        .map_or(0, |word| set_masks[(word & 0xFFFF) as usize]);
                    let mask = touched | completes;
                    if mask == 0 {
                        continue;
                    }
                    out.extra += u64::from(mask.count_ones() - 1);
                    out.for_relations += u64::from((completes & !touched).count_ones());
                    for shard in each(mask) {
                        out.written[shard] += 1;
                    }
                    if options.dry_run {
                        continue;
                    }
                    way.tags(block, &mut pairs)?;
                    split_encode::normalize_tags(&pairs, Repeat::FirstWins, &mut tags);
                    let refs = way.encoded_refs(block, &mut node_ids, &mut refs)?;
                    for shard in each(mask) {
                        encoders[shard].way(&mut framer, way_id, &tags, refs)?;
                    }
                }
            }
            out.frames = encoders
                .iter_mut()
                .map(|encoder| encoder.finish(&mut framer))
                .collect::<Result<_, _>>()?;
            Ok(out)
        },
        |out| {
            if let Some(files) = shard_files.as_mut() {
                files.write(out.frames)?;
            }
            consume.window(consumed.next().unwrap_or_default());
            for (shard, written) in out.written.iter().enumerate() {
                report.shards[shard].ways += written;
            }
            report.way_copies_extra += out.extra;
            report.way_copies_for_relations += out.for_relations;
            Ok(())
        },
    )?;
    consume.flush();
    lap(&mut report, "ways: write");
    let Some(mut shard_files) = shard_files else {
        report.node_copies_extra = needs.pairs();
        return Ok(report);
    };

    // Pass 5: relations again, written to the shards of their members after
    // the ways.
    progress("relations: write");
    let needs_ref = &needs;
    let member_way_masks_ref = &member_way_masks;
    let relation_area_ref = &relation_area;
    let relation_index_ref = &relation_index;
    let node_mask = |cursor: &mut MapCursor<'_>, id: i64| -> u64 {
        let own = cursor.get(id).map_or(0, bit);
        let need = needs_ref.get(id);
        own | need
    };
    // Every relation's own shards first, then propagate them to its parents.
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
        &input,
        u64::MAX,
        |_, window| {
            let mut cursor = node_map.cursor();
            let mut out: Vec<(u64, Vec<i64>)> = Vec::new();
            let mut inflater = flate2::Decompress::new(true);
            let mut buffer = BlockBuffer::new();
            for location in window {
                let bytes = buffer.read(map, location, &mut inflater)?;
                let block = Block::decode(bytes)?;
                let mut members = Vec::new();
                for group in block.groups() {
                    for relation in group.relations.iter() {
                        relation_members(&block, relation, false, &mut members)?;
                        let mut mask = 0u64;
                        let mut parents_of = Vec::new();
                        for member in &members {
                            mask |= match member.member_type {
                                RelationMemberType::Node => node_mask(&mut cursor, member.id),
                                RelationMemberType::Way => member_way_masks_ref.get(member.id),
                                RelationMemberType::Relation => {
                                    parents_of.push(member.id);
                                    0
                                }
                            };
                        }
                        out.push((mask, parents_of));
                    }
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
                    if let Some(child) = relation_index_ref.get(member) {
                        children.push((index as u32, child));
                    }
                }
            }
            Ok(())
        },
    )?;
    propagate_relation_masks(&mut masks, &mut children);
    drop(children);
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
    // The last pass over any blob.
    consume.keep(&[]);
    let mut consumed = relation_blobs.chunks(RELATION_WINDOW);
    struct RelationsWindow {
        frames: ShardFrames,
        global: Vec<Vec<u8>>,
        written: Vec<u64>,
        extra: u64,
    }
    for_windows(
        &relation_blobs,
        RELATION_WINDOW,
        &input,
        u64::MAX,
        |number, window| {
            let mut next = window_firsts_ref[number];
            let bytes = inflate_window(map, window)?;
            let blocks = bytes
                .iter()
                .map(|bytes| Block::decode(bytes.bytes()))
                .collect::<Result<Vec<_>, _>>()?;
            let mut framer = Framer::new(compression);
            let mut encoders: Vec<ShardEncoder<'_>> = (0..shards)
                .map(|_| ShardEncoder::new(Kind::Relations))
                .collect();
            let mut all = ShardEncoder::new(Kind::Relations);
            let mut out = RelationsWindow {
                frames: Vec::new(),
                global: Vec::new(),
                written: vec![0u64; shards],
                extra: 0,
            };
            let mut pairs = Vec::new();
            let mut tags = Vec::new();
            let mut members = Vec::new();
            let (mut memids, mut types) = (Vec::new(), Vec::new());
            for block in &blocks {
                for group in block.groups() {
                    for relation in group.relations.iter() {
                        let mask = masks_ref[next];
                        next += 1;
                        out.extra += u64::from(mask.count_ones().saturating_sub(1));
                        if mask == 0 && !want_global {
                            continue;
                        }
                        relation_members(block, relation, true, &mut members)?;
                        block.tag_pairs(&relation.keys, &relation.vals, &mut pairs)?;
                        split_encode::normalize_tags(&pairs, Repeat::FirstWins, &mut tags);
                        for shard in each(mask) {
                            out.written[shard] += 1;
                            encoders[shard].relation(
                                &mut framer,
                                relation.id,
                                &tags,
                                &members,
                                &mut memids,
                                &mut types,
                            )?;
                        }
                        if want_global {
                            all.relation(
                                &mut framer,
                                relation.id,
                                &tags,
                                &members,
                                &mut memids,
                                &mut types,
                            )?;
                        }
                    }
                }
            }
            out.frames = encoders
                .iter_mut()
                .map(|encoder| encoder.finish(&mut framer))
                .collect::<Result<_, _>>()?;
            out.global = all.finish(&mut framer)?;
            Ok(out)
        },
        |out| {
            shard_files.write(out.frames)?;
            consume.window(consumed.next().unwrap_or_default());
            if let Some(file) = global.as_mut() {
                for frame in out.global {
                    file.write_all(&frame).map_err(|error| error.to_string())?;
                }
            }
            for (shard, written) in out.written.iter().enumerate() {
                report.shards[shard].relations += written;
            }
            report.relation_copies_extra += out.extra;
            Ok(())
        },
    )?;
    if let Some(mut file) = global.take() {
        file.flush().map_err(|error| error.to_string())?;
    }
    report.input_bytes_released = consume.finish();
    for (shard, (path, bytes)) in shard_files.finish()?.into_iter().enumerate() {
        report.shards[shard].bytes = bytes;
        report.output_bytes += bytes;
        report.paths.push(path);
    }
    lap(&mut report, "relations: write");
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
/// node blob, for [`ShardLayout::balanced`]. [`split_pbf`] with
/// [`SplitLayout::Balanced`] takes the same histogram while it indexes the
/// file, without a pass of its own.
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
    let counts: Vec<Cells> = blobs
        .par_iter()
        .map(|location| blob_cells(map, location))
        .collect::<Result<_, _>>()?;
    Ok(histogram_of(counts))
}

/// One blob's node count per histogram cell.
pub(crate) type Cells = HashMap<(i32, i32), u64>;

fn blob_cells(map: &[u8], location: &BlobLocation) -> Result<Cells, String> {
    let mut buffer = BlockBuffer::new();
    let bytes = buffer.read(map, location, &mut flate2::Decompress::new(true))?;
    let block = Block::decode_with(bytes, Decoding::WireWithoutWays)?;
    block_cells(&block)
}

/// A block's node count per histogram cell.
pub(crate) fn block_cells(block: &Block<'_>) -> Result<Cells, String> {
    let mut cells = HashMap::default();
    let mut pairs = Vec::new();
    for group in block.each_group() {
        for_each_node(block, group, false, &mut pairs, |node, _, _| {
            let cell = (
                (i64::from(node.decimicro_lat).div_euclid(CELL)) as i32,
                (i64::from(node.decimicro_lon).div_euclid(CELL)) as i32,
            );
            *cells.entry(cell).or_insert(0) += 1;
            Ok(())
        })?;
    }
    Ok(cells)
}

/// The blobs' cells added up in blob order, as cell centres and counts.
pub(crate) fn histogram_of(counts: impl IntoIterator<Item = Cells>) -> Vec<(i32, i32, u64)> {
    let mut total: Cells = HashMap::default();
    for cells in counts {
        for (cell, count) in cells {
            *total.entry(cell).or_insert(0) += count;
        }
    }
    total
        .into_iter()
        .map(|((lat, lon), count)| {
            let centre = |c: i32| (i64::from(c) * CELL + CELL / 2) as i32;
            (centre(lat), centre(lon), count)
        })
        .collect()
}

/// Reads the mapped input front to back for the index scan, having the
/// pages read a stretch ahead ([`ReadAhead`]) and unmapping them behind.
///
/// The scan hops from blob header to blob header, which defeats the
/// kernel's own readahead on a cold file (Poland: 36 s instead of 2 s).
/// Asking for the whole file at once instead reads all of it before the
/// scan starts, and in a file larger than memory the first pages are gone
/// again by the time the scan gets to them.
struct Sweep<'m> {
    map: &'m Mmap,
    ahead: &'m ReadAhead,
    position: u64,
    advised: usize,
    released: usize,
}

/// How far ahead of the scan [`Sweep`] asks for pages, and in what steps.
const SWEEP_AHEAD: usize = 256 << 20;
const SWEEP_STEP: usize = 32 << 20;

impl<'m> Sweep<'m> {
    fn new(map: &'m Mmap, ahead: &'m ReadAhead) -> Self {
        let mut sweep = Self {
            map,
            ahead,
            position: 0,
            advised: 0,
            released: 0,
        };
        sweep.moved();
        sweep
    }

    fn moved(&mut self) {
        let len = self.map.len();
        let at = usize::try_from(self.position).unwrap_or(usize::MAX);
        if at >= len {
            // The scan measures the file first.
            return;
        }
        if at < self.released {
            // Back to an earlier place: follow on from there.
            (self.released, self.advised) = (at, at);
        }
        while self.advised < len && at + SWEEP_AHEAD > self.advised {
            let end = (self.advised + SWEEP_STEP).min(len);
            if self
                .ahead
                .ask(self.advised as u64, end as u64, false)
                .is_none()
            {
                break;
            }
            self.advised = end;
        }
        #[cfg(unix)]
        {
            if at > self.released + 2 * SWEEP_STEP {
                let end = at - SWEEP_STEP;
                // SAFETY: as in `Release::flush`.
                let _ = unsafe {
                    self.map.unchecked_advise_range(
                        memmap2::UncheckedAdvice::DontNeed,
                        self.released,
                        end - self.released,
                    )
                };
                self.released = end;
            }
        }
    }
}

impl std::io::Read for Sweep<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let len = self.map.len();
        let at = usize::try_from(self.position)
            .unwrap_or(usize::MAX)
            .min(len);
        let count = buf.len().min(len - at);
        buf[..count].copy_from_slice(&self.map[at..at + count]);
        self.position += count as u64;
        self.moved();
        Ok(count)
    }
}

impl std::io::Seek for Sweep<'_> {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        let (base, offset) = match to {
            std::io::SeekFrom::Start(at) => (at, 0),
            std::io::SeekFrom::End(offset) => (self.map.len() as u64, offset),
            std::io::SeekFrom::Current(offset) => (self.position, offset),
        };
        self.position = base.checked_add_signed(offset).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek before the start")
        })?;
        self.moved();
        Ok(self.position)
    }
}

/// The index, its classification and, when asked for, the histogram.
type Indexed = (
    PbfBlobIndex,
    crate::blob_index::ClassifySummary,
    Option<Vec<(i32, i32, u64)>>,
);

/// The index, classification and, with `stride`, histogram from `prepared`;
/// the histogram is sampled from the input only when `prepared` has none of
/// that stride.
fn from_prepared(
    input: &Path,
    map: &Mmap,
    prepared: &PreparedIndex,
    stride: Option<usize>,
) -> Result<Indexed, String> {
    let index = prepared.index().clone();
    if index.file_len() != map.len() as u64 {
        return Err(format!("{}: not the file indexed", input.display()));
    }
    let histogram = match (stride, prepared.histogram()) {
        (None, _) => None,
        (Some(stride), Some(histogram)) if histogram.stride == stride => {
            Some(histogram.cells.clone())
        }
        (Some(stride), _) => {
            let mapped: &[u8] = &map[..];
            let sampled: Vec<&BlobLocation> = index
                .blobs_containing(ObjectKind::Node)
                .step_by(stride)
                .collect();
            let counts = sampled
                .into_par_iter()
                .map(|location| blob_cells(mapped, location))
                .collect::<Result<Vec<_>, _>>()?;
            Some(histogram_of(counts))
        }
    };
    Ok((index, prepared.summary(), histogram))
}

/// Indexes and classifies the input in one read of it, front to back, and
/// with `stride`, takes [`node_histogram`]'s histogram on the way: every
/// `stride`th blob is handed to the rayon threads as the scan passes it,
/// while its pages are fresh. The blobs [`node_histogram`] reads are the
/// `stride`th node blobs, known only after the classification; they are
/// among those taken (the node blobs lead a sorted file, and an unsorted
/// one counts every blob as a node blob), and only theirs are added up.
fn index_and_histogram(
    input: &Path,
    map: &Mmap,
    ahead: &ReadAhead,
    stride: Option<usize>,
) -> Result<Indexed, String> {
    let threads = rayon::current_num_threads();
    let mapped: &[u8] = &map[..];
    let taken: Mutex<Vec<(usize, Result<Cells, String>)>> = Mutex::new(Vec::new());
    let (send, receive) = crossbeam_channel::bounded::<BlobLocation>(4 * threads);
    let scanned = std::thread::scope(|scope| {
        if stride.is_some() {
            let taken = &taken;
            scope.spawn(move || {
                rayon::scope(|workers| {
                    for _ in 0..threads {
                        let receive = receive.clone();
                        workers.spawn(move |_| {
                            for location in receive {
                                let cells = blob_cells(mapped, &location);
                                taken
                                    .lock()
                                    .expect("histogram cells")
                                    .push((location.index, cells));
                            }
                        });
                    }
                });
            });
        } else {
            drop(receive);
        }
        let mut sweep = Sweep::new(map, ahead);
        let scanned = PbfBlobIndex::scan_reader_with(&mut sweep, |location| {
            if stride.is_some_and(|stride| location.index % stride == 0) {
                let _ = send.send(*location);
            }
        });
        drop(send);
        scanned
    });
    let mut index = scanned.map_err(|error| format!("{}: {error}", input.display()))?;
    let summary = index.classify(input).map_err(|error| error.to_string())?;
    let Some(stride) = stride else {
        return Ok((index, summary, None));
    };
    let mut taken: HashMap<usize, Result<Cells, String>> = taken
        .into_inner()
        .expect("histogram cells")
        .into_iter()
        .collect();
    let mut counts = Vec::new();
    for location in index.blobs_containing(ObjectKind::Node).step_by(stride) {
        counts.push(match taken.remove(&location.index) {
            Some(cells) => cells?,
            None => blob_cells(mapped, location)?,
        });
    }
    Ok((index, summary, Some(histogram_of(counts))))
}

/// Propagate member shard masks to their parents until no mask grows.
fn propagate_relation_masks(masks: &mut [u64], edges: &mut [(u32, u32)]) {
    // Keep the compact edge storage, indexed by child so a changed mask
    // only revisits its own parents. A relation can gain at most 64 bits.
    edges.sort_unstable_by_key(|&(_, child)| child);
    let mut pending = vec![false; masks.len()];
    let mut work = Vec::new();
    for &(_, child) in edges.iter() {
        let i = child as usize;
        if masks[i] != 0 && !pending[i] {
            pending[i] = true;
            work.push(child);
        }
    }
    while let Some(child) = work.pop() {
        pending[child as usize] = false;
        let mask = masks[child as usize];
        let first = edges.partition_point(|&(_, c)| c < child);
        for &(parent, c) in &edges[first..] {
            if c != child {
                break;
            }
            let i = parent as usize;
            if mask & !masks[i] != 0 {
                masks[i] |= mask;
                if !pending[i] {
                    pending[i] = true;
                    work.push(parent);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_and_cyclic_relations_reach_the_same_shard_in_both_input_orders() {
        use crate::test_pbf::{
            TestNode, TestRelation, TestRelationMember, node_block, pbf_file, relation_block,
        };
        use osmpbfreader::osmformat::relation::MemberType;

        let node = node_block(&[TestNode {
            id: 1,
            lat: 50.0,
            lng: 19.0,
            tags: &[],
        }]);
        let members: Vec<Vec<_>> = (1..=8)
            .map(|id| {
                let child = match id {
                    6 => 1,
                    8 => 7,
                    _ => id + 1,
                };
                let mut members = vec![TestRelationMember {
                    member_type: MemberType::RELATION,
                    member_id: child,
                    role: "",
                }];
                if id == 6 {
                    members.push(TestRelationMember {
                        member_type: MemberType::NODE,
                        member_id: 1,
                        role: "",
                    });
                }
                members
            })
            .collect();
        let temp = tempfile::tempdir().unwrap();
        let options = SplitOptions {
            layout: SplitLayout::Given(ShardLayout::Grid {
                xs: vec![],
                ys: vec![],
            }),
            compression: SplitCompression::Zlib(1),
            relations_file: true,
            dry_run: false,
        };
        for reversed in [false, true] {
            let mut relations: Vec<_> = members
                .iter()
                .enumerate()
                .map(|(i, members)| TestRelation {
                    id: i as i64 + 1,
                    members,
                    tags: &[],
                })
                .collect();
            if reversed {
                relations.reverse();
            }
            let bytes = pbf_file(false, &[node.clone(), relation_block(&relations)]);
            let input = temp.path().join(format!("{reversed}.osm.pbf"));
            std::fs::write(&input, &bytes).unwrap();
            let index = PreparedIndex::build_file(&input, None).unwrap();
            let indexed = split_pbf_with_index(
                &input,
                &temp.path().join(format!("{reversed}-indexed")),
                &options,
                &index,
                |_| {},
            )
            .unwrap();
            assert_eq!(indexed.shards[0].relations, 6, "reversed={reversed}");
            assert_eq!(std::fs::read(&input).unwrap(), bytes);
            let consumed = split_pbf_consuming(
                &input,
                &temp.path().join(format!("{reversed}-consumed")),
                &options,
                |_| {},
            )
            .unwrap();
            assert_eq!(consumed.shards[0].relations, 6, "reversed={reversed}");
        }
    }

    /// A file of many blocks over 50.0..50.4 N, 19.0..19.4 E: 80 node
    /// blocks, 12 way blocks and 2 relation blocks (multipolygons over ways,
    /// and relations of them), sorted, or with the types interleaved.
    fn many_blocks(sorted: bool) -> Vec<u8> {
        use crate::test_pbf::{
            TestNode, TestRelation, TestRelationMember, TestWay, node_block, pbf_file,
            relation_block, way_block,
        };
        use osmpbfreader::osmformat::relation::MemberType;
        const PER_BLOCK: i64 = 2_000;
        const NODES: i64 = 80 * PER_BLOCK;
        let names: Vec<String> = (0..NODES).map(|id| format!("node {id}")).collect();
        let tags: Vec<[(&str, &str); 2]> = names
            .iter()
            .map(|name| [("name", name.as_str()), ("amenity", "bench")])
            .collect();
        let nodes: Vec<Vec<u8>> = (0..NODES / PER_BLOCK)
            .map(|block| {
                let nodes: Vec<TestNode<'_>> = (block * PER_BLOCK..(block + 1) * PER_BLOCK)
                    .map(|i| TestNode {
                        id: i + 1,
                        lat: 50.0 + (i % 200) as f64 * 0.002,
                        lng: 19.0 + (i / 200 % 200) as f64 * 0.002,
                        tags: &tags[i as usize][..if i % 3 == 0 { 2 } else { 1 }],
                    })
                    .collect();
                node_block(&nodes)
            })
            .collect();
        let refs: Vec<Vec<i64>> = (0..12 * 300)
            .map(|way| {
                let first = (way * 17) % (NODES - 600) + 1;
                (0..6).map(|step| first + step * 100).collect()
            })
            .collect();
        let ways: Vec<Vec<u8>> = refs
            .chunks(300)
            .enumerate()
            .map(|(block, chunk)| {
                let ways: Vec<TestWay<'_>> = chunk
                    .iter()
                    .enumerate()
                    .map(|(i, node_ids)| TestWay {
                        id: (block * 300 + i) as i64 + 1_000,
                        node_ids,
                        tags: &[("highway", "path")],
                    })
                    .collect();
                way_block(&ways)
            })
            .collect();
        let member = |member_type, member_id, role| TestRelationMember {
            member_type,
            member_id,
            role,
        };
        let polygons: Vec<[TestRelationMember<'_>; 2]> = (0..100)
            .map(|i| {
                [
                    member(MemberType::WAY, 1_000 + i * 35, "outer"),
                    member(MemberType::WAY, 1_001 + i * 35, "inner"),
                ]
            })
            .collect();
        let parents: Vec<[TestRelationMember<'_>; 2]> = (0..50)
            .map(|i| {
                [
                    member(MemberType::RELATION, 10_000 + i * 2, "part"),
                    member(MemberType::NODE, 1 + i * 997, "label"),
                ]
            })
            .collect();
        let relations = [
            relation_block(
                &polygons
                    .iter()
                    .enumerate()
                    .map(|(i, members)| TestRelation {
                        id: 10_000 + i as i64,
                        members,
                        tags: &[("type", "multipolygon"), ("landuse", "grass")],
                    })
                    .collect::<Vec<_>>(),
            ),
            relation_block(
                &parents
                    .iter()
                    .enumerate()
                    .map(|(i, members)| TestRelation {
                        id: 20_000 + i as i64,
                        members,
                        tags: &[("type", "site")],
                    })
                    .collect::<Vec<_>>(),
            ),
        ];
        let blocks: Vec<Vec<u8>> = if sorted {
            nodes.into_iter().chain(ways).chain(relations).collect()
        } else {
            let (mut nodes, mut ways) = (nodes.into_iter(), ways.into_iter());
            let mut relations = relations.into_iter();
            let mut blocks = Vec::new();
            blocks.extend(nodes.by_ref().take(50));
            blocks.extend(ways.by_ref().take(5));
            blocks.extend(relations.next());
            blocks.extend(nodes);
            blocks.extend(ways);
            blocks.extend(relations);
            blocks
        };
        pbf_file(sorted, &blocks)
    }

    #[test]
    fn a_consuming_split_writes_the_same_shards_and_empties_the_input() {
        for sorted in [true, false] {
            let bytes = many_blocks(sorted);
            assert!(
                bytes.len() > 3 * CONSUME_ALIGN as usize,
                "{} bytes",
                bytes.len()
            );
            let dir = tempfile::tempdir().unwrap();
            let input = dir.path().join("in.osm.pbf");
            std::fs::write(&input, &bytes).unwrap();
            let first = PbfBlobIndex::scan(&input).unwrap().data_blobs()[0].payload_offset as usize;
            let options = SplitOptions {
                layout: SplitLayout::Given(ShardLayout::Grid {
                    xs: vec![191_000_000, 193_000_000],
                    ys: vec![502_000_000],
                }),
                compression: SplitCompression::Zlib(1),
                relations_file: true,
                dry_run: false,
            };
            let plain = split_pbf(&input, &dir.path().join("plain"), &options, |_| {}).unwrap();
            assert_eq!(plain.input_bytes_released, 0);
            assert_eq!(
                std::fs::read(&input).unwrap(),
                bytes,
                "split_pbf leaves the input"
            );
            let mut names: Vec<String> = (0..6).map(|s| format!("shard-{s:02}.osm.pbf")).collect();
            names.push("relations.osm.pbf".into());
            for indexed in [false, true] {
                std::fs::write(&input, &bytes).unwrap();
                let out = dir.path().join(format!("consumed-{indexed}"));
                let consumed = if indexed {
                    let prepared = PreparedIndex::build_file(&input, None).unwrap();
                    split_pbf_consuming_with_index(&input, &out, &options, &prepared, |_| {})
                } else {
                    split_pbf_consuming(&input, &out, &options, |_| {})
                }
                .unwrap();
                let case = format!("sorted {sorted}, indexed {indexed}");
                for name in &names {
                    let want = std::fs::read(dir.path().join("plain").join(name)).unwrap();
                    let got = std::fs::read(out.join(name)).unwrap();
                    assert!(want.len() > 100, "{name} holds data");
                    assert!(want == got, "{case}: {name} differs");
                }
                let after = std::fs::read(&input).unwrap();
                assert_eq!(after.len(), bytes.len(), "the input keeps its length");
                assert_eq!(after[..first], bytes[..first], "the header stays");
                // A file system that cannot punch holes leaves the input whole.
                if cfg!(target_os = "linux") && consumed.input_bytes_released > 0 {
                    assert_eq!(consumed.input_bytes_released, (bytes.len() - first) as u64);
                    assert!(after[first..].iter().all(|byte| *byte == 0), "{case}");
                } else {
                    assert_eq!(after, bytes);
                }
            }
        }
    }

    /// A consuming split that failed part way leaves holes between ends that
    /// may still match the index's fingerprint: splitting the rest again
    /// with that index must fail, not leave the holes' objects out.
    #[test]
    fn an_index_does_not_hide_the_holes_of_a_failed_consuming_split() {
        for sorted in [true, false] {
            let mut bytes = many_blocks(sorted);
            let dir = tempfile::tempdir().unwrap();
            let input = dir.path().join("in.osm.pbf");
            std::fs::write(&input, &bytes).unwrap();
            let prepared = PreparedIndex::build_file(&input, None).unwrap();
            let path = PreparedIndex::default_path(&input);
            prepared.write(&path).unwrap();
            let middle = bytes.len() / 2;
            let blobs = prepared.index().data_blobs();
            let hole = blobs[blobs.partition_point(|blob| blob.payload_offset < middle as u64)];
            let start = hole.payload_offset as usize;
            bytes[start..start + hole.payload_len as usize].fill(0);
            std::fs::write(&input, &bytes).unwrap();
            let prepared = PreparedIndex::read(&path, &input).unwrap();
            let options = SplitOptions {
                layout: SplitLayout::Given(ShardLayout::Grid {
                    xs: vec![192_000_000],
                    ys: vec![],
                }),
                compression: SplitCompression::Zlib(1),
                relations_file: true,
                dry_run: false,
            };
            let out = dir.path().join("out");
            let split = split_pbf_consuming_with_index(&input, &out, &options, &prepared, |_| {});
            assert!(split.is_err(), "sorted {sorted}");
        }
    }

    /// The pages of the input a pass has read are not left mapped, what a
    /// neighbouring window's faults mapped of a finished one included.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pass_leaves_none_of_the_input_mapped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.osm.pbf");
        std::fs::write(&path, many_blocks(true)).unwrap();
        let index = PbfBlobIndex::scan(&path).unwrap();
        let file = File::open(&path).unwrap();
        // SAFETY: read only, and the file is left alone while mapped.
        let map = unsafe { Mmap::map(&file) }.unwrap();
        let ahead = ReadAhead::new(&file);
        let input = Input {
            map: &map,
            file: &file,
            ahead: &ahead,
        };
        let mapped_kib = || -> u64 {
            let range = format!("{:x}-", map.as_ptr() as usize);
            std::fs::read_to_string("/proc/self/smaps")
                .unwrap()
                .lines()
                .skip_while(|line| !line.starts_with(&range))
                .find_map(|line| line.strip_prefix("Rss:"))
                .and_then(|rest| rest.trim().trim_end_matches("kB").trim().parse().ok())
                .unwrap()
        };
        let mut sum = 0u64;
        let mut most = 0u64;
        for_windows(
            index.data_blobs(),
            2,
            &input,
            u64::MAX,
            |_, window| {
                let (start, len) = Input::span(window).unwrap();
                Ok(map[start..start + len].iter().map(|b| u64::from(*b)).sum())
            },
            |part: u64| {
                sum += part;
                most = most.max(mapped_kib());
                Ok(())
            },
        )
        .unwrap();
        assert!(sum > 0 && most > 0, "the pass read the mapping");
        assert_eq!(mapped_kib(), 0);
    }

    #[test]
    fn an_id_is_found_where_a_search_of_all_the_ids_finds_it() {
        let lists: [Vec<i64>; 6] = [
            vec![],
            vec![7],
            vec![-9, -8, 0, 1, 2, 3],
            (0..500).collect(),
            (0..500).map(|i| i * i * i).collect(),
            (0..40).chain(1_000_000..1_000_040).collect(),
        ];
        for list in lists {
            let words = list.iter().map(|id| IdMasks::word(*id, 0).unwrap());
            let ids = IdMasks::new(words.collect(), vec![1]);
            let near = list.iter().flat_map(|id| [id - 1, *id, id + 1]);
            for id in near.chain([-ID_BIAS, i64::from(i32::MIN), 0, ID_BIAS - 1]) {
                assert_eq!(
                    ids.position(id),
                    list.partition_point(|item| *item < id),
                    "{id} in {list:?}"
                );
                assert_eq!(ids.get(id) == 1, list.contains(&id));
            }
        }
    }

    #[test]
    fn seek_matches_partition_point() {
        let list: Vec<i64> = vec![-5, 1, 1, 2, 9, 9, 9, 40, 41, 1_000, 1_001, 5_000];
        let mut state = 11u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..50 {
            let mut at = 0usize;
            let mut id = -10i64;
            for _ in 0..200 {
                // Mostly forward, sometimes back, sometimes far.
                id += match next() % 10 {
                    0 => -((next() % 50) as i64),
                    1 => (next() % 3_000) as i64,
                    _ => (next() % 4) as i64,
                };
                let want = list.partition_point(|item| *item < id);
                assert_eq!(seek(&list, &mut at, id, |item| *item), want, "id {id}");
            }
        }
        let mut at = 0;
        assert_eq!(seek(&[] as &[i64], &mut at, 3, |item| *item), 0);
    }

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
        for id in &ids {
            assert_eq!(cursor.get(*id), plain(*id), "id {id}");
        }
        // Many at once, in any number, as one at a time.
        let mut many = Vec::new();
        for count in [0, 1, 2, 23, 24, 25, 47, 48, 49, ids.len()] {
            map.get_many(&ids[..count], &mut many);
            assert!(
                many.iter()
                    .copied()
                    .eq(ids[..count].iter().map(|id| plain(*id)))
            );
        }
    }

    #[test]
    fn the_flat_locator_matches_the_layout() {
        let mut state = 7u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let histogram: Vec<(i32, i32, u64)> = (0..2_000)
            .map(|_| {
                let (lat, lon, count) = (next() % 40, next() % 60, next() % 1_000);
                let centre = |cell: u64| (cell as i64 * CELL + CELL / 2) as i32;
                (centre(lat) + 470_000_000, centre(lon) + 50_000_000, count)
            })
            .collect();
        for shards in [1, 2, 3, 16, 64] {
            let layout = ShardLayout::balanced(&histogram, shards);
            let locator = layout.locator();
            let mut cursor = NearLocator::new(&locator);
            for _ in 0..20_000 {
                let lat = (next() % 1_800_000_000) as i32 - 900_000_000;
                let lon = (next() % 3_600_000_000) as i64 - 1_800_000_000;
                let lon = lon as i32;
                assert_eq!(locator.shard(lat, lon), layout.shard(lat, lon));
                assert_eq!(cursor.shard(lat, lon), layout.shard(lat, lon));
                // On a cut, and a step either side of one, after a location
                // nearby: the cursor's remembered area must end there.
                let near = 470_000_000 + (next() % 40) as i32 * CELL as i32;
                assert_eq!(locator.shard(near, near), layout.shard(near, near));
                for (lat, lon) in [
                    (near + 1, near + 1),
                    (near, near),
                    (near - 1, near),
                    (near, near - 1),
                    (near - 1, near - 1),
                    (i32::MIN, near),
                    (near, i32::MAX),
                ] {
                    assert_eq!(cursor.shard(lat, lon), layout.shard(lat, lon));
                }
            }
        }
    }

    #[test]
    fn member_words_keep_the_pairs_and_their_order() {
        let pairs = [
            (-(1i64 << 37), 0u32),
            (-1, 5),
            (0, 0),
            (0, (1 << 26) - 1),
            (7, 3),
            (7, 4),
            ((1 << 37) - 1, 1),
        ];
        let words: Vec<u64> = pairs
            .iter()
            .map(|(way, relation)| MemberOf::word(*way, *relation).unwrap())
            .collect();
        assert!(words.windows(2).all(|pair| pair[0] < pair[1]));
        for ((way, relation), word) in pairs.iter().zip(&words) {
            assert_eq!(
                (MemberOf::way(*word), MemberOf::relation(*word)),
                (*way, *relation)
            );
        }
        assert!(MemberOf::word(1 << 37, 0).is_err());
        assert!(MemberOf::word(1, 1 << 26).is_err());
    }

    #[test]
    fn node_map_edge_cases_match_a_plain_search() {
        let cases: Vec<Vec<i64>> = vec![
            vec![],
            vec![0],
            vec![5],
            vec![4_096, 8_191, 8_192],
            // Long buckets, searched rather than scanned.
            (0..300).map(|i| 4_096 * 3 + i * 13).collect(),
            // Negative ids and unsorted starts keep the plain search.
            vec![-50, -3, 10, 70_000],
            vec![10, 5, 7_000],
            // Out of order after runs in several buckets, one at a bucket's
            // first id: the runs read back as they came.
            vec![0, 4_096, 4_100, 9_000, 20, 30_000],
            // Runs on and either side of every bucket edge.
            (1..40)
                .flat_map(|i| [i * 1_024 - 1, i * 1_024, i * 1_024 + 1])
                .collect(),
        ];
        for starts in cases {
            // The highest shard too.
            let shards: Vec<u16> = (0..starts.len())
                .map(|i| if i % 3 == 0 { 63 } else { (i % 5) as u16 })
                .collect();
            let map = NodeMap::new(starts.clone(), shards.clone());
            let plain = |id: i64| {
                let index = starts.partition_point(|start| *start <= id);
                (index > 0).then(|| shards[index - 1])
            };
            let ids: Vec<i64> = (-100..20_000)
                .chain([1 << 40, i64::MAX, i64::MIN])
                .collect();
            let mut many = Vec::new();
            map.get_many(&ids, &mut many);
            for (id, looked_up) in ids.into_iter().zip(many) {
                assert_eq!(map.get(id), plain(id), "{starts:?} id {id}");
                assert_eq!(looked_up, plain(id), "{starts:?} id {id}, of many");
            }
        }
    }

    /// An index with node cells gives the shards that reading the nodes does,
    /// whether the cuts run between the cells or, the cells being of no use
    /// then, through them.
    #[test]
    fn node_cells_give_the_same_shards() {
        let grid = |xs: Vec<i32>, ys: Vec<i32>| SplitLayout::Given(ShardLayout::Grid { xs, ys });
        let layouts = [
            (
                true,
                SplitLayout::Balanced {
                    shards: 8,
                    stride: 1,
                },
            ),
            (
                true,
                grid(vec![191_000_000, 193_000_000], vec![502_000_000]),
            ),
            (false, grid(vec![191_000_001], vec![502_345_678])),
        ];
        for sorted in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let input = dir.path().join("in.osm.pbf");
            std::fs::write(&input, many_blocks(sorted)).unwrap();
            let path = PreparedIndex::default_path(&input);
            let bytes = std::fs::read(&input).unwrap();
            PreparedIndex::build_to(&bytes[..], None, Some(1), &path).unwrap();
            let prepared = PreparedIndex::read(&path, &input).unwrap();
            assert!(prepared.node_cells().is_some());
            for (number, (between, layout)) in layouts.iter().enumerate() {
                if let SplitLayout::Given(layout) = layout {
                    assert_eq!(layout.cuts_between_cells(), *between);
                }
                let options = SplitOptions {
                    layout: layout.clone(),
                    compression: SplitCompression::Zlib(1),
                    relations_file: true,
                    dry_run: false,
                };
                let plain = dir.path().join(format!("{number}-plain"));
                let with = dir.path().join(format!("{number}-cells"));
                let want = split_pbf(&input, &plain, &options, |_| {}).unwrap();
                let got = split_pbf_with_index(&input, &with, &options, &prepared, |_| {}).unwrap();
                assert_eq!((want.nodes, want.node_runs), (got.nodes, got.node_runs));
                let mut names: Vec<_> = std::fs::read_dir(&plain)
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect();
                names.sort();
                assert_eq!(names.len(), layout.shards() + 1, "nothing else is left");
                for name in names {
                    assert!(
                        std::fs::read(plain.join(&name)).unwrap()
                            == std::fs::read(with.join(&name)).unwrap(),
                        "sorted {sorted}, layout {number}: {name:?} differs"
                    );
                }
            }
        }
    }

    #[test]
    fn a_split_with_a_prepared_index_writes_the_same_shards() {
        use crate::test_pbf;
        let fixture = test_pbf::sorted_fixture();
        let mut unsorted = test_pbf::frame(
            "OSMHeader",
            &test_pbf::header_payload(&[], &["OsmSchema-V0.6", "DenseNodes"]),
        );
        unsorted.extend_from_slice(&fixture[test_pbf::header_frame_len(&fixture)..]);
        let files = |dir: &Path| -> Vec<(String, Vec<u8>)> {
            let mut files: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| {
                    let path = entry.unwrap().path();
                    let name = path.file_name().unwrap().to_string_lossy().into_owned();
                    (name, std::fs::read(&path).unwrap())
                })
                .collect();
            files.sort();
            files
        };
        let temp = tempfile::tempdir().unwrap();
        for (name, bytes) in [("sorted", &fixture), ("unsorted", &unsorted)] {
            let input = temp.path().join(format!("{name}.osm.pbf"));
            std::fs::write(&input, bytes).unwrap();
            let options = SplitOptions {
                layout: SplitLayout::Balanced {
                    shards: 2,
                    stride: 1,
                },
                compression: SplitCompression::Zlib(1),
                relations_file: true,
                dry_run: false,
            };
            let plain = temp.path().join(format!("{name}-plain"));
            split_pbf(&input, &plain, &options, |_| {}).unwrap();
            // The index's own histogram, and one of another stride, which has
            // the split sample the nodes itself.
            for index_stride in [Some(1), Some(2), None] {
                let prepared = PreparedIndex::build_file(&input, index_stride).unwrap();
                let indexed = temp.path().join(format!("{name}-{index_stride:?}"));
                let report =
                    split_pbf_with_index(&input, &indexed, &options, &prepared, |_| {}).unwrap();
                assert_eq!(report.passes[0].0, "prepared index");
                assert_eq!(files(&indexed), files(&plain), "{name} {index_stride:?}");
            }
        }
    }
}
