//! A PBF's blob index kept in a file beside it, so that the passes over a
//! large file need not walk its framing again.
//!
//! [`PbfBlobIndex::scan`] reads every frame header of the file. On a file
//! larger than memory and cold in the page cache, that reads the whole file
//! from disk: 88 s of Europe's 12-minute split. [`PreparedIndex::build`]
//! takes the same index from one front-to-back read of the bytes, a
//! download as it arrives included (`examples/index_pbf.rs` reads standard
//! input and writes the file on the way), and [`PreparedIndex::write`]
//! keeps it for the passes that come later.
//!
//! Since that read decompresses every block, the prepared index holds more
//! than the scan finds:
//!
//! - what each blob actually holds, and the first and last id of each kind
//!   of object in it ([`BlobFacts`]), so that a pass looking for given ids
//!   reads only the blobs whose ranges reach them
//!   ([`PreparedIndex::blobs_with_ids`]);
//! - optionally the node histogram the balanced split samples, so that
//!   [`split_pbf_with_index`](crate::changes::split_pbf_with_index) skips
//!   both the scan and the sampling;
//! - optionally, with [`PreparedIndex::build_to`], the map cell of every
//!   node, about two bytes for each run of nodes in one cell, from which that
//!   split tells the nodes' shards without reading the node blobs.
//!
//! The file names the PBF by its length and a hash of its first and last
//! MiB; [`PreparedIndex::read`] refuses an index whose PBF has changed.

use crate::blob_index::{
    BlobLocation, BlockContents, ClassifySummary, ObjectKind, PbfBlobIndex, PbfFileHeader,
    block_contents, header_from_block,
};
use crate::changes::split::{Cells, block_cells, histogram_of};
use crate::node_cells::{self, NodeCells};
use crate::osm_block::proto::OSMPBF::{BlobHeader, HeaderBlock};
use crate::osm_block::{Block, Decoding, Group, for_each_node};
use buffa::Message as _;
use std::collections::BTreeMap;
use std::fs::File;
use std::hash::Hasher as _;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MAGIC: &[u8; 8] = b"OSMPBFIX";
const VERSION: u32 = 1;
/// The version of an index with node cells: they follow the version, and the
/// rest follows them, ending with where it begins.
const VERSION_WITH_CELLS: u32 = 2;
/// The magic and the version.
const PREFIX_BYTES: u64 = 12;
/// The bytes at each end of the PBF its fingerprint hashes.
const FINGERPRINT_BYTES: usize = 1 << 20;

/// What one data blob holds, from decompressing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobFacts {
    /// The kinds of object the blob holds, exactly.
    pub contents: BlockContents,
    /// The smallest and largest id of its nodes, ways and relations.
    pub ids: [Option<(i64, i64)>; 3],
}

impl BlobFacts {
    fn kind_index(kind: ObjectKind) -> usize {
        match kind {
            ObjectKind::Node => 0,
            ObjectKind::Way => 1,
            ObjectKind::Relation => 2,
        }
    }

    /// Its ids of `kind`, smallest and largest.
    pub fn ids(&self, kind: ObjectKind) -> Option<(i64, i64)> {
        self.ids[Self::kind_index(kind)]
    }
}

/// The node histogram of a balanced split: node counts on 0.05-degree cells,
/// from every `stride`th blob, as
/// [`node_histogram`](crate::changes::node_histogram) takes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeHistogram {
    pub stride: usize,
    /// Cell centres, in 1e-7 degrees, and node counts.
    pub cells: Vec<(i32, i32, u64)>,
}

/// A blob index taken from one read of a PBF, with what each blob holds.
#[derive(Debug, Clone)]
pub struct PreparedIndex {
    index: PbfBlobIndex,
    summary: ClassifySummary,
    facts: Vec<BlobFacts>,
    histogram: Option<NodeHistogram>,
    header_location: (u64, u32),
    fingerprint: u64,
    node_cells: Option<NodeCells>,
}

/// Writes the blobs' node cells to the index file in blob order, as the
/// workers get done with them.
struct CellsWriter {
    out: BufWriter<File>,
    lens: Vec<u32>,
    /// Cells of blobs whose turn has not come.
    waiting: BTreeMap<usize, Vec<u8>>,
    /// Some blob's ids do not rise, so there are no cells to be had.
    given_up: bool,
}

