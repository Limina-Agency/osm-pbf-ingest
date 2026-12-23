//! Shard blocks encoded straight from decoded input blocks.
//!
//! The splitter used to turn every object into an owned [`OsmObject`], clone
//! it for each shard, and encode the shard blocks with
//! [`encode_block`](crate::pbf_writer::encode_block). This writes the same
//! bytes without the owned objects: each shard has a [`ShardEncoder`] that
//! appends an object's protobuf encoding as it comes, interning its strings
//! (borrowed from the input blocks of the window) as `encode_block` does, so
//! the string tables, the blocks and the frames come out byte for byte the
//! same. The tests at the bottom check that against `encode_block`.
//!
//! [`OsmObject`]: super::OsmObject

use super::split::SplitCompression;
use crate::RelationMemberType;
use crate::blob_index::BlobLocation;
use crate::osm_block::proto::OSMPBF::__buffa::view::BlobView;
use crate::osm_block::proto::OSMPBF::__buffa::view::oneof::blob::Data as BlobDataView;
use crate::pbf_writer::OBJECTS_PER_BLOCK;
use crate::tags::Repeat;
use buffa::MessageView as _;
use flate2::Compression;
use flate2::write::ZlibEncoder;
use rustc_hash::FxHashMap;
use std::io::Write;

#[inline]
pub(crate) fn put_varint(buf: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        buf.push(value as u8 | 0x80);
        value >>= 7;
    }
    buf.push(value as u8);
}

#[inline]
fn varint_len(value: u64) -> usize {
    // 1 byte per 7 bits, at least one.
    (64 - (value | 1).leading_zeros() as usize).div_ceil(7)
}

#[inline]
pub(crate) fn zigzag(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

/// `int32` and `int64` fields: negative values take ten bytes, as protobuf
/// sign-extends them.
#[inline]
fn int_varint(value: i64) -> u64 {
    value as u64
}

/// A length-delimited field: tag, length, bytes.
#[inline]
fn put_bytes_field(buf: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
    buf.push(tag);
    put_varint(buf, bytes.len() as u64);
    buf.extend_from_slice(bytes);
}

/// A packed field whose values are already encoded in `bytes`; skipped when
/// empty, as buffa skips an empty list.
#[inline]
fn put_packed(buf: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
    if !bytes.is_empty() {
        put_bytes_field(buf, tag, bytes);
    }
}

/// Puts `pairs` into `out` as [`Tags`](crate::Tags) would hold them: sorted
/// by key, a repeated key keeping its first value, or its last for
/// [`Repeat::LastWins`].
pub(crate) fn normalize_tags<'s>(
    pairs: &[(&'s str, &'s str)],
    repeat: Repeat,
    out: &mut Vec<(&'s str, &'s str)>,
) {
    out.clear();
    match repeat {
        Repeat::FirstWins => out.extend_from_slice(pairs),
        Repeat::LastWins => out.extend(pairs.iter().rev().copied()),
    }
    if out.len() > 1 {
        // Stable, as `Tags` sorts: a repeated key's pairs stay in order.
        out.sort_by(|a, b| a.0.cmp(b.0));
        out.dedup_by(|later, earlier| later.0 == earlier.0);
    }
}

/// A block's string table, encoded as it grows. Index 0 is the empty
/// string the format reserves; as in `encode_block`, an empty tag value
/// still gets an entry of its own.
struct Strings<'s> {
    lookup: FxHashMap<&'s str, u32>,
    encoded: Vec<u8>,
    count: u32,
    /// The indexes of recently interned strings, by address: a string
    /// borrowed from an input block's table has one address per table
    /// entry, so most lookups skip hashing and comparing the text. An
    /// address and a length name the same bytes for the window's life.
    recent: Vec<Recent>,
    generation: u32,
}

#[derive(Clone, Copy, Default)]
struct Recent {
    address: usize,
    len: u32,
    generation: u32,
    index: u32,
}

const RECENT_BITS: u32 = 8;

impl<'s> Strings<'s> {
    fn with(encoded: Vec<u8>, mut recent: Vec<Recent>) -> Self {
        // A pooled table's slots are marked empty again: generations count
        // from 1 in each encoder.
        recent.clear();
        recent.resize(1 << RECENT_BITS, Recent::default());
        let mut strings = Self {
            lookup: FxHashMap::default(),
            encoded,
            count: 0,
            recent,
            generation: 0,
        };
        strings.clear();
        strings
    }

