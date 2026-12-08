//! Extracts of synthetic files, read back with `osmpbfreader`, an
//! encoder-independent decoder.

use super::*;
use crate::blob_index::PbfBlobIndex;
use crate::test_pbf::{
    TestNode, TestRelation, TestRelationMember, TestWay, node_block, pbf_file, relation_block,
    way_block, write_fixture,
};
use osmpbfreader::osmformat::relation::MemberType;
use osmpbfreader::{OsmId, OsmObj, OsmPbfReader};
use std::collections::HashSet;
use std::path::PathBuf;

/// Every object of a file in file order, as `n1`, `w10`, `r20`.
fn ids(path: &Path) -> Vec<String> {
    let mut reader = OsmPbfReader::new(File::open(path).unwrap());
    reader
        .iter()
        .map(|object| match object.unwrap() {
            OsmObj::Node(node) => format!("n{}", node.id.0),
            OsmObj::Way(way) => format!("w{}", way.id.0),
            OsmObj::Relation(relation) => format!("r{}", relation.id.0),
        })
        .collect()
}

/// Every object as text, with its tags, coordinates, nodes and members.
fn objects(path: &Path) -> Vec<String> {
    let mut reader = OsmPbfReader::new(File::open(path).unwrap());
    reader
        .iter()
        .map(|object| {
            let object = object.unwrap();
            let mut tags: Vec<String> = object
                .tags()
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect();
            tags.sort();
            let tags = tags.join(",");
            match object {
                OsmObj::Node(node) => format!(
                    "n{} {} {} {tags}",
                    node.id.0, node.decimicro_lat, node.decimicro_lon
                ),
                OsmObj::Way(way) => {
                    let nodes: Vec<String> =
                        way.nodes.iter().map(|node| node.0.to_string()).collect();
                    format!("w{} {} {tags}", way.id.0, nodes.join(","))
                }
                OsmObj::Relation(relation) => {
                    let members: Vec<String> = relation
                        .refs
                        .iter()
                        .map(|member| {
                            let id = match member.member {
                                OsmId::Node(id) => format!("n{}", id.0),
                                OsmId::Way(id) => format!("w{}", id.0),
                                OsmId::Relation(id) => format!("r{}", id.0),
                            };
                            format!("{id}:{}", member.role)
                        })
                        .collect();
                    format!("r{} {} {tags}", relation.id.0, members.join(","))
                }
            }
        })
        .collect()
}

fn member(
    member_type: MemberType,
    member_id: i64,
    role: &'static str,
) -> TestRelationMember<'static> {
    TestRelationMember {
        member_type,
        member_id,
        role,
    }
}

/// Six nodes, three inside the box 19.0 to 19.5 east, 50.0 to 50.5 north
/// (1, 2 and 6); way 10 crosses its edge, 11 and 12 are outside, 13 inside.
/// Multipolygon 20 has ways 10 and 12; route 21 is outside; 22 has relation
/// 20 as a member and 23 relation 21.
fn fixture() -> Vec<u8> {
    let node = |id, lat, lng, tags| TestNode { id, lat, lng, tags };
    pbf_file(
        true,
        &[
            node_block(&[
                node(1, 50.1, 19.1, &[("amenity", "cafe")]),
                node(2, 50.2, 19.2, &[]),
                node(3, 50.3, 19.8, &[]),
            ]),
            node_block(&[
                node(4, 50.9, 19.9, &[]),
                node(5, 50.95, 19.95, &[("highway", "stop")]),
                node(6, 50.4, 19.4, &[]),
            ]),
            way_block(&[
                TestWay {
                    id: 10,
                    node_ids: &[1, 2, 3],
                    tags: &[("highway", "residential")],
                },
                TestWay {
                    id: 11,
                    node_ids: &[4, 5],
                    tags: &[("highway", "track")],
                },
            ]),
            way_block(&[
                TestWay {
                    id: 12,
                    node_ids: &[3, 4],
                    tags: &[],
                },
                TestWay {
                    id: 13,
                    node_ids: &[2, 6],
                    tags: &[("barrier", "fence")],
                },
            ]),
            relation_block(&[
                TestRelation {
                    id: 20,
                    members: &[
                        member(MemberType::WAY, 10, "outer"),
                        member(MemberType::WAY, 12, "outer"),
                    ],
                    tags: &[("type", "multipolygon"), ("landuse", "forest")],
                },
                TestRelation {
                    id: 21,
                    members: &[
                        member(MemberType::NODE, 5, "stop"),
                        member(MemberType::WAY, 11, ""),
                    ],
                    tags: &[("type", "route"), ("route", "bus")],
                },
                TestRelation {
                    id: 22,
                    members: &[member(MemberType::RELATION, 20, "")],
                    tags: &[("type", "site")],
                },
                TestRelation {
                    id: 23,
                    members: &[member(MemberType::RELATION, 21, "")],
                    tags: &[("type", "superroute")],
                },
            ]),
        ],
    )
}

