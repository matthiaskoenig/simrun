//! The snapshots of working trees, the tests of `tests/test_snapshot.py`
//! ported: what a snapshot holds and leaves out, its provenance, the hard links
//! to the latest snapshot by the hashes of its manifest, the read-only files,
//! concurrent snapshots, the modes and links which make another snapshot, the
//! refusals of a tree which is no source, the hash of release 0.1.0 and the
//! tree of its rsync copy. `tests/test_rust_client.py` checks that the
//! snapshots and uploads of the Rust client are the ones of python. Not
//! ported: the two tests of python which patch its functions (`_git` and
//! `os.path.lexists`, a file gone between the listing of git and the scan, and
//! the message of a failing git command, which `git` keeps private here), and
//! the shadow tree of the python harness.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sha2::{Digest, Sha256};
use simrun_client::git::{SourceError, provenance, scan, scan_json, snapshot};
use simrun_client::snapshot::{UploadError, assemble, manifest_path, parse_scan, tree_hash};
use simrun_core::store::SourceProvenance;

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn init(repo: &Path) {
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "user.email", "a@b.c"]);
    git(repo, &["config", "user.name", "T"]);
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

fn ino(path: &Path) -> u64 {
    fs::metadata(path).unwrap().ino()
}

fn executable(path: &Path) -> bool {
    fs::metadata(path).unwrap().mode() & 0o111 != 0
}

/// A repository with a commit of `.gitignore` (ignoring `big.bin`), `a.py`,
/// `gone.py` and `same.txt`, in a directory of its own with room for a store.
struct Repo {
    dir: tempfile::TempDir,
}

impl Repo {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        init(&repo);
        write(&repo.join(".gitignore"), "big.bin\n");
        write(&repo.join("a.py"), "a = 1\n");
        write(&repo.join("gone.py"), "gone\n");
        write(&repo.join("same.txt"), "same\n");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        Self { dir }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    fn tmp(&self) -> &Path {
        self.dir.path()
    }

    fn store(&self) -> PathBuf {
        self.dir.path().join("store")
    }

    fn snapshot(&self, name: &str) -> SourceProvenance {
        snapshot(&self.path(), &self.store(), name).unwrap()
    }
}

#[test]
fn snapshot_contents() {
    let r = Repo::new();
    let repo = r.path();
    write(&repo.join("a.py"), "a = 2\n");
    write(&repo.join("new.py"), "new\n");
    write(&repo.join("big.bin"), &"x".repeat(100));
    fs::remove_file(repo.join("gone.py")).unwrap();
    let prov = r.snapshot("proj");
    let snap = r.store().join(&prov.snapshot);
    assert_eq!(fs::read_to_string(snap.join("a.py")).unwrap(), "a = 2\n");
    assert!(snap.join("new.py").exists());
    assert!(!snap.join("big.bin").exists());
    assert!(!snap.join("gone.py").exists());
    assert!(!snap.join(".git").exists());
    assert!(prov.dirty);
    let lines: Vec<&str> = prov.changed_files.iter().map(|l| l.trim()).collect();
    for line in ["M a.py", "?? new.py", "D gone.py"] {
        assert!(lines.contains(&line), "{line} of {lines:?}");
    }
    assert_eq!(prov.branch.as_deref(), Some("main"));
    assert_eq!(prov.commit, git(&repo, &["rev-parse", "HEAD"]).trim());
    let patch = prov.patch.as_ref().unwrap();
    assert!(
        fs::read_to_string(r.store().join(patch))
            .unwrap()
            .contains("a = 2")
    );
    let latest = r.store().join("snapshots/proj/latest");
    assert_eq!(
        fs::canonicalize(latest).unwrap(),
        fs::canonicalize(&snap).unwrap()
    );
}

#[test]
fn clean_snapshot_has_no_patch() {
    let r = Repo::new();
    let prov = r.snapshot("proj");
    assert!(!prov.dirty);
    assert_eq!(prov.patch, None);
    assert_eq!(prov.changed_files, Vec::<String>::new());
}