    fn clear(&mut self) {
        self.lookup.clear();
        self.encoded.clear();
        put_bytes_field(&mut self.encoded, 0x0A, b"");
        self.count = 1;
        // Generation 0 marks an empty slot.
        self.generation += 1;
    }

    #[inline]
    fn intern(&mut self, value: &'s str) -> u32 {
        let address = value.as_ptr() as usize;
        let slot =
            ((address as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - RECENT_BITS)) as usize;
        let recent = self.recent[slot];
        if recent.address == address
            && recent.len as usize == value.len()
            && recent.generation == self.generation
        {
            return recent.index;
        }
        let index = match self.lookup.get(value) {
            Some(&index) => index,
            None => {
                let index = self.count;
                self.count += 1;
                put_bytes_field(&mut self.encoded, 0x0A, value.as_bytes());
                self.lookup.insert(value, index);
                index
            }
        };
        if let Ok(len) = u32::try_from(value.len()) {
            self.recent[slot] = Recent {
                address,
                len,
                generation: self.generation,
                index,
            };
        }
        index
    }
}

/// What a [`ShardEncoder`] holds: every block of one shard holds one kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Nodes,
    Ways,
    Relations,
}

/// One relation member, its role borrowed from the input block.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Member<'s> {
    pub member_type: RelationMemberType,
    pub id: i64,
    pub role: &'s str,
}

/// Deflates block payloads and frames them as `OSMData` blobs, reusing one
/// zlib state from block to block.
pub(crate) struct Framer {
    compression: SplitCompression,
    encoder: Option<ZlibEncoder<Vec<u8>>>,
}

impl Framer {
    pub(crate) fn new(compression: SplitCompression) -> Self {
        Self {
            compression,
            encoder: None,
        }
    }

    /// The frame of one block: what `split::frame` made of it.
    pub(crate) fn frame(&mut self, payload: &[u8]) -> Result<Vec<u8>, String> {
        let raw_size = i32::try_from(payload.len()).map_err(|_| "block too large".to_string())?;
        // Blob: the data field (1 raw, 3 zlib), then raw_size (2), in the
        // order buffa writes them.
        let (tag, data) = match self.compression {
            SplitCompression::Raw => (0x0A, None),
            SplitCompression::Zlib(level) => {
                let encoder = self
                    .encoder
                    .get_or_insert_with(|| ZlibEncoder::new(Vec::new(), Compression::new(level)));
                encoder
                    .write_all(payload)
                    .map_err(|error| error.to_string())?;
                let compressed = encoder
                    .reset(Vec::with_capacity(payload.len() / 2))
                    .map_err(|error| error.to_string())?;
                (0x1A, Some(compressed))
            }
        };
        let data: &[u8] = data.as_deref().unwrap_or(payload);
        let blob_len = 1
            + varint_len(data.len() as u64)
            + data.len()
            + 1
            + varint_len(int_varint(i64::from(raw_size)));
        let blob_len_i32 = i32::try_from(blob_len).map_err(|_| "blob too large".to_string())?;
        // BlobHeader: type (1), datasize (3).
        let type_name = b"OSMData";
        let header_len =
            1 + 1 + type_name.len() + 1 + varint_len(int_varint(i64::from(blob_len_i32)));
        let mut out = Vec::with_capacity(4 + header_len + blob_len);
        out.extend_from_slice(&(header_len as u32).to_be_bytes());
        put_bytes_field(&mut out, 0x0A, type_name);
        out.push(0x18);
        put_varint(&mut out, int_varint(i64::from(blob_len_i32)));
        put_bytes_field(&mut out, tag, data);
        out.push(0x10);
        put_varint(&mut out, int_varint(i64::from(raw_size)));
        Ok(out)
    }
}

/// The buffers of a [`ShardEncoder`], which hold no borrowed strings and
/// outlive it: a window makes one encoder per shard, and each of its
/// buffers grows to a block's worth, so making them afresh in every window
/// was most of what the splitter allocated (and what the allocator kept
/// around: Germany's peak memory was half that).
#[derive(Default)]
struct Buffers {
    lists: [Vec<u8>; 10],
    encoded: Vec<u8>,
    recent: Vec<Recent>,
}

/// The most [`Buffers`] a thread keeps: one per shard of a window, and the
/// relations file's.
const POOLED: usize = 65;

/// The largest buffer the pool keeps, in bytes.
const POOLED_CAPACITY: usize = 64 << 10;