fn the_box() -> Region {
    Region::Bounds(PbfHeaderBounds {
        west: 19.0,
        south: 50.0,
        east: 19.5,
        north: 50.5,
    })
}

fn run(dir: &Path, input: &[u8], options: &ExtractOptions) -> (ExtractReport, PathBuf) {
    let input = write_fixture(dir, input);
    let output = dir.join("extract.osm.pbf");
    let report = extract_pbf(&input, &output, options, |_| {}, || false).unwrap();
    (report, output)
}

/// Every node a way of the file uses is in the file.
fn assert_complete_ways(path: &Path) {
    let mut reader = OsmPbfReader::new(File::open(path).unwrap());
    let mut nodes = HashSet::new();
    for object in reader.iter() {
        match object.unwrap() {
            OsmObj::Node(node) => {
                nodes.insert(node.id.0);
            }
            OsmObj::Way(way) => {
                for node in &way.nodes {
                    assert!(
                        nodes.contains(&node.0),
                        "way {} lacks node {}",
                        way.id.0,
                        node.0
                    );
                }
            }
            OsmObj::Relation(_) => {}
        }
    }
}

#[test]
fn a_box_keeps_complete_ways_and_the_relations_that_reach_in() {
    let dir = tempfile::tempdir().unwrap();
    let (report, output) = run(
        dir.path(),
        &fixture(),
        &ExtractOptions::new().region(the_box()),
    );
    assert_eq!(
        ids(&output),
        ["n1", "n2", "n3", "n6", "w10", "w13", "r20", "r22"]
    );
    assert_eq!((report.nodes, report.ways, report.relations), (4, 2, 2));
    assert!(report.sorted);
    assert_complete_ways(&output);
    // Objects come through whole.
    let written = objects(&output);
    assert!(written.contains(&"n1 501000000 191000000 amenity=cafe".to_string()));
    assert!(written.contains(&"w10 1,2,3 highway=residential".to_string()));
    assert!(
        written.contains(&"r20 w10:outer,w12:outer landuse=forest,type=multipolygon".to_string())
    );

    let header = PbfBlobIndex::scan(&output).unwrap().header().clone();
    assert_eq!(
        header.bounds,
        Some(PbfHeaderBounds {
            west: 19.0,
            south: 50.0,
            east: 19.5,
            north: 50.5,
        })
    );
    assert!(header.sorted_type_then_id());
    assert_eq!(
        report.output_bytes,
        std::fs::metadata(&output).unwrap().len()
    );
}

#[test]
fn without_references_a_crossing_way_keeps_only_its_nodes_inside() {
    let dir = tempfile::tempdir().unwrap();
    let options = ExtractOptions::new()
        .region(the_box())
        .references(References::None);
    let (_, output) = run(dir.path(), &fixture(), &options);
    assert_eq!(ids(&output), ["n1", "n2", "n6", "w10", "w13", "r20", "r22"]);
}

