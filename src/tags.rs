//! Owned tags, and borrowed tag access for filters.
//!
//! A pass decides whether to keep an object from its tags before building the
//! owned [`Tags`] it hands out. [`TagsRef`] lets the filter read the tags
//! straight out of the block's string table, so an object the filter rejects
//! costs no allocation at all.

use std::cmp::Ordering;
use std::hash::{Hash, Hasher};

/// An object's tags, owned: the `tags` of the nodes, ways and relations the
/// passes hand out.
///
/// The pairs are sorted by key and each key appears once. They are stored
/// back to back in one string, with where each key and value ends beside it
/// ([`into_parts`](Self::into_parts)), so tags take two allocations however
/// many there are.
///
/// Collecting pairs into `Tags` keeps the first value of a repeated key;
/// [`insert`](Self::insert) replaces the value of a key already present.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Tags {
    /// Each tag's key, then its value, in key order.
    text: String,
    /// Where each tag's key and value end in `text`; a key starts where the
    /// tag before it ends.
    ends: Vec<(u32, u32)>,
}

impl Tags {
    pub fn new() -> Self {
        Self::default()
    }

    /// The value of `key`, or `None` when there is no such tag.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.position(key).ok().map(|index| self.pair(index).1)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.position(key).is_ok()
    }

    /// Whether there is a tag `key` with this `value`.
    pub fn contains(&self, key: &str, value: &str) -> bool {
        self.get(key) == Some(value)
    }

    /// Sets `key` to `value`, replacing the value it had. This writes all of
    /// the tags again: to build tags, collect them.
    pub fn insert(&mut self, key: &str, value: &str) {
        let (before, after) = match self.position(key) {
            Ok(index) => (index, index + 1),
            Err(index) => (index, index),
        };
        let pairs = self.iter();
        *self = Self::from_sorted(
            pairs
                .clone()
                .take(before)
                .chain([(key, value)])
                .chain(pairs.skip(after)),
        );
    }

    /// The key/value pairs, sorted by key.
    pub fn iter(&self) -> TagsIter<'_> {
        TagsIter {
            tags: self,
            range: 0..self.ends.len(),
        }
    }

    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    /// The tags as they are stored, for a caller that keeps them that way:
    /// each tag's key, then its value, back to back in key order, and where
    /// each key and value ends in that. A key starts where the tag before it
    /// ends.
    ///
    /// ```
    /// use osm_pbf_ingest::Tags;
    ///
    /// let tags = Tags::from_iter([("name", "A"), ("highway", "path")]);
    /// let (text, ends) = tags.into_parts();
    /// assert_eq!(text, "highwaypathnameA");
    /// assert_eq!(ends, [(7, 11), (15, 16)]);
    /// ```
    pub fn into_parts(self) -> (String, Vec<(u32, u32)>) {
        (self.text, self.ends)
    }

    /// Tags from pairs in key order, each key once.
    fn from_sorted<'a>(pairs: impl Iterator<Item = (&'a str, &'a str)> + Clone) -> Self {
        let (count, bytes) = pairs.clone().fold((0, 0), |(count, bytes), (key, value)| {
            (count + 1, bytes + key.len() + value.len())
        });
        // Every end fits when the last one does.
        assert!(
            u32::try_from(bytes).is_ok(),
            "an object's tags exceed 4 GiB"
        );
        let mut text = String::with_capacity(bytes);
        let mut ends = Vec::with_capacity(count);
        for (key, value) in pairs {
            text.push_str(key);
            let key_end = text.len() as u32;
            text.push_str(value);
            ends.push((key_end, text.len() as u32));
        }
        Self { text, ends }
    }

    fn pair(&self, index: usize) -> (&str, &str) {
        let start = match index.checked_sub(1) {
            Some(before) => self.ends[before].1 as usize,
            None => 0,
        };
        let (key_end, value_end) = self.ends[index];
        let (key_end, value_end) = (key_end as usize, value_end as usize);
        (&self.text[start..key_end], &self.text[key_end..value_end])
    }

    fn position(&self, key: &str) -> Result<usize, usize> {
        let (mut low, mut high) = (0, self.ends.len());
        while low < high {
            let middle = low + (high - low) / 2;
            match self.pair(middle).0.cmp(key) {
                Ordering::Less => low = middle + 1,
                Ordering::Equal => return Ok(middle),
                Ordering::Greater => high = middle,
            }
        }
        Err(low)
    }
}

