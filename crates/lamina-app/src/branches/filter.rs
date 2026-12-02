//! The sidebar's ref filter: which rows a query keeps and where the query
//! matched each label.
//!
//! The work is pure so it can be tested without a window. The caller builds the
//! ref tree; the filter keeps the leaves whose short name contains the query
//! and the folders above them. Folders that survive count only the matches
//! below them and are always drawn open, so a match is never hidden inside a
//! fold the user closed earlier.

use std::ops::Range;

use super::tree::RefNode;

/// A leaf the filter matches by name.
pub(super) trait Named {
    /// The ref's short name: `main`, `origin/feature/x`, `v1`.
    fn ref_name(&self) -> &str;
}

/// The nodes a query kept, and how many leaves matched.
pub(super) struct Filtered<T> {
    pub(super) nodes: Vec<FilteredNode<T>>,
    pub(super) matches: usize,
}

/// A kept node with the ranges of its label to highlight.
pub(super) enum FilteredNode<T> {
    Leaf {
        label: String,
        value: T,
        highlights: Vec<Range<usize>>,
    },
    Folder {
        path: String,
        segment: String,
        highlights: Vec<Range<usize>>,
        children: Vec<FilteredNode<T>>,
    },
}

impl<T> FilteredNode<T> {
    /// How many matched refs sit below the node.
    pub(super) fn leaf_count(&self) -> usize {
        match self {
            FilteredNode::Leaf { .. } => 1,
            FilteredNode::Folder { children, .. } => {
                children.iter().map(FilteredNode::leaf_count).sum()
            }
        }
    }
}

/// Whether `name` contains `filter` case-insensitively.
pub(super) fn matches(name: &str, filter: &str) -> bool {
    name.to_lowercase().contains(&filter.trim().to_lowercase())
}

/// The nodes of `tree` whose refs match `query`, pruned to the folders above
/// them.
///
/// `scope` is the ref "show only" limits the list to; while both are active a
/// row has to match each, so the scope banner and the filter box cannot
/// disagree about what is listed.
pub(super) fn filter_tree<T: Named>(
    tree: Vec<RefNode<T>>,
    query: &str,
    scope: Option<&str>,
) -> Filtered<T> {
    let query = query.trim();
    let mut matches = 0;
    let nodes = keep(tree, query, scope, &mut matches);
    Filtered { nodes, matches }
}

fn keep<T: Named>(
    tree: Vec<RefNode<T>>,
    query: &str,
    scope: Option<&str>,
    matches: &mut usize,
) -> Vec<FilteredNode<T>> {
    tree.into_iter()
        .filter_map(|node| match node {
            RefNode::Leaf { label, path, value } => {
                if !keeps(&value, query, scope) {
                    return None;
                }
                *matches += 1;
                Some(FilteredNode::Leaf {
                    highlights: label_highlights(&path, &label, query),
                    label,
                    value,
                })
            }
            RefNode::Folder {
                path,
                segment,
                children,
            } => {
                let children = keep(children, query, scope, matches);
                (!children.is_empty()).then(|| FilteredNode::Folder {
                    highlights: highlight_ranges(&segment, query),
                    path,
                    segment,
                    children,
                })
            }
        })
        .collect()
}

fn keeps<T: Named>(value: &T, query: &str, scope: Option<&str>) -> bool {
    let name = value.ref_name();
    matches(name, query) && scope.is_none_or(|scope| matches(name, scope))
}

/// The ranges of `label` to highlight: every match in the ref's path inside
/// its section, clipped to the part the row draws.
///
/// A row under a folder shows only its last segment, so a query that spans the
/// folder and the branch still highlights the branch's part of the match.
fn label_highlights(path: &str, label: &str, query: &str) -> Vec<Range<usize>> {
    let offset = path.len().saturating_sub(label.len());
    highlight_ranges(path, query)
        .into_iter()
        .filter_map(|range| {
            let start = range.start.max(offset);
            let end = range.end.min(path.len());
            (start < end).then(|| start - offset..end - offset)
        })
        .collect()
}

/// The byte ranges of `label` holding every non-overlapping occurrence of
/// `query`, ignoring ASCII case.
///
/// The range has to index the label that is drawn, not the full ref name: a
/// row under a folder shows only its last segment.
fn highlight_ranges(label: &str, query: &str) -> Vec<Range<usize>> {
    let query = query.trim();
    if query.is_empty() {
        return Vec::new();
    }
    let needle = query.as_bytes();
    let mut ranges = Vec::new();
    let mut next = 0;
    for (start, _) in label.char_indices() {
        if start < next {
            continue;
        }
        let end = start + needle.len();
        if end > label.len() {
            break;
        }
        if !label.is_char_boundary(end) {
            continue;
        }
        if label.as_bytes()[start..end].eq_ignore_ascii_case(needle) {
            ranges.push(start..end);
            next = end;
        }
    }
    ranges
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init)]
mod tests {
    use super::*;
    use crate::branches::tree::ref_tree;

