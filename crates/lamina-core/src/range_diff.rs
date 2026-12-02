//! Commit-by-commit range-diff between two commit ranges.
//!
//! Compares `old_base..old_tip` against `new_base..new_tip` purely through
//! `gix` and [`crate::diff`], without invoking the `git` CLI. Each commit's
//! unified patch is normalized to strip hunk line offsets; commits whose
//! normalized patches match are paired as [`RangeDiffEntry::Unchanged`] first,
//! and the remaining commits are paired by minimum patch-diff cost using the
//! Hungarian algorithm with a creation/deletion cost threshold.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;

use gix::bstr::ByteSlice as _;
use gix::remote::Direction;
use imara_diff::{Algorithm, Diff, InternedInput};

use crate::diff::{DiffOptions, FileDiff, diff_text, to_unified};
use crate::repo::Repo;
use crate::{ChangeKind, Error, Oid, Result};

/// Maximum number of commits allowed in either range by default.
pub const MAX_RANGE_COMMITS: usize = 200;

/// Default creation/deletion cost threshold as a percentage (60%).
///
/// A pair `(old, new)` is accepted only when its patch-diff cost is strictly
/// less than `creation_factor / 100` of the cost of treating both commits as
/// removed plus added.
pub const DEFAULT_CREATION_FACTOR: u32 = 60;

/// Space kept for one reflog line while reading backwards.
const REFLOG_LINE_BUFFER: usize = 16 * 1024;

/// A commit range `base..tip` (commits reachable from `tip` and not from
/// `base`). `base: None` walks all commits reachable from `tip`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitRange {
    pub base: Option<Oid>,
    pub tip: Oid,
}

impl CommitRange {
    pub fn new(base: Oid, tip: Oid) -> Self {
        Self {
            base: Some(base),
            tip,
        }
    }

    pub fn from_root(tip: Oid) -> Self {
        Self { base: None, tip }
    }
}

/// Options controlling range-diff computation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeDiffOptions {
    /// Maximum commits permitted in either range.
    pub max_commits: usize,
    /// Creation/deletion cost threshold as a percentage (`0..=100`).
    pub creation_factor: u32,
}

impl Default for RangeDiffOptions {
    fn default() -> Self {
        Self {
            max_commits: MAX_RANGE_COMMITS,
            creation_factor: DEFAULT_CREATION_FACTOR,
        }
    }
}

/// Summary metadata for one commit in a range-diff entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeDiffCommit {
    pub id: Oid,
    pub short_id: String,
    pub subject: String,
}

/// One entry in the ordered range-diff output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RangeDiffEntry {
    /// Both commits have identical patches after ignoring hunk offsets.
    Unchanged {
        old: RangeDiffCommit,
        new: RangeDiffCommit,
    },
    /// Paired commits whose patches differ.
    Modified {
        old: RangeDiffCommit,
        new: RangeDiffCommit,
    },
    /// Present only in the old range.
    Removed { old: RangeDiffCommit },
    /// Present only in the new range.
    Added { new: RangeDiffCommit },
}

impl RangeDiffEntry {
    pub fn old_commit(&self) -> Option<&RangeDiffCommit> {
        match self {
            Self::Unchanged { old, .. } | Self::Modified { old, .. } | Self::Removed { old } => {
                Some(old)
            }
            Self::Added { .. } => None,
        }
    }

    pub fn new_commit(&self) -> Option<&RangeDiffCommit> {
        match self {
            Self::Unchanged { new, .. } | Self::Modified { new, .. } | Self::Added { new } => {
                Some(new)
            }
            Self::Removed { .. } => None,
        }
    }

    /// Subject shown for the entry: the new commit's subject when present,
    /// otherwise the removed commit's subject.
    pub fn subject(&self) -> &str {
        match self {
            Self::Unchanged { new, .. } | Self::Modified { new, .. } | Self::Added { new } => {
                &new.subject
            }
            Self::Removed { old } => &old.subject,
        }
    }

    /// Compact status marker (`=`, `!`, `-`, `+`).
    pub fn marker(&self) -> &'static str {
        match self {
            Self::Unchanged { .. } => "=",
            Self::Modified { .. } => "!",
            Self::Removed { .. } => "-",
            Self::Added { .. } => "+",
        }
    }
}

/// How the base commit for a range-diff was resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBase {
    pub oid: Oid,
    /// Short name of the reference whose merge base with the new tip was used
    /// (for example `origin/main` or `main`).
    pub source_ref: String,
    /// `true` when `source_ref` came from the branch's configured upstream,
    /// `false` when it fell back to the repository's default branch.
    pub from_upstream: bool,
}

/// One changed file in a single commit's patch, ready for structured diff
/// display (file header lines followed by the file's diff hunks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitPatchFile {
    pub header_lines: Vec<String>,
    pub diff: FileDiff,
}

/// Result of comparing two commit ranges.
///
/// The diff between two paired patches (for [`RangeDiffEntry::Modified`]) is
/// computed lazily via [`Self::patch_diff_files`], [`Self::patch_diff`], or
/// [`Self::patch_diff_text`] rather than materialised eagerly for every entry.
#[derive(Debug, Clone)]
pub struct RangeDiff {
    pub entries: Vec<RangeDiffEntry>,
    /// Per-file normalized patches per commit (file headers kept, hunk line
    /// offsets stripped to `@@`), used for lazy diff-of-patches generation.
    file_patches: HashMap<Oid, Vec<NormalizedFilePatch>>,
    /// Full unified patch text per commit (with file headers and original hunk
    /// line numbers).
    raw_patches: HashMap<Oid, String>,
}

impl RangeDiff {
    /// Lazily computes the per-file textual diff between `old`'s patch and
    /// `new`'s patch, preserving file headers for every file whose patch
    /// changed.
    ///
    /// Returns `None` if either commit was not part of this range-diff.
    pub fn patch_diff_files(
        &self,
        old: Oid,
        new: Oid,
        opts: &DiffOptions,
    ) -> Option<Vec<CommitPatchFile>> {
        let old_files = self.file_patches.get(&old)?;
        let new_files = self.file_patches.get(&new)?;

        let old_by_path: HashMap<&str, &NormalizedFilePatch> = old_files
            .iter()
            .map(|file| (file.path.as_str(), file))
            .collect();
        let new_by_path: HashMap<&str, &NormalizedFilePatch> = new_files
            .iter()
            .map(|file| (file.path.as_str(), file))
            .collect();

        let paths: BTreeSet<&str> = old_by_path
            .keys()
            .chain(new_by_path.keys())
            .copied()
            .collect();

        let mut sections = Vec::new();
        for path in paths {
            let old_file = old_by_path.get(path).copied();
            let new_file = new_by_path.get(path).copied();
            if let (Some(a), Some(b)) = (old_file, new_file)
                && a.header_lines == b.header_lines
                && a.body == b.body
            {
                continue;
            }
            let header_lines = new_file
                .or(old_file)
                .map(|file| file.header_lines.clone())
                .unwrap_or_default();
            let old_body = old_file.map_or("", |file| file.body.as_str());
            let new_body = new_file.map_or("", |file| file.body.as_str());
            let diff = if old_body == new_body {
                // Only file metadata headers changed (e.g. a pure rename's
                // source path or mode change without content hunks).
                let old_hdr = old_file
                    .map(|file| file.header_lines.join("\n") + "\n")
                    .unwrap_or_default();
                let new_hdr = new_file
                    .map(|file| file.header_lines.join("\n") + "\n")
                    .unwrap_or_default();
                diff_patches(&old_hdr, &new_hdr, opts)
            } else {
                diff_patches(old_body, new_body, opts)
            };
            sections.push(CommitPatchFile { header_lines, diff });
        }

        Some(sections)
    }