thread_local! {
    static POOL: std::cell::RefCell<Vec<Buffers>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Builds one shard's blocks of one kind, a block at a time, and frames
/// each block as it fills: the frames `split::frames` made of the same
/// objects.
pub(crate) struct ShardEncoder<'s> {
    kind: Kind,
    strings: Strings<'s>,
    count: usize,
    // Dense nodes: each packed list, encoded, and the previous values.
    ids: Vec<u8>,
    lats: Vec<u8>,
    lons: Vec<u8>,
    keys_vals: Vec<u8>,
    last: (i64, i64, i64),
    // Ways and relations: the group's encoded members.
    body: Vec<u8>,
    message: Vec<u8>,
    keys: Vec<u8>,
    vals: Vec<u8>,
    roles: Vec<u8>,
    payload: Vec<u8>,
    frames: Vec<Vec<u8>>,
    pub written: u64,
}

impl<'s> ShardEncoder<'s> {
    /// An encoder, with buffers this thread's last encoders left behind.
    pub(crate) fn new(kind: Kind) -> Self {
        let buffers = POOL
            .with(|pool| pool.borrow_mut().pop())
            .unwrap_or_default();
        let [
            ids,
            lats,
            lons,
            keys_vals,
            body,
            message,
            keys,
            vals,
            roles,
            payload,
        ] = buffers.lists.map(|mut list| {
            list.clear();
            list
        });
        let mut encoded = buffers.encoded;
        encoded.clear();
        Self {
            kind,
            strings: Strings::with(encoded, buffers.recent),
            count: 0,
            ids,
            lats,
            lons,
            keys_vals,
            last: (0, 0, 0),
            body,
            message,
            keys,
            vals,
            roles,
            payload,
            frames: Vec::new(),
            written: 0,
        }
    }

    /// A node, its `tags` already normalized.
    pub(crate) fn node(
        &mut self,
        framer: &mut Framer,
        id: i64,
        lat: i32,
        lon: i32,
        tags: &[(&'s str, &'s str)],
    ) -> Result<(), String> {
        debug_assert_eq!(self.kind, Kind::Nodes);
        let (lat, lon) = (i64::from(lat), i64::from(lon));
        put_varint(&mut self.ids, zigzag(id.wrapping_sub(self.last.0)));
        put_varint(&mut self.lats, zigzag(lat - self.last.1));
        put_varint(&mut self.lons, zigzag(lon - self.last.2));
        self.last = (id, lat, lon);
        for (key, value) in tags {
            let key = self.strings.intern(key);
            put_varint(&mut self.keys_vals, int_varint(i64::from(key as i32)));
            let value = self.strings.intern(value);
            put_varint(&mut self.keys_vals, int_varint(i64::from(value as i32)));
        }
        self.keys_vals.push(0);
        self.added(framer)
    }

    /// Interns `tags` key, value, key, value… as `encode_group` does, and
    /// encodes the keys and the values as packed lists.
    fn tags(&mut self, tags: &[(&'s str, &'s str)]) {
        self.keys.clear();
        self.vals.clear();
        for (key, value) in tags {
            let key = self.strings.intern(key);
            put_varint(&mut self.keys, u64::from(key));
            let value = self.strings.intern(value);
            put_varint(&mut self.vals, u64::from(value));
        }
    }

    /// A way, its `tags` already normalized and its node refs already
    /// encoded by [`encode_refs`].
    pub(crate) fn way(
        &mut self,
        framer: &mut Framer,
        id: i64,
        tags: &[(&'s str, &'s str)],
        refs: &[u8],
    ) -> Result<(), String> {
        debug_assert_eq!(self.kind, Kind::Ways);
        self.tags(tags);
        let message = &mut self.message;
        message.clear();
        message.push(0x08);
        put_varint(message, int_varint(id));
        put_packed(message, 0x12, &self.keys);
        put_packed(message, 0x1A, &self.vals);
        put_packed(message, 0x42, refs);
        put_bytes_field(&mut self.body, 0x1A, message);
        self.added(framer)
    }

