//! The routable network of a PBF as a graph: nodes where ways meet or end,
//! edges with a length, a speed and a geometry between them.
//!
//! [`build_graph`] reads the ways first (pass 2 without the node blobs), keeps
//! those a [`GraphProfile`] may use, then locates only their nodes
//! ([`locate_nodes`]), so it needs no node store and nothing goes to disk. The
//! result is a [`RoadGraph`] to walk in memory, or to write as CSV
//! ([`RoadGraph::write_csv`]: pandas, DuckDB, igraph, pgRouting) or GraphML
//! ([`RoadGraph::write_graphml`]: NetworkX, igraph, Gephi).
//!
//! ```no_run
//! use osm_pbf_ingest::IngestBuildProfile;
//! use osm_pbf_ingest::graph::{GraphOptions, GraphProfile, build_graph};
//! use std::path::Path;
//!
//! # fn main() -> Result<(), String> {
//! let graph = build_graph(
//!     Path::new("monaco.osm.pbf"),
//!     IngestBuildProfile::DesktopFull,
//!     GraphOptions::new(GraphProfile::Walk),
//!     |_progress| {},
//!     || false, // return true to cancel
//! )?;
//! let length: f64 = graph.edges().map(|edge| edge.length_m).sum();
//! println!("{} nodes, {:.0} km of ways", graph.node_count(), length / 1000.0);
//! # Ok(())
//! # }
//! ```
//!
//! # What becomes a node or an edge
//!
//! A way is cut at every node it shares with another kept way or passes
//! twice, at `barrier` nodes and at its ends. Each piece is one edge; the
//! nodes in between only shape it. A road open in both directions is one edge
//! with `oneway` false, not two. A one-way edge always runs from its source
//! to its target, so a way tagged `oneway=-1` is turned around.
//!
//! Where the file lacks a node of a way, as in an extract that cuts ways at
//! its border, the way is cut there and the gap is not bridged.
//!
//! # What the tags decide
//!
//! The most specific access tag with a known value wins (`foot` over `access`
//! on foot; `motorcar`, `motor_vehicle`, `vehicle`, `access` by car), then the
//! `highway` class. Private ways are left out. Edges run up to a barrier the
//! profile cannot pass, and the node there is marked
//! [`blocked`](GraphNode::blocked): a router must not go through it.
//!
//! Not read: turn restrictions, conditional restrictions (`access:conditional`)
//! and limits that differ by direction (`maxspeed:forward`).

mod rules;
#[cfg(test)]
mod tests;
mod write;

use compact_str::CompactString;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use tracing::info;

use crate::locate::{LocateOptions, NodeLocations, locate_nodes};
use crate::model::{NodeBatch, NormalizedNode, NormalizedWay, RelationBatch, WayBatch};
use crate::pass2::{Pass2Options, Pass2Sink, run_pass2_with_options};
use crate::profile::IngestBuildProfile;
use crate::progress::{INGEST_CANCELLED, SharedIngestProgress};
use rules::Direction;

/// Who the graph is for: which ways it holds, in which directions, and the
/// speeds on them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GraphProfile {
    /// On foot: everything but motorways, cycleways and bridleways, unless
    /// tagged for walking. One-way streets run both ways.
    Walk,
    /// By bicycle: roads, cycleways, paths and tracks; footways only when
    /// tagged for cycling. Follows one-way streets, except where a
    /// contraflow lane or `oneway:bicycle=no` allows otherwise.
    Bike,
    /// By car: roads, service roads included; tracks only when tagged for
    /// motor vehicles.
    Drive,
}

impl std::str::FromStr for GraphProfile {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, String> {
        match name {
            "walk" => Ok(Self::Walk),
            "bike" => Ok(Self::Bike),
            "drive" => Ok(Self::Drive),
            _ => Err(format!(
                "unknown graph profile {name:?}: use walk, bike or drive"
            )),
        }
    }
}