    /// Lazily computes a combined textual [`FileDiff`] between `old`'s patch
    /// and `new`'s patch across all changed files.
    ///
    /// Returns `None` if either commit was not part of this range-diff.
    pub fn patch_diff(&self, old: Oid, new: Oid, opts: &DiffOptions) -> Option<FileDiff> {
        let sections = self.patch_diff_files(old, new, opts)?;
        let hunks = sections
            .into_iter()
            .flat_map(|section| section.diff.hunks)
            .collect();
        Some(FileDiff {
            hunks,
            binary: false,
        })
    }

    /// Lazily renders the diff between `old`'s patch and `new`'s patch as
    /// unified diff text with file headers.
    pub fn patch_diff_text(&self, old: Oid, new: Oid, opts: &DiffOptions) -> Option<String> {
        let sections = self.patch_diff_files(old, new, opts)?;
        let mut out = String::new();
        for section in &sections {
            for header in &section.header_lines {
                out.push_str(header);
                out.push('\n');
            }
            out.push_str(&to_unified(
                &section.diff,
                &format!("a/{}", short_oid(old)),
                &format!("b/{}", short_oid(new)),
            ));
        }
        Some(out)
    }

    /// The commit's full unified patch text (with file headers), when `id` was
    /// part of this range-diff.
    pub fn commit_patch(&self, id: Oid) -> Option<&str> {
        self.raw_patches.get(&id).map(String::as_str)
    }
}

/// Computes the range-diff between `old` and `new` with default options.
pub fn compute(repo: &Repo, old: CommitRange, new: CommitRange) -> Result<RangeDiff> {
    compute_with(repo, old, new, RangeDiffOptions::default())
}

/// Computes the range-diff between `old` and `new` with custom options.
pub fn compute_with(
    repo: &Repo,
    old: CommitRange,
    new: CommitRange,
    opts: RangeDiffOptions,
) -> Result<RangeDiff> {
    let old_ids = collect_range_commits(repo, old, opts.max_commits)?;
    let new_ids = collect_range_commits(repo, new, opts.max_commits)?;

    let mut old_commits = Vec::with_capacity(old_ids.len());
    let mut new_commits = Vec::with_capacity(new_ids.len());
    let mut file_patches = HashMap::with_capacity(old_ids.len() + new_ids.len());
    let mut raw_patches = HashMap::with_capacity(old_ids.len() + new_ids.len());

    // Build patch data once per unique commit id in case ranges overlap.
    let mut built_cache: HashMap<Oid, BuiltPatch> = HashMap::new();

    for id in old_ids {
        let meta = read_commit_meta(repo, id)?;
        let patch = match built_cache.get(&id) {
            Some(cached) => cached.clone(),
            None => {
                let built = build_commit_patch(repo, id)?;
                built_cache.insert(id, built.clone());
                built
            }
        };
        file_patches
            .entry(id)
            .or_insert_with(|| patch.files.clone());
        raw_patches.entry(id).or_insert_with(|| patch.raw.clone());
        old_commits.push(CommitWork { meta, patch });
    }

    for id in new_ids {
        let meta = read_commit_meta(repo, id)?;
        let patch = match built_cache.get(&id) {
            Some(cached) => cached.clone(),
            None => {
                let built = build_commit_patch(repo, id)?;
                built_cache.insert(id, built.clone());
                built
            }
        };
        file_patches
            .entry(id)
            .or_insert_with(|| patch.files.clone());
        raw_patches.entry(id).or_insert_with(|| patch.raw.clone());
        new_commits.push(CommitWork { meta, patch });
    }

    let entries = pair_and_order(&old_commits, &new_commits, opts.creation_factor);

    Ok(RangeDiff {
        entries,
        file_patches,
        raw_patches,
    })
}

/// Computes the textual diff between two patch strings.
pub fn diff_patches(old_patch: &str, new_patch: &str, opts: &DiffOptions) -> FileDiff {
    diff_text(old_patch.as_bytes(), new_patch.as_bytes(), opts)
}

/// Computes a commit's full unified patch text (with file headers) against its
/// first parent (or the empty tree for a root commit).
pub fn commit_patch(repo: &Repo, commit: Oid) -> Result<String> {
    Ok(build_commit_patch(repo, commit)?.raw)
}

/// Computes a commit's changed files as structured [`CommitPatchFile`] entries,
/// suitable for rendering a single commit's patch in a diff view.
pub fn commit_patch_files(
    repo: &Repo,
    commit: Oid,
    opts: &DiffOptions,
) -> Result<Vec<CommitPatchFile>> {
    let changes = repo.commit_changes(commit)?;
    let parent = repo.parents(commit)?.into_iter().next();
    let mut files = Vec::with_capacity(changes.len());

    for change in changes {
        let old_path = change.old_path.as_deref().unwrap_or(&change.path);
        let new_path = change.path.as_str();
        let old_bytes = match (change.kind, parent) {
            (ChangeKind::Added, _) | (_, None) => Vec::new(),
            (_, Some(parent_id)) => repo
                .file_at_commit(parent_id, old_path)?
                .unwrap_or_default(),
        };
        let new_bytes = match change.kind {
            ChangeKind::Deleted => Vec::new(),
            _ => repo.file_at_commit(commit, new_path)?.unwrap_or_default(),
        };

        let diff = diff_text(&old_bytes, &new_bytes, opts);
        let mut header_lines = Vec::new();
        header_lines.push(format!("diff --git a/{old_path} b/{new_path}"));
        match change.kind {
            ChangeKind::Added => header_lines.push("new file".to_owned()),
            ChangeKind::Deleted => header_lines.push("deleted file".to_owned()),
            ChangeKind::Renamed => {
                header_lines.push(format!("rename from {old_path}"));
                header_lines.push(format!("rename to {new_path}"));
            }
            ChangeKind::Copied => {
                header_lines.push(format!("copy from {old_path}"));
                header_lines.push(format!("copy to {new_path}"));
            }
            _ => {}
        }
        if diff.binary {
            let old_hdr = if change.kind == ChangeKind::Added {
                "/dev/null".to_owned()
            } else {
                format!("a/{old_path}")
            };
            let new_hdr = if change.kind == ChangeKind::Deleted {
                "/dev/null".to_owned()
            } else {
                format!("b/{new_path}")
            };
            header_lines.push(format!("Binary files {old_hdr} and {new_hdr} differ"));
        } else if !diff.hunks.is_empty() {
            let old_hdr = if change.kind == ChangeKind::Added {
                "/dev/null".to_owned()
            } else {
                format!("a/{old_path}")
            };
            let new_hdr = if change.kind == ChangeKind::Deleted {
                "/dev/null".to_owned()
            } else {
                format!("b/{new_path}")
            };
            header_lines.push(format!("--- {old_hdr}"));
            header_lines.push(format!("+++ {new_hdr}"));
        }
        files.push(CommitPatchFile { header_lines, diff });
    }

    Ok(files)
}

