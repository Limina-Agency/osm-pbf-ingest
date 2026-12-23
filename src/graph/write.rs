//! Writing a [`RoadGraph`] as CSV or GraphML.
//!
//! Both use the attribute names OSMnx uses (`x`, `y`, `osmid`, `length`,
//! `speed_kph`), which pgRouting's `id`, `source`, `target`, `x` and `y` fit
//! beside.

use super::{GraphEdge, RoadGraph};
use rustc_hash::FxHashMap;
use std::io::{self, Write};

/// Edge attributes with a meaning of their own, which a copied way tag cannot
/// take the name of.
const RESERVED: &[&str] = &[
    "id",
    "source",
    "target",
    "osmid",
    "highway",
    "oneway",
    "reversed",
    "length",
    "maxspeed_kph",
    "speed_kph",
    "access",
    "geometry",
];

pub(super) fn check_tag_keys(keys: &[String]) -> Result<(), String> {
    for (index, key) in keys.iter().enumerate() {
        if RESERVED.contains(&key.as_str()) {
            return Err(format!("the graph has its own edge attribute {key:?}"));
        }
        if key.is_empty() || keys[..index].contains(key) {
            return Err(format!("edge tag {key:?} is empty or given twice"));
        }
    }
    Ok(())
}

impl RoadGraph {
    /// Writes the graph as two CSV tables with a header row.
    ///
    /// Nodes: `id` (the OSM node), `x`, `y` (longitude, latitude), `barrier`,
    /// `blocked`.
    ///
    /// Edges: `id` (counted from 0), `source`, `target` (node `id`s), `osmid`
    /// (the way), `highway`, `oneway`, `length` (metres), `maxspeed_kph`,
    /// `speed_kph`, `access`, a column for each
    /// [edge tag](super::GraphOptions::edge_tags), and `geometry` (a WKT
    /// `LINESTRING`, longitude first). An edge with `oneway` false can be
    /// travelled from target to source too. See [`GraphNode`](super::GraphNode)
    /// and [`GraphEdge`] for what the values mean; an absent one is empty.
    pub fn write_csv(&self, nodes: impl Write, edges: impl Write) -> Result<(), String> {
        self.write_csv_nodes(nodes)
            .and_then(|()| self.write_csv_edges(edges))
            .map_err(|error| format!("could not write the graph as CSV: {error}"))
    }

    fn write_csv_nodes(&self, mut out: impl Write) -> io::Result<()> {
        writeln!(out, "id,x,y,barrier,blocked")?;
        for node in self.nodes() {
            write!(out, "{},{:.7},{:.7},", node.id, node.lng, node.lat)?;
            write_field(&mut out, node.barrier)?;
            writeln!(out, ",{}", node.blocked)?;
        }
        out.flush()
    }

    fn write_csv_edges(&self, mut out: impl Write) -> io::Result<()> {
        write!(
            out,
            "id,source,target,osmid,highway,oneway,length,maxspeed_kph,speed_kph,access"
        )?;
        for key in self.edge_tag_keys() {
            write!(out, ",")?;
            write_field(&mut out, Some(key))?;
        }
        writeln!(out, ",geometry")?;
        for (id, edge) in self.edges().enumerate() {
            write!(
                out,
                "{id},{},{},{},{},{},{:.3},",
                self.nodes[edge.source].id,
                self.nodes[edge.target].id,
                edge.way_id,
                edge.highway,
                edge.oneway,
                edge.length_m
            )?;
            if let Some(maxspeed) = edge.maxspeed_kph {
                write!(out, "{maxspeed}")?;
            }
            write!(out, ",{},", edge.speed_kph)?;
            write_field(&mut out, edge.access)?;
            for value in edge.tags() {
                write!(out, ",")?;
                write_field(&mut out, value)?;
            }
            write!(out, ",\"")?;
            write_linestring(&mut out, edge.shape())?;
            writeln!(out, "\"")?;
        }
        out.flush()
    }

    /// Writes the graph as GraphML with typed attributes: directed, so an
    /// edge open both ways is written once for each direction, the second with
    /// `reversed` true and its geometry turned around.
    ///
    /// The attributes are those of [`write_csv`](Self::write_csv). A node's
    /// GraphML `id` is its OSM ID; an edge's counts the edges between the same
    /// two nodes in the same direction from 0, as NetworkX's keys do.
    ///
    /// OSMnx works on the graph NetworkX reads. Its own `load_graphml` does
    /// not take typed attributes, so read it with NetworkX:
    ///
    /// ```python
    /// G = nx.read_graphml("walk.graphml", node_type=int, force_multigraph=True)
    /// for _, _, data in G.edges(data=True):
    ///     data["geometry"] = shapely.from_wkt(data["geometry"])
    /// ```
    pub fn write_graphml(&self, out: impl Write) -> Result<(), String> {
        self.graphml(out)
            .map_err(|error| format!("could not write the graph as GraphML: {error}"))
    }

