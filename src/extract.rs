//! Cutting a region out of a PBF, keeping only what a tag filter accepts, as
//! `osmium extract --strategy complete_ways` and `osmium tags-filter` do.
//!
//! [`extract_pbf`] writes a new PBF holding:
//!
//! - the nodes inside the [`Region`];
//! - the ways with a node inside it;
//! - the relations with a member node inside it or a member way kept above,
//!   and, recursively, the relations that have such a relation as a member;
//!
//! each only when the filter set with [`ExtractOptions::keep`] accepts its
//! tags. [`References`] then adds what the kept objects refer to: by default
//! every node of every kept way, so that no way loses a node at the edge of
//! the region; optionally also every member way (with its nodes) and member
//! node of every kept multipolygon, so that areas stay closed. Without a
//! region ([`Region::All`]) it is a tags filter over the whole file.
//!
//! ```no_run
//! use osm_pbf_ingest::blob_index::PbfHeaderBounds;
//! use osm_pbf_ingest::extract::{ExtractOptions, References, Region, extract_pbf};
//! use std::path::Path;
//!
//! # fn main() -> Result<(), String> {
//! // Kraków's roads and the nodes they use.
//! let options = ExtractOptions::new()
//!     .region(Region::Bounds(PbfHeaderBounds {
//!         west: 19.85,
//!         south: 49.98,
//!         east: 20.10,
//!         north: 50.12,
//!     }))
//!     .keep(|_kind, tags| tags.contains_key("highway"))
//!     .references(References::WayNodes);
//! let report = extract_pbf(
//!     Path::new("malopolskie.osm.pbf"),
//!     Path::new("krakow-roads.osm.pbf"),
//!     &options,
//!     |_progress| {},
//!     || false, // return true to cancel
//! )?;
//! println!("{} nodes, {} ways", report.nodes, report.ways);
//! # Ok(())
//! # }
//! ```
//!
//! # How it reads
//!
//! The file is read in up to five passes, each over only the blocks holding
//! the object type it needs (on a file sorted by type then id): the nodes,
//! for the ones inside the region; the ways; the relations; the ways again,
//! only when multipolygon members are added and only the blocks holding one;
//! then every block holding a kept object, to write it. A block whose objects
//! are all kept is copied byte for byte; the kept objects of the other blocks
//! are written in new blocks of up to 8,000 objects, without object metadata,
//! as [`changes::apply_changes`](crate::changes::apply_changes) writes them.
//! What is kept is held as id sets, about 2 bytes per object in an extract
//! sorted by id.
//!
//! # What is written
//!
//! The objects in type then id order: the output declares
//! `Sort.Type_then_ID` when the input is sorted that way, whatever its header
//! says. The header's box is the region's (the polygon's bounding box), or
//! the input's for [`Region::All`]; the replication timestamp, sequence
//! number and server are the input's, since the data is as current as it
//! was.

use crate::blob_index::{BlobLocation, ClassifyMethod, ObjectKind, PbfBlobIndex, PbfHeaderBounds};
use crate::changes::base::{payload, read_block};
use crate::changes::{OsmNode, OsmObject, OsmRelation, OsmWay};
use crate::osm_block::{Block, Decoding, Group, TagPair, for_each_node};
use crate::pbf_writer::{
    BLOB_TYPE_DATA, BLOB_TYPE_HEADER, Header, OBJECTS_PER_BLOCK, encode_block, encode_header,
    frame, frame_blob,
};
use crate::progress::INGEST_CANCELLED;
use crate::tags::{Repeat, TagsRef};
use memmap2::Mmap;
use rayon::prelude::*;
use roaring::RoaringTreemap;
use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Cow;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;

const FEATURE_SORTED: &str = "Sort.Type_then_ID";
const FEATURE_HAS_METADATA: &str = "Has_Metadata";
const FEATURE_LOCATIONS_ON_WAYS: &str = "LocationsOnWays";

/// Blocks decoded in parallel before their results are merged, in order.
const WINDOW: usize = 64;

/// Where the kept objects are.
#[derive(Debug, Clone, Default, PartialEq)]
#[non_exhaustive]
pub enum Region {
    /// The whole file: with a filter, [`extract_pbf`] is a tags filter.
    #[default]
    All,
    /// A box in degrees, edges included; `west > east` crosses the
    /// antimeridian.
    Bounds(PbfHeaderBounds),
    /// Rings of `[longitude, latitude]` points in degrees, each closed or
    /// not. A point is inside when it is inside an odd number of rings, so
    /// holes and several outer rings (a GeoJSON MultiPolygon's rings, all
    /// together) need no marking.
    Polygon(Vec<Vec<[f64; 2]>>),
}

/// What [`extract_pbf`] adds to the objects the region and the filter keep.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum References {
    /// Nothing: a way crossing the region's edge keeps only its nodes inside
    /// it, as osmium's `simple` strategy writes it, and a filter's ways may
    /// have no nodes at all.
    None,
    /// Every node of every kept way, as osmium's `complete_ways` strategy
    /// and `tags-filter` write them.
    #[default]
    WayNodes,
    /// [`WayNodes`](Self::WayNodes), and every member way of every kept
    /// `type=multipolygon` relation with all its nodes, and its member
    /// nodes, as osmium's `smart` strategy completes multipolygons. Members
    /// the input lacks stay missing.
    Multipolygons,
}