#[test]
fn detached_head_and_worktree() {
    let r = Repo::new();
    let wt = r.tmp().join("wt");
    git(
        &r.path(),
        &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
    );
    assert!(wt.join(".git").is_file());
    let prov = snapshot(&wt, &r.store(), "proj").unwrap();
    assert_eq!(prov.branch, None);
    assert!(r.store().join(&prov.snapshot).join("a.py").exists());
}

#[test]
fn unchanged_files_are_hard_links() {
    let r = Repo::new();
    let p1 = r.snapshot("proj");
    write(&r.path().join("a.py"), "a = 3\n");
    let p2 = r.snapshot("proj");
    assert_ne!(p1.snapshot, p2.snapshot);
    let (s1, s2) = (r.store().join(&p1.snapshot), r.store().join(&p2.snapshot));
    assert_eq!(ino(&s1.join("same.txt")), ino(&s2.join("same.txt")));
    assert_ne!(ino(&s1.join("a.py")), ino(&s2.join("a.py")));
}

#[test]
fn identical_trees_stored_once() {
    let r = Repo::new();
    write(&r.path().join("new.py"), "n\n");
    assert_eq!(r.snapshot("proj"), r.snapshot("proj"));
}

#[test]
fn concurrent_snapshots() {
    let r = Repo::new();
    write(&r.path().join("new.py"), "n\n");
    let (repo, store) = (r.path(), r.store());
    let outs: Vec<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| snapshot(&repo, &store, "proj").unwrap().snapshot))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert!(outs.iter().all(|o| *o == outs[0]), "{outs:?}");
    assert!(store.join(&outs[0]).join("new.py").exists());
    assert!(store.join(&outs[0]).join("a.py").exists());
    let leftovers: Vec<_> = fs::read_dir(store.join("snapshots/proj"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn equal_size_edit_with_restored_mtime() {
    let r = Repo::new();
    let file = r.path().join("a.py");
    let old = fs::metadata(&file).unwrap();
    r.snapshot("proj");
    write(&file, "a = 9\n");
    let times = fs::FileTimes::new()
        .set_accessed(old.accessed().unwrap())
        .set_modified(old.modified().unwrap());
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_times(times)
        .unwrap();
    let prov = r.snapshot("proj");
    let copied = r.store().join(&prov.snapshot).join("a.py");
    assert_eq!(fs::read_to_string(copied).unwrap(), "a = 9\n");
}

#[test]
fn mode_change_gives_other_snapshot() {
    let r = Repo::new();
    let script = r.path().join("run.sh");
    write(&script, "x\n");
    let p1 = r.snapshot("proj");
    chmod(&script, 0o755);
    let p2 = r.snapshot("proj");
    assert_ne!(p1.snapshot, p2.snapshot);
    assert!(executable(&r.store().join(&p2.snapshot).join("run.sh")));
    assert!(!executable(&r.store().join(&p1.snapshot).join("run.sh")));
}

#[test]
fn symlink_differs_from_file() {
    let r = Repo::new();
    let link = r.path().join("l");
    symlink("a.py", &link).unwrap();
    let p1 = r.snapshot("proj");
    fs::remove_file(&link).unwrap();
    write(&link, "a.py");
    let p2 = r.snapshot("proj");
    assert_ne!(p1.snapshot, p2.snapshot);
    assert!(r.store().join(&p1.snapshot).join("l").is_symlink());
    assert!(!r.store().join(&p2.snapshot).join("l").is_symlink());
}

#[test]
fn a_directory_outside_of_git_is_no_source() {
    // an unpacked archive of a release is refused with what a source is
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("unpacked");
    write(&folder.join("a.py"), "x = 1\n");
    let SourceError(message) = snapshot(&folder, &dir.path().join("store"), "proj").unwrap_err();
    assert!(message.contains("is not a git working tree"), "{message}");
    let SourceError(message) = provenance(&folder, "proj").unwrap_err();
    assert!(message.contains("e.g. a clone"), "{message}");
}

#[test]
fn a_repository_without_a_commit_is_no_source() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("fresh");
    fs::create_dir(&folder).unwrap();
    git(&folder, &["init", "-q"]);
    let SourceError(message) = provenance(&folder, "proj").unwrap_err();
    assert!(message.contains("has no commit"), "{message}");
}

#[test]
fn directory_symlink_target_is_hashed() {
    let r = Repo::new();
    let repo = r.path();
    fs::create_dir(repo.join("d1")).unwrap();
    fs::create_dir(repo.join("d2")).unwrap();
    symlink("d1", repo.join("l")).unwrap();
    let p1 = r.snapshot("proj");
    fs::remove_file(repo.join("l")).unwrap();
    symlink("d2", repo.join("l")).unwrap();
    let p2 = r.snapshot("proj");
    assert_ne!(p1.snapshot, p2.snapshot);
    let target =
        |p: &SourceProvenance| fs::read_link(r.store().join(&p.snapshot).join("l")).unwrap();
    assert_eq!(target(&p1), Path::new("d1"));
    assert_eq!(target(&p2), Path::new("d2"));
}

fn files_below(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(root).unwrap().flatten() {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            found.extend(files_below(&path));
        } else if meta.is_file() {
            found.push(path);
        }
    }
    found
}