/// By the pairs, as a sorted map compares.
impl Ord for Tags {
    fn cmp(&self, other: &Self) -> Ordering {
        self.iter().cmp(other.iter())
    }
}

impl PartialOrd for Tags {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Hash for Tags {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.text.hash(state);
        self.ends.hash(state);
    }
}

impl<K: AsRef<str>, V: AsRef<str>> FromIterator<(K, V)> for Tags {
    /// Collects the pairs, keeping the first value of a key that repeats.
    fn from_iter<I: IntoIterator<Item = (K, V)>>(pairs: I) -> Self {
        let mut pairs: Vec<(K, V)> = pairs.into_iter().collect();
        // A stable sort keeps a repeated key's pairs in their given order, and
        // `dedup_by` removes all but the first of each run.
        pairs.sort_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));
        pairs.dedup_by(|later, earlier| later.0.as_ref() == earlier.0.as_ref());
        Self::from_sorted(pairs.iter().map(|(k, v)| (k.as_ref(), v.as_ref())))
    }
}

impl<'a> IntoIterator for &'a Tags {
    type Item = (&'a str, &'a str);
    type IntoIter = TagsIter<'a>;

    fn into_iter(self) -> TagsIter<'a> {
        self.iter()
    }
}

impl std::fmt::Debug for Tags {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_map().entries(self.iter()).finish()
    }
}

/// The pairs of a [`Tags`], sorted by key.
#[derive(Clone)]
pub struct TagsIter<'a> {
    tags: &'a Tags,
    range: std::ops::Range<usize>,
}

impl<'a> Iterator for TagsIter<'a> {
    type Item = (&'a str, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        self.range.next().map(|index| self.tags.pair(index))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.range.size_hint()
    }

    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        self.range.nth(n).map(|index| self.tags.pair(index))
    }
}

impl DoubleEndedIterator for TagsIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.range.next_back().map(|index| self.tags.pair(index))
    }
}

impl ExactSizeIterator for TagsIter<'_> {}

/// An object's tags, borrowed from the block that holds it. Filters such as
/// [`PrepareOptions::keep_nodes`](crate::PrepareOptions::keep_nodes) receive
/// one.
///
/// [`get`](Self::get) answers exactly as the owned [`Tags`] built for the same
/// object would, including for a key the file repeats. [`iter`](Self::iter)
/// yields the pairs in file order, repeats included.
#[derive(Clone, Copy)]
pub struct TagsRef<'a> {
    pairs: &'a [(&'a str, &'a str)],
    /// Which value a repeated key resolves to. As in osmpbfreader, the last
    /// one wins for dense nodes and the first for every other object.
    repeat: Repeat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Repeat {
    FirstWins,
    LastWins,
}

impl<'a> TagsRef<'a> {
    pub(crate) fn new(pairs: &'a [(&'a str, &'a str)], repeat: Repeat) -> Self {
        Self { pairs, repeat }
    }