    fn graphml(&self, mut out: impl Write) -> io::Result<()> {
        writeln!(out, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>")?;
        writeln!(
            out,
            "<graphml xmlns=\"http://graphml.graphdrawing.org/xmlns\">"
        )?;
        let mut declare = |owner: &str, name: &str, kind: &str| {
            write!(out, "<key id=\"{owner}.")?;
            write_xml(&mut out, name)?;
            write!(out, "\" for=\"{owner}\" attr.name=\"")?;
            write_xml(&mut out, name)?;
            writeln!(out, "\" attr.type=\"{kind}\"/>")
        };
        declare("graph", "crs", "string")?;
        for (name, kind) in [
            ("x", "double"),
            ("y", "double"),
            ("barrier", "string"),
            ("blocked", "boolean"),
        ] {
            declare("node", name, kind)?;
        }
        for (name, kind) in [
            ("osmid", "long"),
            ("highway", "string"),
            ("oneway", "boolean"),
            ("reversed", "boolean"),
            ("length", "double"),
            ("maxspeed_kph", "double"),
            ("speed_kph", "double"),
            ("access", "string"),
        ] {
            declare("edge", name, kind)?;
        }
        for key in self.edge_tag_keys() {
            declare("edge", key, "string")?;
        }
        declare("edge", "geometry", "string")?;

        writeln!(out, "<graph edgedefault=\"directed\">")?;
        writeln!(out, "<data key=\"graph.crs\">epsg:4326</data>")?;
        for node in self.nodes() {
            write!(
                out,
                "<node id=\"{}\"><data key=\"node.x\">{:.7}</data><data key=\"node.y\">{:.7}</data>",
                node.id, node.lng, node.lat
            )?;
            write_data(&mut out, "node", "barrier", node.barrier)?;
            writeln!(
                out,
                "<data key=\"node.blocked\">{}</data></node>",
                node.blocked
            )?;
        }
        let mut parallel: FxHashMap<(usize, usize), u32> = FxHashMap::default();
        for edge in self.edges() {
            let mut key = |source: usize, target: usize| {
                let next = parallel.entry((source, target)).or_default();
                *next += 1;
                *next - 1
            };
            let there = key(edge.source, edge.target);
            self.graphml_edge(&mut out, &edge, there, false)?;
            if !edge.oneway {
                let back = key(edge.target, edge.source);
                self.graphml_edge(&mut out, &edge, back, true)?;
            }
        }
        writeln!(out, "</graph>")?;
        writeln!(out, "</graphml>")?;
        out.flush()
    }

    fn graphml_edge(
        &self,
        out: &mut impl Write,
        edge: &GraphEdge<'_>,
        key: u32,
        reversed: bool,
    ) -> io::Result<()> {
        let (source, target) = if reversed {
            (edge.target, edge.source)
        } else {
            (edge.source, edge.target)
        };
        write!(
            out,
            "<edge id=\"{key}\" source=\"{}\" target=\"{}\">\
             <data key=\"edge.osmid\">{}</data>\
             <data key=\"edge.highway\">{}</data>\
             <data key=\"edge.oneway\">{}</data>\
             <data key=\"edge.reversed\">{reversed}</data>\
             <data key=\"edge.length\">{:.3}</data>",
            self.nodes[source].id,
            self.nodes[target].id,
            edge.way_id,
            edge.highway,
            edge.oneway,
            edge.length_m
        )?;
        if let Some(maxspeed) = edge.maxspeed_kph {
            write!(out, "<data key=\"edge.maxspeed_kph\">{maxspeed}</data>")?;
        }
        write!(
            out,
            "<data key=\"edge.speed_kph\">{}</data>",
            edge.speed_kph
        )?;
        write_data(out, "edge", "access", edge.access)?;
        for (name, value) in self.edge_tag_keys().iter().zip(edge.tags()) {
            write_data(out, "edge", name, value)?;
        }
        write!(out, "<data key=\"edge.geometry\">")?;
        if reversed {
            let shape: Vec<_> = edge.shape().collect();
            write_linestring(out, shape.into_iter().rev())?;
        } else {
            write_linestring(out, edge.shape())?;
        }
        writeln!(out, "</data></edge>")
    }
}

fn write_linestring(
    out: &mut impl Write,
    shape: impl Iterator<Item = (f64, f64)>,
) -> io::Result<()> {
    write!(out, "LINESTRING (")?;
    for (index, (lat, lng)) in shape.enumerate() {
        let separator = if index == 0 { "" } else { ", " };
        write!(out, "{separator}{lng:.7} {lat:.7}")?;
    }
    write!(out, ")")
}

/// A CSV field, quoted when it has to be.
fn write_field(out: &mut impl Write, value: Option<&str>) -> io::Result<()> {
    let value = value.unwrap_or_default();
    if value.contains([',', '"', '\n', '\r']) {
        write!(out, "\"{}\"", value.replace('"', "\"\""))
    } else {
        write!(out, "{value}")
    }
}

/// A GraphML `data` element, or nothing without a value.
fn write_data(
    out: &mut impl Write,
    owner: &str,
    name: &str,
    value: Option<&str>,
) -> io::Result<()> {
    let Some(value) = value else { return Ok(()) };
    write!(out, "<data key=\"{owner}.")?;
    write_xml(out, name)?;
    write!(out, "\">")?;
    write_xml(out, value)?;
    write!(out, "</data>")
}

/// Text or an attribute value, escaped, without the characters XML 1.0 has no
/// way to write.
fn write_xml(out: &mut impl Write, text: &str) -> io::Result<()> {
    for c in text.chars() {
        match c {
            '&' => write!(out, "&amp;")?,
            '<' => write!(out, "&lt;")?,
            '>' => write!(out, "&gt;")?,
            '"' => write!(out, "&quot;")?,
            '\u{fffe}' | '\u{ffff}' => {}
            c if c.is_control() && !matches!(c, '\t' | '\n' | '\r' | '\u{85}') => {}
            c => write!(out, "{c}")?,
        }
    }
    Ok(())
}