    /// A relation, its `tags` already normalized.
    pub(crate) fn relation(
        &mut self,
        framer: &mut Framer,
        id: i64,
        tags: &[(&'s str, &'s str)],
        members: &[Member<'s>],
        memids: &mut Vec<u8>,
        types: &mut Vec<u8>,
    ) -> Result<(), String> {
        debug_assert_eq!(self.kind, Kind::Relations);
        self.tags(tags);
        self.roles.clear();
        memids.clear();
        types.clear();
        let mut previous = 0i64;
        for member in members {
            let role = self.strings.intern(member.role);
            put_varint(&mut self.roles, int_varint(i64::from(role as i32)));
            put_varint(memids, zigzag(member.id.wrapping_sub(previous)));
            previous = member.id;
            types.push(match member.member_type {
                RelationMemberType::Node => 0,
                RelationMemberType::Way => 1,
                RelationMemberType::Relation => 2,
            });
        }
        let message = &mut self.message;
        message.clear();
        message.push(0x08);
        put_varint(message, int_varint(id));
        put_packed(message, 0x12, &self.keys);
        put_packed(message, 0x1A, &self.vals);
        put_packed(message, 0x42, &self.roles);
        put_packed(message, 0x4A, memids);
        put_packed(message, 0x52, types);
        put_bytes_field(&mut self.body, 0x22, message);
        self.added(framer)
    }

    #[inline]
    fn added(&mut self, framer: &mut Framer) -> Result<(), String> {
        self.count += 1;
        self.written += 1;
        if self.count == OBJECTS_PER_BLOCK {
            self.flush(framer)?;
        }
        Ok(())
    }

    /// Frames the block so far, if it holds anything.
    pub(crate) fn flush(&mut self, framer: &mut Framer) -> Result<(), String> {
        if self.count == 0 {
            return Ok(());
        }
        let payload = &mut self.payload;
        payload.clear();
        put_bytes_field(payload, 0x0A, &self.strings.encoded);
        match self.kind {
            Kind::Nodes => {
                let dense_len = [&self.ids, &self.lats, &self.lons, &self.keys_vals]
                    .iter()
                    .filter(|list| !list.is_empty())
                    .map(|list| 1 + varint_len(list.len() as u64) + list.len())
                    .sum::<usize>();
                let group_len = 1 + varint_len(dense_len as u64) + dense_len;
                payload.push(0x12);
                put_varint(payload, group_len as u64);
                payload.push(0x12);
                put_varint(payload, dense_len as u64);
                put_packed(payload, 0x0A, &self.ids);
                put_packed(payload, 0x42, &self.lats);
                put_packed(payload, 0x4A, &self.lons);
                put_packed(payload, 0x52, &self.keys_vals);
                self.ids.clear();
                self.lats.clear();
                self.lons.clear();
                self.keys_vals.clear();
                self.last = (0, 0, 0);
            }
            Kind::Ways | Kind::Relations => {
                put_bytes_field(payload, 0x12, &self.body);
                self.body.clear();
            }
        }
        self.frames.push(framer.frame(payload)?);
        self.strings.clear();
        self.count = 0;
        Ok(())
    }

    /// The frames so far, the last block flushed.
    pub(crate) fn finish(&mut self, framer: &mut Framer) -> Result<Vec<Vec<u8>>, String> {
        self.flush(framer)?;
        Ok(std::mem::take(&mut self.frames))
    }
}

impl Drop for ShardEncoder<'_> {
    /// Leaves the buffers to this thread's next encoders.
    fn drop(&mut self) {
        use std::mem::take;
        let buffers = Buffers {
            lists: [
                take(&mut self.ids),
                take(&mut self.lats),
                take(&mut self.lons),
                take(&mut self.keys_vals),
                take(&mut self.body),
                take(&mut self.message),
                take(&mut self.keys),
                take(&mut self.vals),
                take(&mut self.roles),
                take(&mut self.payload),
            ],
            encoded: take(&mut self.strings.encoded),
            recent: take(&mut self.strings.recent),
        };
        // A buffer that grew past the usual size of a shard's share of a
        // window is let go: kept, every pooled buffer would in time grow to
        // the largest share any window had.
        let mut buffers = buffers;
        for list in buffers.lists.iter_mut().chain([&mut buffers.encoded]) {
            if list.capacity() > POOLED_CAPACITY {
                *list = Vec::new();
            }
        }
        // A thread that is exiting has no pool left to fill.
        let _ = POOL.try_with(|pool| {
            let mut pool = pool.borrow_mut();
            if pool.len() < POOLED {
                pool.push(buffers);
            }
        });
    }
}

/// A way's node refs as the packed `refs` list: deltas, zigzag-encoded.
pub(crate) fn encode_refs(node_ids: &[i64], out: &mut Vec<u8>) {
    out.clear();
    let mut previous = 0i64;
    for &id in node_ids {
        put_varint(out, zigzag(id.wrapping_sub(previous)));
        previous = id;
    }
}