/// The way tags an edge carries by default.
pub const DEFAULT_EDGE_TAGS: [&str; 3] = ["name", "ref", "surface"];

/// Settings for [`build_graph`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct GraphOptions {
    pub profile: GraphProfile,
    /// Way tags copied to each edge as they are, besides what the graph makes
    /// of the tags itself. Defaults to [`DEFAULT_EDGE_TAGS`].
    pub edge_tags: Vec<String>,
    /// Decode workers. Defaults to the build profile's worker count.
    pub worker_threads: Option<usize>,
}

impl GraphOptions {
    pub fn new(profile: GraphProfile) -> Self {
        Self {
            profile,
            edge_tags: DEFAULT_EDGE_TAGS.map(String::from).to_vec(),
            worker_threads: None,
        }
    }

    /// Replaces the way tags copied to each edge; see
    /// [`edge_tags`](Self::edge_tags).
    pub fn edge_tags<I>(mut self, keys: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<String>,
    {
        self.edge_tags = keys.into_iter().map(Into::into).collect();
        self
    }

    pub fn worker_threads(mut self, worker_threads: usize) -> Self {
        self.worker_threads = Some(worker_threads);
        self
    }
}

/// A node of a [`RoadGraph`].
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct GraphNode<'a> {
    /// The OSM node ID.
    pub id: i64,
    /// Degrees.
    pub lat: f64,
    /// Degrees.
    pub lng: f64,
    /// The value of the node's `barrier` tag.
    pub barrier: Option<&'a str>,
    /// Whether the barrier stops the graph's profile: a route may end here
    /// but not go through.
    pub blocked: bool,
}

/// An edge of a [`RoadGraph`].
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct GraphEdge<'a> {
    /// The positions of its ends among the graph's nodes
    /// ([`RoadGraph::node`]). Equal for a loop.
    pub source: usize,
    pub target: usize,
    /// The OSM ID of the way this is a piece of.
    pub way_id: i64,
    /// The way's `highway` value, or `ferry` or `shuttle_train`.
    pub highway: &'static str,
    /// Open from source to target only. Otherwise it is open both ways.
    pub oneway: bool,
    /// Along the geometry, on a sphere of 6,371,009 m radius.
    pub length_m: f64,
    /// The value of the access tag that lets the profile in, such as
    /// `destination`; `None` when the way's class alone does.
    pub access: Option<&'a str>,
    /// The `maxspeed` tag in km/h, when it is a number.
    pub maxspeed_kph: Option<f32>,
    /// An assumed speed in km/h: by car the limit, or a typical speed for the
    /// class; on foot and by bicycle a constant for the class.
    pub speed_kph: f32,
    graph: &'a RoadGraph,
    way: usize,
    shape: &'a [(i32, i32)],
    turned: bool,
}

impl<'a> GraphEdge<'a> {
    /// `(lat, lng)` in degrees from the source to the target, both included.
    pub fn shape(&self) -> impl ExactSizeIterator<Item = (f64, f64)> + 'a {
        let (shape, turned) = (self.shape, self.turned);
        (0..shape.len()).map(move |index| {
            let index = if turned {
                shape.len() - 1 - index
            } else {
                index
            };
            degrees(shape[index])
        })
    }

    /// The way's values for [`RoadGraph::edge_tag_keys`], in that order.
    pub fn tags(&self) -> impl ExactSizeIterator<Item = Option<&'a str>> + 'a {
        let graph = self.graph;
        let width = graph.tag_keys.len();
        graph.way_tags[self.way * width..(self.way + 1) * width]
            .iter()
            .map(|&value| graph.strings.get(value))
    }
}

/// What [`build_graph`] read and built.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct GraphMetrics {
    /// Ways the profile may use.
    pub ways: usize,
    /// Node references of those ways that the file has no node for.
    pub missing_node_refs: usize,
    pub read_ways_ms: u64,
    pub locate_nodes_ms: u64,
    /// Finding junctions and cutting the ways into edges.
    pub build_ms: u64,
}