impl CellsWriter {
    fn push(&mut self, index: usize, cells: Option<Vec<u8>>) -> Result<(), String> {
        let Some(cells) = cells.filter(|_| !self.given_up) else {
            self.given_up = true;
            self.waiting.clear();
            return Ok(());
        };
        self.waiting.insert(index, cells);
        while let Some(cells) = self.waiting.remove(&self.lens.len()) {
            self.out
                .write_all(&cells)
                .map_err(|error| error.to_string())?;
            self.lens.push(cells.len() as u32);
        }
        Ok(())
    }
}

impl PreparedIndex {
    /// Where [`write`](Self::write) puts the index of `pbf` by default:
    /// beside it, `.idx` added to its name.
    pub fn default_path(pbf: &Path) -> PathBuf {
        let mut name = pbf.as_os_str().to_owned();
        name.push(".idx");
        PathBuf::from(name)
    }

    /// Indexes the PBF `reader` reads, front to back, decompressing every
    /// blob on the current rayon pool; every byte read is written to `tee`
    /// as well, if given (a download kept as it arrives). With `stride`, the
    /// node histogram of a balanced split is taken too.
    pub fn build(
        reader: impl Read,
        tee: Option<&mut dyn Write>,
        stride: Option<usize>,
    ) -> Result<Self, String> {
        Self::build_with(reader, tee, stride, None)
    }

    /// [`build`](Self::build), writing the index to `path` as
    /// [`write`](Self::write) does, with the map cell of every node in it:
    /// they are too many to hold until then (Europe: about a gigabyte).
    /// A PBF whose node ids do not rise gets an index without them.
    pub fn build_to(
        reader: impl Read,
        tee: Option<&mut dyn Write>,
        stride: Option<usize>,
        path: &Path,
    ) -> Result<Self, String> {
        let fail = |error: std::io::Error| format!("{}: {error}", path.display());
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .map_err(fail)?;
        let mut out = BufWriter::with_capacity(1 << 20, file);
        out.write_all(MAGIC)
            .and_then(|()| out.write_all(&VERSION_WITH_CELLS.to_le_bytes()))
            .map_err(fail)?;
        let cells = Mutex::new(CellsWriter {
            out,
            lens: Vec::new(),
            waiting: BTreeMap::new(),
            given_up: false,
        });
        let mut prepared = Self::build_with(reader, tee, stride, Some(&cells))?;
        let cells = cells.into_inner().map_err(|_| "node cells".to_string())?;
        if cells.given_up {
            drop(cells);
            prepared.write(path)?;
            return Ok(prepared);
        }
        let file = cells.out.into_inner().map_err(|error| fail(error.into()))?;
        prepared.node_cells = Some(NodeCells {
            file: Arc::new(file),
            start: PREFIX_BYTES,
            lens: cells.lens,
        });
        let cells = prepared.node_cells.as_ref().expect("just set");
        // The file's place is past the cells.
        (&*cells.file)
            .write_all(&prepared.tail(PREFIX_BYTES + cells.bytes()))
            .map_err(fail)?;
        Ok(prepared)
    }