/// A predicate over an object's kind and tags.
pub type ObjectFilter = dyn Fn(ObjectKind, &TagsRef<'_>) -> bool + Send + Sync;

/// What [`extract_pbf`] keeps and how it writes it.
#[derive(Clone, Default)]
pub struct ExtractOptions {
    region: Region,
    filter: Option<Arc<ObjectFilter>>,
    references: References,
    writing_program: Option<String>,
}

impl std::fmt::Debug for ExtractOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExtractOptions")
            .field("region", &self.region)
            .field("filter", &self.filter.is_some())
            .field("references", &self.references)
            .field("writing_program", &self.writing_program)
            .finish()
    }
}

impl ExtractOptions {
    /// Everything, with the nodes of every way: a copy of the file.
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep the objects in `region` [default: [`Region::All`]].
    pub fn region(mut self, region: Region) -> Self {
        self.region = region;
        self
    }

    /// Keep only the objects `filter` accepts (and what they refer to, see
    /// [`references`](Self::references)). It sees each object's borrowed
    /// tags, so a rejected object never gets owned ones, and runs on the
    /// decode workers.
    pub fn keep(
        mut self,
        filter: impl Fn(ObjectKind, &TagsRef<'_>) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.filter = Some(Arc::new(filter));
        self
    }

    /// What to add to the kept objects [default: [`References::WayNodes`]].
    pub fn references(mut self, references: References) -> Self {
        self.references = references;
        self
    }

    /// The header's writing program [default: `osm-pbf-ingest <version>`].
    pub fn writing_program(mut self, writing_program: impl Into<String>) -> Self {
        self.writing_program = Some(writing_program.into());
        self
    }
}

/// The passes [`extract_pbf`] reports progress for, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExtractStage {
    /// The nodes inside the region.
    Nodes,
    /// The ways that reach into it.
    Ways,
    /// The relations with a kept member.
    Relations,
    /// The nodes of the member ways of kept multipolygons
    /// ([`References::Multipolygons`] only).
    MemberWays,
    /// Writing the kept objects.
    Write,
}

impl ExtractStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nodes => "nodes",
            Self::Ways => "ways",
            Self::Relations => "relations",
            Self::MemberWays => "member_ways",
            Self::Write => "write",
        }
    }
}

/// A progress report, sent after every few dozen blocks of a stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtractProgress {
    pub stage: ExtractStage,
    pub blobs_read: usize,
    /// The blocks the stage reads.
    pub blobs_total: usize,
}

impl ExtractProgress {
    /// Share of the stage's blocks read, 0 to 1.
    pub fn fraction(&self) -> f64 {
        crate::progress::read_fraction(self.blobs_read, self.blobs_total)
    }
}

/// What [`extract_pbf`] wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExtractReport {
    pub nodes: u64,
    pub ways: u64,
    pub relations: u64,
    /// Blocks copied unchanged from the input.
    pub blobs_copied: usize,
    /// Blocks written from decoded objects.
    pub blobs_written: usize,
    /// Whether the output is sorted by type then id (the input was).
    pub sorted: bool,
    pub output_bytes: u64,
}

/// Writes the objects of `input` that `options` keeps to `output`, which must
/// not exist; see the [module docs](self). Runs on rayon's current pool.
///
/// `on_progress` gets a report after every few dozen blocks; when
/// `should_cancel` returns true the extract stops with
/// [`INGEST_CANCELLED`](crate::INGEST_CANCELLED). On any failure, a cancel
/// included, the partial output is removed.
pub fn extract_pbf(
    input: &Path,
    output: &Path,
    options: &ExtractOptions,
    mut on_progress: impl FnMut(ExtractProgress),
    should_cancel: impl Fn() -> bool,
) -> Result<ExtractReport, String> {
    let locator = Locator::new(&options.region)?;
    let mut index = PbfBlobIndex::scan(input).map_err(|error| error.to_string())?;
    let unsupported = index.header().unsupported_required_features();
    if !unsupported.is_empty() {
        return Err(format!(
            "{} needs features this crate does not read: {}",
            input.display(),
            unsupported.join(", ")
        ));
    }
    let summary = index.classify(input).map_err(|error| error.to_string())?;
    let source = File::open(input).map_err(|error| format!("{}: {error}", input.display()))?;
    // SAFETY: read only, for the duration of this call.
    let map =
        unsafe { Mmap::map(&source) }.map_err(|error| format!("{}: {error}", input.display()))?;
    let file = File::options()
        .write(true)
        .create_new(true)
        .open(output)
        .map_err(|error| format!("{}: {error}", output.display()))?;
    let extractor = Extractor {
        map: &map,
        index: &index,
        classified: summary.method != ClassifyMethod::Assumed,
        options,
        locator: &locator,
    };
    let mut hooks = Hooks {
        progress: &mut on_progress,
        cancel: &should_cancel,
    };
    let result = extractor.run(&mut hooks, file);
    if result.is_err() {
        let _ = std::fs::remove_file(output);
    }
    result
}

/// Ids of one object kind, or every id.
enum IdSet {
    All,
    Ids(RoaringTreemap),
}

impl IdSet {
    fn contains(&self, id: i64) -> bool {
        match self {
            Self::All => true,
            Self::Ids(ids) => ids.contains(id as u64),
        }
    }

