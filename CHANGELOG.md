# Changelog

## Unreleased

### Exporting a routing graph

- New `graph::build_graph` reads the ways a walk, bike or drive profile may
  use and returns them as a `RoadGraph`: nodes where ways meet or end, and
  edges with their length, class, direction, speed, access, chosen way tags
  and geometry. `RoadGraph::write_csv` writes two tables and
  `RoadGraph::write_graphml` a directed graph for NetworkX or igraph. The
  drivable network of Małopolskie (585,581 nodes, 622,493 edges) builds in
  1.5 s on 4 threads. `examples/export_graph.rs` runs it.

## 0.9.0 (2026-12-25)

### Breaking

- `changes::SplitReport` has a new public field, `input_bytes_released`.
  Code that builds the struct field by field must set it; code that only
  reads the report is unaffected (#22).

### Splitting a file into shards

Europe into 64 shards, with an index made during the download, takes 5.5 to
6 minutes on a 4-core GitHub runner with an EPYC 9V45, where it took 9. It
reads 44 GiB from the disk and writes 37, where it read 93 and wrote 50, and
its memory peaks at about 3.4 GiB. The shards hold the same bytes as before,
apart from the nested relations below.

- New `index_file::PreparedIndex` keeps a PBF's blob index, what each blob
  holds with its ID ranges, a balanced split's node histogram and the
  0.05-degree cell of every node in a file beside the PBF.
  `changes::split_pbf_with_index` splits with it instead of reading the input
  for them first; with the cells it does not read the nodes to find their
  shards either. The index names its PBF by length and a hash of its first
  and last MiB, and is refused once the PBF changes. The new `index_pbf`
  example writes it, with `--stdin` while a download arrives, and
  `split_shards` takes `--index`. `index_pbf --no-node-cells` leaves the
  cells out, which are most of its size (Germany: 96 MB) (#23). If
  `index_pbf` is interrupted, the PBF is the old or the new one, never a
  partial file, and the index may be missing: the README says how to rebuild
  it (#26).
- New `changes::split_pbf_consuming` splits as `split_pbf` does and gives
  the input's disk back as it goes: each blob becomes a hole in the input
  (`FALLOC_FL_PUNCH_HOLE`, Linux) once the last pass that reads it is done,
  so the shards fill the room the input frees instead of sitting beside a
  whole copy of it. The input is left as zeros past its header, also when
  the split fails. Europe's disk peak falls from 70 to 37 GiB.
  `SplitReport::input_bytes_released` gives the bytes freed, and the
  `split_shards` example takes `--consume-input` (#22).
  `changes::split_pbf_consuming_with_index` does the same with an index.
- Nodes, ways and relations are written straight into the shard files. The
  ways and relations went to temporary files first and were copied behind
  the nodes at the end, which wrote 15 GB of a Europe split twice.
- On Linux, a split whose files do not fit in memory keeps the ways in the
  page cache between its two passes over them, as far as they fit, and drops
  the nodes and the shards from it.
- The splitter leaves none of the input mapped behind the blobs it has read.
  Page faults of a neighbouring window mapped pages of a finished one again,
  and they stayed mapped for the rest of the split.
- The node map takes two bytes an entry instead of four, and the relation
  member lists half their room. Encoder and block buffers are reused from
  window to window (#23).
- The nodes of many ways are looked up together, and a relation's members
  among a few IDs rather than all of them.
- Relations nested in other relations reach every shard their members do,
  however deep the nesting and whatever order the file has them in. Shards
  were passed up through three rounds of parents, which could leave a deeper
  parent out of a shard (#27).
- New build profile `dist` (`cargo build --profile dist`), for the examples
  on large files: 8% less CPU for the splitter.

### Reading blobs and tags

- Passes 1 and 2 unpack blobs with libdeflate, as the blob index and the
  splitter do, into a buffer each worker keeps. A blob whose `raw_size` is
  wrong or missing still goes through flate2, so what is accepted and what
  is an error stay the same.
- `Tags` stores its pairs back to back in one string, with where each key and
  value ends beside it, instead of a string for every key and value: two
  allocations an object, whatever its tags. New `Tags::into_parts` hands
  those over to a caller that keeps tags the same way.
- Together these take pass 1 over Małopolskie from 415 to 377 ms on 4
  threads, and the decoding in pass 2 from 2.70 to 2.47 s of thread time.
- Dense node groups are decoded as they are walked instead of into three
  vectors first: framing and walking Germany's 450 million nodes takes 7.2
  CPU-seconds instead of 9.0 (#23).

### Node lookups

- A node store in mapped files that fits in memory stays there. The store
  told the kernel its pages are read at random, to turn readahead off, and
  since Linux 6.3 that also makes the kernel reclaim them as if nothing had
  read them: whatever else streamed through the page cache pushed the store
  out, and lookups read it back a page at a time. The advice is now only
  given to a store of more than half the available memory (`MemAvailable`,
  or the room under a cgroup limit), where readahead does cost more.
  Compiling Poland with 4.2 GB of memory: 476,000 major page faults to
  10,000, and 159 s to 137 s (with the faster lookups below).
- `PackedNodeStore::get_many_decimicro` takes about 11% less time
  (Małopolskie's 31 million way nodes from RAM: 51 to 45 ns each). A way's
  next node is stored just before the last one as often as just after it, so
  both sides are looked at before searching; the search has no branches to
  mispredict; and the block index and each location are prefetched, instead
  of up to 1 KiB of every block.

## 0.8.1 (2026-12-24)

### Locating more nodes than fit in memory

- New `stream_node_locations` reads the node blobs once and hands a callback
  every node's location, one `NodeBlock` at a time in file order (sorted by
  ID within the block, the first of a repeated ID kept), plus the tagged
  nodes `LocateOptions::keep_nodes` accepts, and keeps none of them. A caller
  whose wanted nodes are too many to hold as `locate_nodes` holds them (16
  bytes each, plus their IDs) merges each block against its own record of
  the IDs and stores the matches where it likes, instead of calling
  `locate_nodes` once per slice of its IDs and decoding every node blob each
  time. Wayfarer's continental partition, which located Europe's road nodes
  in 8 such reads, reads the nodes once: on Poland in 4 slices, locating its
  road nodes took 36.8 s with `locate_nodes` and 10.9 s with this, about the
  time of one `locate_nodes` read.

## 0.8.0 (2026-12-10)

### Breaking

- `roaring` goes from 0.11 to 0.12. `pass1::Pass1::multipolygon_way_ids` is
  a `RoaringTreemap`, so callers that name roaring's types must move to
  roaring 0.12 too (#20).
- `NormalizedRelationMember::role` is a `Role` instead of a `String`: an
  interned 4-byte handle that reads as the `&str` it stands for
  (`Role::new`, `as_str`, `Deref<Target = str>`, comparisons with `&str`,
  serde as a string). A member is 16 bytes instead of 40, and Poland's
  compile holds 30% less heap at the same speed (#16).

### Splitting a file into shards

- New `changes::split_pbf` writes one PBF per shard (`shard-NN.osm.pbf`, up
  to `MAX_SHARDS`) for sharded compiles: each shard holds the nodes in its
  area, the ways and relations that reach it and the nodes they need.
  `SplitOptions` picks the layout (`SplitLayout`, including a balanced k-d
  layout from a node histogram, `ShardLayout`, `node_histogram`), the
  compression and a dry run; `SplitReport` gives per-shard counts, copies
  across shards, pass timings and the memory held (#16).
- The splitter reads the input in long requests ahead of its workers and
  lets the kernel drop the input's pages once read. Germany into 64 shards,
  cold, under a 3 GiB memory limit with reads capped at 400 MB/s: 359 s to
  76 s, with the mapped peak down from 5.7 GB to 1.1 GB. Warm runs are
  unchanged (#19).

### Reading faster

- `NodeLocationStore::get_many` (and `PackedNodeStore::get_many_decimicro`)
  look up many node locations at once, fetching blocks ahead;
  `PackedRelationIndex::cursor` walks the way-to-relations index in way
  order (#16).
- `PrepareOptions::keep_relations` keeps only the relations a caller's tag
  test accepts (#16).
- `PbfBlobIndex::scan_reader_with` hands each data blob over as soon as its
  frame is read (#16).
- Mapped node stores are marked as read at random on Unix. On Poland under a
  memory limit that left about 60% of the store cacheable, disk reads fell
  from 141 GB to 16 GB and the read stage from 292 s to 211 s (#16).
- Blobs whose size is declared are inflated with libdeflate (`libdeflater`),
  about 1.2 times faster than zlib-rs on OSM blocks; flate2 stays the
  fallback (#19).

### Cutting a region or filtering by tags

- New `extract::extract_pbf` writes the objects of a box or polygon
  (`Region`), optionally only those a tag filter over `TagsRef` keeps
  (`ExtractOptions::keep`), as a new PBF sorted by type then id, like
  `osmium extract --strategy complete_ways` and `osmium tags-filter`. Ways
  that reach into the region and relations with a member there (and their
  parent relations) are kept; `References` adds the nodes of kept ways (the
  default) and the member ways and nodes of kept multipolygons. The header's
  box is the region's and its replication fields are the input's. Blocks
  whose objects are all kept are copied unchanged. Progress reports
  (`ExtractProgress`) and a cancel callback, as the passes have; a cancelled
  or failed extract removes its output. A 20 by 20 km box of the Małopolskie
  extract takes 3.4 s on 4 threads, against 5.8 s for osmium, which writes
  the same objects. `examples/clip_pbf.rs` runs it (#18).

## 0.7.0 (2026-11-24)

### Where changes reach

- New `changes::changed_area(base, changes)` returns the boxes, in degrees,
  of every object a change set creates, modifies or deletes, before and
  after; of every way the set doesn't hold whose node moved; and of every
  multipolygon or non-administrative boundary relation whose member changed
  (`ChangedArea`, `ChangedBox`). An area relation's box covers its node and
  way members; other relations (routes, administrative boundaries), drawn
  along their members, get a box per member. `changed_area_with` and
  `AreaOptions` also box every way in two or more "ordered" relations when an
  "indexed" relation changes, for renderers that, like Planetiler, order a
  way's relations by an index over the whole file. It reads
  the base file's way and relation blocks, a second pass for a relation's
  other members, and only the node blocks whose id range holds a node it
  needs. `osm-tile-compiler update --changed-tiles` turns the boxes into a
  `z/x/y` list.

## 0.6.0 (2026-11-23)

### Merging extracts

- New `changes::merge_files` (and `merge_files_with_progress`, which reports
  blocks read and can stop the merge) writes several PBFs sorted by type then
  id as one sorted PBF, as `osmium merge` does. Objects the inputs share are
  written once, from the first input that holds them. Blocks whose id range
  no other input reaches are copied byte for byte; the others are decoded,
  merged and written in blocks of 8,000 objects without metadata. The
  header's box covers every input's; its replication timestamp is the oldest
  input's, and its sequence number and server are kept only when every input
  names the same ones. Merging Małopolskie and Pomorskie takes 25 s on 4
  threads, and a compile of the result gives the same tiles as one of the
  file `osmium merge` writes. `examples/merge_pbf.rs` runs it.

## 0.5.0 (2026-11-21)

### Ways first: no node store

- New `locate_nodes` reads the node blobs once and returns the locations of a
  given set of node IDs (any order, repeats allowed), kept in memory in ID
  order at 16 bytes per ID, plus the tagged nodes `LocateOptions::keep_nodes`
  accepts, exactly as pass 1 keeps them. A caller that reads its ways first
  (pass 2 with `skip_nodes`) knows which nodes it needs and no longer needs
  pass 1: no node store, no relation index and no scratch files. A repeated
  node keeps its first location in file order, so files not sorted by ID work
  too. On Poland it locates the 40.2 M of 247.6 M nodes that roads use in
  10.7 s with 0.64 GB on four cores; Germany's road collection, which took
  975 s with the node store as it fell out of the page cache, takes 105 s
  plus 25 s for this pass.
- Breaking: `IngestStage` has a new variant, `IngestNodeLocations`, for this
  pass's progress reports.

### Build

- Dependency lower bounds are raised to the versions the code builds with
  (`serde` 1.0.229, `serde_json` 1.0.154, `tracing` 0.1.44, `tempfile`
  3.27.0).

## 0.4.0 (2026-11-19)

### Change files

The new `changes` module keeps an extract fresh without a database.
`ChangeSet::read_osc` reads OSM change files (`.osc`, `.osc.gz`) from a
replication server, and `apply_changes` writes an updated PBF from a
`BaseIndex` of the old one. Only the blocks a change touches are decoded and
written again; the rest are copied byte for byte, so 13 hours of planet diffs
apply to the Małopolskie extract in about 13 seconds on four threads, most of
it reading the diffs. The result holds the same objects as `osmium
apply-changes` writes. `examples/apply_osc.rs` runs the whole flow.

- A `Clip` keeps the planet diffs' changes that an extract could hold:
  changes to objects it holds, nodes created inside its header box, ways and
  relations that reach into it, and the nodes of every kept way. On
  Małopolskie, ways with missing nodes after 13 hours of diffs drop from 251
  to 1.
- Breaking: `PbfFileHeader` has a new public field, `replication_base_url`,
  the replication server whose diffs continue the file. Code that builds the
  struct with a literal needs to set it.

### Reading

- Pass 2 reads groups of ways straight from the wire, one value at a time as
  it uses them, instead of decoding every packed list into a vector up front.
  Ways in any encoding but the plain one every writer produces still go
  through a view, with the same results. Single-threaded on Małopolskie,
  inflating and reading the way blocks takes 0.8 s instead of 1.25 s, and
  classifying the blobs 50 ms instead of 95 ms. Pass 1 skips way groups
  undecoded, which matters on files not sorted by type.
- `Pass2Options::skip_relations` hands the sink no relations and decodes
  none, for a caller that took them from pass 1; on a file sorted by type the
  relation-only blobs are not read at all. `Pass2Options::queue_capacity`
  bounds the decoded blocks waiting for a slow sink (16 by default, as
  before).
- A relation's members are collected at their exact size, and
  `PackedRelationIndex` keeps way IDs, relation IDs and their boundaries in
  exact-size arrays, 16 bytes per way and 8 per membership instead of 24-byte
  ranges in doubling vectors. Together they take about 20 MB less of pass 1's
  memory on Małopolskie.

## 0.3.0 (2026-11-19)

### Packed node store

On a file sorted by ID, pass 1 now builds `NodeLocationStore::Packed`: the
node locations in ID order, in blocks of up to 128 nodes packed with a frame
of reference, about 6 bytes per node instead of 16. Each decode worker packs
its block's nodes and the collector appends them in file order, so there is
no spill, sort or rewrite. On the Małopolskie extract (24.3 million nodes)
the store takes 146 MiB instead of 370 MiB, pass 1 takes 0.6 s instead of
0.9 s on four threads, and a lookup about 80 ns instead of 140 ns.

- Breaking: `NodeLocationStore` has a third variant, `Packed(PackedNodeStore)`.
  `NodeStoreStrategy` still picks where the store lives: `Ram`, or `Disk`, a
  mapped file `temp_dir/node_store/nodes.packed` that the store deletes when
  dropped.
- A file whose node IDs do not increase from block to block falls back to
  the sharded `Ram` or `Disk` store, as before; so does a store reopened with
  `NodeLocationStore::open_disk`. `persist_to` writes the same shard files for
  every variant.
- `NodeLocationStore::cursor` returns a `NodeCursor`, which answers like
  `get` and skips the block search while IDs stay in one block.
- `NodeLocationStore::may_touch(node_ids, areas)` says whether nodes may lie
  in any of the `DecimicroBox`es, from the packed blocks' boxes, without
  looking the nodes up (always true for the sharded stores).
- `node_store::decode_decimicro` converts 1e-7 degree units as
  `decode_lat_lng` does.

### Reading one area

- `PrepareOptions::keep_nodes_within(boxes)` keeps only the tagged nodes
  inside the boxes, so a caller reading one area can skip the node blobs in
  pass 2.
- `Pass2Options::keep_ways_where(filter)` takes a `WayFilter`, a closure that
  sees each way's ID, node IDs and borrowed tags (`WayRef`) on the decode
  workers. With `may_touch` it drops the ways outside an area before they get
  owned tags.
- Breaking: `PrepareOptions` and `Pass2Options` are no longer `Copy`, since
  they can hold the boxes and the filter; clone them instead.

## 0.2.0 (2026-11-17)

### No more `osmpbfreader` at runtime

`osmpbfreader` and `protobuf` are now dev-dependencies only (the tests still
check the decoder against `osmpbfreader`). That drops the unmaintained
`smartstring` and, with it, `futures` 0.1, `futures-cpupool`, `par-map`,
`pub-iterator-type`, `flat_map` and `self_cell` from the dependency tree.

- Breaking: `Tags` is the crate's own type (`NodeTags` stays as another name
  for it). Keys and values are `compact_str` strings, so ones up to 24 bytes
  are stored inline as before; the pairs are still sorted by key, and a key
  the file repeats resolves as before. `get` returns `Option<&str>`, so drop
  a `.map(|value| value.as_str())` after it; `iter` yields `(&str, &str)`.
  `insert` takes `&str` and returns nothing.
- Breaking: `blob_index::read_blob_at` returns `blob_index::Blob`, generated
  by buffa from `proto/fileformat.proto`, and its payload is the
  `blob_index::BlobData` enum. A buffa release that changes generated
  messages is now a breaking change for this crate.
- The blob framing and file header are decoded with buffa, and pass 2 walks
  the file's blobs with the crate's own reader. Unlike `protobuf`, buffa does
  not reject a `BlobHeader` or `HeaderBBox` with a `required` field missing.

## 0.1.0 (2026-11-17)

First release on crates.io, as `osm-pbf-ingest`. Until now the crate was
`meridian-osm-ingest`, used from Git: depend on `osm-pbf-ingest` and import
`osm_pbf_ingest` instead.

### Progress share and cancel error

Ported from `meridian-routing`, where it landed after the split (the route
compiler's progress bar and cancel button need it):

- `SharedIngestProgress::fraction`: the share of the pass's blobs handled,
  0 to 1, for pass 1 and for pass 2 with `Pass2Options::skip_nodes` (the
  passes that plan their read set from the blob index); `None` for passes
  that stream the whole file. Breaking for code that builds the struct.
- `INGEST_CANCELLED`, the error every pass returns when `should_cancel`
  stopped it.
- `IngestBuildProfile::worker_threads` is public: the worker count a pass
  uses when the options set none.
- Pass 1 checks for a cancel once more before sorting the node store.

The routing copy's `prepare_ingest_index_keeping_nodes_with_threads` and
`run_pass2_ways_and_relations_with_threads` are not ported: they took owned
`Tags` filters, and `PrepareOptions` / `Pass2Options` cover them.

### Code layout

`lib.rs` is now the crate docs and re-exports. Pass 1 and pass 2 live in
their own modules, and the reader, decode-worker and in-order collector
threads both passes ran as separate copies are one `pipeline` module with its
own tests. Output is unchanged (checked byte-for-byte on five extracts).

- Breaking: removed `run_shared_ingest` and `SharedIngestSink`, the
  three-pass ingest that decoded every object through `osmpbfreader`. Nothing
  called them; use pass 1 and pass 2. `IngestStage::Pass1Relations`,
  `Pass2Ways` and `Pass3Nodes` are no longer reported, and stay only so
  serialized metrics that name them still deserialize.
- A `Pass2Sink` error now stops the reader and workers and waits for them
  before pass 2 returns, as a decode error or a cancel already did.
- When a worker fails to decode a block, pass 1 and pass 2 report that error
  after handing on every block before it, instead of the first error to
  arrive.
- A panic while decoding a block is now that block's error. Before, the
  pass kept decoding the rest of the file, holding every later block in
  memory, and only reported the panic at the end.

### buffa block decoding

Pass 1, pass 2, blob classification and `PbfObjectReader` decode
`PrimitiveBlock`s with buffa views over `proto/osmformat.proto`, a copy of
the OSM schema trimmed to the fields this crate reads. Object metadata and
changesets are skipped unparsed, string tables and packed arrays are read in
place, and each worker reuses one inflate buffer. Output is byte-identical
(pass 1 with and without a node filter, pass 2 full and ways-only, checked
on five real extracts). On 95–194 MiB extracts:

- pass 1: 1.17–1.31x faster;
- pass 2, every object: 1.13–1.22x faster;
- pass 2, ways and relations with a way filter: 1.43–1.83x faster.

A string-table index past the end of the table is now an error instead of a
panic in a worker thread. The generated code is checked in under
`src/proto/`; regenerate it with `scripts/gen-proto.sh`. The crate depends
on buffa 0.9.2 from crates.io. The speedups above were measured with buffa's
proposed `PackedView` (anthropics/buffa#815 and #816), which reads the packed
fields of nodes, ways and relations without a `Vec` per field; on 0.9.2,
which decodes them into `Vec`s, pass 2 over every object is 15–20% slower
than that.

### Borrowed tag filters

- New `TagsRef`, an object's tags borrowed from its block, and `TagLookup`,
  implemented by `TagsRef` and `Tags`, for helpers shared by filters and sinks.
- `PrepareOptions::keep_nodes` now takes `fn(&TagsRef) -> bool`, so pass 1
  builds owned tags only for the nodes it keeps.
- New `Pass2Options` and `run_pass2_with_options`: worker count, `skip_nodes`
  and a `keep_ways` filter over `TagsRef`. `run_pass2` and
  `run_pass2_with_threads` are shorthands for it.
- Deprecated `prepare_ingest_index_keeping_nodes` and
  `run_pass2_ways_and_relations`, whose filters take owned `Tags`. They still
  work, and keep exactly what the new filters keep.

### Pass 1 speedups

`prepare_ingest_index*` produces the same output as before (checked
byte-for-byte on five real extracts), about 10% faster on 95–194 MiB
regional extracts with the default disk node store:

- Decode workers insert node locations into the store themselves. Before, the
  single in-order collector thread did it, and that was the slowest part of
  pass 1.
- Dense nodes are decoded straight from the packed arrays. Pass 1 no longer
  builds an `osmpbfreader::Node` for every node, or allocates tag strings
  unless a `keep_node` filter needs them.

Desktop builds still keep the node store in RAM only for inputs up to
32 MiB. Callers with memory to spare can pick the RAM store for larger
inputs with `PrepareOptions::node_store`, which skips the disk store's
spill and rewrite at about twice the PBF size in RAM.

### API

- New `PrepareOptions` and `prepare_ingest_index_with_options`: worker count,
  node-store strategy and `keep_node` filter in any combination. The existing
  `prepare_ingest_index*` functions are shorthands for it.
- New `node_store::encode_decimicro` and `NodeWorkerChunk::push_decimicro`.
- New metric `PreparedIngestMetrics::node_insert_ms`, summed across workers.
  `collector_node_push_ms` is now always 0.
- Breaking: `NodeLocationStoreBuilder` is now an opaque struct instead of an
  enum, and `push_chunk` takes `&self` so threads can share the builder.

Moved out of the `meridian-routing` workspace into its own repository, with
its history. The code is unchanged from `meridian-routing` at `c4b88ea`.
