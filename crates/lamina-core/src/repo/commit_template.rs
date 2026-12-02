//! The commit message template (`commit.template`).
//!
//! The template is what `git commit` opens the editor with, comments and all.
//! The editor keeps the comment lines, because they are instructions for the
//! person writing the message; `git commit` then drops them again with its
//! `strip` cleanup. This read only finds the file and returns it as it is, plus
//! the comment marker the caller needs to recognise those instruction lines.
//!
//! The commit itself runs the `git` CLI here, so the caller has to do the
//! dropping: `git commit -F -` takes the message through stdin, and git uses
//! the `whitespace` cleanup for that path, which keeps `#` lines.

use std::path::{Path, PathBuf};

use gix::bstr::ByteSlice as _;

use super::Repo;
use crate::Result;

/// A `commit.template` file's contents and the comment marker git would use
/// to strip its instruction lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitTemplate {
    /// The file exactly as the editor should show it.
    pub text: String,
    /// The line prefix that marks a comment, from `core.commentChar` (or `#`).
    pub comment: String,
}

impl Repo {
    /// The configured `commit.template`, or `None` when none is set or it
    /// cannot be read.
    ///
    /// A missing file is not an error here: the message box falls back to an
    /// empty message instead of failing to open a commit. `git commit` would
    /// refuse to start, and the warning in the log is what explains the empty
    /// box when someone looks.
    ///
    /// A bare repository has no working tree to resolve a relative template
    /// against, so it has none.
    pub fn commit_template(&self) -> Result<Option<CommitTemplate>> {
        let repo = self.local();
        let Some(workdir) = self.workdir() else {
            return Ok(None);
        };
        let Some(value) = repo.config_snapshot().string("commit.template") else {
            return Ok(None);
        };
        let value = value.to_str_lossy().into_owned();
        let home = gix::path::env::home_dir();
        let Some(path) = resolve_template_path(&value, workdir, home.as_deref()) else {
            log::warn!("commit.template is not a usable path: {value}");
            return Ok(None);
        };
        match std::fs::read(&path) {
            Ok(bytes) => {
                let text = bytes.to_str_lossy().into_owned();
                if text.trim().is_empty() {
                    return Ok(None);
                }
                Ok(Some(CommitTemplate {
                    text,
                    comment: String::from_utf8_lossy(&self.comment_prefix()).into_owned(),
                }))
            }
            Err(error) => {
                log::warn!("cannot read commit.template {}: {error}", path.display());
                Ok(None)
            }
        }
    }
}

/// Resolve a `commit.template` value the way `git commit` does.
///
/// `~/` and a lone `~` expand to the home directory, an absolute path is kept,
/// and a relative path is resolved against the working tree root — git expands
/// the value before changing into the repository, so a template named
/// `docs/message` is `docs/message` in the root even when the command ran in a
/// subdirectory.
///
/// `~user` needs that user's home directory, which this app cannot ask for
/// portably, so it resolves to nothing instead of guessing. An empty value is
/// how git says there is no template.
pub fn resolve_template_path(value: &str, worktree: &Path, home: Option<&Path>) -> Option<PathBuf> {
    if value.is_empty() {
        return None;
    }
    if let Some(home) = home {
        if let Some(rest) = value
            .strip_prefix("~/")
            .or_else(|| value.strip_prefix("~\\"))
        {
            return Some(home.join(rest));
        }
        if value == "~" {
            return Some(home.to_path_buf());
        }
    }
    if value.starts_with('~') {
        return None;
    }
    let path = Path::new(value);
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        Some(worktree.join(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_values_resolve_against_the_worktree_root() {
        let worktree = Path::new("/repo");
        assert_eq!(
            resolve_template_path("docs/message", worktree, None),
            Some(PathBuf::from("/repo/docs/message"))
        );
        assert_eq!(
            resolve_template_path("/etc/message", worktree, None),
            Some(PathBuf::from("/etc/message"))
        );
    }

    #[test]
    fn a_leading_tilde_is_the_home_directory() {
        let home = Path::new("/home/someone");
        let worktree = Path::new("/repo");
        assert_eq!(
            resolve_template_path("~/message", worktree, Some(home)),
            Some(PathBuf::from("/home/someone/message"))
        );
        assert_eq!(
            resolve_template_path("~", worktree, Some(home)),
            Some(PathBuf::from("/home/someone"))
        );
        assert_eq!(
            resolve_template_path("~someone/message", worktree, Some(home)),
            None,
            "another user's home directory is not this app's to guess"
        );
        assert_eq!(
            resolve_template_path("~/message", worktree, None),
            None,
            "without a home directory there is nothing to expand to"
        );
    }

    #[test]
    fn an_empty_value_means_no_template() {
        assert_eq!(resolve_template_path("", Path::new("/repo"), None), None);
    }
}
