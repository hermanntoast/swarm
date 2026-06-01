// SPDX-License-Identifier: GPL-3.0-or-later
//! Server-side directory browsing for the "Add Remote Project" path picker.
//!
//! The desktop's local picker is the native folder dialog, which can't reach a
//! remote filesystem. Instead the remote daemon serves [`list_directory`] over
//! the `list_dir` RPC so the modal can walk the server's directory tree and let
//! the user pick a project folder after the SSH login (not before).
//!
//! Directories only: a project root is always a directory, so files are omitted
//! to keep the list focused. Each entry is flagged `is_repo` when it contains a
//! `.git`, so the picker can highlight repositories.

use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

/// One immediate subdirectory of a listed path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirEntry {
    /// The directory's own name (no path components).
    pub name: String,
    /// Whether the directory looks like a git repo (contains a `.git`).
    pub is_repo: bool,
}

/// The result of listing a directory: the resolved path, its parent (for an
/// "up" affordance), and its immediate subdirectories.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirListing {
    /// The canonical absolute path that was listed (`~` expanded, symlinks
    /// resolved).
    pub path: String,
    /// The parent directory's absolute path, or `None` at the filesystem root.
    pub parent: Option<String>,
    /// Immediate subdirectories, sorted case-insensitively by name.
    pub entries: Vec<DirEntry>,
}

/// Expand a leading `~` against `$HOME`: `~` → `$HOME`, `~/foo` → `$HOME/foo`.
/// A bare `~user` form is left untouched (we only resolve the current user's
/// home). Any other input is returned verbatim.
fn expand_tilde(input: &str) -> PathBuf {
    if input == "~" || input.starts_with("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            return match input.strip_prefix("~/") {
                Some(rest) => home.join(rest),
                None => home,
            };
        }
    }
    PathBuf::from(input)
}

/// List the immediate subdirectories of `input` (with `~` expanded). The path
/// is canonicalized first, so the returned `path`/`parent` are absolute and
/// symlink-free and a caller navigating via `parent` never accumulates `..`
/// segments. Errors if the path does not exist or is not a directory.
pub fn list_directory(input: &str) -> io::Result<DirListing> {
    let expanded = expand_tilde(input);
    let canon = std::fs::canonicalize(&expanded)?;
    if !canon.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("not a directory: {}", canon.display()),
        ));
    }

    let mut entries = Vec::new();
    for ent in std::fs::read_dir(&canon)? {
        let Ok(ent) = ent else { continue };
        // Resolve symlinked dirs too: a symlink pointing at a directory is a
        // navigable entry. `file_type()` reports the link itself, so fall back
        // to a `Path::is_dir` (which follows the link) when it's a symlink.
        let is_dir = match ent.file_type() {
            Ok(ft) if ft.is_dir() => true,
            Ok(ft) if ft.is_symlink() => ent.path().is_dir(),
            _ => false,
        };
        if !is_dir {
            continue;
        }
        let name = ent.file_name().to_string_lossy().into_owned();
        entries.push(DirEntry {
            is_repo: is_git_repo(&ent.path()),
            name,
        });
    }
    entries.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

    Ok(DirListing {
        path: canon.to_string_lossy().into_owned(),
        parent: canon.parent().map(|p| p.to_string_lossy().into_owned()),
        entries,
    })
}

/// A directory is treated as a repo when it has a `.git` child (a normal repo's
/// directory, or a worktree/submodule's `.git` file — both qualify).
fn is_git_repo(dir: &Path) -> bool {
    dir.join(".git").exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn lists_subdirs_sorted_and_skips_files() {
        let tmp = std::env::temp_dir().join(format!("fsbrowse-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("Zeta")).unwrap();
        fs::create_dir_all(tmp.join("alpha")).unwrap();
        fs::write(tmp.join("a-file.txt"), b"x").unwrap();

        let listing = list_directory(tmp.to_str().unwrap()).unwrap();
        let names: Vec<&str> = listing.entries.iter().map(|e| e.name.as_str()).collect();
        // Files omitted; dirs sorted case-insensitively (alpha before Zeta).
        assert_eq!(names, vec!["alpha", "Zeta"]);
        assert!(listing.parent.is_some());
        // Canonical path round-trips back through the listing.
        assert!(listing
            .path
            .ends_with(tmp.file_name().unwrap().to_str().unwrap()));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn flags_git_repos() {
        let tmp = std::env::temp_dir().join(format!("fsbrowse-repo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("proj/.git")).unwrap();
        fs::create_dir_all(tmp.join("plain")).unwrap();

        let listing = list_directory(tmp.to_str().unwrap()).unwrap();
        let proj = listing.entries.iter().find(|e| e.name == "proj").unwrap();
        let plain = listing.entries.iter().find(|e| e.name == "plain").unwrap();
        assert!(proj.is_repo);
        assert!(!plain.is_repo);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn expands_tilde_against_home() {
        std::env::set_var("HOME", "/home/someone");
        assert_eq!(expand_tilde("~"), PathBuf::from("/home/someone"));
        assert_eq!(expand_tilde("~/proj"), PathBuf::from("/home/someone/proj"));
        // No tilde: verbatim.
        assert_eq!(expand_tilde("/abs/path"), PathBuf::from("/abs/path"));
    }

    #[test]
    fn errors_on_missing_path() {
        assert!(list_directory("/no/such/path/xyzzy-fsbrowse").is_err());
    }
}