    fn build_with(
        reader: impl Read,
        mut tee: Option<&mut dyn Write>,
        stride: Option<usize>,
        cells: Option<&Mutex<CellsWriter>>,
    ) -> Result<Self, String> {
        let node_cells = cells;
        let stride = stride.map(|stride| stride.max(1));
        let mut reader = BufReader::with_capacity(8 << 20, reader);
        let mut ends = Ends::default();
        let threads = rayon::current_num_threads();
        let (send, receive) = crossbeam_channel::bounded::<(usize, Vec<u8>)>(4 * threads);
        let facts: Mutex<Vec<Option<Result<BlobFacts, String>>>> = Mutex::new(Vec::new());
        let total: Mutex<Cells> = Mutex::new(Cells::default());
        let mut header = None;
        let mut locations = Vec::new();
        let mut offset = 0u64;
        let read: Result<(), String> = std::thread::scope(|scope| {
            let (facts, total) = (&facts, &total);
            scope.spawn(move || {
                rayon::scope(|workers| {
                    for _ in 0..threads {
                        let receive = receive.clone();
                        workers.spawn(move |_| {
                            let mut inflater = flate2::Decompress::new(true);
                            for (index, payload) in receive {
                                let sample = stride.is_some_and(|stride| index % stride == 0);
                                let outcome = blob_facts(
                                    &payload,
                                    index,
                                    &mut inflater,
                                    sample,
                                    node_cells.is_some(),
                                );
                                let outcome = outcome.and_then(|(facts, cells, runs)| {
                                    if let Some(node_cells) = node_cells {
                                        node_cells
                                            .lock()
                                            .map_err(|_| "node cells".to_string())?
                                            .push(index, runs)?;
                                    }
                                    if let Some(cells) = cells
                                        && let Ok(mut total) = total.lock()
                                    {
                                        for (cell, count) in cells {
                                            *total.entry(cell).or_insert(0) += count;
                                        }
                                    }
                                    Ok(facts)
                                });
                                if let Ok(mut facts) = facts.lock() {
                                    if facts.len() <= index {
                                        facts.resize(index + 1, None);
                                    }
                                    facts[index] = Some(outcome);
                                }
                            }
                        });
                    }
                });
            });
            let mut frame = Vec::new();
            loop {
                frame.clear();
                let mut length = [0u8; 4];
                let got = read_up_to(&mut reader, &mut length)?;
                if got == 0 {
                    break;
                }
                if got < 4 {
                    return Err(format!("the PBF ends mid-frame at byte {offset}"));
                }
                let header_len = u32::from_be_bytes(length) as usize;
                if header_len == 0 || header_len > 64 * 1024 {
                    return Err(format!(
                        "a blob header of {header_len} bytes at byte {offset}"
                    ));
                }
                frame.extend_from_slice(&length);
                frame.resize(4 + header_len, 0);
                read_exact(&mut reader, &mut frame[4..], offset)?;
                let blob_header = BlobHeader::decode_from_slice(&frame[4..])
                    .map_err(|error| format!("blob header at byte {offset}: {error}"))?;
                let payload_len = usize::try_from(blob_header.datasize)
                    .ok()
                    .filter(|len| *len <= 64 << 20)
                    .ok_or_else(|| format!("a blob of {} bytes", blob_header.datasize))?;
                let mut payload = vec![0u8; payload_len];
                read_exact(&mut reader, &mut payload, offset)?;
                let payload_offset = offset + frame.len() as u64;
                for bytes in [&frame[..], &payload[..]] {
                    ends.add(bytes);
                    if let Some(tee) = tee.as_mut() {
                        tee.write_all(bytes).map_err(|error| error.to_string())?;
                    }
                }
                offset = payload_offset + payload_len as u64;
                match blob_header.r#type.as_str() {
                    "OSMData" => {
                        let index = locations.len();
                        locations.push(BlobLocation {
                            index,
                            payload_offset,
                            payload_len: payload_len as u32,
                        });
                        send.send((index, payload))
                            .map_err(|_| "the index workers stopped".to_string())?;
                    }
                    "OSMHeader" if header.is_none() => {
                        let bytes = inflate(&payload, 0, &mut flate2::Decompress::new(true))?;
                        let block = HeaderBlock::decode_from_slice(&bytes)
                            .map_err(|error| format!("OSMHeader: {error}"))?;
                        header = Some((
                            header_from_block(block),
                            (payload_offset, payload_len as u32),
                        ));
                    }
                    _ => {}
                }
            }
            drop(send);
            Ok(())
        });
        read?;
        if let Some(tee) = tee.as_mut() {
            tee.flush().map_err(|error| error.to_string())?;
        }
        let (header, header_location) = header.ok_or("the PBF has no OSMHeader block")?;
        let facts = facts
            .into_inner()
            .map_err(|_| "index facts".to_string())?
            .into_iter()
            .map(|outcome| outcome.unwrap_or_else(|| Err("a blob was not indexed".into())))
            .collect::<Result<Vec<_>, _>>()?;
        if facts.len() != locations.len() {
            return Err("a blob was not indexed".into());
        }
        let histogram = stride.map(|stride| NodeHistogram {
            stride,
            cells: sorted(histogram_of([total.into_inner().unwrap_or_default()])),
        });
        let known: Vec<BlockContents> = facts.iter().map(|facts| facts.contents).collect();
        let (index, summary) = PbfBlobIndex::from_known(header, locations, &known, offset);
        Ok(Self {
            index,
            summary,
            facts,
            histogram,
            header_location,
            fingerprint: ends.fingerprint(offset),
            node_cells: None,
        })
    }

    /// [`build`](Self::build) from a file.
    pub fn build_file(pbf: &Path, stride: Option<usize>) -> Result<Self, String> {
        let file = File::open(pbf).map_err(|error| format!("{}: {error}", pbf.display()))?;
        Self::build(file, None, stride)
    }

    /// The blob index, its content flags as [`PbfBlobIndex::classify`]
    /// would set them.
    pub fn index(&self) -> &PbfBlobIndex {
        &self.index
    }

    pub fn summary(&self) -> ClassifySummary {
        self.summary
    }

    /// What each data blob holds, by its index.
    pub fn facts(&self) -> &[BlobFacts] {
        &self.facts
    }

    pub fn histogram(&self) -> Option<&NodeHistogram> {
        self.histogram.as_ref()
    }

    pub(crate) fn node_cells(&self) -> Option<&NodeCells> {
        self.node_cells.as_ref()
    }

    /// The blobs holding an object of `kind` whose id range reaches one of
    /// `ids`, in file order. `ids` must be sorted.
    pub fn blobs_with_ids<'a>(
        &'a self,
        kind: ObjectKind,
        ids: &'a [i64],
    ) -> impl Iterator<Item = &'a BlobLocation> + 'a {
        self.index
            .data_blobs()
            .iter()
            .zip(&self.facts)
            .filter(move |(_, facts)| {
                facts.ids(kind).is_some_and(|(first, last)| {
                    let at = ids.partition_point(|id| *id < first);
                    ids.get(at).is_some_and(|id| *id <= last)
                })
            })
            .map(|(location, _)| location)
    }

    /// Writes the index to `path`.
    pub fn write(&self, path: &Path) -> Result<(), String> {
        let fail = |error: std::io::Error| format!("{}: {error}", path.display());
        let mut out = BufWriter::new(File::create(path).map_err(fail)?);
        let version = match self.node_cells {
            None => VERSION,
            Some(_) => VERSION_WITH_CELLS,
        };
        out.write_all(MAGIC)
            .and_then(|()| out.write_all(&version.to_le_bytes()))
            .map_err(fail)?;
        let mut at = PREFIX_BYTES;
        for stretch in self.node_cells.iter().flat_map(|c| c.stretches(8 << 20)) {
            let cells = self.node_cells.as_ref().expect("stretches of them");
            let bytes = cells.read(stretch)?;
            at += bytes.len() as u64;
            out.write_all(&bytes).map_err(fail)?;
        }
        out.write_all(&self.tail(at))
            .and_then(|()| out.flush())
            .map_err(fail)
    }

    /// All of the index file but the node cells, for it to begin at `at`.
    fn tail(&self, at: u64) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&self.index.file_len().to_le_bytes());
        out.extend_from_slice(&self.fingerprint.to_le_bytes());
        put_varint(&mut out, self.header_location.0);
        put_varint(&mut out, u64::from(self.header_location.1));
        put_varint(&mut out, self.facts.len() as u64);
        let mut end = 0u64;
        let mut previous = [0i64; 3];
        for (location, facts) in self.index.data_blobs().iter().zip(&self.facts) {
            // The gap from the last payload's end: its frame header.
            put_varint(&mut out, location.payload_offset - end);
            put_varint(&mut out, u64::from(location.payload_len));
            end = location.payload_offset + u64::from(location.payload_len);
            let contents = facts.contents;
            let mut bits = u8::from(contents.has_nodes)
                | u8::from(contents.has_ways) << 1
                | u8::from(contents.has_relations) << 2;
            for (kind, ids) in facts.ids.iter().enumerate() {
                if ids.is_some() {
                    bits |= 8 << kind;
                }
            }
            out.push(bits);
            for (kind, ids) in facts.ids.iter().enumerate() {
                if let Some((first, last)) = ids {
                    put_varint(&mut out, zigzag(first.wrapping_sub(previous[kind])));
                    put_varint(&mut out, last.wrapping_sub(*first) as u64);
                    previous[kind] = *first;
                }
            }
        }
        match &self.histogram {
            None => put_varint(&mut out, 0),
            Some(histogram) => {
                put_varint(&mut out, histogram.stride as u64);
                put_varint(&mut out, histogram.cells.len() as u64);
                for (lat, lon, count) in &histogram.cells {
                    put_varint(&mut out, zigzag(i64::from(*lat)));
                    put_varint(&mut out, zigzag(i64::from(*lon)));
                    put_varint(&mut out, *count);
                }
            }
        }
        if let Some(cells) = &self.node_cells {
            put_varint(&mut out, cells.lens.len() as u64);
            for len in &cells.lens {
                put_varint(&mut out, u64::from(*len));
            }
            out.extend_from_slice(&at.to_le_bytes());
        }
        out
    }

    /// Reads the index of `pbf` from `path`, checking that it is the index
    /// of that file as it is now.
    pub fn read(path: &Path, pbf: &Path) -> Result<Self, String> {
        let fail = |what: &str| format!("{}: {what}", path.display());
        let failed = |error: std::io::Error| fail(&error.to_string());
        let mut file = File::open(path).map_err(failed)?;
        let len = file.metadata().map_err(failed)?.len();
        let mut prefix = [0u8; PREFIX_BYTES as usize];
        if len < PREFIX_BYTES {
            return Err(fail("not a PBF index"));
        }
        file.read_exact(&mut prefix).map_err(failed)?;
        if prefix[..8] != MAGIC[..] {
            return Err(fail("not a PBF index"));
        }
        let version = u32::from_le_bytes(prefix[8..].try_into().unwrap_or_default());
        // Where the part after the node cells begins and ends.
        let (tail, end) = match version {
            VERSION => (PREFIX_BYTES, len),
            VERSION_WITH_CELLS => {
                let end = len.saturating_sub(8).max(PREFIX_BYTES);
                let mut tail = [0u8; 8];
                file.seek(SeekFrom::Start(end))
                    .and_then(|_| file.read_exact(&mut tail))
                    .map_err(|_| fail("the index is cut short"))?;
                (u64::from_le_bytes(tail), end)
            }
            _ => {
                return Err(fail(&format!(
                    "index version {version}, not {VERSION} or {VERSION_WITH_CELLS}"
                )));
            }
        };
        if tail < PREFIX_BYTES || tail > end {
            return Err(fail("the index is cut short"));
        }
        let mut bytes = vec![0u8; (end - tail) as usize];
        node_cells::read_exact_at(&file, &mut bytes, tail).map_err(failed)?;
        let mut at = 0usize;
        let mut take = |len: usize| -> Result<&[u8], String> {
            let slice = bytes
                .get(at..at + len)
                .ok_or_else(|| fail("the index is cut short"))?;
            at += len;
            Ok(slice)
        };
        let file_len = u64::from_le_bytes(take(8)?.try_into().unwrap_or_default());
        let fingerprint = u64::from_le_bytes(take(8)?.try_into().unwrap_or_default());
        let mut pbf_file =
            File::open(pbf).map_err(|error| format!("{}: {error}", pbf.display()))?;
        let pbf_len = pbf_file
            .metadata()
            .map_err(|error| format!("{}: {error}", pbf.display()))?
            .len();
        if pbf_len != file_len || file_fingerprint(&mut pbf_file, pbf_len)? != fingerprint {
            return Err(fail(&format!(
                "not the index of {} as it is now",
                pbf.display()
            )));
        }
        let varint = |at: &mut usize| -> Result<u64, String> {
            crate::wire::varint(&bytes, at).ok_or_else(|| fail("a malformed number"))
        };
        let header_location = (varint(&mut at)?, varint(&mut at)? as u32);
        let count = varint(&mut at)? as usize;
        let mut locations = Vec::with_capacity(count.min(1 << 24));
        let mut facts = Vec::with_capacity(count.min(1 << 24));
        let mut end = 0u64;
        let mut previous = [0i64; 3];
        for index in 0..count {
            let payload_offset = end + varint(&mut at)?;
            let payload_len =
                u32::try_from(varint(&mut at)?).map_err(|_| fail("a blob too large"))?;
            end = payload_offset + u64::from(payload_len);
            locations.push(BlobLocation {
                index,
                payload_offset,
                payload_len,
            });
            let bits = *bytes
                .get(at)
                .ok_or_else(|| fail("the index is cut short"))?;
            at += 1;
            let mut ids = [None; 3];
            for (kind, ids) in ids.iter_mut().enumerate() {
                if bits & (8 << kind) != 0 {
                    let first = previous[kind].wrapping_add(unzigzag(varint(&mut at)?));
                    let last = first.wrapping_add(varint(&mut at)? as i64);
                    *ids = Some((first, last));
                    previous[kind] = first;
                }
            }
            facts.push(BlobFacts {
                contents: BlockContents {
                    has_nodes: bits & 1 != 0,
                    has_ways: bits & 2 != 0,
                    has_relations: bits & 4 != 0,
                },
                ids,
            });
        }
        let histogram = match varint(&mut at)? as usize {
            0 => None,
            stride => {
                let cells = varint(&mut at)? as usize;
                let mut list = Vec::with_capacity(cells.min(1 << 24));
                for _ in 0..cells {
                    let lat = unzigzag(varint(&mut at)?) as i32;
                    let lon = unzigzag(varint(&mut at)?) as i32;
                    list.push((lat, lon, varint(&mut at)?));
                }
                Some(NodeHistogram {
                    stride,
                    cells: list,
                })
            }
        };
        if end > file_len {
            return Err(fail("blobs past the end of the PBF"));
        }
        let node_cells = if version == VERSION_WITH_CELLS {
            if varint(&mut at)? as usize != count {
                return Err(fail("node cells of other blobs"));
            }
            let lens = (0..count)
                .map(|_| {
                    u32::try_from(varint(&mut at)?).map_err(|_| fail("a blob's cells too large"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let cells = NodeCells {
                file: Arc::new(file),
                start: PREFIX_BYTES,
                lens,
            };
            if PREFIX_BYTES + cells.bytes() != tail {
                return Err(fail("node cells of another length"));
            }
            Some(cells)
        } else {
            None
        };
        let header = read_header(&mut pbf_file, header_location)
            .map_err(|error| format!("{}: {error}", pbf.display()))?;
        let known: Vec<BlockContents> = facts.iter().map(|facts| facts.contents).collect();
        let (index, summary) = PbfBlobIndex::from_known(header, locations, &known, file_len);
        Ok(Self {
            index,
            summary,
            facts,
            histogram,
            header_location,
            fingerprint,
            node_cells,
        })
    }
}

/// One blob's facts, its histogram cells when `sample`, and its nodes' cells
/// when `node_cells`, unless its ids do not rise.
#[allow(clippy::type_complexity)]
fn blob_facts(
    payload: &[u8],
    index: usize,
    inflater: &mut flate2::Decompress,
    sample: bool,
    node_cells: bool,
) -> Result<(BlobFacts, Option<Cells>, Option<Vec<u8>>), String> {
    let bytes = inflate(payload, index, inflater)?;
    let block = Block::decode_with(&bytes, Decoding::Wire)?;
    let mut ids: [Option<(i64, i64)>; 3] = [None; 3];
    let mut note = |kind: usize, id: i64| {
        ids[kind] = Some(match ids[kind] {
            None => (id, id),
            Some((first, last)) => (first.min(id), last.max(id)),
        });
    };
    let contents = block_contents(&block);
    let mut runs = node_cells.then(Vec::new);
    let mut pairs = Vec::new();
    if contents.has_nodes
        && let Some(out) = &mut runs
        && !node_cells::encode(&block, out, |id| note(0, id))?
    {
        runs = None;
    }
    for group in block.each_group() {
        if !node_cells {
            for_each_node(&block, group, false, &mut pairs, |node, _, _| {
                note(0, node.id);
                Ok(())
            })?;
        }
        match group {
            Group::Ways(ways) => ways.iter().for_each(|way| note(1, way.id)),
            Group::View(view) => {
                view.ways.iter().for_each(|way| note(1, way.id));
                view.relations
                    .iter()
                    .for_each(|relation| note(2, relation.id));
            }
            Group::Dense(_) => {}
        }
    }
    let cells = if sample {
        Some(block_cells(&block)?)
    } else {
        None
    };
    Ok((BlobFacts { contents, ids }, cells, runs))
}

/// A blob payload's block, inflated.
fn inflate(
    payload: &[u8],
    index: usize,
    inflater: &mut flate2::Decompress,
) -> Result<Vec<u8>, String> {
    let location = BlobLocation {
        index,
        payload_offset: 0,
        payload_len: payload.len() as u32,
    };
    crate::changes::split_encode::read_block(payload, &location, inflater)
}

fn read_header(file: &mut File, (offset, len): (u64, u32)) -> Result<PbfFileHeader, String> {
    let mut payload = vec![0u8; len as usize];
    file.seek(SeekFrom::Start(offset))
        .and_then(|_| file.read_exact(&mut payload))
        .map_err(|error| error.to_string())?;
    let bytes = inflate(&payload, 0, &mut flate2::Decompress::new(true))?;
    let block =
        HeaderBlock::decode_from_slice(&bytes).map_err(|error| format!("OSMHeader: {error}"))?;
    Ok(header_from_block(block))
}

/// The first and the last [`FINGERPRINT_BYTES`] of a stream, kept as it
/// passes.
#[derive(Default)]
struct Ends {
    head: Vec<u8>,
    /// The last bytes, as a ring from `tail_at`.
    tail: Vec<u8>,
    tail_at: usize,
}

impl Ends {
    fn add(&mut self, mut bytes: &[u8]) {
        if self.head.len() < FINGERPRINT_BYTES {
            let take = bytes.len().min(FINGERPRINT_BYTES - self.head.len());
            self.head.extend_from_slice(&bytes[..take]);
        }
        if bytes.len() > FINGERPRINT_BYTES {
            bytes = &bytes[bytes.len() - FINGERPRINT_BYTES..];
        }
        for &byte in bytes {
            if self.tail.len() < FINGERPRINT_BYTES {
                self.tail.push(byte);
            } else {
                self.tail[self.tail_at] = byte;
                self.tail_at = (self.tail_at + 1) % FINGERPRINT_BYTES;
            }
        }
    }

    fn fingerprint(&self, len: u64) -> u64 {
        let tail: Vec<u8> = self.tail[self.tail_at..]
            .iter()
            .chain(&self.tail[..self.tail_at])
            .copied()
            .collect();
        fingerprint(len, &self.head, &tail)
    }
}

fn fingerprint(len: u64, head: &[u8], tail: &[u8]) -> u64 {
    let mut hasher = rustc_hash::FxHasher::default();
    hasher.write_u64(len);
    hasher.write(head);
    hasher.write(tail);
    hasher.finish()
}

/// [`fingerprint`] of a file, from its first and last MiB.
fn file_fingerprint(file: &mut File, len: u64) -> Result<u64, String> {
    let ends = FINGERPRINT_BYTES as u64;
    let mut head = vec![0u8; len.min(ends) as usize];
    let mut tail = vec![0u8; len.min(ends) as usize];
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.read_exact(&mut head))
        .and_then(|()| file.seek(SeekFrom::Start(len - tail.len() as u64)))
        .and_then(|_| file.read_exact(&mut tail))
        .map_err(|error| error.to_string())?;
    Ok(fingerprint(len, &head, &tail))
}

fn sorted(mut cells: Vec<(i32, i32, u64)>) -> Vec<(i32, i32, u64)> {
    cells.sort_unstable();
    cells
}

fn read_up_to(reader: &mut impl Read, buffer: &mut [u8]) -> Result<usize, String> {
    let mut got = 0;
    while got < buffer.len() {
        match reader.read(&mut buffer[got..]) {
            Ok(0) => break,
            Ok(read) => got += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(got)
}

fn read_exact(reader: &mut impl Read, buffer: &mut [u8], offset: u64) -> Result<(), String> {
    if read_up_to(reader, buffer)? < buffer.len() {
        return Err(format!("the PBF ends mid-frame after byte {offset}"));
    }
    Ok(())
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn zigzag(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

fn unzigzag(value: u64) -> i64 {
    crate::wire::zigzag(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_pbf;

    /// The sorted fixture, or the same data frames behind a header that does
    /// not claim a sort order.
    fn sample(sorted: bool) -> Vec<u8> {
        let fixture = test_pbf::sorted_fixture();
        if sorted {
            return fixture;
        }
        let mut bytes = test_pbf::frame(
            "OSMHeader",
            &test_pbf::header_payload(&[], &["OsmSchema-V0.6", "DenseNodes"]),
        );
        bytes.extend_from_slice(&fixture[test_pbf::header_frame_len(&fixture)..]);
        bytes
    }

    #[test]
    fn a_prepared_index_matches_the_scan_and_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        for sorted_file in [true, false] {
            let pbf = dir.path().join(format!("test-{sorted_file}.osm.pbf"));
            std::fs::write(&pbf, sample(sorted_file)).unwrap();
            let mut scanned = PbfBlobIndex::scan(&pbf).unwrap();
            let summary = scanned.classify(&pbf).unwrap();

            let mut copy = Vec::new();
            let bytes = std::fs::read(&pbf).unwrap();
            let prepared =
                PreparedIndex::build(&bytes[..], Some(&mut copy as &mut dyn Write), Some(1))
                    .unwrap();
            assert_eq!(copy, bytes);
            assert_eq!(prepared.index().data_blobs(), scanned.data_blobs());
            assert_eq!(prepared.index().header(), scanned.header());
            assert_eq!(prepared.summary().method, summary.method);
            for location in scanned.data_blobs() {
                assert_eq!(
                    prepared.index().contents(location.index),
                    scanned.contents(location.index)
                );
            }
            let histogram = prepared.histogram().unwrap();
            let mut expected = crate::changes::node_histogram(&pbf, 1).unwrap();
            expected.sort_unstable();
            assert_eq!(histogram.cells, expected);
            let every_other = PreparedIndex::build(&bytes[..], None, Some(2)).unwrap();
            let mut expected = crate::changes::node_histogram(&pbf, 2).unwrap();
            expected.sort_unstable();
            assert_eq!(every_other.histogram().unwrap().cells, expected);

            let path = PreparedIndex::default_path(&pbf);
            prepared.write(&path).unwrap();
            let read = PreparedIndex::read(&path, &pbf).unwrap();
            assert_eq!(read.index().data_blobs(), scanned.data_blobs());
            assert_eq!(read.facts(), prepared.facts());
            assert_eq!(read.histogram(), prepared.histogram());
            assert_eq!(read.summary().method, summary.method);

            // Every node blob reaching an id is found, and no other.
            let ids: Vec<i64> = vec![3];
            let found: Vec<usize> = read
                .blobs_with_ids(ObjectKind::Node, &ids)
                .map(|location| location.index)
                .collect();
            assert_eq!(found.len(), 1);
            for (location, facts) in read.index().data_blobs().iter().zip(read.facts()) {
                let reaches = facts
                    .ids(ObjectKind::Node)
                    .is_some_and(|(first, last)| ids.iter().any(|id| (first..=last).contains(id)));
                assert_eq!(found.contains(&location.index), reaches);
            }

            // A changed file is refused.
            let mut changed = bytes.clone();
            let last = changed.len() - 1;
            changed[last] ^= 1;
            std::fs::write(&pbf, &changed).unwrap();
            assert!(PreparedIndex::read(&path, &pbf).is_err());
        }
    }

    #[test]
    fn node_cells_are_kept_in_the_index_and_copied_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let pbf = dir.path().join("test.osm.pbf");
        let bytes = sample(true);
        std::fs::write(&pbf, &bytes).unwrap();
        let path = PreparedIndex::default_path(&pbf);
        let built = PreparedIndex::build_to(&bytes[..], None, Some(1), &path).unwrap();
        let read = PreparedIndex::read(&path, &pbf).unwrap();
        assert_eq!(read.facts(), built.facts());
        assert_eq!(read.histogram(), built.histogram());
        let plain = PreparedIndex::build(&bytes[..], None, Some(1)).unwrap();
        assert_eq!(read.facts(), plain.facts());
        assert!(plain.node_cells().is_none());

        let cells = read.node_cells().unwrap();
        let mut nodes = 0;
        for (stretch, facts) in cells.stretches(1).into_iter().zip(read.facts()) {
            let blob = cells.read(stretch).unwrap();
            assert_eq!(blob.is_empty(), !facts.contents.has_nodes);
            if !blob.is_empty() {
                let mut first = None;
                nodes += node_cells::decode(
                    &blob,
                    |cell| cell,
                    |id, _| {
                        first.get_or_insert(id);
                    },
                )
                .unwrap();
                assert_eq!(first, facts.ids(ObjectKind::Node).map(|ids| ids.0));
            }
        }
        let counted: u64 = read.histogram().unwrap().cells.iter().map(|c| c.2).sum();
        assert_eq!(nodes, counted);

        let copy = dir.path().join("copy.idx");
        read.write(&copy).unwrap();
        let index = std::fs::read(&path).unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), index);
        for len in [0, 11, 12, 19, index.len() / 2, index.len() - 1] {
            std::fs::write(&copy, &index[..len]).unwrap();
            assert!(PreparedIndex::read(&copy, &pbf).is_err(), "{len} bytes");
        }
    }

    #[test]
    fn a_pbf_whose_ids_do_not_rise_is_indexed_without_node_cells() {
        let node = |id, lng| test_pbf::TestNode {
            id,
            lat: 50.0,
            lng,
            tags: &[],
        };
        let nodes = [node(5, 19.0), node(3, 20.0)];
        let bytes = test_pbf::pbf_file(false, &[test_pbf::node_block(&nodes)]);
        let dir = tempfile::tempdir().unwrap();
        let pbf = dir.path().join("test.osm.pbf");
        std::fs::write(&pbf, &bytes).unwrap();
        let path = PreparedIndex::default_path(&pbf);
        PreparedIndex::build_to(&bytes[..], None, None, &path).unwrap();
        let read = PreparedIndex::read(&path, &pbf).unwrap();
        assert!(read.node_cells().is_none());
        assert_eq!(read.facts()[0].ids(ObjectKind::Node), Some((3, 5)));
    }
}