    /// How many ids between `low` and `high` the set holds; `None` when that
    /// cannot be counted (a range crossing zero, whose ids don't map to one
    /// range of the set).
    fn count_in(&self, stats: &BlobStats) -> Option<u64> {
        match self {
            Self::All => Some(stats.count),
            Self::Ids(ids) => count_in(ids, stats.low, stats.high),
        }
    }
}

fn count_in(ids: &RoaringTreemap, low: i64, high: i64) -> Option<u64> {
    ((low >= 0) == (high >= 0)).then(|| ids.range_cardinality(low as u64..=high as u64))
}

/// One block's objects of the kind a pass reads.
#[derive(Debug, Clone, Copy, Default)]
struct BlobStats {
    count: u64,
    low: i64,
    high: i64,
    /// The first and last id, in file order.
    first: i64,
    last: i64,
    /// Ids rise through the block.
    ascending: bool,
    /// The block holds objects of no other kind.
    only_kind: bool,
}

impl BlobStats {
    fn new(only_kind: bool) -> Self {
        Self {
            ascending: true,
            only_kind,
            ..Self::default()
        }
    }

    fn add(&mut self, id: i64) {
        if self.count == 0 {
            (self.low, self.high, self.first) = (id, id, id);
        } else {
            self.ascending &= id > self.last;
            self.low = self.low.min(id);
            self.high = self.high.max(id);
        }
        self.last = id;
        self.count += 1;
    }
}

/// The blocks of one kind and what the first pass over them found.
struct KindBlobs {
    blobs: Vec<BlobLocation>,
    stats: Vec<BlobStats>,
}

impl KindBlobs {
    /// Ids rise through every block and from block to block.
    fn sorted(&self) -> bool {
        let mut previous: Option<i64> = None;
        for stats in self.stats.iter().filter(|stats| stats.count > 0) {
            if !stats.ascending || previous.is_some_and(|previous| stats.first <= previous) {
                return false;
            }
            previous = Some(stats.last);
        }
        true
    }
}

/// What a block holds, by kind.
fn kinds_in(block: &Block<'_>) -> [bool; 3] {
    let mut kinds = [false; 3];
    for group in block.each_group() {
        match group {
            Group::View(group) => {
                kinds[0] |= !group.nodes.is_empty() || !group.dense.id.is_empty();
                kinds[1] |= !group.ways.is_empty();
                kinds[2] |= !group.relations.is_empty();
            }
            Group::Ways(_) => kinds[1] = true,
            Group::Dense(dense) => kinds[0] |= dense.has_ids(),
        }
    }
    kinds
}

fn only(kinds: [bool; 3], kind: usize) -> bool {
    kinds
        .iter()
        .enumerate()
        .all(|(index, present)| index == kind || !present)
}

