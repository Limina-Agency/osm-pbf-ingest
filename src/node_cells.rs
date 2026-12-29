//! Which map cell each node of a PBF lies in, in a small fraction of the
//! room its node blobs take.
//!
//! A sharded split has to know every node's shard before it can place the
//! first way, and read all the node blobs for that alone. The shards of a
//! balanced split are cut along the lines of a 0.05-degree grid, so a node's
//! cell on that grid tells its shard, whatever the number of shards. Nodes of
//! nearby ids mostly lie together, and a run of nodes in one cell takes about
//! two bytes: 96 MB for Germany, whose node blobs take 3.5 GB.
//!
//! [`PreparedIndex::build_to`](crate::index_file::PreparedIndex::build_to)
//! writes them into the index as it reads the PBF.

use crate::osm_block::{Block, for_each_node};
use crate::wire;
use std::fs::File;
use std::sync::Arc;

/// One cell, in 1e-7 degrees (0.05 degrees).
pub(crate) const CELL: i64 = 500_000;

/// A cell's row and column: its south and west edges over [`CELL`].
pub(crate) type Cell = (i32, i32);

pub(crate) fn cell_of(lat: i32, lon: i32) -> Cell {
    (
        i64::from(lat).div_euclid(CELL) as i32,
        i64::from(lon).div_euclid(CELL) as i32,
    )
}

/// The cells met last in a blob, the latest first. A way's nodes, drawn
/// along a cell's edge, go back and forth between a few of them.
struct Recent<T> {
    entries: [(Cell, T); RECENT],
    len: usize,
}

const RECENT: usize = 7;
/// The bits of a run's first number that name one of the recent cells, or
/// [`RECENT`] for a cell that is not among them.
const SLOT_BITS: u32 = 3;
const _: () = assert!(RECENT < 1 << SLOT_BITS);

impl<T: Copy + Default> Recent<T> {
    fn new() -> Self {
        Self {
            entries: [((0, 0), T::default()); RECENT],
            len: 0,
        }
    }

    fn find(&self, cell: Cell) -> Option<usize> {
        self.entries[..self.len]
            .iter()
            .position(|entry| entry.0 == cell)
    }

    /// Moves entry `slot` to the front.
    #[inline]
    fn touch(&mut self, slot: usize) -> (Cell, T) {
        let entry = self.entries[slot];
        self.entries.copy_within(0..slot, 1);
        self.entries[0] = entry;
        entry
    }

    fn insert(&mut self, cell: Cell, value: T) {
        self.len = (self.len + 1).min(RECENT);
        self.entries.copy_within(0..self.len - 1, 1);
        self.entries[0] = (cell, value);
    }
}

/// Appends the runs of `block`'s nodes to `out`: the number of nodes, then
/// for each run its first id, as the difference from the run before, and its
/// cell. `false`, with `out` as it was, when the ids do not rise. `visit` is
/// called with every node's id.
pub(crate) fn encode(
    block: &Block<'_>,
    out: &mut Vec<u8>,
    mut visit: impl FnMut(i64),
) -> Result<bool, String> {
    use crate::changes::split_encode::{put_varint, zigzag};
    let begin = out.len();
    let mut runs = Vec::new();
    let mut recent = Recent::<()>::new();
    let mut pairs = Vec::new();
    let mut nodes = 0u64;
    let mut last: Option<i64> = None;
    let mut rising = true;
    // The current cell's box: south, north, west and east, in 1e-7 degrees.
    let mut area = [0i64; 4];
    for group in block.each_group() {
        for_each_node(block, group, false, &mut pairs, |node, _, _| {
            nodes += 1;
            visit(node.id);
            let (lat, lon) = (i64::from(node.decimicro_lat), i64::from(node.decimicro_lon));
            if lat >= area[0] && lat < area[1] && lon >= area[2] && lon < area[3] {
                return Ok(());
            }
            let cell = cell_of(node.decimicro_lat, node.decimicro_lon);
            let (south, west) = (i64::from(cell.0) * CELL, i64::from(cell.1) * CELL);
            area = [south, south + CELL, west, west + CELL];
            let step = node.id.wrapping_sub(last.unwrap_or(0));
            if step >> (62 - SLOT_BITS) != 0 || (step == 0 && last.is_some()) {
                rising = false;
            }
            last = Some(node.id);
            let slot = recent.find(cell);
            put_varint(
                &mut runs,
                (step as u64) << SLOT_BITS | slot.unwrap_or(RECENT) as u64,
            );
            match slot {
                Some(slot) => {
                    recent.touch(slot);
                }
                None => {
                    // From the cell before, which is mostly next to it.
                    let from = recent.entries[0].0;
                    put_varint(&mut runs, zigzag(i64::from(cell.0) - i64::from(from.0)));
                    put_varint(&mut runs, zigzag(i64::from(cell.1) - i64::from(from.1)));
                    recent.insert(cell, ());
                }
            }
            Ok(())
        })?;
    }
    if !rising {
        out.truncate(begin);
        return Ok(false);
    }
    put_varint(out, nodes);
    out.extend_from_slice(&runs);
    Ok(true)
}