/// [`read_block`] into `out`, a buffer kept from block to block: returns
/// the block's length, its bytes being `out[..length]`. A buffer that
/// already holds that many bytes is inflated into as it is, not cleared
/// first, so the bytes past the block are left over from earlier ones.
pub(crate) fn read_block_into(
    map: &[u8],
    location: &BlobLocation,
    inflater: &mut flate2::Decompress,
    out: &mut Vec<u8>,
) -> Result<usize, String> {
    let payload = super::base::payload(map, location)?;
    let blob = BlobView::decode_view(payload)
        .map_err(|error| format!("blob {}: {error}", location.index))?;
    if let Some(BlobDataView::ZlibData(data)) = blob.data {
        let expected = usize::try_from(blob.raw_size.unwrap_or(0).max(0)).unwrap_or(0);
        if expected > 0 && expected <= crate::blob_index::MAX_BLOB_PAYLOAD_BYTES as usize {
            if out.len() < expected {
                out.resize(expected, 0);
            }
            let wrote = DEFLATE
                .with(|deflate| {
                    deflate
                        .borrow_mut()
                        .zlib_decompress(data, &mut out[..expected])
                })
                .ok();
            if wrote == Some(expected) {
                return Ok(expected);
            }
        }
    }
    let block = read_block(map, location, inflater)?;
    let len = block.len();
    *out = block;
    Ok(len)
}

/// One blob's `PrimitiveBlock` bytes, inflated when compressed: what
/// `base::read_block` returns, without copying the compressed bytes first
/// and inflating straight into a buffer of the declared size.
pub(crate) fn read_block(
    map: &[u8],
    location: &BlobLocation,
    inflater: &mut flate2::Decompress,
) -> Result<Vec<u8>, String> {
    let payload = super::base::payload(map, location)?;
    let blob = BlobView::decode_view(payload)
        .map_err(|error| format!("blob {}: {error}", location.index))?;
    match blob.data {
        Some(BlobDataView::Raw(raw)) => Ok(raw.to_vec()),
        Some(BlobDataView::ZlibData(data)) => {
            let expected = usize::try_from(blob.raw_size.unwrap_or(0).max(0)).unwrap_or(0);
            if expected > 0
                && expected <= crate::blob_index::MAX_BLOB_PAYLOAD_BYTES as usize
                && let Some(out) = inflate_declared(data, expected)
            {
                return Ok(out);
            }
            let mut out = Vec::with_capacity(
                expected.min(crate::blob_index::MAX_BLOB_PAYLOAD_BYTES as usize) + 1,
            );
            inflater.reset(true);
            loop {
                let (read, wrote) = (inflater.total_in(), inflater.total_out());
                let status = inflater
                    .decompress_vec(
                        &data[read as usize..],
                        &mut out,
                        flate2::FlushDecompress::Finish,
                    )
                    .map_err(|error| format!("blob {}: {error}", location.index))?;
                if status == flate2::Status::StreamEnd {
                    break;
                }
                if out.len() == out.capacity() {
                    out.reserve(out.capacity().max(1 << 16));
                } else if inflater.total_in() == read && inflater.total_out() == wrote {
                    return Err(format!("blob {}: corrupt deflate stream", location.index));
                }
            }
            Ok(out)
        }
        None => Err(format!(
            "blob at offset {} has no data in a supported compression",
            location.payload_offset
        )),
    }
}

thread_local! {
    static DEFLATE: std::cell::RefCell<libdeflater::Decompressor> =
        std::cell::RefCell::new(libdeflater::Decompressor::new());
}

/// Inflates a zlib stream whose inflated size the blob declares, in one
/// call. `None` when the stream doesn't inflate to exactly that size (a
/// wrong `raw_size`, or a corrupt stream), for the streaming inflater to
/// handle or report.
fn inflate_declared(data: &[u8], expected: usize) -> Option<Vec<u8>> {
    let mut out = vec![0u8; expected];
    let wrote = DEFLATE
        .with(|deflate| deflate.borrow_mut().zlib_decompress(data, &mut out))
        .ok()?;
    (wrote == expected).then_some(out)
}

/// A blob's block, or word that it holds only ways.
pub(crate) enum Peeked {
    OnlyWays,
    Block(Vec<u8>),
}

