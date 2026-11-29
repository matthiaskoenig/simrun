//! The working trees of the sources: what git says of them, their scan and their
//! provenance, the client side of `simrun.snapshot` (`scan`, `provenance`,
//! `snapshot`) and the state of a tree of `simrun edit` (`tree_state`).
//!
//! A source is the working tree of a git repository with a commit; its snapshot
//! is the files git knows (tracked and untracked, not ignored, uncommitted
//! changes included), assembled into the store by [`crate::snapshot`] with the
//! names, manifests and hashes of the python implementation, so a snapshot of
//! either client is linked to by the other and a run records the same
//! provenance.

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use base64::Engine;
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use simrun_core::store::{SourceProvenance, pydantic_json};

use crate::random::hex;
use crate::snapshot::{self, FileEntry, Scan, UploadError};

/// Why a working tree cannot be a source, or git failed in it: the message of
/// python's `SourceError` and `RuntimeError`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SourceError(pub String);

impl From<UploadError> for SourceError {
    fn from(error: UploadError) -> Self {
        match error {
            UploadError::Io(e) => Self(crate::py_os_error(&e, None)),
            other => Self(other.to_string()),
        }
    }
}

/// The message of an `OSError` of python for a failed start of a program.
fn spawn_error(error: &std::io::Error, program: &str) -> SourceError {
    SourceError(crate::py_os_error(error, Some(program)))
}