/// Calls `run` with the first id and the value of each run of `bytes`, one
/// blob's as [`encode`] wrote them; `value` gives a cell's, and is asked once
/// for a cell while it is among the recent ones. The number of nodes.
pub(crate) fn decode<T: Copy + Default>(
    bytes: &[u8],
    mut value: impl FnMut(Cell) -> T,
    mut run: impl FnMut(i64, T),
) -> Result<u64, String> {
    let mut at = 0usize;
    let next = |at: &mut usize| {
        wire::varint(bytes, at).ok_or_else(|| "the index's node cells are damaged".to_string())
    };
    let nodes = next(&mut at)?;
    let mut recent = Recent::<T>::new();
    let mut id = 0i64;
    while at < bytes.len() {
        let word = next(&mut at)?;
        id = id.wrapping_add((word >> SLOT_BITS) as i64);
        let slot = (word & ((1 << SLOT_BITS) - 1)) as usize;
        if slot < recent.len {
            run(id, recent.touch(slot).1);
        } else if slot == RECENT {
            let from = recent.entries[0].0;
            let row = i64::from(from.0) + wire::zigzag(next(&mut at)?);
            let column = i64::from(from.1) + wire::zigzag(next(&mut at)?);
            let (Ok(row), Ok(column)) = (i32::try_from(row), i32::try_from(column)) else {
                return Err("the index's node cells are damaged".into());
            };
            let of = value((row, column));
            recent.insert((row, column), of);
            run(id, of);
        } else {
            return Err("the index's node cells are damaged".into());
        }
    }
    Ok(nodes)
}

/// The node cells of a whole PBF, left on disk in its index file.
#[derive(Debug, Clone)]
pub(crate) struct NodeCells {
    pub file: Arc<File>,
    /// Where the first blob's begin in `file`.
    pub start: u64,
    /// Each data blob's bytes, one after the other; none for a blob without
    /// nodes.
    pub lens: Vec<u32>,
}

impl NodeCells {
    pub(crate) fn bytes(&self) -> u64 {
        self.lens.iter().map(|len| u64::from(*len)).sum()
    }

    /// The blobs in stretches of about `size` bytes: where each begins in
    /// the file, and its blobs' lengths.
    pub(crate) fn stretches(&self, size: usize) -> Vec<(u64, &[u32])> {
        let mut stretches = Vec::new();
        let mut at = self.start;
        let mut first = 0usize;
        let mut held = 0usize;
        for (index, len) in self.lens.iter().enumerate() {
            held += *len as usize;
            if held >= size || index + 1 == self.lens.len() {
                stretches.push((at, &self.lens[first..=index]));
                at += held as u64;
                (first, held) = (index + 1, 0);
            }
        }
        stretches
    }

    /// The bytes of a stretch.
    pub(crate) fn read(&self, (start, lens): (u64, &[u32])) -> Result<Vec<u8>, String> {
        let mut bytes = vec![0u8; lens.iter().map(|len| *len as usize).sum()];
        read_exact_at(&self.file, &mut bytes, start)
            .map_err(|error| format!("the index's node cells: {error}"))?;
        Ok(bytes)
    }
}

#[cfg(unix)]
pub(crate) fn read_at(file: &File, buffer: &mut [u8], at: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buffer, at)
}

#[cfg(windows)]
pub(crate) fn read_at(file: &File, buffer: &mut [u8], at: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buffer, at)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn read_at(_: &File, _: &mut [u8], _: u64) -> std::io::Result<usize> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

/// Fills `buffer` from `at` in `file`.
pub(crate) fn read_exact_at(file: &File, buffer: &mut [u8], at: u64) -> std::io::Result<()> {
    let mut got = 0usize;
    while got < buffer.len() {
        match read_at(file, &mut buffer[got..], at + got as u64) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => got += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