#[test]
fn multipolygons_get_every_member_way_with_its_nodes() {
    let dir = tempfile::tempdir().unwrap();
    let options = ExtractOptions::new()
        .region(the_box())
        .references(References::Multipolygons);
    let (_, output) = run(dir.path(), &fixture(), &options);
    assert_eq!(
        ids(&output),
        [
            "n1", "n2", "n3", "n4", "n6", "w10", "w12", "w13", "r20", "r22"
        ]
    );
    assert_complete_ways(&output);
}

#[test]
fn a_filter_over_the_whole_file_keeps_its_ways_nodes() {
    let dir = tempfile::tempdir().unwrap();
    let options = ExtractOptions::new()
        .keep(|kind, tags| kind == ObjectKind::Way && tags.contains_key("highway"));
    let (report, output) = run(dir.path(), &fixture(), &options);
    assert_eq!(ids(&output), ["n1", "n2", "n3", "n4", "n5", "w10", "w11"]);
    assert_eq!(report.relations, 0);
    // The header keeps the input's box.
    let header = PbfBlobIndex::scan(&output).unwrap().header().clone();
    assert_eq!(header.bounds.unwrap().west, 18.85);
}

#[test]
fn a_filter_sees_every_kind() {
    let dir = tempfile::tempdir().unwrap();
    let options = ExtractOptions::new()
        .keep(|_, tags| tags.contains_key("highway"))
        .references(References::None);
    let (_, output) = run(dir.path(), &fixture(), &options);
    assert_eq!(ids(&output), ["n5", "w10", "w11"]);
}

#[test]
fn a_filtered_multipolygon_brings_its_members() {
    let dir = tempfile::tempdir().unwrap();
    let options = ExtractOptions::new()
        .keep(|_, tags| tags.get("landuse") == Some("forest"))
        .references(References::Multipolygons);
    let (_, output) = run(dir.path(), &fixture(), &options);
    assert_eq!(ids(&output), ["n1", "n2", "n3", "n4", "w10", "w12", "r20"]);
    // Only the multipolygon matched; its members come without a match.
    let options = options.references(References::WayNodes);
    std::fs::remove_file(&output).unwrap();
    let (_, output) = run(dir.path(), &fixture(), &options);
    assert_eq!(ids(&output), ["r20"]);
}

#[test]
fn a_filter_and_a_box_together() {
    let dir = tempfile::tempdir().unwrap();
    let options = ExtractOptions::new()
        .region(the_box())
        .keep(|_, tags| tags.contains_key("amenity") || tags.contains_key("barrier"));
    let (_, output) = run(dir.path(), &fixture(), &options);
    assert_eq!(ids(&output), ["n1", "n2", "n6", "w13"]);
}

#[test]
fn a_polygon_with_a_hole() {
    let dir = tempfile::tempdir().unwrap();
    let outer = vec![
        [19.0, 50.0],
        [19.5, 50.0],
        [19.5, 50.5],
        [19.0, 50.5],
        [19.0, 50.0],
    ];
    // Around node 2.
    let hole = vec![
        [19.15, 50.15],
        [19.25, 50.15],
        [19.25, 50.25],
        [19.15, 50.25],
    ];
    let options = ExtractOptions::new()
        .region(Region::Polygon(vec![outer, hole]))
        .references(References::None);
    let (_, output) = run(dir.path(), &fixture(), &options);
    // Node 2 is in the hole; ways 10 and 13 reach in through nodes 1 and 6.
    assert_eq!(ids(&output), ["n1", "n6", "w10", "w13", "r20", "r22"]);
    let header = PbfBlobIndex::scan(&output).unwrap().header().clone();
    assert_eq!(header.bounds.unwrap().north, 50.5);
}

#[test]
fn everything_is_a_copy_of_every_block() {
    let dir = tempfile::tempdir().unwrap();
    let input = fixture();
    let (report, output) = run(dir.path(), &input, &ExtractOptions::new());
    assert_eq!(report.blobs_copied, 5);
    assert_eq!(report.blobs_written, 0);
    assert_eq!(
        objects(&output),
        objects(&dir.path().join("fixture.osm.pbf"))
    );
}