/// A routable network, built by [`build_graph`]. Nodes are in the order of
/// their OSM IDs; edges in the order of the ways in the file.
#[derive(Debug, Default)]
pub struct RoadGraph {
    nodes: Vec<NodeRecord>,
    edges: Vec<EdgeRecord>,
    ways: Vec<WayRecord>,
    /// `tag_keys.len()` values for each way.
    way_tags: Vec<StringId>,
    tag_keys: Vec<String>,
    /// The located nodes of every way, in 1e-7 degrees: consecutive edges of a
    /// way share the point between them.
    shapes: Vec<(i32, i32)>,
    strings: Strings,
    metrics: GraphMetrics,
}

#[derive(Debug, Clone, Copy)]
struct NodeRecord {
    id: i64,
    location: (i32, i32),
    barrier: StringId,
    blocked: bool,
}

#[derive(Debug, Clone, Copy)]
struct EdgeRecord {
    /// In the way's direction: positions among the wanted node IDs while the
    /// graph is built, among its nodes afterwards.
    from: u32,
    to: u32,
    way: u32,
    shape_len: u32,
    shape_start: usize,
    length_m: f64,
}

#[derive(Debug, Clone, Copy)]
struct WayRecord {
    way_id: i64,
    class: &'static str,
    direction: Direction,
    access: StringId,
    maxspeed_kph: Option<f32>,
    speed_kph: f32,
}

impl RoadGraph {
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    /// The node at `index`, below [`node_count`](Self::node_count).
    ///
    /// # Panics
    ///
    /// When there is no such node.
    pub fn node(&self, index: usize) -> GraphNode<'_> {
        let node = &self.nodes[index];
        let (lat, lng) = degrees(node.location);
        GraphNode {
            id: node.id,
            lat,
            lng,
            barrier: self.strings.get(node.barrier),
            blocked: node.blocked,
        }
    }

    pub fn nodes(&self) -> impl ExactSizeIterator<Item = GraphNode<'_>> {
        (0..self.nodes.len()).map(|index| self.node(index))
    }

    /// The edge at `index`, below [`edge_count`](Self::edge_count).
    ///
    /// # Panics
    ///
    /// When there is no such edge.
    pub fn edge(&self, index: usize) -> GraphEdge<'_> {
        let edge = &self.edges[index];
        let way = &self.ways[edge.way as usize];
        let turned = way.direction == Direction::Backward;
        let (source, target) = if turned {
            (edge.to, edge.from)
        } else {
            (edge.from, edge.to)
        };
        GraphEdge {
            source: source as usize,
            target: target as usize,
            way_id: way.way_id,
            highway: way.class,
            oneway: way.direction != Direction::Both,
            length_m: edge.length_m,
            access: self.strings.get(way.access),
            maxspeed_kph: way.maxspeed_kph,
            speed_kph: way.speed_kph,
            graph: self,
            way: edge.way as usize,
            shape: &self.shapes[edge.shape_start..edge.shape_start + edge.shape_len as usize],
            turned,
        }
    }

    pub fn edges(&self) -> impl ExactSizeIterator<Item = GraphEdge<'_>> {
        (0..self.edges.len()).map(|index| self.edge(index))
    }

    /// The way tags each edge carries ([`GraphOptions::edge_tags`]), in the
    /// order [`GraphEdge::tags`] gives their values.
    pub fn edge_tag_keys(&self) -> &[String] {
        &self.tag_keys
    }

    pub fn metrics(&self) -> &GraphMetrics {
        &self.metrics
    }
}