    struct TestLeaf(String);

    impl Named for TestLeaf {
        fn ref_name(&self) -> &str {
            &self.0
        }
    }

    fn tree(names: &[&str]) -> Vec<RefNode<TestLeaf>> {
        ref_tree(
            names
                .iter()
                .map(|name| ((*name).to_owned(), TestLeaf((*name).to_owned())))
                .collect(),
        )
    }

    /// The kept tree as each row reads: a folder prints its segment, a leaf its
    /// label.
    fn shape<T>(nodes: &[FilteredNode<T>]) -> Vec<String> {
        nodes
            .iter()
            .map(|node| match node {
                FilteredNode::Leaf { label, .. } => format!("leaf:{label}"),
                FilteredNode::Folder {
                    segment, children, ..
                } => format!("folder:{segment}[{}]", shape(children).join(",")),
            })
            .collect()
    }

    #[test]
    fn a_query_keeps_only_matching_leaves_and_the_folders_above_them() {
        let names = ["feature/ble-pairing", "feature/other", "release/v2", "main"];

        let filtered = filter_tree(tree(&names), "ble", None);
        assert_eq!(shape(&filtered.nodes), ["folder:feature[leaf:ble-pairing]"]);
        assert_eq!(filtered.matches, 1, "only the matching ref counts");

        // A folder that loses every match disappears with its parent.
        let nested = filter_tree(tree(&["a/b/c", "a/b/d"]), "zzz", None);
        assert!(nested.nodes.is_empty());
        assert_eq!(nested.matches, 0);
    }

    #[test]
    fn matching_ignores_case_and_is_a_substring_of_the_short_name() {
        // The remote prefix is part of the short name, so `ORIGIN` finds every
        // branch under that remote.
        let names = ["origin/feature/ble-pairing", "origin/main"];
        let filtered = filter_tree(tree(&names), "ORIGIN/FEATURE", None);
        assert_eq!(
            shape(&filtered.nodes),
            ["folder:origin[leaf:feature/ble-pairing]"]
        );
        assert_eq!(filtered.matches, 1);

        let found = filter_tree(tree(&names), "bLe-Pa", None);
        assert_eq!(found.matches, 1);
    }

    #[test]
    fn no_match_keeps_nothing() {
        let filtered = filter_tree(tree(&["main", "topic"]), "release", None);
        assert!(filtered.nodes.is_empty());
        assert_eq!(filtered.matches, 0);
    }

    #[test]
    fn highlights_index_the_drawn_label_and_skip_overlaps() {
        assert_eq!(highlight_ranges("ble-pairing", "ble"), [0..3].to_vec());
        assert_eq!(highlight_ranges("feature/Ble-x", "BLE"), [8..11].to_vec());
        assert_eq!(
            highlight_ranges("aaaa", "aa"),
            [0..2, 2..4],
            "matches do not overlap each other"
        );
        assert!(highlight_ranges("main", "zzz").is_empty());
        assert!(highlight_ranges("main", "").is_empty());
    }

    #[test]
    fn a_match_spanning_a_folder_still_highlights_the_leaf() {
        let filtered = filter_tree(
            tree(&["feature/ble-pairing", "feature/other"]),
            "feature/ble",
            None,
        );
        let highlight = filtered.nodes.iter().find_map(|node| match node {
            FilteredNode::Folder { children, .. } => {
                children.iter().find_map(|child| match child {
                    FilteredNode::Leaf {
                        label, highlights, ..
                    } => Some((label.clone(), highlights.clone())),
                    FilteredNode::Folder { .. } => None,
                })
            }
            FilteredNode::Leaf { .. } => None,
        });
        assert_eq!(
            highlight,
            Some(("ble-pairing".to_owned(), [0..3].to_vec())),
            "the folder's part of the match is not drawn on the leaf"
        );
    }

    #[test]
    fn the_scope_narrows_the_same_tree_as_the_query() {
        let names = ["origin/main", "origin/topic"];
        let filtered = filter_tree(tree(&names), "origin", Some("main"));
        assert_eq!(shape(&filtered.nodes), ["folder:origin[leaf:main]"]);
        assert_eq!(filtered.matches, 1);
    }
}
