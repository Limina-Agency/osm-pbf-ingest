use super::*;
use crate::test_pbf::{TestNode, TestWay, node_block, pbf_file, way_block, write_fixture};

fn node<'a>(id: i64, lat: f64, lng: f64, tags: &'a [(&'a str, &'a str)]) -> TestNode<'a> {
    TestNode { id, lat, lng, tags }
}

fn way<'a>(id: i64, node_ids: &'a [i64], tags: &'a [(&'a str, &'a str)]) -> TestWay<'a> {
    TestWay { id, node_ids, tags }
}

const ROAD: &[(&str, &str)] = &[("highway", "residential")];

fn build(nodes: &[TestNode<'_>], ways: &[TestWay<'_>], options: GraphOptions) -> RoadGraph {
    let dir = tempfile::tempdir().unwrap();
    let path = write_fixture(
        dir.path(),
        &pbf_file(true, &[node_block(nodes), way_block(ways)]),
    );
    build_graph(
        &path,
        IngestBuildProfile::DesktopFull,
        options,
        |_| {},
        || false,
    )
    .unwrap()
}

fn drive(nodes: &[TestNode<'_>], ways: &[TestWay<'_>]) -> RoadGraph {
    build(nodes, ways, GraphOptions::new(GraphProfile::Drive))
}

/// Nodes 1 to `count`, going east along the equator, 0.001 degrees apart.
fn row(count: i64) -> Vec<TestNode<'static>> {
    (1..=count)
        .map(|id| node(id, 0.0, id as f64 / 1000.0, &[]))
        .collect()
}

/// `(way, source, target, points)` of each edge.
fn edges(graph: &RoadGraph) -> Vec<(i64, i64, i64, usize)> {
    graph
        .edges()
        .map(|edge| {
            (
                edge.way_id,
                graph.node(edge.source).id,
                graph.node(edge.target).id,
                edge.shape().len(),
            )
        })
        .collect()
}

fn node_ids(graph: &RoadGraph) -> Vec<i64> {
    graph.nodes().map(|node| node.id).collect()
}

#[test]
fn ways_are_cut_where_they_meet() {
    let graph = drive(
        &row(7),
        &[
            way(10, &[1, 2, 3, 4], ROAD),
            way(11, &[5, 3, 6], ROAD),
            // Meets way 10 at node 2, but is not a road: no junction there.
            way(12, &[2, 7], &[("waterway", "ditch")]),
        ],
    );
    assert_eq!(
        edges(&graph),
        [(10, 1, 3, 3), (10, 3, 4, 2), (11, 5, 3, 2), (11, 3, 6, 2)]
    );
    assert_eq!(node_ids(&graph), [1, 3, 4, 5, 6]);
    assert_eq!(graph.metrics().ways, 2);
    // 0.001 degrees of the equator is 111.195 m.
    let first = graph.edge(0);
    assert!((first.length_m - 222.39).abs() < 0.01, "{}", first.length_m);
    assert_eq!(
        first.shape().collect::<Vec<_>>(),
        [(0.0, 0.001), (0.0, 0.002), (0.0, 0.003)]
    );
    let mut lengths: f64 = graph.edges().map(|edge| edge.length_m).sum();
    // Way 10 is 3 steps long, way 11 is 2 + 3.
    lengths -= 8.0 * 111.195;
    assert!(lengths.abs() < 0.01, "{lengths}");
}

#[test]
fn loops_and_crossings_of_one_way_are_cut_where_it_repeats() {
    let graph = drive(
        &row(9),
        &[
            // A ring no other road reaches.
            way(10, &[1, 2, 3, 1], ROAD),
            // A lollipop: a stem and a loop at its end.
            way(11, &[4, 5, 6, 7, 5], ROAD),
            // A node repeated in place is not a junction.
            way(12, &[8, 8, 9, 9], ROAD),
        ],
    );
    assert_eq!(
        edges(&graph),
        [(10, 1, 1, 4), (11, 4, 5, 2), (11, 5, 5, 4), (12, 8, 9, 2)]
    );
}

#[test]
fn one_way_edges_run_in_their_direction() {
    let graph = drive(
        &row(6),
        &[
            way(10, &[1, 2], &[("highway", "primary"), ("oneway", "yes")]),
            way(11, &[3, 4, 5], &[("highway", "primary"), ("oneway", "-1")]),
            way(12, &[5, 6], ROAD),
        ],
    );
    assert_eq!(edges(&graph), [(10, 1, 2, 2), (11, 5, 3, 3), (12, 5, 6, 2)]);
    assert_eq!(
        graph.edges().map(|edge| edge.oneway).collect::<Vec<_>>(),
        [true, true, false]
    );
    assert_eq!(
        graph.edge(1).shape().collect::<Vec<_>>(),
        [(0.0, 0.005), (0.0, 0.004), (0.0, 0.003)]
    );
}

#[test]
fn a_barrier_cuts_the_way_and_marks_who_it_stops() {
    let mut nodes = row(3);
    nodes[1].tags = &[("barrier", "bollard")];
    // A barrier on no road.
    nodes.push(node(4, 1.0, 1.0, &[("barrier", "gate")]));
    let ways = [way(10, &[1, 2, 3], ROAD)];
    for (profile, blocked) in [(GraphProfile::Drive, true), (GraphProfile::Walk, false)] {
        let graph = build(&nodes, &ways, GraphOptions::new(profile));
        assert_eq!(edges(&graph), [(10, 1, 2, 2), (10, 2, 3, 2)]);
        let barrier = graph.node(1);
        assert_eq!(
            (barrier.id, barrier.barrier, barrier.blocked),
            (2, Some("bollard"), blocked)
        );
        assert_eq!(graph.node(0).barrier, None);
        assert_eq!(graph.node_count(), 3);
    }
}