    /// The value of `key`, or `None` when the object has no such tag.
    pub fn get(&self, key: &str) -> Option<&'a str> {
        let matches = |&&(k, _): &&(&str, &str)| k == key;
        let found = match self.repeat {
            Repeat::FirstWins => self.pairs.iter().find(matches),
            Repeat::LastWins => self.pairs.iter().rev().find(matches),
        };
        found.map(|&(_, value)| value)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.pairs.iter().any(|&(k, _)| k == key)
    }

    /// The key/value pairs in file order. A key the file repeats appears once
    /// per occurrence.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&'a str, &'a str)> + 'a {
        self.pairs.iter().copied()
    }

    /// The number of pairs in the file, repeats included.
    pub fn len(&self) -> usize {
        self.pairs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    /// The owned tags a pass hands out for this object.
    pub fn to_tags(&self) -> Tags {
        // Files mostly list an object's tags in key order.
        if self.pairs.is_sorted_by(|a, b| a.0 < b.0) {
            return Tags::from_sorted(self.pairs.iter().copied());
        }
        match self.repeat {
            Repeat::FirstWins => self.iter().collect(),
            // Collecting keeps the first of a repeated key, so collect the
            // pairs back to front to keep the last.
            Repeat::LastWins => self.pairs.iter().rev().copied().collect(),
        }
    }
}

/// Which objects a pass keeps, judged by their tags.
#[derive(Debug, Clone, Copy)]
pub(crate) enum TagFilter {
    All,
    /// The filter of a deprecated entry point, which reads owned tags.
    Owned(fn(&Tags) -> bool),
    Borrowed(fn(&TagsRef<'_>) -> bool),
}

impl TagFilter {
    /// The owned tags of an object this keeps, or `None` when it rejects it.
    pub(crate) fn keep(self, pairs: &[(&str, &str)], repeat: Repeat) -> Option<Tags> {
        let tags = TagsRef::new(pairs, repeat);
        match self {
            Self::All => Some(tags.to_tags()),
            Self::Owned(keep) => {
                let owned = tags.to_tags();
                keep(&owned).then_some(owned)
            }
            Self::Borrowed(keep) => keep(&tags).then(|| tags.to_tags()),
        }
    }
}

impl std::fmt::Debug for TagsRef<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_map().entries(self.iter()).finish()
    }
}

/// Read access shared by [`Tags`] and [`TagsRef`], so one helper can serve a
/// pass filter and the code that later reads the kept objects' owned tags.
///
/// ```
/// use osm_pbf_ingest::TagLookup;
///
/// fn is_road(tags: &(impl TagLookup + ?Sized)) -> bool {
///     tags.has_tag("highway") || tags.tag("route") == Some("ferry")
/// }
/// ```
pub trait TagLookup {
    /// The value of `key`, or `None` when there is no such tag.
    fn tag(&self, key: &str) -> Option<&str>;

    fn has_tag(&self, key: &str) -> bool {
        self.tag(key).is_some()
    }
}

impl TagLookup for Tags {
    fn tag(&self, key: &str) -> Option<&str> {
        self.get(key)
    }

    fn has_tag(&self, key: &str) -> bool {
        self.contains_key(key)
    }
}

