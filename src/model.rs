//! The objects the passes hand out: nodes, ways and relations with owned tags,
//! grouped into batches.

use crate::tags::Tags;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationMemberType {
    Node,
    Way,
    Relation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NormalizedRelationMember {
    pub member_type: RelationMemberType,
    pub member_id: i64,
    #[serde(default)]
    pub role: Role,
}

/// A relation member's role, interned for the life of the process: a few
/// hundred distinct roles fill millions of members, so a member holds a
/// 4-byte handle (16 bytes in all) rather than a string of its own (40 bytes
/// and most often an allocation). It reads as the `&str` it stands for.
///
/// ```
/// use osm_pbf_ingest::Role;
///
/// let outer = Role::new("outer");
/// assert_eq!(outer, "outer");
/// assert_eq!(outer, Role::from(String::from("outer")));
/// assert!(Role::default().is_empty());
/// ```
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Role(u32);

/// Every role seen, by handle and by name; the names are leaked, so that a
/// role reads as `&'static str`. Handle 0 is the empty role.
struct Roles {
    names: Vec<&'static str>,
    handles: std::collections::HashMap<&'static str, u32>,
}

fn roles() -> &'static std::sync::RwLock<Roles> {
    static ROLES: std::sync::OnceLock<std::sync::RwLock<Roles>> = std::sync::OnceLock::new();
    ROLES.get_or_init(|| {
        std::sync::RwLock::new(Roles {
            names: vec![""],
            handles: std::collections::HashMap::from([("", 0)]),
        })
    })
}

impl Role {
    pub fn new(name: &str) -> Self {
        if name.is_empty() {
            return Self(0);
        }
        let read = roles()
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(&handle) = read.handles.get(name) {
            return Self(handle);
        }
        drop(read);
        let mut roles = roles()
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(&handle) = roles.handles.get(name) {
            return Self(handle);
        }
        let handle = u32::try_from(roles.names.len()).expect("fewer than 2^32 distinct roles");
        let name: &'static str = Box::leak(name.into());
        roles.names.push(name);
        roles.handles.insert(name, handle);
        Self(handle)
    }

    pub fn as_str(&self) -> &'static str {
        if self.0 == 0 {
            return "";
        }
        let roles = roles()
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        roles.names[self.0 as usize]
    }
}

impl std::ops::Deref for Role {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for Role {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl From<&str> for Role {
    fn from(name: &str) -> Self {
        Self::new(name)
    }
}

impl From<String> for Role {
    fn from(name: String) -> Self {
        Self::new(&name)
    }
}

impl PartialEq<str> for Role {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for Role {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl std::fmt::Debug for Role {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), formatter)
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for Role {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Role {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = std::borrow::Cow::<'de, str>::deserialize(deserializer)?;
        Ok(Self::new(&name))
    }
}

#[derive(Debug, Clone)]
pub struct NormalizedRelation {
    pub relation_id: i64,
    pub tags: Tags,
    /// In file order.
    pub members: Vec<NormalizedRelationMember>,
}

#[derive(Debug, Clone)]
pub struct NormalizedWay {
    pub way_id: i64,
    /// In file order, repeats included.
    pub node_ids: Vec<i64>,
    pub tags: Tags,
    /// At least four node refs, the first equal to the last.
    pub is_closed: bool,
}

#[derive(Debug, Clone)]
pub struct NormalizedNode {
    pub node_id: i64,
    /// Degrees.
    pub lat: f64,
    /// Degrees.
    pub lng: f64,
    pub tags: Tags,
}

impl NormalizedNode {
    /// A node at a position in units of 100 nanodegrees, converted to degrees
    /// exactly as `osmpbfreader::Node::lat` and `lon` convert it.
    pub(crate) fn from_decimicro(
        node_id: i64,
        decimicro_lat: i32,
        decimicro_lon: i32,
        tags: Tags,
    ) -> Self {
        Self {
            node_id,
            lat: decimicro_lat as f64 * 1e-7,
            lng: decimicro_lon as f64 * 1e-7,
            tags,
        }
    }
}

/// The relations of one block, in file order.
#[derive(Debug, Clone, Default)]
pub struct RelationBatch {
    pub relations: Vec<NormalizedRelation>,
    /// A rough size of the batch in memory, for sinks that buffer batches.
    pub estimated_bytes: usize,
}

/// The ways of one block, in file order.
#[derive(Debug, Clone, Default)]
pub struct WayBatch {
    pub ways: Vec<NormalizedWay>,
    /// A rough size of the batch in memory, for sinks that buffer batches.
    pub estimated_bytes: usize,
}

/// The tagged nodes of one block, in file order.
#[derive(Debug, Clone, Default)]
pub struct NodeBatch {
    pub nodes: Vec<NormalizedNode>,
    /// A rough size of the batch in memory, for sinks that buffer batches.
    pub estimated_bytes: usize,
}

// `push` adds a rough heap footprint to `estimated_bytes`: a fixed overhead,
// 64 bytes per tag, and the size of each member or node ref.

impl RelationBatch {
    pub(crate) fn push(&mut self, relation: NormalizedRelation) {
        self.estimated_bytes += 48usize
            .saturating_add(relation.tags.len().saturating_mul(64))
            .saturating_add(relation.members.len().saturating_mul(32));
        self.relations.push(relation);
    }
}

impl WayBatch {
    pub(crate) fn push(&mut self, way: NormalizedWay) {
        self.estimated_bytes += 32usize
            .saturating_add(way.tags.len().saturating_mul(64))
            .saturating_add(way.node_ids.len().saturating_mul(size_of::<i64>()));
        self.ways.push(way);
    }
}

impl NodeBatch {
    pub(crate) fn push(&mut self, node: NormalizedNode) {
        self.estimated_bytes += 24usize.saturating_add(node.tags.len().saturating_mul(64));
        self.nodes.push(node);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_member_holds_its_role_as_a_handle() {
        assert_eq!(size_of::<NormalizedRelationMember>(), 16);
        let roles = std::thread::scope(|scope| {
            let workers = (0..4)
                .map(|_| scope.spawn(|| ["inner", "outer", "", "stop"].map(Role::new)))
                .collect::<Vec<_>>();
            workers
                .into_iter()
                .map(|w| w.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(roles.windows(2).all(|pair| pair[0] == pair[1]));
        assert_eq!(
            roles[0].map(|role| role.as_str()),
            ["inner", "outer", "", "stop"]
        );
        let json = serde_json::to_string(&roles[0][1]).unwrap();
        assert_eq!(json, "\"outer\"");
        assert_eq!(serde_json::from_str::<Role>(&json).unwrap(), roles[0][1]);
    }
}