/// The previous commit id recorded in `<branch>`'s reflog (`<branch>@{1}`), or
/// `None` when the branch has no previous position (or the recorded commit no
/// longer exists).
pub fn previous_branch_tip(repo: &Repo, branch: &str) -> Result<Option<Oid>> {
    let local = repo.local();
    let full_name: gix::refs::FullName = match format!("refs/heads/{branch}").try_into() {
        Ok(name) => name,
        Err(_) => return Ok(None),
    };
    let Some(mut reference) = local
        .try_find_reference(full_name.as_ref())
        .map_err(Error::gix)?
    else {
        return Ok(None);
    };
    let Ok(current_tip) = reference.peel_to_commit().map(|c| c.id) else {
        return Ok(None);
    };

    let mut buffer = vec![0u8; REFLOG_LINE_BUFFER];
    let Some(lines) = local
        .refs
        .reflog_iter_rev(full_name.as_ref(), &mut buffer)
        .map_err(Error::gix)?
    else {
        return Ok(None);
    };

    for line in lines {
        let line = line.map_err(|err| Error::other(err.to_string()))?;
        let candidate = line.previous_oid;
        if candidate.is_null() {
            return Ok(None);
        }
        // Skip no-op reflog entries (such as a branch rename) whose previous
        // oid equals the current tip.
        if candidate == current_tip {
            continue;
        }
        if local.find_commit(candidate).is_ok() {
            return Ok(Some(candidate));
        }
        return Ok(None);
    }

    Ok(None)
}

/// Resolves the base commit for a range-diff ending at `new_tip`.
///
/// Uses the merge base of `new_tip` with `branch`'s configured upstream when
/// one exists; otherwise falls back to the merge base of `new_tip` with the
/// repository's default branch.
pub fn resolve_base(
    repo: &Repo,
    branch: Option<&str>,
    new_tip: Oid,
) -> Result<Option<ResolvedBase>> {
    if let Some(branch_name) = branch
        && let Some((upstream_name, upstream_oid)) = resolve_branch_upstream(repo, branch_name)?
    {
        return Ok(repo
            .merge_base(new_tip, upstream_oid)?
            .map(|oid| ResolvedBase {
                oid,
                source_ref: upstream_name,
                from_upstream: true,
            }));
    }

    let Some((default_name, default_oid)) = resolve_default_branch(repo, branch)? else {
        return Ok(None);
    };
    Ok(repo
        .merge_base(new_tip, default_oid)?
        .map(|oid| ResolvedBase {
            oid,
            source_ref: default_name,
            from_upstream: false,
        }))
}

fn resolve_branch_upstream(repo: &Repo, branch: &str) -> Result<Option<(String, Oid)>> {
    let mut local = repo.local();
    let _ = local.reload();
    let config = local.config_snapshot();
    let plumbing = config.plumbing();
    let branch_bstr = branch.as_bytes().as_bstr();
    let (Some(remote_val), Some(merge_val)) = (
        plumbing.string_by("branch", Some(branch_bstr), "remote"),
        plumbing.string_by("branch", Some(branch_bstr), "merge"),
    ) else {
        return Ok(None);
    };

    let tracking: gix::refs::FullName = if remote_val.as_bstr() == b".".as_bstr() {
        match gix::refs::FullName::try_from(merge_val.as_bstr()) {
            Ok(name) => name,
            Err(_) => return Ok(None),
        }
    } else {
        let full_branch: gix::refs::FullName = match format!("refs/heads/{branch}").try_into() {
            Ok(name) => name,
            Err(_) => return Ok(None),
        };
        let Some(tracking) =
            local.branch_remote_tracking_ref_name(full_branch.as_ref(), Direction::Fetch)
        else {
            return Ok(None);
        };
        tracking.map_err(Error::gix)?
    };

    let Some(mut tracking_ref) = local.try_find_reference(&tracking).map_err(Error::gix)? else {
        return Ok(None);
    };
    let Ok(commit) = tracking_ref.peel_to_commit() else {
        return Ok(None);
    };
    Ok(Some((tracking.shorten().to_string(), commit.id)))
}