#[test]
fn snapshot_files_are_read_only() {
    let r = Repo::new();
    let repo = r.path();
    write(&repo.join("run.sh"), "#!/bin/sh\n");
    chmod(&repo.join("run.sh"), 0o755);
    write(&repo.join("dirty.py"), "x = 1\n");
    let prov = r.snapshot("model");
    let root = r.store().join(&prov.snapshot);
    let files = files_below(&root);
    assert_ne!(files.len(), 0);
    for path in &files {
        assert_eq!(mode(path) & 0o222, 0, "{}", path.display());
    }
    assert_ne!(mode(&root.join("run.sh")) & 0o111, 0); // still executable
    let patch = r.store().join(prov.patch.as_ref().unwrap());
    assert_eq!(mode(&patch) & 0o222, 0);
    // a write into a file of the snapshot fails instead of changing it
    let opened = fs::OpenOptions::new()
        .write(true)
        .open(root.join("same.txt"));
    assert_eq!(
        opened.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert_eq!(fs::read_to_string(root.join("same.txt")).unwrap(), "same\n");
    // unchanged files of the next snapshot are still hard links
    write(&repo.join("dirty.py"), "x = 2\n");
    let second = r.store().join(r.snapshot("model").snapshot);
    assert_eq!(ino(&root.join("same.txt")), ino(&second.join("same.txt")));
}

#[test]
fn provenance_matches_the_snapshot_without_copying() {
    let r = Repo::new();
    let repo = r.path();
    write(&repo.join("a.py"), "a = 2\n");
    write(&repo.join("sub/n.py"), "n\n");
    write(&repo.join("a.txt"), "t\n");
    write(&repo.join("run.sh"), "#!/bin/sh\n");
    chmod(&repo.join("run.sh"), 0o755);
    symlink("a.py", repo.join("l")).unwrap();
    fs::remove_file(repo.join("gone.py")).unwrap();
    let prov = provenance(&repo, "proj").unwrap();
    assert!(!r.store().exists());
    assert_eq!((prov.snapshot.as_str(), &prov.patch), ("", &None));
    // the working tree, which a task imports from (`podspec::import_root`)
    let resolved = fs::canonicalize(&repo).unwrap();
    assert_eq!(prov.path.as_deref(), resolved.to_str());
    assert!(prov.dirty);
    let full = r.snapshot("proj");
    assert_eq!(full.path, None);
    let without = |p: &SourceProvenance| SourceProvenance {
        snapshot: String::new(),
        patch: None,
        path: None,
        ..p.clone()
    };
    assert_eq!(without(&prov), without(&full));
}

#[test]
fn provenance_hash_follows_the_content() {
    let r = Repo::new();
    let before = provenance(&r.path(), "proj").unwrap();
    assert!(!before.dirty);
    write(&r.path().join("a.py"), "a = 3\n");
    let after = provenance(&r.path(), "proj").unwrap();
    assert_ne!(after.diff_sha256, before.diff_sha256);
}

#[test]
fn hash_of_a_tree_is_the_one_of_release_0_1_0() {
    // the value of the `_tree_hash` of 0.1.0 for this tree with read-only files
    let pinned = "517bc4fde6ab69c9a211afa22e867b03c7530df1f814a6da7088bd572d0f5e90";
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("pin");
    for (rel, text) in [
        ("b.txt", "1\n"),
        ("a.txt", "2\n"),
        ("sub/x.py", "3\n"),
        ("sub/deep/y", "4\n"),
        ("a/z", "5\n"),
        ("run.sh", "#!/bin/sh\n"),
    ] {
        write(&repo.join(rel), text);
    }
    chmod(&repo.join("run.sh"), 0o755);
    symlink("sub/x.py", repo.join("link")).unwrap();
    symlink("sub", repo.join("dirlink")).unwrap();
    init(&repo);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    assert_eq!(provenance(&repo, "pin").unwrap().diff_sha256, pinned);
    let full = snapshot(&repo, &dir.path().join("store"), "pin").unwrap();
    assert_eq!(full.diff_sha256, pinned);
}

/// The copy of release 0.1.0 (rsync), the reference of the snapshot of today,
/// and the hash of the copied tree.
fn rsync_copy(repo: &Path, dest: &Path) -> String {
    let listing = git(
        repo,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    );
    let files: Vec<&str> = listing
        .split('\0')
        .filter(|line| !line.is_empty() && fs::symlink_metadata(repo.join(line)).is_ok())
        .collect();
    fs::create_dir_all(dest).unwrap();
    let mut child = Command::new("rsync")
        .args([
            "-a",
            "--checksum",
            "--chmod=F-w",
            "--files-from=-",
            "--from0",
        ])
        .arg(format!("{}/", repo.display()))
        .arg(format!("{}/", dest.display()))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(child.stdin.as_mut().unwrap(), files.join("\0").as_bytes()).unwrap();
    assert!(child.wait().unwrap().success());
    tree_hash(dest, &files)
}

/// Every entry below `root`: its kind, its mode and its content (the target of
/// a link).
fn tree(root: &Path) -> BTreeMap<String, (char, u32, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, found: &mut BTreeMap<String, (char, u32, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_symlink() {
                let target = fs::read_link(&path).unwrap();
                found.insert(rel, ('l', 0, target.into_os_string().into_encoded_bytes()));
            } else if meta.is_dir() {
                found.insert(rel, ('d', mode(&path), Vec::new()));
                walk(root, &path, found);
            } else if meta.is_file() {
                found.insert(rel, ('f', mode(&path), fs::read(&path).unwrap()));
            }
        }
    }
    let mut found = BTreeMap::new();
    walk(root, root, &mut found);
    found
}