/// Whether `ours` holds the same pairs, in the same order, as the tags
/// osmpbfreader builds.
#[cfg(test)]
pub(crate) fn same_as_osmpbfreader(ours: &Tags, theirs: &osmpbfreader::Tags) -> bool {
    ours.iter()
        .eq(theirs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
}

impl TagLookup for TagsRef<'_> {
    fn tag(&self, key: &str) -> Option<&str> {
        self.get(key)
    }

    fn has_tag(&self, key: &str) -> bool {
        self.contains_key(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPEATED: &[(&str, &str)] = &[("highway", "primary"), ("name", "A"), ("name", "B")];

    #[test]
    fn get_resolves_a_repeated_key_as_the_owned_tags_do() {
        for repeat in [Repeat::FirstWins, Repeat::LastWins] {
            let tags = TagsRef::new(REPEATED, repeat);
            let owned = tags.to_tags();
            assert_eq!(tags.get("name"), owned.tag("name"), "{repeat:?}");
            assert_eq!(tags.get("highway"), Some("primary"));
            assert_eq!(tags.get("missing"), None);
            assert_eq!(owned.len(), 2);
        }
        assert_eq!(
            TagsRef::new(REPEATED, Repeat::FirstWins).get("name"),
            Some("A")
        );
        assert_eq!(
            TagsRef::new(REPEATED, Repeat::LastWins).get("name"),
            Some("B")
        );
    }

    /// The pairs osmpbfreader builds an object's tags from: out of order, with
    /// repeated keys, and long enough values to leave the inline storage.
    const SHUFFLED: &[(&str, &str)] = &[
        ("name", "A"),
        ("highway", "primary"),
        ("name", "B"),
        ("addr:street", "a street name longer than twenty-four bytes"),
        ("amenity", "cafe"),
        ("highway", "secondary"),
        ("name", "C"),
    ];

    #[test]
    fn to_tags_matches_osmpbfreader_construction() {
        for pairs in [REPEATED, SHUFFLED] {
            // Every object but a dense node: osmpbfreader collects the pairs.
            let collected: osmpbfreader::Tags =
                pairs.iter().map(|&(k, v)| (k.into(), v.into())).collect();
            let ours = TagsRef::new(pairs, Repeat::FirstWins).to_tags();
            assert!(same_as_osmpbfreader(&ours, &collected), "{ours:?}");

            // A dense node: osmpbfreader inserts them one by one.
            let mut inserted = osmpbfreader::Tags::new();
            for &(k, v) in pairs {
                inserted.insert(k.into(), v.into());
            }
            let ours = TagsRef::new(pairs, Repeat::LastWins).to_tags();
            assert!(same_as_osmpbfreader(&ours, &inserted), "{ours:?}");
        }
    }

    #[test]
    fn owned_tags_read_like_a_sorted_map() {
        let mut tags: Tags = SHUFFLED.iter().copied().collect();
        assert_eq!(tags.len(), 4);
        assert_eq!(
            tags.iter().map(|(k, _)| k).collect::<Vec<_>>(),
            ["addr:street", "amenity", "highway", "name"]
        );
        assert_eq!(tags.get("name"), Some("A"));
        assert!(tags.contains("highway", "primary"));
        assert!(!tags.contains("highway", "secondary"));
        assert!(!tags.contains_key("missing"));

        tags.insert("name", "D");
        tags.insert("barrier", "gate");
        assert_eq!(tags.get("name"), Some("D"));
        assert_eq!(tags.len(), 5);
        assert_eq!((&tags).into_iter().nth(1), Some(("amenity", "cafe")));
        assert_eq!(tags.iter().next_back(), Some(("name", "D")));
        assert_eq!(
            format!("{:?}", Tags::from_iter([("a", "1")])),
            r#"{"a": "1"}"#
        );
        assert!(Tags::new().is_empty());
        // As maps compare: by the pairs, not by the text they add up to.
        let of = |pairs: &[(&str, &str)]| pairs.iter().copied().collect::<Tags>();
        assert!(of(&[("a", "b")]) != of(&[("ab", "")]));
        assert!(of(&[("a", "z")]) < of(&[("ab", "")]));
        assert!(of(&[("a", "1")]) < of(&[("a", "1"), ("b", "")]));
        assert_eq!(of(&[("b", "2"), ("a", "1")]), of(&[("a", "1"), ("b", "2")]));
    }

    #[test]
    fn tag_lookup_reads_owned_and_borrowed_tags_alike() {
        fn is_cafe(tags: &(impl TagLookup + ?Sized)) -> bool {
            tags.tag("amenity") == Some("cafe") && tags.has_tag("name")
        }
        let pairs = [("amenity", "cafe"), ("name", "A")];
        let borrowed = TagsRef::new(&pairs, Repeat::FirstWins);
        assert!(is_cafe(&borrowed));
        assert!(is_cafe(&borrowed.to_tags()));
        assert!(!is_cafe(&TagsRef::new(&pairs[..1], Repeat::FirstWins)));
    }

    #[test]
    fn iter_and_len_keep_file_order_and_repeats() {
        let tags = TagsRef::new(REPEATED, Repeat::FirstWins);
        assert_eq!(tags.len(), 3);
        assert!(!tags.is_empty());
        assert_eq!(tags.iter().collect::<Vec<_>>(), REPEATED);
        assert!(TagsRef::new(&[], Repeat::FirstWins).is_empty());
    }
}