fn resolve_default_branch(
    repo: &Repo,
    exclude_branch: Option<&str>,
) -> Result<Option<(String, Oid)>> {
    let local = repo.local();

    // 1. Remote symbolic HEAD (prefer `origin/HEAD`, then any other remote).
    let mut remote_heads = Vec::new();
    let platform = local.references().map_err(Error::gix)?;
    for reference in platform.prefixed("refs/remotes/").map_err(Error::gix)? {
        let reference = reference.map_err(Error::gix)?;
        let name = reference.name().as_bstr();
        if name.ends_with(b"/HEAD") {
            let short = reference.name().shorten().to_string();
            let priority = if short == "origin/HEAD" { 0 } else { 1 };
            remote_heads.push((priority, short, reference.name().to_owned()));
        }
    }
    remote_heads.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    for (_, _, full_name) in remote_heads {
        let Some(mut reference) = local
            .try_find_reference(full_name.as_ref())
            .map_err(Error::gix)?
        else {
            continue;
        };
        let target_full = match reference.target() {
            gix::refs::TargetRef::Symbolic(target) => target.to_owned(),
            gix::refs::TargetRef::Object(_) => continue,
        };
        let remote_short = target_full.shorten().to_string();
        let leaf = remote_short
            .split_once('/')
            .map(|(_, rest)| rest)
            .unwrap_or(remote_short.as_str());

        // Prefer the local counterpart when it exists and is not the branch
        // being compared itself; otherwise use the remote-tracking ref.
        if exclude_branch != Some(leaf)
            && let Some(oid) = peel_ref_to_commit(&local, &format!("refs/heads/{leaf}"))?
        {
            return Ok(Some((leaf.to_owned(), oid)));
        }
        if let Ok(commit) = reference.peel_to_commit() {
            return Ok(Some((remote_short, commit.id)));
        }
    }

    // 2. Configured `init.defaultBranch`, then conventional local names.
    let mut local_candidates = Vec::new();
    if let Some(configured) = local
        .config_snapshot()
        .plumbing()
        .string("init.defaultBranch")
        && let Ok(name) = std::str::from_utf8(configured.as_ref())
        && !name.is_empty()
    {
        local_candidates.push(name.to_owned());
    }
    for name in ["main", "master"] {
        if !local_candidates.iter().any(|existing| existing == name) {
            local_candidates.push(name.to_owned());
        }
    }

    for candidate in &local_candidates {
        if exclude_branch == Some(candidate.as_str()) {
            continue;
        }
        if let Some(oid) = peel_ref_to_commit(&local, &format!("refs/heads/{candidate}"))? {
            return Ok(Some((candidate.clone(), oid)));
        }
    }

    // 3. Conventional remote-tracking names when no local counterpart exists
    // (or when the user is comparing the default local branch itself).
    for candidate in &local_candidates {
        let remote_short = format!("origin/{candidate}");
        if let Some(oid) = peel_ref_to_commit(&local, &format!("refs/remotes/{remote_short}"))? {
            return Ok(Some((remote_short, oid)));
        }
    }

    Ok(None)
}

fn peel_ref_to_commit(local: &gix::Repository, full_name: &str) -> Result<Option<Oid>> {
    let Some(mut reference) = local.try_find_reference(full_name).map_err(Error::gix)? else {
        return Ok(None);
    };
    Ok(reference.peel_to_commit().ok().map(|commit| commit.id))
}

// ---------------------------------------------------------------------------
// Internal range collection, patch building, and optimal assignment.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct NormalizedFilePatch {
    path: String,
    header_lines: Vec<String>,
    body: String,
}

#[derive(Clone)]
struct BuiltPatch {
    /// Raw unified diff text (with file headers and original hunk offsets).
    raw: String,
    /// Normalized unified diff text (with file headers and `@@` hunk headers).
    normalized: String,
    /// Per-file normalized patches for file-header-preserving lazy patch diffs.
    files: Vec<NormalizedFilePatch>,
    /// Semantic lines used for pair cost calculation, omitting boilerplate
    /// lines (`@@`, `--- /dev/null`, etc.) that unrelated commits would share.
    cost_text: String,
    /// Number of lines in `cost_text` (clamped to at least 1).
    cost_size: usize,
}

struct CommitWork {
    meta: RangeDiffCommit,
    patch: BuiltPatch,
}

/// Collects commits in `range` in topological oldest-first order, failing fast
/// if the range exceeds `max_commits`.
fn collect_range_commits(repo: &Repo, range: CommitRange, max_commits: usize) -> Result<Vec<Oid>> {
    if range.base == Some(range.tip) {
        return Ok(Vec::new());
    }
    let local = repo.local();
    let walk = match range.base {
        Some(base) => local
            .rev_walk([range.tip])
            .with_hidden([base])
            .all()
            .map_err(Error::gix)?,
        None => local.rev_walk([range.tip]).all().map_err(Error::gix)?,
    };

    let mut walked = Vec::new();
    for step in walk {
        let id = step.map_err(Error::gix)?.id().detach();
        if walked.len() >= max_commits {
            return Err(Error::other(format!(
                "range exceeds maximum of {max_commits} commits"
            )));
        }
        walked.push(id);
    }

    if walked.len() <= 1 {
        return Ok(walked);
    }

    // Order parents before children deterministically even when timestamps tie
    // or a range includes a merge commit.
    let in_range: HashSet<Oid> = walked.iter().copied().collect();
    let mut visited = HashSet::with_capacity(walked.len());
    let mut ordered = Vec::with_capacity(walked.len());

    // Iterative post-order DFS from each walked commit ensures every in-range
    // parent is emitted before its children.
    for start in walked {
        if !visited.insert(start) {
            continue;
        }
        let mut stack: Vec<(Oid, bool)> = vec![(start, false)];
        while let Some((oid, expanded)) = stack.pop() {
            if expanded {
                ordered.push(oid);
                continue;
            }
            stack.push((oid, true));
            let commit = local.find_commit(oid).map_err(Error::gix)?;
            let parents: Vec<Oid> = commit
                .parent_ids()
                .map(|p| p.detach())
                .filter(|p| in_range.contains(p))
                .collect();
            // Push in reverse so first-parent ancestors are visited first.
            for parent in parents.into_iter().rev() {
                if visited.insert(parent) {
                    stack.push((parent, false));
                }
            }
        }
    }

    Ok(ordered)
}

fn read_commit_meta(repo: &Repo, id: Oid) -> Result<RangeDiffCommit> {
    let local = repo.local();
    let commit = local.find_commit(id).map_err(Error::gix)?;
    let message = commit.message_raw_sloppy();
    let subject = message
        .to_str_lossy()
        .lines()
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_owned();
    Ok(RangeDiffCommit {
        id,
        short_id: short_oid(id),
        subject,
    })
}