/// Calls `visit` with every way of a block: its id, node ids and, when
/// `with_tags`, its tag pairs (otherwise none).
fn each_way<'s>(
    block: &'s Block<'_>,
    with_tags: bool,
    mut visit: impl FnMut(i64, &[i64], &[TagPair<'s>]) -> Result<(), String>,
) -> Result<(), String> {
    let mut pairs: Vec<TagPair<'s>> = Vec::new();
    let mut node_ids = Vec::new();
    for group in block.each_group() {
        match group {
            Group::View(group) => {
                for way in group.ways.iter() {
                    block.way_node_ids(way, &mut node_ids);
                    if with_tags {
                        block.tag_pairs(&way.keys, &way.vals, &mut pairs)?;
                    }
                    visit(way.id, &node_ids, &pairs)?;
                }
            }
            Group::Ways(ways) => {
                for way in ways {
                    way.node_ids(&mut node_ids)?;
                    if with_tags {
                        block.plain_tag_pairs(way, &mut pairs)?;
                    }
                    visit(way.id, &node_ids, &pairs)?;
                }
            }
            Group::Dense(_) => {}
        }
    }
    Ok(())
}

/// Whether a point is inside the region.
enum Locator {
    All,
    Bounds(PbfHeaderBounds),
    Polygon(PolygonIndex),
}

impl Locator {
    fn new(region: &Region) -> Result<Self, String> {
        match region {
            Region::All => Ok(Self::All),
            Region::Bounds(bounds) => {
                let values = [bounds.west, bounds.south, bounds.east, bounds.north];
                if values.iter().any(|value| !value.is_finite())
                    || bounds.south > bounds.north
                    || bounds.south < -90.0
                    || bounds.north > 90.0
                    || bounds.west < -180.0
                    || bounds.east > 180.0
                {
                    return Err(format!(
                        "{} {} {} {} is not a box in degrees (west south east north)",
                        bounds.west, bounds.south, bounds.east, bounds.north
                    ));
                }
                Ok(Self::Bounds(*bounds))
            }
            Region::Polygon(rings) => PolygonIndex::new(rings).map(Self::Polygon),
        }
    }

    fn is_all(&self) -> bool {
        matches!(self, Self::All)
    }

    /// `lat` and `lon` in units of 100 nanodegrees.
    fn contains(&self, lat: i32, lon: i32) -> bool {
        let (lat, lon) = (f64::from(lat) / 1e7, f64::from(lon) / 1e7);
        match self {
            Self::All => true,
            Self::Bounds(bounds) => {
                let within_lon = if bounds.west <= bounds.east {
                    (bounds.west..=bounds.east).contains(&lon)
                } else {
                    lon >= bounds.west || lon <= bounds.east
                };
                within_lon && (bounds.south..=bounds.north).contains(&lat)
            }
            Self::Polygon(polygon) => polygon.contains(lon, lat),
        }
    }

    /// The box the header declares: the region's.
    fn bounds(&self) -> Option<PbfHeaderBounds> {
        match self {
            Self::All => None,
            Self::Bounds(bounds) => Some(*bounds),
            // Rings may run past ±180 to cross the antimeridian.
            Self::Polygon(polygon) => Some(PbfHeaderBounds {
                west: polygon.bounds.west.max(-180.0),
                east: polygon.bounds.east.min(180.0),
                ..polygon.bounds
            }),
        }
    }
}

/// Polygon rings as edges, in horizontal bands so that a point is tested
/// against the few edges that span its latitude.
struct PolygonIndex {
    bounds: PbfHeaderBounds,
    /// `[x1, y1, x2, y2]`, longitude then latitude.
    edges: Vec<[f64; 4]>,
    /// Each band's edges, by index.
    bands: Vec<Vec<u32>>,
    band_height: f64,
}

impl PolygonIndex {
    fn new(rings: &[Vec<[f64; 2]>]) -> Result<Self, String> {
        let mut edges = Vec::new();
        for ring in rings {
            let points = ring.as_slice();
            if points.iter().flatten().any(|value| !value.is_finite()) {
                return Err("a polygon point is not a number".to_string());
            }
            let distinct = points.len()
                - usize::from(points.len() > 1 && points[0] == points[points.len() - 1]);
            if distinct < 3 {
                return Err("a polygon ring needs at least three points".to_string());
            }
            for (index, start) in points.iter().enumerate() {
                let end = points[(index + 1) % points.len()];
                if *start != end {
                    edges.push([start[0], start[1], end[0], end[1]]);
                }
            }
        }
        if edges.is_empty() {
            return Err("the polygon has no rings".to_string());
        }
        let mut bounds = PbfHeaderBounds {
            west: f64::INFINITY,
            south: f64::INFINITY,
            east: f64::NEG_INFINITY,
            north: f64::NEG_INFINITY,
        };
        for edge in &edges {
            bounds.west = bounds.west.min(edge[0]);
            bounds.east = bounds.east.max(edge[0]);
            bounds.south = bounds.south.min(edge[1]);
            bounds.north = bounds.north.max(edge[1]);
        }
        let band_count = edges.len().clamp(1, 4096);
        let band_height =
            ((bounds.north - bounds.south) / band_count as f64).max(f64::MIN_POSITIVE);
        let mut bands = vec![Vec::new(); band_count];
        let band_of =
            |lat: f64| (((lat - bounds.south) / band_height) as usize).min(band_count - 1);
        for (index, edge) in edges.iter().enumerate() {
            let (low, high) = (edge[1].min(edge[3]), edge[1].max(edge[3]));
            for band in &mut bands[band_of(low)..=band_of(high)] {
                band.push(index as u32);
            }
        }
        Ok(Self {
            bounds,
            edges,
            bands,
            band_height,
        })
    }

    fn contains(&self, lon: f64, lat: f64) -> bool {
        let bounds = &self.bounds;
        if lon < bounds.west || lon > bounds.east || lat < bounds.south || lat > bounds.north {
            return false;
        }
        let band = (((lat - bounds.south) / self.band_height) as usize).min(self.bands.len() - 1);
        let mut inside = false;
        for &index in &self.bands[band] {
            let [x1, y1, x2, y2] = self.edges[index as usize];
            if (y1 > lat) != (y2 > lat) && lon < (x2 - x1) * (lat - y1) / (y2 - y1) + x1 {
                inside = !inside;
            }
        }
        inside
    }
}

/// The input and what to keep from it, shared with the decode workers.
struct Extractor<'r> {
    map: &'r [u8],
    index: &'r PbfBlobIndex,
    /// The index knows which blocks hold which kinds.
    classified: bool,
    options: &'r ExtractOptions,
    locator: &'r Locator,
}

/// The caller's progress and cancel callbacks.
struct Hooks<'h> {
    progress: &'h mut dyn FnMut(ExtractProgress),
    cancel: &'h dyn Fn() -> bool,
}

impl Hooks<'_> {
    /// Runs `work` over `blobs` in windows on rayon's pool, handing each
    /// window's results to `merge` in order, checking for a cancel and
    /// reporting progress between windows.
    fn each_window<T: Send>(
        &mut self,
        stage: ExtractStage,
        blobs: &[BlobLocation],
        work: impl Fn(usize, &BlobLocation) -> Result<T, String> + Sync,
        mut merge: impl FnMut(usize, T) -> Result<(), String>,
    ) -> Result<(), String> {
        let total = blobs.len();
        for (window_index, window) in blobs.chunks(WINDOW).enumerate() {
            if (self.cancel)() {
                return Err(INGEST_CANCELLED.to_string());
            }
            let start = window_index * WINDOW;
            let results: Vec<Result<T, String>> = window
                .par_iter()
                .enumerate()
                .map(|(offset, location)| work(start + offset, location))
                .collect();
            for (offset, result) in results.into_iter().enumerate() {
                merge(start + offset, result?)?;
            }
            (self.progress)(ExtractProgress {
                stage,
                blobs_read: start + window.len(),
                blobs_total: total,
            });
        }
        if (self.cancel)() {
            return Err(INGEST_CANCELLED.to_string());
        }
        Ok(())
    }
}