/// Reads the network `options.profile` may use from `pbf_path`: the way blobs
/// once, then the node blobs once.
///
/// Keeps in memory about 8 bytes for each node reference of the kept ways and
/// 40 for each edge; while it builds, about 40 more for each node of those
/// ways.
pub fn build_graph<F, C>(
    pbf_path: &Path,
    build_profile: IngestBuildProfile,
    options: GraphOptions,
    mut on_progress: F,
    should_cancel: C,
) -> Result<RoadGraph, String>
where
    F: FnMut(SharedIngestProgress),
    C: Fn() -> bool,
{
    write::check_tag_keys(&options.edge_tags)?;
    let profile = options.profile;
    let mut pass2 = Pass2Options::new()
        .skip_nodes()
        .skip_relations()
        .keep_ways_where(Arc::new(move |way| {
            rules::usable(profile, &way.tags).is_some()
        }));
    let mut locate = LocateOptions::new().keep_nodes(|tags| tags.contains_key("barrier"));
    if let Some(worker_threads) = options.worker_threads {
        pass2 = pass2.worker_threads(worker_threads);
        locate = locate.worker_threads(worker_threads);
    }

    let started = Instant::now();
    let mut ways = Ways {
        profile,
        tag_keys: options.edge_tags,
        records: Vec::new(),
        tags: Vec::new(),
        refs: Vec::new(),
        refs_ends: Vec::new(),
        strings: Strings::default(),
    };
    run_pass2_with_options(
        pbf_path,
        build_profile,
        pass2,
        &mut ways,
        &mut on_progress,
        &should_cancel,
    )?;
    let read_ways_ms = started.elapsed().as_millis() as u64;

    let finding = Instant::now();
    let (node_ids, junctions) = distinct_nodes(&ways.refs);
    let mut build_ms = finding.elapsed().as_millis() as u64;
    if should_cancel() {
        return Err(INGEST_CANCELLED.to_string());
    }

    let locating = Instant::now();
    let located = locate_nodes(
        pbf_path,
        build_profile,
        node_ids,
        locate,
        &mut on_progress,
        &should_cancel,
    )?;
    let locate_nodes_ms = locating.elapsed().as_millis() as u64;

    let building = Instant::now();
    let mut graph = cut_ways(ways, junctions, &located.locations, &located.tagged_nodes)?;
    build_ms += building.elapsed().as_millis() as u64;
    if should_cancel() {
        return Err(INGEST_CANCELLED.to_string());
    }
    graph.metrics.read_ways_ms = read_ways_ms;
    graph.metrics.locate_nodes_ms = locate_nodes_ms;
    graph.metrics.build_ms = build_ms;
    info!(
        ?profile,
        nodes = graph.nodes.len(),
        edges = graph.edges.len(),
        ways = graph.metrics.ways,
        missing_node_refs = graph.metrics.missing_node_refs,
        read_ways_ms,
        locate_nodes_ms,
        build_ms,
        "Built graph"
    );
    Ok(graph)
}

/// The kept ways, gathered from pass 2.
struct Ways {
    profile: GraphProfile,
    tag_keys: Vec<String>,
    records: Vec<WayRecord>,
    tags: Vec<StringId>,
    /// The node IDs of every way, one after another, without a node that
    /// directly repeats the one before it.
    refs: Vec<i64>,
    /// Where each way's node IDs end in `refs`.
    refs_ends: Vec<usize>,
    strings: Strings,
}

impl Ways {
    fn push(&mut self, way: &NormalizedWay) {
        let Some(usable) = rules::usable(self.profile, &way.tags) else {
            return;
        };
        self.records.push(WayRecord {
            way_id: way.way_id,
            class: usable.class,
            direction: usable.direction,
            access: self.strings.intern(usable.access),
            maxspeed_kph: usable.maxspeed_kph,
            speed_kph: usable.speed_kph,
        });
        for key in &self.tag_keys {
            self.tags.push(self.strings.intern(way.tags.get(key)));
        }
        let start = self.refs.len();
        for &node_id in &way.node_ids {
            if self.refs[start..].last() != Some(&node_id) {
                self.refs.push(node_id);
            }
        }
        self.refs_ends.push(self.refs.len());
    }
}

