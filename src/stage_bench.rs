//! Stage-level benchmarks: the cost of each step between a PBF's bytes and
//! the objects a pass hands out, measured on their own.
//!
//! [`run`] reads every data blob of a file once, on a pool of threads, and
//! times each stage of its decoding separately: inflating, framing the
//! block's groups, walking the objects with and without their tags, and, for
//! the splitter's write path, encoding them again and deflating the result
//! with the two zlib implementations the crate links. Times are CPU seconds
//! summed over the threads, so a stage's share of a pass doesn't depend on
//! how many threads ran it; `examples/bench_stages.rs` prints them.
//!
//! This is a measuring tool for the crate's own work, not part of its API:
//! the stages are the crate's internal ones and change with them.

use crate::RelationMemberType;
use crate::blob_index::{BlobLocation, PbfBlobIndex};
use crate::changes::SplitCompression;
use crate::changes::split_encode::{
    self, Framer, Kind, Member, ShardEncoder, encode_refs, normalize_tags,
};
use crate::osm_block::{Block, Decoding, Group, for_each_node};
use crate::tags::Repeat;
use memmap2::Mmap;
use rayon::prelude::*;
use serde::Serialize;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

/// The stages [`run`] times, in the order each blob goes through them.
pub const STAGES: [&str; 8] = [
    "inflate",
    "frame",
    "walk",
    "tags",
    "encode",
    "deflate_zlib_rs_1",
    "deflate_libdeflate_1",
    "deflate_libdeflate_6",
];

/// What [`run`] measured for the blobs holding one kind of object.
#[derive(Debug, Clone, Default, Serialize)]
pub struct KindStages {
    pub blobs: u64,
    pub objects: u64,
    pub compressed_bytes: u64,
    pub inflated_bytes: u64,
    /// Bytes of the blocks [`ShardEncoder`] wrote again, uncompressed.
    pub encoded_bytes: u64,
    /// Those blocks deflated: zlib-rs at level 1, libdeflate at 1 and 6.
    pub deflated_bytes: [u64; 3],
    /// CPU seconds per stage, as [`STAGES`] names them.
    pub seconds: [f64; STAGES.len()],
}

/// [`run`]'s report: the index scan, then each kind's stages.
#[derive(Debug, Clone, Default, Serialize)]
pub struct StageReport {
    pub file_bytes: u64,
    pub threads: usize,
    /// Walking the blob framing ([`PbfBlobIndex::scan`]), on one thread.
    pub scan_seconds: f64,
    pub wall_seconds: f64,
    pub nodes: KindStages,
    pub ways: KindStages,
    pub relations: KindStages,
}

impl StageReport {
    fn kind(&mut self, kind: Kind) -> &mut KindStages {
        match kind {
            Kind::Nodes => &mut self.nodes,
            Kind::Ways => &mut self.ways,
            Kind::Relations => &mut self.relations,
        }
    }
}

/// Times each stage over every data blob of `path`, on the current rayon
/// pool. `encode` turns the encode and deflate stages on; they cost more
/// than the rest together.
pub fn run(path: &Path, encode: bool) -> Result<StageReport, String> {
    let started = Instant::now();
    let index = PbfBlobIndex::scan(path).map_err(|error| error.to_string())?;
    let scan_seconds = started.elapsed().as_secs_f64();
    let file = File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
    // SAFETY: read only, for the duration of this call.
    let map =
        unsafe { Mmap::map(&file) }.map_err(|error| format!("{}: {error}", path.display()))?;
    let report = Mutex::new(StageReport {
        file_bytes: index.file_len(),
        threads: rayon::current_num_threads(),
        scan_seconds,
        ..StageReport::default()
    });
    let walked = Instant::now();
    index.data_blobs().par_iter().try_for_each_init(
        || flate2::Decompress::new(true),
        |inflater, location| {
            let (kind, stages) = blob_stages(&map, location, inflater, encode)?;
            let mut report = report.lock().map_err(|_| "stage report".to_string())?;
            let into = report.kind(kind);
            into.blobs += 1;
            into.objects += stages.objects;
            into.compressed_bytes += stages.compressed_bytes;
            into.inflated_bytes += stages.inflated_bytes;
            into.encoded_bytes += stages.encoded_bytes;
            for (into, from) in into.deflated_bytes.iter_mut().zip(stages.deflated_bytes) {
                *into += from;
            }
            for (into, from) in into.seconds.iter_mut().zip(stages.seconds) {
                *into += from;
            }
            Ok::<(), String>(())
        },
    )?;
    let mut report = report
        .into_inner()
        .map_err(|_| "stage report".to_string())?;
    report.wall_seconds = walked.elapsed().as_secs_f64();
    Ok(report)
}