/// What the nodes pass found in one block.
struct NodeScan {
    stats: BlobStats,
    inside: Vec<i64>,
    kept: Vec<i64>,
}

/// What the ways pass found in one block.
struct WayScan {
    stats: BlobStats,
    touching: Vec<i64>,
    kept: Vec<i64>,
    nodes: Vec<i64>,
}

/// One relation, as the relations pass saw it.
struct RelationScan {
    id: i64,
    /// A member node is inside the region or a member way reaches into it.
    touches: bool,
    /// The filter accepts it.
    accepted: bool,
    member_relations: Vec<i64>,
    /// The member ways and nodes of an accepted multipolygon, when
    /// [`References::Multipolygons`] asks for them.
    multipolygon_members: Option<(Vec<i64>, Vec<i64>)>,
}

/// What one block contributes to the output.
enum Piece {
    Skip,
    Copy(Vec<u8>, u64),
    Objects(Vec<OsmObject>),
}

impl Extractor<'_> {
    fn blobs_of(&self, kind: ObjectKind) -> Vec<BlobLocation> {
        if self.classified {
            self.index.blobs_containing(kind).copied().collect()
        } else {
            self.index.data_blobs().to_vec()
        }
    }

    fn accepts(&self, kind: ObjectKind, pairs: &[TagPair<'_>], repeat: Repeat) -> bool {
        self.options
            .filter
            .as_ref()
            .is_none_or(|filter| filter(kind, &TagsRef::new(pairs, repeat)))
    }

    fn run(&self, hooks: &mut Hooks<'_>, file: File) -> Result<ExtractReport, String> {
        let map = self.map;
        let locator = self.locator;
        let filtering = self.options.filter.is_some();
        let references = self.options.references;

        // Nodes: which are inside the region, and which of those the filter
        // keeps.
        let node_blobs = self.blobs_of(ObjectKind::Node);
        let mut node_stats = Vec::with_capacity(node_blobs.len());
        let mut inside = RoaringTreemap::new();
        let mut kept_nodes = RoaringTreemap::new();
        {
            let this = self;
            let work = |_: usize, location: &BlobLocation| -> Result<NodeScan, String> {
                let bytes = read_block(map, location)?;
                let block = Block::decode_with(&bytes, Decoding::Wire)?;
                let mut scan = NodeScan {
                    stats: BlobStats::new(only(kinds_in(&block), 0)),
                    inside: Vec::new(),
                    kept: Vec::new(),
                };
                let mut pairs = Vec::new();
                for group in block.each_group() {
                    for_each_node(
                        &block,
                        group,
                        filtering,
                        &mut pairs,
                        |node, tags, repeat| {
                            scan.stats.add(node.id);
                            if locator.contains(node.decimicro_lat, node.decimicro_lon) {
                                if !locator.is_all() {
                                    scan.inside.push(node.id);
                                }
                                if filtering && this.accepts(ObjectKind::Node, tags, repeat) {
                                    scan.kept.push(node.id);
                                }
                            }
                            Ok(())
                        },
                    )?;
                }
                Ok(scan)
            };
            let mut results = Vec::with_capacity(node_blobs.len());
            hooks.each_window(ExtractStage::Nodes, &node_blobs, work, |_, scan| {
                results.push(scan);
                Ok(())
            })?;
            for scan in results {
                node_stats.push(scan.stats);
                inside.extend(scan.inside.into_iter().map(|id| id as u64));
                kept_nodes.extend(scan.kept.into_iter().map(|id| id as u64));
            }
        }
        let inside = if locator.is_all() {
            IdSet::All
        } else {
            IdSet::Ids(inside)
        };
        let mut nodes_out = if filtering {
            IdSet::Ids(kept_nodes)
        } else {
            match &inside {
                IdSet::All => IdSet::All,
                IdSet::Ids(ids) => IdSet::Ids(ids.clone()),
            }
        };
        let collect_way_nodes =
            references != References::None && matches!(nodes_out, IdSet::Ids(_));

        // Ways: which reach into the region, which of those the filter keeps,
        // and the nodes of the kept ones.
        let way_blobs = self.blobs_of(ObjectKind::Way);
        let mut way_stats = Vec::with_capacity(way_blobs.len());
        let mut touching = RoaringTreemap::new();
        let mut kept_ways = RoaringTreemap::new();
        let mut extra_nodes = RoaringTreemap::new();
        {
            let this = self;
            let inside = &inside;
            let work = |_: usize, location: &BlobLocation| -> Result<WayScan, String> {
                let bytes = read_block(map, location)?;
                let block = Block::decode_with(&bytes, Decoding::Wire)?;
                let mut scan = WayScan {
                    stats: BlobStats::new(only(kinds_in(&block), 1)),
                    touching: Vec::new(),
                    kept: Vec::new(),
                    nodes: Vec::new(),
                };
                each_way(&block, filtering, |id, node_ids, tags| {
                    scan.stats.add(id);
                    let touches = match inside {
                        IdSet::All => true,
                        IdSet::Ids(_) => node_ids.iter().any(|&node| inside.contains(node)),
                    };
                    if touches {
                        if matches!(inside, IdSet::Ids(_)) {
                            scan.touching.push(id);
                        }
                        if this.accepts(ObjectKind::Way, tags, Repeat::FirstWins) {
                            scan.kept.push(id);
                            if collect_way_nodes {
                                scan.nodes.extend_from_slice(node_ids);
                            }
                        }
                    }
                    Ok(())
                })?;
                Ok(scan)
            };
            let mut results = Vec::with_capacity(way_blobs.len());
            hooks.each_window(ExtractStage::Ways, &way_blobs, work, |_, scan| {
                results.push(scan);
                Ok(())
            })?;
            for mut scan in results {
                way_stats.push(scan.stats);
                touching.extend(scan.touching.into_iter().map(|id| id as u64));
                kept_ways.extend(scan.kept.into_iter().map(|id| id as u64));
                scan.nodes.sort_unstable();
                extra_nodes.extend(scan.nodes.into_iter().map(|id| id as u64));
            }
        }
        let touching = match inside {
            IdSet::All => IdSet::All,
            IdSet::Ids(_) => IdSet::Ids(touching),
        };
        // Every way is kept when the whole file is and nothing filters.
        let all_ways = locator.is_all() && !filtering;

        // Relations: which have a member in the region, directly or through
        // a member relation, and which of those the filter keeps.
        let relation_blobs = self.blobs_of(ObjectKind::Relation);
        let mut relation_stats = Vec::with_capacity(relation_blobs.len());
        let mut relations: Vec<RelationScan> = Vec::new();
        {
            let this = self;
            let inside = &inside;
            let touching = &touching;
            let work = |_: usize,
                        location: &BlobLocation|
             -> Result<(BlobStats, Vec<RelationScan>), String> {
                let bytes = read_block(map, location)?;
                let block = Block::decode(&bytes)?;
                let mut stats = BlobStats::new(only(kinds_in(&block), 2));
                let mut scans = Vec::new();
                let mut pairs = Vec::new();
                for group in block.groups() {
                    for relation in group.relations.iter() {
                        stats.add(relation.id);
                        block.tag_pairs(&relation.keys, &relation.vals, &mut pairs)?;
                        let accepted =
                            this.accepts(ObjectKind::Relation, &pairs, Repeat::FirstWins);
                        let tags = TagsRef::new(&pairs, Repeat::FirstWins);
                        let multipolygon = accepted
                            && references == References::Multipolygons
                            && tags.get("type") == Some("multipolygon");
                        let mut scan = RelationScan {
                            id: relation.id,
                            touches: false,
                            accepted,
                            member_relations: Vec::new(),
                            multipolygon_members: multipolygon.then(|| (Vec::new(), Vec::new())),
                        };
                        let mut member = 0i64;
                        for (delta, member_type) in
                            relation.memids.iter().zip(relation.types.iter().copied())
                        {
                            member += delta;
                            match member_type {
                                0 => {
                                    scan.touches |= inside.contains(member);
                                    if let Some((_, nodes)) = &mut scan.multipolygon_members {
                                        nodes.push(member);
                                    }
                                }
                                1 => {
                                    scan.touches |= touching.contains(member);
                                    if let Some((ways, _)) = &mut scan.multipolygon_members {
                                        ways.push(member);
                                    }
                                }
                                2 => scan.member_relations.push(member),
                                _ => {}
                            }
                        }
                        // In the whole file every relation is in the region,
                        // even one without members.
                        scan.touches |= matches!(inside, IdSet::All);
                        scans.push(scan);
                    }
                }
                Ok((stats, scans))
            };
            hooks.each_window(
                ExtractStage::Relations,
                &relation_blobs,
                work,
                |_, (stats, scans)| {
                    relation_stats.push(stats);
                    relations.extend(scans);
                    Ok(())
                },
            )?;
        }
        // A relation with a member relation in the region is in it too.
        let mut parents: FxHashMap<i64, Vec<usize>> = FxHashMap::default();
        for (position, relation) in relations.iter().enumerate() {
            for &member in &relation.member_relations {
                parents.entry(member).or_default().push(position);
            }
        }
        let mut in_region: Vec<bool> = relations.iter().map(|relation| relation.touches).collect();
        let mut queue: Vec<i64> = relations
            .iter()
            .filter(|relation| relation.touches)
            .map(|relation| relation.id)
            .collect();
        let mut seen: FxHashSet<i64> = queue.iter().copied().collect();
        while let Some(id) = queue.pop() {
            for &parent in parents.get(&id).into_iter().flatten() {
                in_region[parent] = true;
                let parent_id = relations[parent].id;
                if seen.insert(parent_id) {
                    queue.push(parent_id);
                }
            }
        }
        let mut kept_relations = RoaringTreemap::new();
        let mut member_ways = RoaringTreemap::new();
        for (relation, in_region) in relations.iter().zip(in_region) {
            if !(in_region && relation.accepted) {
                continue;
            }
            kept_relations.insert(relation.id as u64);
            if let Some((ways, nodes)) = &relation.multipolygon_members {
                for &way in ways {
                    if !all_ways && !kept_ways.contains(way as u64) {
                        member_ways.insert(way as u64);
                    }
                }
                if matches!(nodes_out, IdSet::Ids(_)) {
                    extra_nodes.extend(nodes.iter().map(|&node| node as u64));
                }
            }
        }
        drop(relations);

        // The nodes of the multipolygons' member ways.
        if !member_ways.is_empty() && matches!(nodes_out, IdSet::Ids(_)) {
            let wanted: Vec<BlobLocation> = way_blobs
                .iter()
                .zip(&way_stats)
                .filter(|(_, stats)| {
                    stats.count > 0 && count_in(&member_ways, stats.low, stats.high) != Some(0)
                })
                .map(|(location, _)| *location)
                .collect();
            let member_ways = &member_ways;
            let work = |_: usize, location: &BlobLocation| -> Result<Vec<i64>, String> {
                let bytes = read_block(map, location)?;
                let block = Block::decode_with(&bytes, Decoding::Wire)?;
                let mut nodes = Vec::new();
                each_way(&block, false, |id, node_ids, _| {
                    if member_ways.contains(id as u64) {
                        nodes.extend_from_slice(node_ids);
                    }
                    Ok(())
                })?;
                nodes.sort_unstable();
                Ok(nodes)
            };
            hooks.each_window(ExtractStage::MemberWays, &wanted, work, |_, nodes| {
                extra_nodes.extend(nodes.into_iter().map(|id| id as u64));
                Ok(())
            })?;
        }

        if let IdSet::Ids(ids) = &mut nodes_out {
            *ids |= extra_nodes;
        }
        let ways_out = if all_ways {
            IdSet::All
        } else {
            IdSet::Ids(kept_ways | member_ways)
        };
        let relations_out = if locator.is_all() && !filtering {
            IdSet::All
        } else {
            IdSet::Ids(kept_relations)
        };

        let kinds = [
            KindBlobs {
                blobs: node_blobs,
                stats: node_stats,
            },
            KindBlobs {
                blobs: way_blobs,
                stats: way_stats,
            },
            KindBlobs {
                blobs: relation_blobs,
                stats: relation_stats,
            },
        ];
        let sorted = kinds.iter().all(KindBlobs::sorted);
        self.write(
            hooks,
            file,
            &kinds,
            [&nodes_out, &ways_out, &relations_out],
            sorted,
        )
    }

    fn write(
        &self,
        hooks: &mut Hooks<'_>,
        file: File,
        kinds: &[KindBlobs; 3],
        keep: [&IdSet; 3],
        sorted: bool,
    ) -> Result<ExtractReport, String> {
        let map = self.map;
        let mut out = BufWriter::with_capacity(4 << 20, file);
        let mut report = ExtractReport {
            sorted,
            ..ExtractReport::default()
        };
        let header = frame(
            BLOB_TYPE_HEADER,
            &encode_header(&self.output_header(sorted)),
        )?;
        out.write_all(&header).map_err(|error| error.to_string())?;
        report.output_bytes += header.len() as u64;

        // The blocks holding a kept object, by kind; a block on a boundary
        // between kinds is read once for each.
        let mut wanted: Vec<(usize, BlobLocation, BlobStats)> = Vec::new();
        for (kind, blobs) in kinds.iter().enumerate() {
            for (location, stats) in blobs.blobs.iter().zip(&blobs.stats) {
                if stats.count > 0 && keep[kind].count_in(stats) != Some(0) {
                    wanted.push((kind, *location, *stats));
                }
            }
        }
        let locations: Vec<BlobLocation> =
            wanted.iter().map(|(_, location, _)| *location).collect();
        let work = |position: usize, location: &BlobLocation| -> Result<Piece, String> {
            let (kind, _, stats) = wanted[position];
            let set = keep[kind];
            // A block whose objects are all kept is copied, when no other
            // block's ids can fall in its range.
            if sorted && stats.only_kind && set.count_in(&stats) == Some(stats.count) {
                return Ok(Piece::Copy(
                    frame_blob(BLOB_TYPE_DATA, payload(map, location)?),
                    stats.count,
                ));
            }
            let bytes = read_block(map, location)?;
            let objects = match kind {
                0 => select_nodes(&bytes, set)?,
                1 => select_ways(&bytes, set)?,
                _ => select_relations(&bytes, set)?,
            };
            Ok(if objects.is_empty() {
                Piece::Skip
            } else {
                Piece::Objects(objects)
            })
        };

        let mut pending: Vec<OsmObject> = Vec::new();
        let mut pending_kind: Option<usize> = None;
        let mut ready: Vec<Ready> = Vec::new();
        let mut counts = [0u64; 3];
        hooks.each_window(ExtractStage::Write, &locations, work, |position, piece| {
            let kind = wanted[position].0;
            if pending_kind.is_some_and(|pending_kind| pending_kind != kind) && !pending.is_empty()
            {
                ready.push(Ready::Encode(std::mem::take(&mut pending)));
            }
            pending_kind = Some(kind);
            match piece {
                Piece::Skip => {}
                Piece::Copy(framed, count) => {
                    if !pending.is_empty() {
                        ready.push(Ready::Encode(std::mem::take(&mut pending)));
                    }
                    counts[kind] += count;
                    ready.push(Ready::Copy(framed));
                }
                Piece::Objects(objects) => {
                    counts[kind] += objects.len() as u64;
                    for object in objects {
                        pending.push(object);
                        if pending.len() == OBJECTS_PER_BLOCK {
                            ready.push(Ready::Encode(std::mem::take(&mut pending)));
                        }
                    }
                }
            }
            if ready.len() >= WINDOW {
                write_ready(&mut ready, &mut out, &mut report)?;
            }
            Ok(())
        })?;
        if !pending.is_empty() {
            ready.push(Ready::Encode(pending));
        }
        write_ready(&mut ready, &mut out, &mut report)?;
        [report.nodes, report.ways, report.relations] = counts;
        out.flush().map_err(|error| error.to_string())?;
        out.into_inner()
            .map_err(|error| error.to_string())?
            .sync_all()
            .map_err(|error| error.to_string())?;
        Ok(report)
    }

    fn output_header(&self, sorted: bool) -> Header {
        let source = self.index.header();
        // Written blocks carry no metadata, and no locations on ways.
        let mut optional_features: Vec<String> = source
            .optional_features
            .iter()
            .filter(|feature| {
                *feature != FEATURE_HAS_METADATA
                    && *feature != FEATURE_SORTED
                    && *feature != FEATURE_LOCATIONS_ON_WAYS
            })
            .cloned()
            .collect();
        if sorted {
            optional_features.push(FEATURE_SORTED.to_string());
        }
        const NANODEGREES: f64 = 1e9;
        Header {
            bbox: self.locator.bounds().or(source.bounds).map(|bounds| {
                [
                    (bounds.west * NANODEGREES).round() as i64,
                    (bounds.south * NANODEGREES).round() as i64,
                    (bounds.east * NANODEGREES).round() as i64,
                    (bounds.north * NANODEGREES).round() as i64,
                ]
            }),
            required_features: source.required_features.clone(),
            optional_features,
            writing_program: Some(self.options.writing_program.clone().unwrap_or_else(|| {
                concat!("osm-pbf-ingest ", env!("CARGO_PKG_VERSION")).to_string()
            })),
            source: source.source.clone(),
            replication_timestamp: source.replication_timestamp,
            replication_sequence_number: source.replication_sequence_number,
            replication_base_url: source.replication_base_url.clone(),
        }
    }
}