impl Pass2Sink for Ways {
    fn on_relation_batch(&mut self, _batch: RelationBatch) -> Result<(), String> {
        Ok(())
    }

    fn on_way_batch(&mut self, batch: WayBatch) -> Result<(), String> {
        batch.ways.iter().for_each(|way| self.push(way));
        Ok(())
    }

    fn on_node_batch(&mut self, _batch: NodeBatch) -> Result<(), String> {
        Ok(())
    }
}

/// The distinct IDs in `refs`, sorted, and which of them appear more than
/// once: where ways meet, or one passes twice.
fn distinct_nodes(refs: &[i64]) -> (Vec<i64>, Bits) {
    let mut ids = refs.to_vec();
    ids.par_sort_unstable();
    let mut repeated = Bits::new(ids.len());
    let mut distinct = 0;
    for index in 0..ids.len() {
        if distinct > 0 && ids[distinct - 1] == ids[index] {
            repeated.set(distinct - 1);
        } else {
            ids[distinct] = ids[index];
            distinct += 1;
        }
    }
    ids.truncate(distinct);
    (ids, repeated)
}

/// Cuts the ways into edges at the nodes `cuts` marks (by position in the
/// located IDs), at barriers and where a node is missing.
fn cut_ways(
    ways: Ways,
    mut cuts: Bits,
    locations: &NodeLocations,
    barriers: &[NormalizedNode],
) -> Result<RoadGraph, String> {
    let Ways {
        profile,
        tag_keys,
        records,
        tags: way_tags,
        refs,
        refs_ends,
        mut strings,
    } = ways;
    // Positions of nodes and ways are held as `u32`.
    if u32::try_from(locations.len().max(records.len())).is_err() {
        return Err("the network has too many nodes for one graph".to_string());
    }

    let mut barrier_at: FxHashMap<u32, (StringId, bool)> = FxHashMap::default();
    let mut cursor = locations.cursor();
    for node in barriers {
        if let Some(position) = cursor.position(node.node_id) {
            cuts.set(position);
            // The first of a repeated node, as for its location.
            barrier_at.entry(position as u32).or_insert_with(|| {
                (
                    strings.intern(node.tags.get("barrier")),
                    rules::blocks(profile, &node.tags),
                )
            });
        }
    }

    let mut shapes: Vec<(i32, i32)> = Vec::with_capacity(refs.len());
    let mut edges: Vec<EdgeRecord> = Vec::new();
    let mut is_end = Bits::new(locations.len());
    let mut missing_node_refs = 0;
    let mut way_start = 0;
    for (way, &way_end) in refs_ends.iter().enumerate() {
        // The piece being followed: where it starts, and the last node on it.
        let mut piece: Option<Piece> = None;
        let mut finish = |piece: Piece, shape_end: usize| {
            // A lone node between two gaps is no edge.
            if piece.last != piece.first || shape_end - piece.shape_start > 1 {
                is_end.set(piece.first as usize);
                is_end.set(piece.last as usize);
                edges.push(EdgeRecord {
                    from: piece.first,
                    to: piece.last,
                    way: way as u32,
                    shape_len: (shape_end - piece.shape_start) as u32,
                    shape_start: piece.shape_start,
                    length_m: piece.length_m,
                });
            }
        };
        for &node_id in &refs[way_start..way_end] {
            let found = cursor
                .position(node_id)
                .and_then(|position| Some((position, locations.at(position)?)));
            let Some((position, location)) = found else {
                missing_node_refs += 1;
                if let Some(piece) = piece.take() {
                    finish(piece, shapes.len());
                }
                continue;
            };
            if let Some(piece) = &mut piece {
                piece.length_m += distance_m(shapes[shapes.len() - 1], location);
                piece.last = position as u32;
            }
            shapes.push(location);
            let start = Piece {
                first: position as u32,
                last: position as u32,
                shape_start: shapes.len() - 1,
                length_m: 0.0,
            };
            match piece {
                None => piece = Some(start),
                Some(done) if cuts.get(position) => {
                    finish(done, shapes.len());
                    piece = Some(start);
                }
                Some(_) => {}
            }
        }
        if let Some(piece) = piece {
            finish(piece, shapes.len());
        }
        way_start = way_end;
    }
    drop(refs);

    let mut nodes = Vec::new();
    let mut node_index = vec![0u32; locations.len()];
    for (position, &id) in locations.node_ids().iter().enumerate() {
        if !is_end.get(position) {
            continue;
        }
        let Some(location) = locations.at(position) else {
            continue;
        };
        let (barrier, blocked) = barrier_at
            .get(&(position as u32))
            .copied()
            .unwrap_or_default();
        node_index[position] = nodes.len() as u32;
        nodes.push(NodeRecord {
            id,
            location,
            barrier,
            blocked,
        });
    }
    for edge in &mut edges {
        edge.from = node_index[edge.from as usize];
        edge.to = node_index[edge.to as usize];
    }
    Ok(RoadGraph {
        nodes,
        edges,
        metrics: GraphMetrics {
            ways: records.len(),
            missing_node_refs,
            ..GraphMetrics::default()
        },
        ways: records,
        way_tags,
        tag_keys,
        shapes,
        strings,
    })
}