#[test]
fn snapshot_equals_the_rsync_copy_of_0_1_0() {
    let Ok(version) = Command::new("rsync").arg("--version").output() else {
        eprintln!("skipped: needs rsync");
        return;
    };
    // the openrsync of macOS keeps no mode of a directory it creates for a file
    if [&version.stdout, &version.stderr]
        .iter()
        .any(|out| String::from_utf8_lossy(out).contains("openrsync"))
    {
        eprintln!("skipped: needs the rsync of samba, not openrsync");
        return;
    }
    let r = Repo::new();
    let repo = r.path();
    write(&repo.join("a.py"), "a = 2\n");
    write(&repo.join("sub/deep/n.py"), "n\n");
    chmod(&repo.join("sub"), 0o750);
    write(&repo.join("run.sh"), "#!/bin/sh\n");
    chmod(&repo.join("run.sh"), 0o755);
    write(&repo.join("sgid.sh"), "#!/bin/sh\n");
    chmod(&repo.join("sgid.sh"), 0o2755);
    write(&repo.join("sticky"), "s\n");
    chmod(&repo.join("sticky"), 0o1644);
    symlink("a.py", repo.join("l")).unwrap();
    symlink("sub", repo.join("dl")).unwrap();
    fs::remove_file(repo.join("gone.py")).unwrap();
    let reference = r.tmp().join("reference");
    let diff = rsync_copy(&repo, &reference);
    let prov = r.snapshot("proj");
    let commit = git(&repo, &["rev-parse", "HEAD"]);
    assert_eq!(prov.diff_sha256, diff);
    assert_eq!(provenance(&repo, "proj").unwrap().diff_sha256, diff);
    let name = Path::new(&prov.snapshot).file_name().unwrap();
    assert_eq!(
        name.to_str().unwrap(),
        format!("{}-{}", &commit[..12], &diff[..12])
    );
    let found = tree(&r.store().join(&prov.snapshot));
    assert_eq!(found, tree(&reference));
    assert_eq!(found["sgid.sh"].1, 0o2555);
    assert_eq!(found["sub"].1, 0o750);
}