fn build_commit_patch(repo: &Repo, commit: Oid) -> Result<BuiltPatch> {
    let changes = repo.commit_changes(commit)?;
    let parent = repo.parents(commit)?.into_iter().next();
    let opts = DiffOptions::default();

    let mut raw = String::new();
    let mut normalized = String::new();
    let mut files = Vec::with_capacity(changes.len());
    let mut cost_text = String::new();
    let mut cost_size = 0usize;

    for change in changes {
        let old_path = change.old_path.as_deref().unwrap_or(&change.path);
        let new_path = change.path.as_str();

        let old_bytes = match (change.kind, parent) {
            (ChangeKind::Added, _) | (_, None) => Vec::new(),
            (_, Some(parent_id)) => repo
                .file_at_commit(parent_id, old_path)?
                .unwrap_or_default(),
        };
        let new_bytes = match change.kind {
            ChangeKind::Deleted => Vec::new(),
            _ => repo.file_at_commit(commit, new_path)?.unwrap_or_default(),
        };

        let file_diff = diff_text(&old_bytes, &new_bytes, &opts);
        let old_hdr = if change.kind == ChangeKind::Added {
            "/dev/null".to_owned()
        } else {
            format!("a/{old_path}")
        };
        let new_hdr = if change.kind == ChangeKind::Deleted {
            "/dev/null".to_owned()
        } else {
            format!("b/{new_path}")
        };

        let mut header_lines = vec![format!("diff --git a/{old_path} b/{new_path}")];
        let git_header = format!("diff --git a/{old_path} b/{new_path}\n");
        raw.push_str(&git_header);
        normalized.push_str(&git_header);

        let kind_tag = match change.kind {
            ChangeKind::Added => " (new)",
            ChangeKind::Deleted => " (deleted)",
            ChangeKind::Renamed => " (renamed)",
            ChangeKind::Copied => " (copied)",
            ChangeKind::TypeChanged => " (type)",
            _ => "",
        };
        let _ = writeln!(cost_text, "diff --git a/{old_path} b/{new_path}{kind_tag}");
        cost_size += 1;

        match change.kind {
            ChangeKind::Added => header_lines.push("new file".to_owned()),
            ChangeKind::Deleted => header_lines.push("deleted file".to_owned()),
            ChangeKind::Renamed => {
                header_lines.push(format!("rename from {old_path}"));
                header_lines.push(format!("rename to {new_path}"));
                let rename = format!("rename from {old_path}\nrename to {new_path}\n");
                raw.push_str(&rename);
                normalized.push_str(&rename);
            }
            ChangeKind::Copied => {
                header_lines.push(format!("copy from {old_path}"));
                header_lines.push(format!("copy to {new_path}"));
                let copy = format!("copy from {old_path}\ncopy to {new_path}\n");
                raw.push_str(&copy);
                normalized.push_str(&copy);
            }
            _ => {}
        }

        if file_diff.binary {
            let binary_line = format!("Binary files {old_hdr} and {new_hdr} differ\n");
            raw.push_str(&binary_line);
            // Include blob hashes for binary files so different binary edits
            // do not normalize to the exact same string.
            let old_hash = blob_oid_label(repo, parent, old_path, change.kind == ChangeKind::Added);
            let new_hash = blob_oid_label(
                repo,
                Some(commit),
                new_path,
                change.kind == ChangeKind::Deleted,
            );
            let norm_bin =
                format!("Binary files {old_hdr} ({old_hash}) and {new_hdr} ({new_hash}) differ\n");
            normalized.push_str(&norm_bin);
            cost_text.push_str(&norm_bin);
            cost_size += 1;
            files.push(NormalizedFilePatch {
                path: change.path,
                header_lines,
                body: norm_bin,
            });
            continue;
        }

        let unified = to_unified(&file_diff, &old_hdr, &new_hdr);
        raw.push_str(&unified);

        let mut file_body = String::new();
        if !file_diff.hunks.is_empty() {
            let _ = writeln!(normalized, "--- {old_hdr}");
            let _ = writeln!(normalized, "+++ {new_hdr}");
            for hunk in &file_diff.hunks {
                normalized.push_str("@@\n");
                file_body.push_str("@@\n");
                for line in &hunk.lines {
                    let prefix = match line.kind {
                        crate::diff::LineKind::Context => ' ',
                        crate::diff::LineKind::Added => '+',
                        crate::diff::LineKind::Removed => '-',
                    };
                    normalized.push(prefix);
                    normalized.push_str(&line.content);
                    normalized.push('\n');
                    file_body.push(prefix);
                    file_body.push_str(&line.content);
                    file_body.push('\n');
                    cost_text.push(prefix);
                    cost_text.push_str(&line.content);
                    cost_text.push('\n');
                    cost_size += 1;
                    if line.no_newline_at_eof {
                        normalized.push_str("\\ No newline at end of file\n");
                        file_body.push_str("\\ No newline at end of file\n");
                        cost_text.push_str("\\ No newline at end of file\n");
                        cost_size += 1;
                    }
                }
            }
        }
        files.push(NormalizedFilePatch {
            path: change.path,
            header_lines,
            body: file_body,
        });
    }

    Ok(BuiltPatch {
        raw,
        normalized,
        files,
        cost_text,
        cost_size: cost_size.max(1),
    })
}