/// `git -C <repo> <args>`: its output, or the error `_run` raises.
fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>, SourceError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| spawn_error(&e, "git"))?;
    if !output.status.success() {
        return Err(SourceError(format!(
            "git failed with exit code {}: {}",
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
}

/// `Path.absolute()` of python: the path joined to the current directory.
fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Refuse a source which is no git working tree or has no commit.
fn check_work_tree(repo: &Path) -> Result<(), SourceError> {
    let inside = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .map_err(|e| spawn_error(&e, "git"))?;
    if !inside.status.success() || inside.stdout.trim_ascii() != b"true" {
        return Err(SourceError(format!(
            "{} is not a git working tree: a source is the working tree of a git \
             repository, e.g. a clone (git clone <url>)",
            absolute(repo).display()
        )));
    }
    let head = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()
        .map_err(|e| spawn_error(&e, "git"))?;
    if !head.status.success() {
        return Err(SourceError(format!(
            "the git working tree {} has no commit: a source is recorded by its \
             commit, commit the files first",
            absolute(repo).display()
        )));
    }
    Ok(())
}

/// What git says of a working tree.
struct GitState {
    commit: String,
    branch: Option<String>,
    changed: Vec<String>,
    patch: Vec<u8>,
    files: Vec<String>,
}

/// The commit, branch, status, diff and files of a working tree, `_git_state`.
fn git_state(repo: &Path) -> Result<GitState, SourceError> {
    check_work_tree(repo)?;
    let text = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).trim().to_owned();
    let commit = text(git(repo, &["rev-parse", "HEAD"])?);
    let branch = Some(text(git(repo, &["branch", "--show-current"])?)).filter(|b| !b.is_empty());
    let status = git(repo, &["status", "--porcelain", "--untracked-files=all"])?;
    let changed = String::from_utf8_lossy(&status)
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    let patch = git(repo, &["diff", "HEAD", "--binary"])?;
    let listed = git(
        repo,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    )?;
    // the deleted files and the directories of submodules are left out
    let mut files: Vec<String> = listed
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .filter(|p| {
            let file = repo.join(std::ffi::OsStr::from_bytes(p));
            std::fs::symlink_metadata(&file)
                .is_ok_and(|m| m.file_type().is_symlink() || !m.is_dir())
        })
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    files.sort();
    files.dedup();
    Ok(GitState {
        commit,
        branch,
        changed,
        patch,
        files,
    })
}

/// The provenance of a working tree without copying it, `provenance`: the hash
/// a snapshot of the tree would have, no snapshot, no patch, and the absolute
/// path of the tree.
pub fn provenance(repo: &Path, name: &str) -> Result<SourceProvenance, SourceError> {
    let state = git_state(repo)?;
    let files: Vec<&str> = state.files.iter().map(String::as_str).collect();
    let resolved = std::fs::canonicalize(repo).unwrap_or_else(|_| absolute(repo));
    Ok(SourceProvenance {
        name: name.to_owned(),
        branch: state.branch,
        commit: state.commit,
        dirty: !state.changed.is_empty(),
        changed_files: state.changed,
        diff_sha256: snapshot::tree_hash(repo, &files),
        snapshot: String::new(),
        patch: None,
        path: Some(resolved.to_string_lossy().into_owned()),
        rest: indexmap::IndexMap::new(),
    })
}

fn sha256_of(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut digest = Sha256::new();
    std::io::copy(&mut file, &mut digest)?;
    Ok(hex(&digest.finalize()))
}

/// The files of a working tree with their modes and content hashes, `scan`; a
/// file which is gone between the listing of git and its hash is left out.
pub fn scan(repo: &Path) -> Result<Scan, SourceError> {
    let state = git_state(repo)?;
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let mut files = Vec::new();
    for name in &state.files {
        let path = repo.join(name);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if gone(&e) => continue,
            Err(e) => return Err(SourceError(crate::py_os_error(&e, None))),
        };
        let mode = i64::from(meta.mode() & 0o7777);
        let entry = if meta.file_type().is_symlink() {
            let target = match std::fs::read_link(&path) {
                Ok(target) => target,
                Err(e) if gone(&e) => continue,
                Err(e) => return Err(SourceError(crate::py_os_error(&e, None))),
            };
            FileEntry {
                path: name.clone(),
                // the mode of a link on Linux; macOS gives it the one of the umask
                mode: 0o777,
                sha256: None,
                link: Some(target.to_string_lossy().into_owned()),
            }
        } else if meta.is_file() {
            let sha256 = match sha256_of(&path) {
                Ok(sha256) => sha256,
                Err(e) if gone(&e) => continue,
                Err(e) => return Err(SourceError(crate::py_os_error(&e, None))),
            };
            FileEntry {
                path: name.clone(),
                mode: mode & !0o222,
                sha256: Some(sha256),
                link: None,
            }
        } else {
            continue;
        };
        files.push(entry);
    }
    // the directories which hold the files, the nearest first, as python walks
    // `PurePosixPath.parents`
    let mut dirs: Vec<(String, i64)> = Vec::new();
    for entry in &files {
        let mut parent = entry.path.as_str();
        while let Some((head, _)) = parent.rsplit_once('/') {
            parent = head;
            if dirs.iter().any(|(d, _)| d == parent) {
                continue;
            }
            if let Ok(meta) = std::fs::symlink_metadata(repo.join(parent)) {
                dirs.push((parent.to_owned(), i64::from(meta.mode() & 0o7777)));
            }
        }
    }
    Ok(Scan {
        branch: state.branch,
        commit: state.commit,
        dirty: !state.changed.is_empty(),
        changed_files: state.changed,
        patch: state.patch,
        files,
        dirs,
    })
}

/// Copy a working tree into `store/snapshots/<name>`, `snapshot`.
pub fn snapshot(repo: &Path, store: &Path, name: &str) -> Result<SourceProvenance, SourceError> {
    let found = scan(repo)?;
    let files = |path: &str| Ok(repo.join(path));
    Ok(snapshot::assemble(store, name, &found, &files, false)?)
}

/// The JSON of a file entry, as `FileEntry.model_dump(mode="json")`.
pub fn file_entry_json(entry: &FileEntry) -> Json {
    json!({"path": entry.path, "mode": entry.mode, "sha256": entry.sha256, "link": entry.link})
}

/// The text of a scan as `Scan.model_dump_json()` writes it: the patch in
/// base64, the directories by path.
pub fn scan_json(scan: &Scan) -> String {
    let dirs: serde_json::Map<String, Json> = scan
        .dirs
        .iter()
        .map(|(path, mode)| (path.clone(), Json::from(*mode)))
        .collect();
    let value = json!({
        "branch": scan.branch,
        "commit": scan.commit,
        "dirty": scan.dirty,
        "changed_files": scan.changed_files,
        "patch": base64::engine::general_purpose::STANDARD.encode(&scan.patch),
        "files": scan.files.iter().map(file_entry_json).collect::<Vec<_>>(),
        "dirs": dirs,
    });
    pydantic_json(&value, None)
}

/// The live state of a working tree for `simrun edit`: branch (None for a
/// detached HEAD), commit and the changed files, `simrun.edit.tree_state`.
pub fn tree_state(name: &str, repo: &Path) -> Result<Json, SourceError> {
    let run = |args: &[&str]| -> Result<String, SourceError> {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .map_err(|e| spawn_error(&e, "git"))?;
        if !output.status.success() {
            return Err(SourceError(format!(
                "git {} in {}: {}",
                args.join(" "),
                repo.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    };
    let branch = run(&["rev-parse", "--abbrev-ref", "HEAD"])?
        .trim()
        .to_owned();
    let changed: Vec<String> = run(&["status", "--porcelain"])?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    let commit = run(&["rev-parse", "HEAD"])?.trim().to_owned();
    Ok(json!({
        "name": name,
        "branch": if branch == "HEAD" { None } else { Some(branch) },
        "commit": commit,
        "changed_files": changed,
    }))
}