#[test]
fn a_missing_node_leaves_a_gap() {
    // Nodes 10 and up are not in the file.
    let graph = drive(
        &row(6),
        &[
            way(20, &[10, 1, 2, 11, 3, 12, 4, 5, 6], ROAD),
            way(21, &[10, 11], ROAD),
        ],
    );
    assert_eq!(edges(&graph), [(20, 1, 2, 2), (20, 4, 6, 3)]);
    assert_eq!(node_ids(&graph), [1, 2, 4, 6]);
    assert_eq!(graph.metrics().missing_node_refs, 5);
}

#[test]
fn an_empty_network_has_no_nodes_or_edges() {
    let graph = drive(&row(2), &[way(10, &[1, 2], &[("building", "yes")])]);
    assert_eq!((graph.node_count(), graph.edge_count()), (0, 0));
    let (mut nodes, mut edges) = (Vec::new(), Vec::new());
    graph.write_csv(&mut nodes, &mut edges).unwrap();
    assert_eq!(nodes, b"id,x,y,barrier,blocked\n");
    assert_eq!(edges.iter().filter(|&&byte| byte == b'\n').count(), 1);
}

/// Two parallel roads between nodes 1 and 3, one of them one-way and named
/// with characters that need escaping.
fn written(options: GraphOptions) -> RoadGraph {
    build(
        &[
            node(1, 50.0614300, 19.9365800, &[]),
            node(2, 50.0614301, 19.9365900, &[]),
            node(3, -0.5, 19.94, &[("barrier", "gate"), ("access", "no")]),
        ],
        &[
            way(
                10,
                &[1, 2, 3],
                &[
                    ("highway", "primary"),
                    ("maxspeed", "50"),
                    ("name", "A \"B\" & <C>, D\u{1}"),
                    ("oneway", "yes"),
                    ("motor_vehicle", "destination"),
                ],
            ),
            way(11, &[1, 3], ROAD),
        ],
        options,
    )
}

#[test]
fn csv_tables() {
    let graph = written(GraphOptions::new(GraphProfile::Drive).edge_tags(["name"]));
    let (mut nodes, mut edges) = (Vec::new(), Vec::new());
    graph.write_csv(&mut nodes, &mut edges).unwrap();
    assert_eq!(
        String::from_utf8(nodes).unwrap(),
        "id,x,y,barrier,blocked\n\
         1,19.9365800,50.0614300,,false\n\
         3,19.9400000,-0.5000000,gate,true\n"
    );
    let (long, short) = (graph.edge(0).length_m, graph.edge(1).length_m);
    assert_eq!(
        String::from_utf8(edges).unwrap(),
        format!(
            "id,source,target,osmid,highway,oneway,length,maxspeed_kph,speed_kph,access,name,geometry\n\
             0,1,3,10,primary,true,{long:.3},50,50,destination,\"A \"\"B\"\" & <C>, D\u{1}\",\
             \"LINESTRING (19.9365800 50.0614300, 19.9365900 50.0614301, 19.9400000 -0.5000000)\"\n\
             1,1,3,11,residential,false,{short:.3},,25,,,\
             \"LINESTRING (19.9365800 50.0614300, 19.9400000 -0.5000000)\"\n"
        )
    );
}

#[test]
fn graphml_is_directed_and_well_formed() {
    let graph = written(GraphOptions::new(GraphProfile::Drive));
    let mut out = Vec::new();
    graph.write_graphml(&mut out).unwrap();
    let text = String::from_utf8(out).unwrap();

    let mut reader = quick_xml::Reader::from_str(&text);
    reader.config_mut().check_end_names = true;
    let mut found = Vec::new();
    let mut declared = std::collections::HashSet::new();
    loop {
        use quick_xml::events::Event;
        let event = reader.read_event().unwrap();
        let (Event::Start(tag) | Event::Empty(tag)) = &event else {
            if event == Event::Eof {
                break;
            }
            continue;
        };
        let attribute = |name: &str| {
            let value = tag.try_get_attribute(name).unwrap().unwrap().value;
            value.into_owned()
        };
        match tag.name().as_ref() {
            "key" => assert!(declared.insert(attribute("id"))),
            "data" => assert!(declared.contains(&attribute("key"))),
            "edge" => found.push(["id", "source", "target"].map(attribute).join(" ")),
            _ => {}
        }
    }
    // The one-way road once, the other in both directions; the two that run
    // from 1 to 3 have different keys.
    assert_eq!(found, ["0 1 3", "1 1 3", "0 3 1"]);
    assert!(text.contains("<data key=\"edge.name\">A &quot;B&quot; &amp; &lt;C&gt;, D</data>"));
    assert!(text.contains("<data key=\"edge.reversed\">true</data><data key=\"edge.length\">"));
    assert!(text.contains("LINESTRING (19.9400000 -0.5000000, 19.9365800 50.0614300)"));
}

#[test]
fn edge_tags_cannot_shadow_the_graphs_own() {
    for keys in [&["highway"][..], &["lit", "lit"], &[""]] {
        let options = GraphOptions::new(GraphProfile::Walk).edge_tags(keys.iter().copied());
        let result = build_graph(
            Path::new("not read"),
            IngestBuildProfile::DesktopFull,
            options,
            |_| {},
            || false,
        );
        assert!(result.unwrap_err().contains("edge"), "{keys:?}");
    }
}

#[test]
fn cancelling_stops_the_build() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_fixture(dir.path(), &crate::test_pbf::sorted_fixture());
    let result = build_graph(
        &path,
        IngestBuildProfile::DesktopFull,
        GraphOptions::new(GraphProfile::Drive),
        |_| {},
        || true,
    );
    assert_eq!(result.unwrap_err(), INGEST_CANCELLED);
}