fn blob_oid_label(repo: &Repo, commit: Option<Oid>, path: &str, absent: bool) -> String {
    if absent {
        return "none".to_owned();
    }
    let Some(commit) = commit else {
        return "none".to_owned();
    };
    let local = repo.local();
    local
        .find_commit(commit)
        .ok()
        .and_then(|c| c.tree().ok())
        .and_then(|tree| tree.lookup_entry_by_path(path).ok().flatten())
        .map(|entry| short_oid(entry.object_id()))
        .unwrap_or_else(|| "none".to_owned())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PairKind {
    Unchanged,
    Modified,
}

/// Pairs commits in `old` and `new`, then orders the result following `new`
/// with removed commits inserted near their old position.
fn pair_and_order(
    old: &[CommitWork],
    new: &[CommitWork],
    creation_factor: u32,
) -> Vec<RangeDiffEntry> {
    let mut old_matched: Vec<Option<(usize, PairKind)>> = vec![None; old.len()];
    let mut new_matched: Vec<Option<(usize, PairKind)>> = vec![None; new.len()];

    // Pass 1: exact normalized patch matches (patch-id-like equivalence,
    // ignoring hunk line offsets).
    let mut by_norm: HashMap<&str, VecDeque<usize>> = HashMap::new();
    for (idx, commit) in old.iter().enumerate() {
        by_norm
            .entry(commit.patch.normalized.as_str())
            .or_default()
            .push_back(idx);
    }
    for (new_idx, commit) in new.iter().enumerate() {
        if let Some(queue) = by_norm.get_mut(commit.patch.normalized.as_str())
            && let Some(old_idx) = queue.pop_front()
        {
            old_matched[old_idx] = Some((new_idx, PairKind::Unchanged));
            new_matched[new_idx] = Some((old_idx, PairKind::Unchanged));
        }
    }

    // Pass 2: optimal minimum-cost assignment on remaining unmatched commits.
    let unmatched_old: Vec<usize> = (0..old.len())
        .filter(|&i| old_matched[i].is_none())
        .collect();
    let unmatched_new: Vec<usize> = (0..new.len())
        .filter(|&j| new_matched[j].is_none())
        .collect();

    if !unmatched_old.is_empty() && !unmatched_new.is_empty() && creation_factor > 0 {
        let m = unmatched_old.len();
        let n = unmatched_new.len();
        let dim = m + n;
        let factor = i64::from(creation_factor.min(100));

        // Costs are scaled by 100 so the threshold check
        // `diff_cost * 100 < factor * (old_size + new_size)` stays exact in
        // integer arithmetic without rounding drift.
        let mut matrix = vec![vec![0i64; dim]; dim];
        let mut raw_costs = vec![vec![0i64; n]; m];
        let mut thresholds = vec![vec![0i64; n]; m];

        for (r, &old_idx) in unmatched_old.iter().enumerate() {
            let old_size = old[old_idx].patch.cost_size as i64;
            let del_cost = factor * old_size;
            matrix[r][n..n + m].fill(del_cost);
            for (c, &new_idx) in unmatched_new.iter().enumerate() {
                let new_size = new[new_idx].patch.cost_size as i64;
                let threshold = factor * (old_size + new_size);
                let dist =
                    patch_diff_cost(&old[old_idx].patch.cost_text, &new[new_idx].patch.cost_text)
                        as i64;
                let scaled = dist * 100;
                raw_costs[r][c] = scaled;
                thresholds[r][c] = threshold;
                // Any pair at or above the threshold is penalized above the
                // delete+create alternative so the solver leaves both unpaired.
                matrix[r][c] = if scaled < threshold {
                    scaled
                } else {
                    threshold + 1
                };
            }
        }
        for (c, &new_idx) in unmatched_new.iter().enumerate() {
            let add_cost = factor * (new[new_idx].patch.cost_size as i64);
            for row in &mut matrix[m..m + n] {
                row[c] = add_cost;
            }
        }

        let assignment = hungarian(&matrix);
        for (r, &assigned_col) in assignment.iter().enumerate().take(m) {
            if assigned_col < n && raw_costs[r][assigned_col] < thresholds[r][assigned_col] {
                let old_idx = unmatched_old[r];
                let new_idx = unmatched_new[assigned_col];
                old_matched[old_idx] = Some((new_idx, PairKind::Modified));
                new_matched[new_idx] = Some((old_idx, PairKind::Modified));
            }
        }
    }

    // Order entries following the new range, inserting removed commits near
    // their original position in the old range.
    let mut entries = Vec::with_capacity(old.len() + new.len());
    let mut emitted_old = vec![false; old.len()];
    let mut old_cursor = 0usize;

    for (new_idx, new_commit) in new.iter().enumerate() {
        while old_cursor < old.len() && emitted_old[old_cursor] {
            old_cursor += 1;
        }
        match new_matched[new_idx] {
            Some((old_idx, kind)) => {
                for i in 0..old_idx {
                    if !emitted_old[i] && old_matched[i].is_none() {
                        emitted_old[i] = true;
                        entries.push(RangeDiffEntry::Removed {
                            old: old[i].meta.clone(),
                        });
                    }
                }
                emitted_old[old_idx] = true;
                let entry = match kind {
                    PairKind::Unchanged => RangeDiffEntry::Unchanged {
                        old: old[old_idx].meta.clone(),
                        new: new_commit.meta.clone(),
                    },
                    PairKind::Modified => RangeDiffEntry::Modified {
                        old: old[old_idx].meta.clone(),
                        new: new_commit.meta.clone(),
                    },
                };
                entries.push(entry);
                if old_idx >= old_cursor {
                    old_cursor = old_idx + 1;
                }
            }
            None => {
                // Flush contiguous removed old commits at the current cursor
                // before an added commit so replacements read as `-old` then `+new`.
                while old_cursor < old.len()
                    && !emitted_old[old_cursor]
                    && old_matched[old_cursor].is_none()
                {
                    emitted_old[old_cursor] = true;
                    entries.push(RangeDiffEntry::Removed {
                        old: old[old_cursor].meta.clone(),
                    });
                    old_cursor += 1;
                }
                entries.push(RangeDiffEntry::Added {
                    new: new_commit.meta.clone(),
                });
            }
        }
    }

    for (i, commit) in old.iter().enumerate() {
        if !emitted_old[i] && old_matched[i].is_none() {
            entries.push(RangeDiffEntry::Removed {
                old: commit.meta.clone(),
            });
        }
    }

    entries
}

/// Counts changed lines (removed + added) between two normalized patch texts.
fn patch_diff_cost(old_text: &str, new_text: &str) -> usize {
    let input = InternedInput::new(old_text, new_text);
    let diff = Diff::compute(Algorithm::Histogram, &input);
    diff.hunks()
        .map(|hunk| {
            (hunk.before.end - hunk.before.start) as usize
                + (hunk.after.end - hunk.after.start) as usize
        })
        .sum()
}

/// Solves the minimum-cost square linear assignment problem via the O(n^3)
/// Hungarian (Kuhn-Munkres) algorithm with potentials.
///
/// Returns `assignment[row] = col` for each row `0..n`.
fn hungarian(cost: &[Vec<i64>]) -> Vec<usize> {
    let n = cost.len();
    if n == 0 {
        return Vec::new();
    }
    let mut u = vec![0i64; n + 1];
    let mut v = vec![0i64; n + 1];
    // `p[j]` is the 1-indexed row currently assigned to column `j` (0 = free).
    let mut p = vec![0usize; n + 1];
    let mut way = vec![0usize; n + 1];

    for i in 1..=n {
        p[0] = i;
        let mut j0 = 0usize;
        let mut minv = vec![i64::MAX; n + 1];
        let mut used = vec![false; n + 1];
        loop {
            used[j0] = true;
            let i0 = p[j0];
            let mut delta = i64::MAX;
            let mut j1 = 0usize;
            for j in 1..=n {
                if !used[j] {
                    let cur = cost[i0 - 1][j - 1] - u[i0] - v[j];
                    if cur < minv[j] {
                        minv[j] = cur;
                        way[j] = j0;
                    }
                    if minv[j] < delta {
                        delta = minv[j];
                        j1 = j;
                    }
                }
            }
            for j in 0..=n {
                if used[j] {
                    u[p[j]] += delta;
                    v[j] -= delta;
                } else {
                    minv[j] -= delta;
                }
            }
            j0 = j1;
            if p[j0] == 0 {
                break;
            }
        }
        loop {
            let j1 = way[j0];
            p[j0] = p[j1];
            j0 = j1;
            if j0 == 0 {
                break;
            }
        }
    }

    let mut assignment = vec![0usize; n];
    for j in 1..=n {
        if p[j] > 0 {
            assignment[p[j] - 1] = j - 1;
        }
    }
    assignment
}

fn short_oid(id: Oid) -> String {
    let hex = id.to_hex().to_string();
    hex[..7.min(hex.len())].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestRepo;

    fn kinds_and_subjects(diff: &RangeDiff) -> Vec<(&'static str, &str)> {
        diff.entries
            .iter()
            .map(|entry| (entry.marker(), entry.subject()))
            .collect()
    }

    #[test]
    fn hungarian_matches_brute_force_on_small_matrices() {
        let matrices = [
            vec![vec![4, 1, 3], vec![2, 0, 5], vec![3, 2, 2]],
            vec![
                vec![9, 2, 7, 8],
                vec![6, 4, 3, 7],
                vec![5, 8, 1, 8],
                vec![7, 6, 9, 4],
            ],
            vec![vec![10, 10], vec![10, 10]],
        ];

        for matrix in matrices {
            let n = matrix.len();
            let got = hungarian(&matrix);
            let got_cost: i64 = (0..n).map(|r| matrix[r][got[r]]).sum();

            // Verify valid permutation.
            let mut cols = got.clone();
            cols.sort_unstable();
            assert_eq!(cols, (0..n).collect::<Vec<_>>());

            // Verify optimality against every permutation.
            let mut perm: Vec<usize> = (0..n).collect();
            let mut best = i64::MAX;
            permute(&mut perm, 0, &mut |p| {
                let c: i64 = (0..n).map(|r| matrix[r][p[r]]).sum();
                best = best.min(c);
            });
            assert_eq!(got_cost, best);
        }
    }

    fn permute(items: &mut [usize], start: usize, visit: &mut impl FnMut(&[usize])) {
        if start == items.len() {
            visit(items);
            return;
        }
        for i in start..items.len() {
            items.swap(start, i);
            permute(items, start + 1, visit);
            items.swap(start, i);
        }
    }

    #[test]
    fn pure_reorder_pairs_all_as_unchanged_in_new_order() {
        let repo = TestRepo::new();
        repo.write("base.txt", "base\n");
        let base = repo.commit("base");

        // Old range: A then B (independent files).
        repo.git(&["checkout", "-q", "-b", "old"]);
        repo.write("a.txt", "alpha\n");
        repo.commit("add a");
        repo.write("b.txt", "beta\n");
        let old_tip = repo.commit("add b");

        // New range: B then A.
        repo.git(&["checkout", "-q", "-b", "new", &base.to_string()]);
        repo.write("b.txt", "beta\n");
        repo.commit("add b");
        repo.write("a.txt", "alpha\n");
        let new_tip = repo.commit("add a");

        let rd = compute(
            &repo.open(),
            CommitRange::new(base, old_tip),
            CommitRange::new(base, new_tip),
        )
        .expect("range-diff");

        assert_eq!(
            kinds_and_subjects(&rd),
            vec![("=", "add b"), ("=", "add a")],
            "entries must follow new range order with all commits unchanged"
        );
    }

    #[test]
    fn dropped_commit_is_inserted_near_old_position() {
        let repo = TestRepo::new();
        repo.write("base.txt", "base\n");
        let base = repo.commit("base");

        repo.git(&["checkout", "-q", "-b", "old"]);
        repo.write("a.txt", "a\n");
        repo.commit("first");
        repo.write("b.txt", "b\n");
        repo.commit("second");
        repo.write("c.txt", "c\n");
        let old_tip = repo.commit("third");

        repo.git(&["checkout", "-q", "-b", "new", &base.to_string()]);
        repo.write("a.txt", "a\n");
        repo.commit("first");
        repo.write("c.txt", "c\n");
        let new_tip = repo.commit("third");

        let rd = compute(
            &repo.open(),
            CommitRange::new(base, old_tip),
            CommitRange::new(base, new_tip),
        )
        .expect("range-diff");

        assert_eq!(
            kinds_and_subjects(&rd),
            vec![("=", "first"), ("-", "second"), ("=", "third")]
        );
    }

    #[test]
    fn added_commit_appears_in_new_position() {
        let repo = TestRepo::new();
        repo.write("base.txt", "base\n");
        let base = repo.commit("base");

        repo.git(&["checkout", "-q", "-b", "old"]);
        repo.write("a.txt", "a\n");
        repo.commit("first");
        repo.write("c.txt", "c\n");
        let old_tip = repo.commit("third");

        repo.git(&["checkout", "-q", "-b", "new", &base.to_string()]);
        repo.write("a.txt", "a\n");
        repo.commit("first");
        repo.write("b.txt", "b\n");
        repo.commit("second");
        repo.write("c.txt", "c\n");
        let new_tip = repo.commit("third");

        let rd = compute(
            &repo.open(),
            CommitRange::new(base, old_tip),
            CommitRange::new(base, new_tip),
        )
        .expect("range-diff");

        assert_eq!(
            kinds_and_subjects(&rd),
            vec![("=", "first"), ("+", "second"), ("=", "third")]
        );
    }

    #[test]
    fn modified_commit_is_paired_and_provides_lazy_patch_diff() {
        let repo = TestRepo::new();
        repo.write("app.txt", "line1\nline2\nline3\nline4\nline5\n");
        let base = repo.commit("base");

        repo.git(&["checkout", "-q", "-b", "old"]);
        repo.write("app.txt", "line1\nline2\nline3_v1\nline4\nline5\n");
        let old_tip = repo.commit("update line3");

        repo.git(&["checkout", "-q", "-b", "new", &base.to_string()]);
        repo.write("app.txt", "line1\nline2\nline3_v2\nline4\nline5\n");
        let new_tip = repo.commit("update line3");

        let rd = compute(
            &repo.open(),
            CommitRange::new(base, old_tip),
            CommitRange::new(base, new_tip),
        )
        .expect("range-diff");

        assert_eq!(kinds_and_subjects(&rd), vec![("!", "update line3")]);
        let RangeDiffEntry::Modified { old, new } = &rd.entries[0] else {
            panic!("expected Modified entry");
        };
        assert_eq!(old.id, old_tip);
        assert_eq!(new.id, new_tip);

        let diff_text = rd
            .patch_diff_text(old.id, new.id, &DiffOptions::default())
            .expect("lazy patch diff");
        assert!(
            diff_text.contains("-+line3_v1"),
            "expected removed old patch line in diff: {diff_text}"
        );
        assert!(
            diff_text.contains("++line3_v2"),
            "expected added new patch line in diff: {diff_text}"
        );
        assert!(
            diff_text.contains("app.txt"),
            "expected file header context in patch diff: {diff_text}"
        );
    }

    #[test]
    fn rebase_onto_moved_base_marks_shifted_patches_unchanged() {
        let repo = TestRepo::new();
        repo.write(
            "code.txt",
            "header\n\nsection1\nalpha\nbeta\ngamma\ndelta\nfooter\n",
        );
        let old_base = repo.commit("base");

        // Topic commits edit near the bottom of `code.txt`.
        repo.git(&["checkout", "-q", "-b", "topic"]);
        repo.write(
            "code.txt",
            "header\n\nsection1\nalpha\nbeta\ngamma\ndelta_changed\nfooter\n",
        );
        repo.commit("edit delta");
        repo.write("extra.txt", "extra\n");
        let old_tip = repo.commit("add extra");

        // Advance main by inserting lines at the top of `code.txt`, shifting
        // line numbers for `edit delta` without changing its context or change.
        repo.git(&["checkout", "-q", "main"]);
        repo.write(
            "code.txt",
            "banner1\nbanner2\nbanner3\nbanner4\nbanner5\nheader\n\nsection1\nalpha\nbeta\ngamma\ndelta\nfooter\n",
        );
        let new_base = repo.commit("add banner lines");

        // Rebase topic onto the moved base.
        repo.git(&["checkout", "-q", "topic"]);
        repo.git(&["rebase", "-q", "main"]);
        let new_tip = repo.head();
        assert_ne!(old_tip, new_tip);

        // Explicit bases (old_base..old_tip vs new_base..new_tip).
        let rd_explicit = compute(
            &repo.open(),
            CommitRange::new(old_base, old_tip),
            CommitRange::new(new_base, new_tip),
        )
        .expect("range-diff with explicit bases");
        assert_eq!(
            kinds_and_subjects(&rd_explicit),
            vec![("=", "edit delta"), ("=", "add extra")]
        );

        // Single shared base = merge_base(new_tip, main) == new_base also works
        // because old_base is an ancestor of new_base.
        let rd_shared = compute(
            &repo.open(),
            CommitRange::new(new_base, old_tip),
            CommitRange::new(new_base, new_tip),
        )
        .expect("range-diff with shared moved base");
        assert_eq!(
            kinds_and_subjects(&rd_shared),
            vec![("=", "edit delta"), ("=", "add extra")]
        );
    }

    #[test]
    fn squash_two_commits_into_one_yields_modified_and_removed() {
        let repo = TestRepo::new();
        repo.write("a.txt", "a0\na1\na2\n");
        repo.write("b.txt", "b0\nb1\nb2\n");
        let base = repo.commit("base");

        // Old range: two separate commits.
        repo.git(&["checkout", "-q", "-b", "old"]);
        repo.write("a.txt", "a0\na1_new\na2\n");
        repo.commit("change a");
        repo.write("b.txt", "b0\nb1_new\nb2\n");
        let old_tip = repo.commit("change b");

        // New range: one squashed commit containing both changes.
        repo.git(&["checkout", "-q", "-b", "new", &base.to_string()]);
        repo.write("a.txt", "a0\na1_new\na2\n");
        repo.write("b.txt", "b0\nb1_new\nb2\n");
        let new_tip = repo.commit("change a and b");

        let rd = compute(
            &repo.open(),
            CommitRange::new(base, old_tip),
            CommitRange::new(base, new_tip),
        )
        .expect("range-diff");

        assert_eq!(rd.entries.len(), 2);
        let modified = rd
            .entries
            .iter()
            .filter(|e| matches!(e, RangeDiffEntry::Modified { .. }))
            .count();
        let removed = rd
            .entries
            .iter()
            .filter(|e| matches!(e, RangeDiffEntry::Removed { .. }))
            .count();
        assert_eq!(modified, 1, "one old commit should pair with the squash");
        assert_eq!(removed, 1, "the other old commit should be marked removed");
    }

    #[test]
    fn unrelated_single_line_additions_do_not_falsely_pair() {
        let repo = TestRepo::new();
        repo.write("base.txt", "base\n");
        let base = repo.commit("base");

        repo.git(&["checkout", "-q", "-b", "old"]);
        repo.write("x.txt", "hello\n");
        let old_tip = repo.commit("add x");

        repo.git(&["checkout", "-q", "-b", "new", &base.to_string()]);
        repo.write("y.txt", "world\n");
        let new_tip = repo.commit("add y");

        let rd = compute(
            &repo.open(),
            CommitRange::new(base, old_tip),
            CommitRange::new(base, new_tip),
        )
        .expect("range-diff");

        assert_eq!(
            kinds_and_subjects(&rd),
            vec![("-", "add x"), ("+", "add y")]
        );
    }

    #[test]
    fn range_exceeding_max_commits_returns_error() {
        let repo = TestRepo::new();
        repo.write("a.txt", "0\n");
        let base = repo.commit("base");
        for i in 1..=4 {
            repo.write("a.txt", &format!("{i}\n"));
            repo.commit(&format!("c{i}"));
        }
        let tip = repo.head();

        let err = compute_with(
            &repo.open(),
            CommitRange::new(base, tip),
            CommitRange::new(base, tip),
            RangeDiffOptions {
                max_commits: 3,
                creation_factor: DEFAULT_CREATION_FACTOR,
            },
        )
        .expect_err("range above cap must fail");
        assert!(
            err.to_string().contains("maximum of 3 commits"),
            "unexpected error message: {err}"
        );
    }

    #[test]
    fn previous_branch_tip_and_resolve_base_cover_upstream_and_default_branch() {
        let repo = TestRepo::new();
        repo.write("main.txt", "v1\n");
        let base = repo.commit("initial");

        // Fresh branch with no previous move has no previous tip.
        repo.git(&["checkout", "-q", "-b", "feature"]);
        let opened = repo.open();
        assert_eq!(
            previous_branch_tip(&opened, "feature").expect("previous tip"),
            None
        );

        // Commit on feature, then amend it -> previous tip is the pre-amend commit.
        repo.write("feat.txt", "v1\n");
        let first_feat = repo.commit("feat");
        repo.write("feat.txt", "v2\n");
        repo.git(&["commit", "-q", "-a", "--amend", "-m", "feat v2"]);
        let amended = repo.head();

        assert_eq!(
            previous_branch_tip(&opened, "feature").expect("previous tip"),
            Some(first_feat)
        );

        // No upstream configured -> falls back to default branch `main`.
        let resolved = resolve_base(&opened, Some("feature"), amended)
            .expect("resolve base")
            .expect("default branch base");
        assert_eq!(resolved.oid, base);
        assert_eq!(resolved.source_ref, "main");
        assert!(!resolved.from_upstream);

        // Configure a local upstream branch (`branch.feature.remote = .`) and
        // verify upstream wins over default branch.
        repo.git(&["branch", "upstream-base", &base.to_string()]);
        repo.git(&["branch", "--set-upstream-to=upstream-base", "feature"]);
        let with_upstream = resolve_base(&opened, Some("feature"), amended)
            .expect("resolve base")
            .expect("upstream base");
        assert_eq!(with_upstream.oid, base);
        assert_eq!(with_upstream.source_ref, "upstream-base");
        assert!(with_upstream.from_upstream);

        // Default branch itself with no upstream and no remote has no base.
        assert_eq!(
            resolve_base(&opened, Some("main"), base).expect("resolve main base"),
            None
        );
    }
}