#[test]
fn scan_lists_files_hashes_and_links() {
    let r = Repo::new();
    let repo = r.path();
    write(&repo.join("a.py"), "a = 2\n");
    write(&repo.join("run.sh"), "#!/bin/sh\n");
    chmod(&repo.join("run.sh"), 0o775);
    symlink("a.py", repo.join("l")).unwrap();
    let found = scan(&repo).unwrap();
    assert!(found.dirty);
    assert_eq!(found.branch.as_deref(), Some("main"));
    assert!(found.patch.windows(5).any(|w| w == b"a = 2"));
    let by_path: BTreeMap<&str, _> = found.files.iter().map(|f| (f.path.as_str(), f)).collect();
    assert_eq!(
        by_path.keys().copied().collect::<Vec<_>>(),
        [".gitignore", "a.py", "gone.py", "l", "run.sh", "same.txt"]
    );
    assert_eq!(by_path["run.sh"].mode, 0o555); // as a snapshot holds it
    assert_eq!(by_path["a.py"].mode, 0o444);
    assert_eq!(by_path["a.py"].link, None);
    assert_eq!(by_path["l"].link.as_deref(), Some("a.py"));
    assert_eq!(by_path["l"].sha256, None);
    let digest = Sha256::digest(b"a = 2\n");
    let hex = digest.iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    });
    assert_eq!(by_path["a.py"].sha256.as_deref(), Some(hex.as_str()));
    assert_eq!(parse_scan(scan_json(&found).as_bytes()).unwrap(), found);
}

#[test]
fn snapshot_writes_a_manifest_the_next_one_links_by() {
    let r = Repo::new();
    let p1 = r.snapshot("proj");
    let path = manifest_path(&r.store().join(&p1.snapshot));
    let manifest: BTreeMap<String, Option<String>> =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let expected: BTreeMap<String, Option<String>> = scan(&r.path())
        .unwrap()
        .files
        .into_iter()
        .map(|f| (f.path, f.sha256))
        .collect();
    assert_eq!(manifest, expected);
    assert_eq!(mode(&path) & 0o222, 0);
    write(&r.path().join("renamed.txt"), "same\n"); // the content of same.txt
    let p2 = r.snapshot("proj");
    let (s1, s2) = (r.store().join(&p1.snapshot), r.store().join(&p2.snapshot));
    assert_eq!(ino(&s1.join("same.txt")), ino(&s2.join("renamed.txt")));
}

#[test]
fn snapshot_without_a_manifest_links_nothing() {
    let r = Repo::new();
    let p1 = r.snapshot("proj");
    fs::remove_file(manifest_path(&r.store().join(&p1.snapshot))).unwrap(); // as 0.1.0 made it
    write(&r.path().join("a.py"), "a = 3\n");
    let p2 = r.snapshot("proj");
    let (s1, s2) = (r.store().join(&p1.snapshot), r.store().join(&p2.snapshot));
    assert_ne!(ino(&s1.join("same.txt")), ino(&s2.join("same.txt")));
    assert_eq!(fs::read_to_string(s2.join("same.txt")).unwrap(), "same\n");
}

#[test]
fn assemble_takes_the_files_and_copies_a_known_hash_of_another_mode() {
    let r = Repo::new();
    let repo = r.path();
    let first = r.snapshot("proj");
    chmod(&repo.join("same.txt"), 0o755); // same content, other mode: a copy, no link
    let found = scan(&repo).unwrap();
    let files = |path: &str| -> Result<PathBuf, UploadError> { Ok(repo.join(path)) };
    let prov = assemble(&r.store(), "proj", &found, &files, false).unwrap();
    assert_eq!(prov, r.snapshot("proj"));
    let same = r.store().join(&prov.snapshot).join("same.txt");
    assert_eq!(mode(&same), 0o555);
    assert_ne!(
        ino(&same),
        ino(&r.store().join(&first.snapshot).join("same.txt"))
    );
}