/// A piece of the output, in order, waiting to be written.
enum Ready {
    Copy(Vec<u8>),
    /// Objects of one kind to encode as one block.
    Encode(Vec<OsmObject>),
}

/// Encodes the waiting blocks in parallel and writes everything in order.
fn write_ready(
    ready: &mut Vec<Ready>,
    out: &mut BufWriter<File>,
    report: &mut ExtractReport,
) -> Result<(), String> {
    let framed: Vec<Result<Cow<'_, [u8]>, String>> = ready
        .par_iter()
        .map(|piece| match piece {
            Ready::Copy(framed) => Ok(Cow::Borrowed(framed.as_slice())),
            Ready::Encode(objects) => {
                let objects: Vec<&OsmObject> = objects.iter().collect();
                frame(BLOB_TYPE_DATA, &encode_block(&objects)).map(Cow::Owned)
            }
        })
        .collect();
    for (piece, framed) in ready.iter().zip(framed) {
        let framed = framed?;
        match piece {
            Ready::Copy(_) => report.blobs_copied += 1,
            Ready::Encode(_) => report.blobs_written += 1,
        }
        out.write_all(&framed).map_err(|error| error.to_string())?;
        report.output_bytes += framed.len() as u64;
    }
    ready.clear();
    Ok(())
}