/// [`read_block`] for a pass that only needs to know which blobs hold ways:
/// stops inflating once the block shows itself to be one group of ways and
/// nothing else, its string table followed by a single group that runs to
/// the declared end of the block and starts with a way. The format puts one
/// type of object in a group, so the rest of it can only be ways. Any other
/// block is inflated to the end and returned.
pub(crate) fn read_block_unless_only_ways(
    map: &[u8],
    location: &BlobLocation,
    inflater: &mut flate2::Decompress,
) -> Result<Peeked, String> {
    let payload = super::base::payload(map, location)?;
    let blob = BlobView::decode_view(payload)
        .map_err(|error| format!("blob {}: {error}", location.index))?;
    let data = match blob.data {
        Some(BlobDataView::ZlibData(data)) => data,
        _ => return read_block(map, location, inflater).map(Peeked::Block),
    };
    let declared = usize::try_from(blob.raw_size.unwrap_or(0).max(0)).unwrap_or(0);
    let mut out =
        Vec::with_capacity(declared.min(crate::blob_index::MAX_BLOB_PAYLOAD_BYTES as usize) + 1);
    inflater.reset(true);
    let mut ended = false;
    // Inflates until `out` holds `need` bytes or the stream ends, into a
    // slice no longer than that (or a few KiB): inflating into all of the
    // spare capacity inflated the whole block at the first look.
    let mut fill = |out: &mut Vec<u8>, need: usize, ended: &mut bool| -> Result<(), String> {
        while out.len() < need && !*ended {
            let start = out.len();
            out.resize(start + (need - start).max(4096), 0);
            let (read, wrote) = (inflater.total_in(), inflater.total_out());
            let status = inflater.decompress(
                &data[read as usize..],
                &mut out[start..],
                flate2::FlushDecompress::None,
            );
            out.truncate(start + (inflater.total_out() - wrote) as usize);
            let status = status.map_err(|error| format!("blob {}: {error}", location.index))?;
            if status == flate2::Status::StreamEnd {
                *ended = true;
            } else if inflater.total_in() == read && inflater.total_out() == wrote {
                return Err(format!("blob {}: corrupt deflate stream", location.index));
            }
        }
        Ok(())
    };
    let only_ways = (|| -> Result<bool, String> {
        let mut pos = 0usize;
        fill(&mut out, 16, &mut ended)?;
        if crate::wire::varint(&out, &mut pos) != Some(0x0A) {
            return Ok(false);
        }
        let Some(table) = crate::wire::varint(&out, &mut pos) else {
            return Ok(false);
        };
        let Some(mut pos) = usize::try_from(table).ok().and_then(|t| t.checked_add(pos)) else {
            return Ok(false);
        };
        fill(&mut out, pos.saturating_add(24), &mut ended)?;
        if crate::wire::varint(&out, &mut pos) != Some(0x12) {
            return Ok(false);
        }
        let Some(group) = crate::wire::varint(&out, &mut pos) else {
            return Ok(false);
        };
        if usize::try_from(group).ok().and_then(|g| g.checked_add(pos)) != Some(declared)
            || group == 0
        {
            return Ok(false);
        }
        // Ways are field 3 of a group, length-delimited.
        Ok(crate::wire::varint(&out, &mut pos) == Some(3 << 3 | 2))
    })()?;
    if only_ways {
        return Ok(Peeked::OnlyWays);
    }
    // The rest of the block: inflated again from the start in one call,
    // which takes less than streaming on from the few KiB looked at.
    if !ended
        && declared > 0
        && declared <= crate::blob_index::MAX_BLOB_PAYLOAD_BYTES as usize
        && let Some(block) = inflate_declared(data, declared)
    {
        return Ok(Peeked::Block(block));
    }
    while !ended {
        let need = out.capacity() + 1;
        fill(&mut out, need, &mut ended)?;
    }
    Ok(Peeked::Block(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::{OsmNode, OsmObject, OsmRelation, OsmWay};
    use crate::pbf_writer::encode_block;
    use crate::tags::TagsRef;
    use crate::{NormalizedRelationMember, Tags};

    fn tags_of<'a>(
        pairs: &[(&'a str, &'a str)],
        repeat: Repeat,
    ) -> (Tags, Vec<(&'a str, &'a str)>) {
        let owned = TagsRef::new(pairs, repeat).to_tags();
        let mut normalized = Vec::new();
        normalize_tags(pairs, repeat, &mut normalized);
        (owned, normalized)
    }

    #[test]
    fn normalized_tags_match_owned_tags() {
        let cases: &[&[(&str, &str)]] = &[
            &[],
            &[("b", "1"), ("a", "2"), ("b", "3"), ("", "x"), ("a", "")],
            &[("name", "A"), ("highway", "primary"), ("name", "B")],
        ];
        for pairs in cases {
            for repeat in [Repeat::FirstWins, Repeat::LastWins] {
                let (owned, normalized) = tags_of(pairs, repeat);
                assert!(owned.iter().eq(normalized.iter().copied()), "{pairs:?}");
            }
        }
    }

    /// id, lat, lon, tags, way nodes, relation members.
    type Sample = (
        i64,
        i32,
        i32,
        Vec<(String, String)>,
        Vec<i64>,
        Vec<(u8, i64, String)>,
    );

    /// A deterministic mix of objects with shared, repeated, empty and
    /// unusual strings, negative deltas and big ids.
    fn sample(kind: Kind, n: usize) -> Vec<Sample> {
        let mut state = 0x9e3779b97f4a7c15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let words = [
            "",
            "highway",
            "name",
            "residential",
            "ü",
            "a:b",
            "x",
            "outer",
            "inner",
            "1",
        ];
        let mut id = 1i64;
        (0..n)
            .map(|_| {
                id += (next() % 1000) as i64 - 100;
                let tags = (0..next() % 4)
                    .map(|_| {
                        (
                            words[(next() % 10) as usize].to_string(),
                            words[(next() % 10) as usize].to_string(),
                        )
                    })
                    .collect();
                let refs = if kind == Kind::Ways {
                    (0..1 + next() % 6)
                        .map(|_| (next() % 13_000_000_000) as i64)
                        .collect()
                } else {
                    Vec::new()
                };
                let members = if kind == Kind::Relations {
                    (0..next() % 5)
                        .map(|_| {
                            (
                                (next() % 3) as u8,
                                (next() % 1_000_000_000) as i64,
                                words[(next() % 10) as usize].to_string(),
                            )
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let lat = (next() % 1_800_000_000) as i32 - 900_000_000;
                let lon = (next() % 2_000_000_000) as i32 - 1_000_000_000;
                (id, lat, lon, tags, refs, members)
            })
            .collect()
    }

    fn check(kind: Kind, n: usize, compression: SplitCompression) {
        let objects = sample(kind, n);
        // The old way: owned objects, encode_block, split::frame.
        let owned: Vec<OsmObject> = objects
            .iter()
            .map(|(id, lat, lon, tags, refs, members)| {
                let pairs: Vec<(&str, &str)> =
                    tags.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                let repeat = if kind == Kind::Nodes {
                    Repeat::LastWins
                } else {
                    Repeat::FirstWins
                };
                let tags = TagsRef::new(&pairs, repeat).to_tags();
                match kind {
                    Kind::Nodes => OsmObject::Node(OsmNode {
                        id: *id,
                        version: 0,
                        decimicro_lat: *lat,
                        decimicro_lon: *lon,
                        tags,
                    }),
                    Kind::Ways => OsmObject::Way(OsmWay {
                        id: *id,
                        version: 0,
                        node_ids: refs.clone(),
                        tags,
                    }),
                    Kind::Relations => OsmObject::Relation(OsmRelation {
                        id: *id,
                        version: 0,
                        members: members
                            .iter()
                            .map(|(t, id, role)| NormalizedRelationMember {
                                member_type: match t {
                                    0 => RelationMemberType::Node,
                                    1 => RelationMemberType::Way,
                                    _ => RelationMemberType::Relation,
                                },
                                member_id: *id,
                                role: crate::Role::new(role),
                            })
                            .collect(),
                        tags,
                    }),
                }
            })
            .collect();
        let refs: Vec<&OsmObject> = owned.iter().collect();
        let old: Vec<Vec<u8>> = refs
            .chunks(OBJECTS_PER_BLOCK)
            .map(|chunk| super::super::split::frame(&encode_block(chunk), compression).unwrap())
            .collect();

        // The new way.
        let mut framer = Framer::new(compression);
        let mut encoder = ShardEncoder::new(kind);
        let mut normalized = Vec::new();
        let mut packed = Vec::new();
        let (mut memids, mut types) = (Vec::new(), Vec::new());
        for (id, lat, lon, tags, node_ids, members) in &objects {
            let pairs: Vec<(&str, &str)> =
                tags.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            match kind {
                Kind::Nodes => {
                    normalize_tags(&pairs, Repeat::LastWins, &mut normalized);
                    encoder
                        .node(&mut framer, *id, *lat, *lon, &normalized)
                        .unwrap();
                }
                Kind::Ways => {
                    normalize_tags(&pairs, Repeat::FirstWins, &mut normalized);
                    encode_refs(node_ids, &mut packed);
                    encoder.way(&mut framer, *id, &normalized, &packed).unwrap();
                }
                Kind::Relations => {
                    normalize_tags(&pairs, Repeat::FirstWins, &mut normalized);
                    let members: Vec<Member<'_>> = members
                        .iter()
                        .map(|(t, id, role)| Member {
                            member_type: match t {
                                0 => RelationMemberType::Node,
                                1 => RelationMemberType::Way,
                                _ => RelationMemberType::Relation,
                            },
                            id: *id,
                            role,
                        })
                        .collect();
                    encoder
                        .relation(
                            &mut framer,
                            *id,
                            &normalized,
                            &members,
                            &mut memids,
                            &mut types,
                        )
                        .unwrap();
                }
            }
        }
        let new = encoder.finish(&mut framer).unwrap();
        assert_eq!(old.len(), new.len(), "{kind:?}");
        for (index, (a, b)) in old.iter().zip(&new).enumerate() {
            assert!(a == b, "{kind:?} {compression:?}: frame {index} differs");
        }
    }

    /// The blob location of a frame `Framer` wrote at the start of `map`.
    fn location(map: &[u8]) -> BlobLocation {
        let header = u32::from_be_bytes(map[..4].try_into().unwrap()) as usize;
        BlobLocation {
            index: 0,
            payload_offset: (4 + header) as u64,
            payload_len: (map.len() - 4 - header) as u32,
        }
    }

    #[test]
    fn peeking_finds_only_way_blocks_and_returns_the_rest_whole() {
        let way = OsmObject::Way(OsmWay {
            id: 7,
            version: 0,
            node_ids: (1..2000).collect(),
            tags: [("highway", "residential"), ("name", "Długa")]
                .into_iter()
                .collect(),
        });
        let node = OsmObject::Node(OsmNode {
            id: 3,
            version: 0,
            decimicro_lat: 500_000_000,
            decimicro_lon: 200_000_000,
            tags: [("amenity", "cafe")].into_iter().collect(),
        });
        let relation = OsmObject::Relation(OsmRelation {
            id: 9,
            version: 0,
            members: vec![NormalizedRelationMember {
                member_type: RelationMemberType::Way,
                member_id: 7,
                role: "outer".into(),
            }],
            tags: [("type", "multipolygon")].into_iter().collect(),
        });
        let ways: Vec<&OsmObject> = std::iter::repeat_n(&way, 300).collect();
        let cases: Vec<(Vec<&OsmObject>, bool)> = vec![
            (ways.clone(), true),
            (vec![&node, &node], false),
            (vec![&relation], false),
            // Two groups: ways, then a relation.
            ([ways.as_slice(), &[&relation]].concat(), false),
        ];
        let mut inflater = flate2::Decompress::new(true);
        for (objects, only_ways) in cases {
            let payload = encode_block(&objects);
            for compression in [SplitCompression::Zlib(1), SplitCompression::Raw] {
                let map = Framer::new(compression).frame(&payload).unwrap();
                let location = location(&map);
                let full = read_block(&map, &location, &mut inflater).unwrap();
                assert_eq!(full, payload);
                match read_block_unless_only_ways(&map, &location, &mut inflater).unwrap() {
                    Peeked::OnlyWays => {
                        assert!(only_ways && compression != SplitCompression::Raw)
                    }
                    Peeked::Block(block) => {
                        assert!(!only_ways || compression == SplitCompression::Raw);
                        assert_eq!(block, payload);
                    }
                }
            }
        }
    }

    #[test]
    fn shard_blocks_match_encode_block() {
        for compression in [
            SplitCompression::Zlib(1),
            SplitCompression::Zlib(6),
            SplitCompression::Raw,
        ] {
            for kind in [Kind::Nodes, Kind::Ways, Kind::Relations] {
                for n in [
                    0,
                    1,
                    7,
                    OBJECTS_PER_BLOCK,
                    OBJECTS_PER_BLOCK + 1,
                    2 * OBJECTS_PER_BLOCK + 123,
                ] {
                    check(kind, n, compression);
                }
            }
        }
    }
}