/// A piece of a way that is becoming an edge.
struct Piece {
    first: u32,
    last: u32,
    shape_start: usize,
    length_m: f64,
}

fn degrees((lat, lng): (i32, i32)) -> (f64, f64) {
    // Dividing gives the double nearest to the decimal, so that it prints as
    // written in OSM.
    (f64::from(lat) / 1e7, f64::from(lng) / 1e7)
}

/// The great-circle distance between two points in 1e-7 degrees, on the sphere
/// OSMnx uses.
fn distance_m(from: (i32, i32), to: (i32, i32)) -> f64 {
    const EARTH_RADIUS_M: f64 = 6_371_009.0;
    let radians = |units: i32| (f64::from(units) / 1e7).to_radians();
    let (from_lat, to_lat) = (radians(from.0), radians(to.0));
    let half_lat = (to_lat - from_lat) / 2.0;
    let half_lng = (radians(to.1) - radians(from.1)) / 2.0;
    let a = half_lat.sin().powi(2) + from_lat.cos() * to_lat.cos() * half_lng.sin().powi(2);
    2.0 * EARTH_RADIUS_M * a.sqrt().min(1.0).asin()
}

/// A string in [`Strings`]; 0 is no string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
struct StringId(u32);

/// Tag values, each held once: a street's name repeats on every way of it.
#[derive(Debug, Default)]
struct Strings {
    values: Vec<CompactString>,
    ids: FxHashMap<CompactString, StringId>,
}

impl Strings {
    fn intern(&mut self, value: Option<&str>) -> StringId {
        let Some(value) = value else {
            return StringId::default();
        };
        if let Some(&id) = self.ids.get(value) {
            return id;
        }
        self.values.push(value.into());
        let id = StringId(self.values.len() as u32);
        self.ids.insert(value.into(), id);
        id
    }

    fn get(&self, id: StringId) -> Option<&str> {
        let index = (id.0 as usize).checked_sub(1)?;
        Some(self.values[index].as_str())
    }
}

#[derive(Debug)]
struct Bits(Vec<u64>);

impl Bits {
    fn new(len: usize) -> Self {
        Self(vec![0; len.div_ceil(64)])
    }

    fn set(&mut self, index: usize) {
        self.0[index / 64] |= 1 << (index % 64);
    }

    fn get(&self, index: usize) -> bool {
        self.0[index / 64] & (1 << (index % 64)) != 0
    }
}