fn select_nodes(bytes: &[u8], keep: &IdSet) -> Result<Vec<OsmObject>, String> {
    let block = Block::decode_with(bytes, Decoding::WireWithoutWays)?;
    let mut objects = Vec::new();
    let mut pairs = Vec::new();
    for group in block.each_group() {
        for_each_node(&block, group, true, &mut pairs, |node, tags, repeat| {
            if keep.contains(node.id) {
                objects.push(OsmObject::Node(OsmNode {
                    id: node.id,
                    version: 0,
                    decimicro_lat: node.decimicro_lat,
                    decimicro_lon: node.decimicro_lon,
                    tags: TagsRef::new(tags, repeat).to_tags(),
                }));
            }
            Ok(())
        })?;
    }
    Ok(objects)
}

fn select_ways(bytes: &[u8], keep: &IdSet) -> Result<Vec<OsmObject>, String> {
    let block = Block::decode_with(bytes, Decoding::Wire)?;
    let mut objects = Vec::new();
    each_way(&block, true, |id, node_ids, tags| {
        if keep.contains(id) {
            objects.push(OsmObject::Way(OsmWay {
                id,
                version: 0,
                node_ids: node_ids.to_vec(),
                tags: TagsRef::new(tags, Repeat::FirstWins).to_tags(),
            }));
        }
        Ok(())
    })?;
    Ok(objects)
}

fn select_relations(bytes: &[u8], keep: &IdSet) -> Result<Vec<OsmObject>, String> {
    let block = Block::decode(bytes)?;
    let mut objects = Vec::new();
    let mut pairs = Vec::new();
    for group in block.groups() {
        for relation in group.relations.iter() {
            if !keep.contains(relation.id) {
                continue;
            }
            let relation = block.normalized_relation(relation, &mut pairs)?;
            objects.push(OsmObject::Relation(OsmRelation {
                id: relation.relation_id,
                version: 0,
                members: relation.members,
                tags: relation.tags,
            }));
        }
    }
    Ok(objects)
}

#[cfg(test)]
mod tests;