#[test]
fn kept_objects_of_many_blocks_are_packed_into_full_blocks() {
    let dir = tempfile::tempdir().unwrap();
    // Three blocks of 6,000 nodes on a line west to east, every other node
    // inside the box.
    let tags: &[(&str, &str)] = &[];
    let blocks: Vec<Vec<u8>> = (0..3)
        .map(|block| {
            let nodes: Vec<TestNode<'_>> = (0..6000)
                .map(|index| {
                    let id = block * 6000 + index + 1;
                    TestNode {
                        id,
                        lat: 50.25,
                        lng: if id % 2 == 0 { 19.25 } else { 20.0 },
                        tags,
                    }
                })
                .collect();
            node_block(&nodes)
        })
        .collect();
    let (report, output) = run(
        dir.path(),
        &pbf_file(true, &blocks),
        &ExtractOptions::new().region(the_box()),
    );
    assert_eq!(report.nodes, 9000);
    // 9,000 nodes: one full block and one of 1,000.
    assert_eq!((report.blobs_written, report.blobs_copied), (2, 0));
    let written = ids(&output);
    assert_eq!(written.len(), 9000);
    assert_eq!(written.first().unwrap(), "n2");
    assert_eq!(written.last().unwrap(), "n18000");
}

#[test]
fn an_unsorted_file_is_written_by_type_but_not_declared_sorted() {
    let dir = tempfile::tempdir().unwrap();
    let node = |id, lat, lng| TestNode {
        id,
        lat,
        lng,
        tags: &[],
    };
    let input = pbf_file(
        false,
        &[
            way_block(&[TestWay {
                id: 10,
                node_ids: &[2, 1],
                tags: &[],
            }]),
            node_block(&[node(2, 50.1, 19.1), node(1, 50.2, 19.2)]),
        ],
    );
    let (report, output) = run(dir.path(), &input, &ExtractOptions::new().region(the_box()));
    assert!(!report.sorted);
    assert_eq!(ids(&output), ["n2", "n1", "w10"]);
    let header = PbfBlobIndex::scan(&output).unwrap().header().clone();
    assert!(!header.sorted_type_then_id());
}

#[test]
fn a_cancelled_extract_leaves_no_output() {
    let dir = tempfile::tempdir().unwrap();
    let input = write_fixture(dir.path(), &fixture());
    let output = dir.path().join("extract.osm.pbf");
    let reports = std::cell::Cell::new(0);
    let result = extract_pbf(
        &input,
        &output,
        &ExtractOptions::new(),
        |_| reports.set(reports.get() + 1),
        || reports.get() >= 1,
    );
    assert_eq!(result.unwrap_err(), crate::INGEST_CANCELLED);
    assert!(!output.exists());
}

#[test]
fn an_existing_output_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let input = write_fixture(dir.path(), &fixture());
    let output = dir.path().join("taken.osm.pbf");
    std::fs::write(&output, b"keep").unwrap();
    assert!(extract_pbf(&input, &output, &ExtractOptions::new(), |_| {}, || false).is_err());
    assert_eq!(std::fs::read(&output).unwrap(), b"keep");
}

#[test]
fn bad_regions_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let input = write_fixture(dir.path(), &fixture());
    let output = dir.path().join("extract.osm.pbf");
    for region in [
        Region::Bounds(PbfHeaderBounds {
            west: 19.0,
            south: 51.0,
            east: 19.5,
            north: 50.0,
        }),
        Region::Polygon(vec![vec![[19.0, 50.0], [19.5, 50.0]]]),
        Region::Polygon(Vec::new()),
    ] {
        let options = ExtractOptions::new().region(region);
        assert!(extract_pbf(&input, &output, &options, |_| {}, || false).is_err());
        assert!(!output.exists());
    }
}