/// One blob's measurements, and the kind of its first object.
fn blob_stages(
    map: &[u8],
    location: &BlobLocation,
    inflater: &mut flate2::Decompress,
    encode: bool,
) -> Result<(Kind, KindStages), String> {
    let mut out = KindStages {
        compressed_bytes: u64::from(location.payload_len),
        ..KindStages::default()
    };
    let mut clock = Instant::now();
    let mut lap = |out: &mut KindStages, stage: usize| {
        let now = Instant::now();
        out.seconds[stage] += (now - clock).as_secs_f64();
        clock = now;
    };
    let bytes = split_encode::read_block(map, location, inflater)?;
    out.inflated_bytes = bytes.len() as u64;
    lap(&mut out, 0);
    let block = Block::decode_with(&bytes, Decoding::Wire)?;
    lap(&mut out, 1);

    // The kind: the first group's.
    let mut kind = Kind::Nodes;
    for group in block.each_group() {
        match group {
            Group::Ways(ways) if !ways.is_empty() => {
                kind = Kind::Ways;
                break;
            }
            Group::View(view) if !view.ways.is_empty() => {
                kind = Kind::Ways;
                break;
            }
            Group::View(view) if !view.relations.is_empty() => {
                kind = Kind::Relations;
                break;
            }
            Group::View(view) if !view.nodes.is_empty() || !view.dense.id.is_empty() => break,
            Group::Dense(dense) if dense.has_ids() => break,
            _ => {}
        }
    }

    // Walk: ids, coordinates, refs and members; no strings.
    let mut pairs = Vec::new();
    let mut node_ids = Vec::new();
    let mut members = Vec::new();
    let mut check = 0i64;
    match kind {
        Kind::Nodes => {
            for group in block.each_group() {
                for_each_node(&block, group, false, &mut pairs, |node, _, _| {
                    out.objects += 1;
                    check = check
                        .wrapping_add(node.id)
                        .wrapping_add(i64::from(node.decimicro_lat ^ node.decimicro_lon));
                    Ok(())
                })?;
            }
        }
        Kind::Ways => {
            for way in ways_of(&block) {
                out.objects += 1;
                way.node_ids(&block, &mut node_ids)?;
                check = check
                    .wrapping_add(way.id())
                    .wrapping_add(node_ids.len() as i64);
            }
        }
        Kind::Relations => {
            for group in block.groups() {
                for relation in group.relations.iter() {
                    out.objects += 1;
                    relation_members(&block, relation, false, &mut members)?;
                    check = check
                        .wrapping_add(relation.id)
                        .wrapping_add(members.len() as i64);
                }
            }
        }
    }
    std::hint::black_box(check);
    lap(&mut out, 2);

    // Tags: every object's resolved against the string table.
    let mut count = 0usize;
    match kind {
        Kind::Nodes => {
            for group in block.each_group() {
                for_each_node(&block, group, true, &mut pairs, |_, pairs, _| {
                    count += pairs.len();
                    Ok(())
                })?;
            }
        }
        Kind::Ways => {
            for way in ways_of(&block) {
                way.tags(&block, &mut pairs)?;
                count += pairs.len();
            }
        }
        Kind::Relations => {
            for group in block.groups() {
                for relation in group.relations.iter() {
                    block.tag_pairs(&relation.keys, &relation.vals, &mut pairs)?;
                    relation_members(&block, relation, true, &mut members)?;
                    count += pairs.len() + members.len();
                }
            }
        }
    }
    std::hint::black_box(count);
    lap(&mut out, 3);
    if !encode {
        return Ok((kind, out));
    }

    // Encode: every object into one shard's blocks, uncompressed.
    let mut framer = Framer::new(SplitCompression::Raw);
    let mut encoder = ShardEncoder::new(kind);
    let mut tags = Vec::new();
    let mut refs = Vec::new();
    let (mut memids, mut types) = (Vec::new(), Vec::new());
    match kind {
        Kind::Nodes => {
            for group in block.each_group() {
                for_each_node(&block, group, true, &mut pairs, |node, pairs, repeat| {
                    normalize_tags(pairs, repeat, &mut tags);
                    encoder.node(
                        &mut framer,
                        node.id,
                        node.decimicro_lat,
                        node.decimicro_lon,
                        &tags,
                    )
                })?;
            }
        }
        Kind::Ways => {
            for way in ways_of(&block) {
                way.node_ids(&block, &mut node_ids)?;
                way.tags(&block, &mut pairs)?;
                normalize_tags(&pairs, Repeat::FirstWins, &mut tags);
                encode_refs(&node_ids, &mut refs);
                encoder.way(&mut framer, way.id(), &tags, &refs)?;
            }
        }
        Kind::Relations => {
            for group in block.groups() {
                for relation in group.relations.iter() {
                    relation_members(&block, relation, true, &mut members)?;
                    block.tag_pairs(&relation.keys, &relation.vals, &mut pairs)?;
                    normalize_tags(&pairs, Repeat::FirstWins, &mut tags);
                    encoder.relation(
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
    let frames = encoder.finish(&mut framer)?;
    out.encoded_bytes = frames.iter().map(|frame| frame.len() as u64).sum();
    lap(&mut out, 4);

    // Deflate the encoded blocks three ways.
    let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(1));
    for frame in &frames {
        zlib.write_all(frame).map_err(|error| error.to_string())?;
        let compressed = zlib
            .reset(Vec::with_capacity(frame.len() / 2))
            .map_err(|error| error.to_string())?;
        out.deflated_bytes[0] += compressed.len() as u64;
    }
    lap(&mut out, 5);
    for (slot, level) in [(1usize, 1), (2, 6)] {
        let mut compressor = libdeflater::Compressor::new(
            libdeflater::CompressionLvl::new(level).map_err(|_| "level".to_string())?,
        );
        let mut buffer = Vec::new();
        for frame in &frames {
            buffer.resize(compressor.zlib_compress_bound(frame.len()), 0);
            let written = compressor
                .zlib_compress(frame, &mut buffer)
                .map_err(|error| error.to_string())?;
            out.deflated_bytes[slot] += written as u64;
        }
        lap(&mut out, 4 + slot + 1);
    }
    Ok((kind, out))
}

/// The ways of a block, from the wire or from views.
enum AnyWay<'b, 'a> {
    View(&'b crate::osm_block::proto::OSMPBF::__buffa::view::WayView<'a>),
    Plain(&'b crate::osm_block::PlainWay<'a>),
}

impl<'b, 'a> AnyWay<'b, 'a> {
    fn id(&self) -> i64 {
        match self {
            Self::View(way) => way.id,
            Self::Plain(way) => way.id,
        }
    }

    fn node_ids(&self, block: &Block<'a>, out: &mut Vec<i64>) -> Result<(), String> {
        match self {
            Self::View(way) => {
                block.way_node_ids(way, out);
                Ok(())
            }
            Self::Plain(way) => way.node_ids(out),
        }
    }

    fn tags<'s>(
        &self,
        block: &'s Block<'a>,
        pairs: &mut Vec<crate::osm_block::TagPair<'s>>,
    ) -> Result<(), String> {
        match self {
            Self::View(way) => block.tag_pairs(&way.keys, &way.vals, pairs),
            Self::Plain(way) => block.plain_tag_pairs(way, pairs),
        }
    }
}

fn ways_of<'b, 'a>(block: &'b Block<'a>) -> impl Iterator<Item = AnyWay<'b, 'a>> {
    block.each_group().flat_map(|group| {
        let (views, plain): (&'b [_], &'b [_]) = match group {
            Group::View(group) => (&group.ways[..], &[][..]),
            Group::Ways(ways) => (&[][..], ways),
            Group::Dense(_) => (&[][..], &[][..]),
        };
        views
            .iter()
            .map(AnyWay::View)
            .chain(plain.iter().map(AnyWay::Plain))
    })
}

fn relation_members<'s>(
    block: &'s Block<'_>,
    relation: &crate::osm_block::proto::OSMPBF::__buffa::view::RelationView<'_>,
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
