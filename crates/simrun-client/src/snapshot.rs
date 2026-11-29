//! The snapshots of the store: the checks of an upload, the files the store
//! lacks and the assembly of a scanned tree, `simrun.snapshot` (`check_name`,
//! `check_files`, `check_scan`, `missing`, `upload`, `assemble`); the scan of a
//! working tree with git is [`crate::git`]. The service assembles an upload,
//! the client a tree into a store mounted on its machine.
//!
//! A snapshot is `snapshots/<name>/<commit[:12]>-<hash[:12]>/` of the store, its
//! manifest `<dir>.files.json` (the hashes of its files) beside it and
//! `snapshots/<name>/latest` the link to the last one. The files whose content
//! the latest snapshot has are hard links to it, read-only; the others are the
//! members of the tar of the upload. The bytes of a snapshot, its manifest, its
//! patch and its hash are the ones the python service writes, so either
//! service links to the snapshots of the other.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use simrun_core::pyfmt::repr_str;
use simrun_core::store::SourceProvenance;

use crate::random::{hex, token_hex};

/// The link to the latest snapshot of a source.
pub const LATEST_LINK: &str = "latest";
/// The suffix of the manifest of a snapshot.
pub const MANIFEST_SUFFIX: &str = ".files.json";
/// The mode bits a file of an upload may have: read and execute.
pub const FILE_MODES: i64 = 0o555;
/// The mode bits a directory of an upload may have: permissions and setgid.
pub const DIR_MODES: i64 = 0o2777;
/// The bits a directory of a snapshot always has, so the store can remove it.
pub const DIR_OWNER: u32 = 0o700;
/// The refusal of an upload whose file changed between the scan and the tar.
pub const CHANGED_DURING_UPLOAD: &str = "it changed during the upload";
/// The links followed to resolve the target of a link of an upload.
pub const MAX_LINK_HOPS: usize = 40;
const CHUNK: usize = 1 << 20;

/// A file of a working tree as a snapshot holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Path below the tree, with `/`.
    pub path: String,
    /// Mode bits without the write bits; the ones of the link for a link.
    pub mode: i64,
    /// Hash of the content of a regular file, None for a link.
    pub sha256: Option<String>,
    /// Target of a symbolic link, None for a regular file.
    pub link: Option<String>,
}

/// What a snapshot of a working tree is made of, before it is copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scan {
    /// Branch of the working tree, None for a detached HEAD.
    pub branch: Option<String>,
    /// Commit of HEAD.
    pub commit: String,
    /// Whether the working tree differs from HEAD.
    pub dirty: bool,
    /// Porcelain status lines.
    pub changed_files: Vec<String>,
    /// `git diff HEAD --binary`.
    pub patch: Vec<u8>,
    /// The files of the snapshot, in the order of git.
    pub files: Vec<FileEntry>,
    /// The mode bits of the directories which hold the files, by path.
    pub dirs: Vec<(String, i64)>,
}

/// An upload which cannot become a snapshot: a 422.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SnapshotError(pub String);

/// The content of a file which neither the archive nor the store has: a 409.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct MissingContent(pub String);

/// Why an upload failed.
#[derive(Debug, thiserror::Error)]
pub enum UploadError {
    /// See [`SnapshotError`].
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    /// See [`MissingContent`].
    #[error(transparent)]
    Missing(#[from] MissingContent),
    /// The store cannot be written: a 500.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

const FILE_ENTRY_SCHEMA: &str = r##"{"type": "array", "items": {"$ref": "#/$defs/FileEntry"}, "$defs": {"FileEntry": {"type": "object", "title": "FileEntry", "properties": {"path": {"type": "string", "title": "Path"}, "mode": {"type": "integer", "title": "Mode"}, "sha256": {"anyOf": [{"type": "string"}, {"type": "null"}], "title": "Sha256"}, "link": {"anyOf": [{"type": "string"}, {"type": "null"}], "title": "Link"}}, "required": ["path", "mode", "sha256", "link"]}}}"##;

const SCAN_SCHEMA: &str = r##"{"type": "object", "title": "Scan", "properties": {"branch": {"anyOf": [{"type": "string"}, {"type": "null"}], "title": "Branch"}, "commit": {"type": "string", "title": "Commit"}, "dirty": {"type": "boolean", "title": "Dirty"}, "changed_files": {"type": "array", "items": {"type": "string"}, "title": "Changed Files"}, "patch": {"type": "string", "title": "Patch"}, "files": {"type": "array", "items": {"$ref": "#/$defs/FileEntry"}, "title": "Files"}, "dirs": {"type": "object", "additionalProperties": {"type": "integer"}, "default": {}, "title": "Dirs"}}, "required": ["branch", "commit", "dirty", "changed_files", "patch", "files"], "$defs": {"FileEntry": {"type": "object", "title": "FileEntry", "properties": {"path": {"type": "string", "title": "Path"}, "mode": {"type": "integer", "title": "Mode"}, "sha256": {"anyOf": [{"type": "string"}, {"type": "null"}], "title": "Sha256"}, "link": {"anyOf": [{"type": "string"}, {"type": "null"}], "title": "Link"}}, "required": ["path", "mode", "sha256", "link"]}}}"##;

/// The text of the errors of a model, as `str(ValidationError)` of pydantic
/// begins: the count, the title, and per error its location and message.
pub fn validation_message(title: &str, errors: &[simrun_core::error::FieldError]) -> String {
    let count = errors.len();
    let mut text = format!(
        "{count} validation error{} for {title}",
        if count == 1 { "" } else { "s" }
    );
    for error in errors {
        let loc: Vec<String> = error.loc.iter().map(ToString::to_string).collect();
        if !loc.is_empty() {
            text.push('\n');
            text.push_str(&loc.join("."));
        }
        // a JSON text is validated in the JSON mode of pydantic, which names a
        // list an array and a dictionary an object
        let msg = match error.kind.as_str() {
            "list_type" => "Input should be a valid array",
            "dict_type" => "Input should be an object",
            _ => error.msg.as_str(),
        };
        let _ = write!(text, "\n  {msg} [type={}]", error.kind);
    }
    text
}

fn validated(text: &[u8], schema: &str, title: &str) -> Result<Json, SnapshotError> {
    let json: Json = serde_json::from_slice(text).map_err(|e| {
        SnapshotError(format!(
            "1 validation error for {title}\n  Invalid JSON: {e} [type=json_invalid]"
        ))
    })?;
    let schema = simrun_core::schema::Schema::parse(
        &serde_json::from_str(schema).expect("a schema is JSON"),
    )
    .expect("the schema is of the subset");
    let value = schema
        .validate(&simrun_core::value::Value::from_json(&json))
        .map_err(|errors| SnapshotError(validation_message(title, &errors)))?;
    Ok(value.to_json())
}

/// The file list of `POST /snapshots/{name}/missing`, validated as
/// `TypeAdapter(list[FileEntry]).validate_json` validates it.
pub fn parse_file_list(text: &[u8]) -> Result<Vec<FileEntry>, SnapshotError> {
    let json = validated(text, FILE_ENTRY_SCHEMA, "list[FileEntry]")?;
    serde_json::from_value(json).map_err(|e| SnapshotError(e.to_string()))
}

fn decode_base64(text: &str) -> Option<Vec<u8>> {
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
    let config =
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent);
    let url = GeneralPurpose::new(&base64::alphabet::URL_SAFE, config);
    let standard = GeneralPurpose::new(&base64::alphabet::STANDARD, config);
    url.decode(text).ok().or_else(|| standard.decode(text).ok())
}

/// A scan of the part `scan` of an upload, validated as `Scan.model_validate_json`.
pub fn parse_scan(text: &[u8]) -> Result<Scan, SnapshotError> {
    let json = validated(text, SCAN_SCHEMA, "Scan")?;
    let str_of = |key: &str| json[key].as_str().unwrap_or_default().to_owned();
    let patch = decode_base64(json["patch"].as_str().unwrap_or_default()).ok_or_else(|| {
        SnapshotError(
            "1 validation error for Scan\npatch\n  Base64 decoding error [type=bytes_invalid_encoding]"
                .to_owned(),
        )
    })?;
    Ok(Scan {
        branch: json["branch"].as_str().map(str::to_owned),
        commit: str_of("commit"),
        dirty: json["dirty"].as_bool().unwrap_or_default(),
        changed_files: serde_json::from_value(json["changed_files"].clone()).unwrap_or_default(),
        patch,
        files: serde_json::from_value(json["files"].clone())
            .map_err(|e| SnapshotError(e.to_string()))?,
        dirs: json["dirs"]
            .as_object()
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), v.as_i64().unwrap_or_default()))
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// The manifest of a snapshot: its paths and the hashes of their contents.
pub fn manifest_path(snapshot_dir: &Path) -> PathBuf {
    let name = snapshot_dir
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    snapshot_dir.with_file_name(format!("{name}{MANIFEST_SUFFIX}"))
}

/// The components of a path as `PurePosixPath` keeps them: without empty ones
/// and `.`; None for an absolute path.
fn pure_parts(path: &str) -> Option<Vec<&str>> {
    if path.starts_with('/') {
        return None;
    }
    Some(
        path.split('/')
            .filter(|p| !p.is_empty() && *p != ".")
            .collect(),
    )
}

/// Why a path of an upload is not one of a tree, None when it is.
fn path_problem(path: &str) -> Option<&'static str> {
    if path.is_empty() || path.contains('\0') {
        return Some("is empty or has a NUL");
    }
    let Some(parts) = pure_parts(path) else {
        return Some("is not a plain relative path");
    };
    if parts.is_empty() || parts.join("/") != path {
        return Some("is not a plain relative path");
    }
    if parts.iter().any(|p| *p == ".." || *p == ".git") {
        return Some("has a component .. or .git");
    }
    None
}

/// The parents of a path as `PurePosixPath.parents` names them, without `.`.
fn parents(path: &str) -> Vec<String> {
    let parts: Vec<&str> = path.split('/').collect();
    (1..parts.len())
        .rev()
        .map(|n| parts[..n].join("/"))
        .collect()
}

/// Whether the target of the link `path` resolves within the tree, component by
/// component from the directory of the link, following the links of the tree.
fn stays_inside(path: &str, links: &HashMap<&str, &str>) -> bool {
    let target = links[path];
    if target.is_empty() || target.contains('\0') || target.starts_with('/') {
        return false;
    }
    let mut current: Vec<String> = parents(path)
        .first()
        .map(|p| p.split('/').map(str::to_owned).collect())
        .unwrap_or_default();
    let mut pending: std::collections::VecDeque<String> =
        target.split('/').map(str::to_owned).collect();
    let mut hops = 0;
    while let Some(part) = pending.pop_front() {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if current.pop().is_none() {
                return false;
            }
            continue;
        }
        let candidate = if current.is_empty() {
            part.clone()
        } else {
            format!("{}/{part}", current.join("/"))
        };
        if let Some(next) = links.get(candidate.as_str()) {
            hops += 1;
            if hops > MAX_LINK_HOPS || next.is_empty() || next.starts_with('/') {
                return false;
            }
            for (i, p) in next.split('/').enumerate() {
                pending.insert(i, p.to_owned());
            }
            continue;
        }
        current.push(part);
    }
    true
}

/// Refuse a source name which is not a directory name of `snapshots/`.
pub fn check_name(name: &str) -> Result<(), SnapshotError> {
    let mut chars = name.chars();
    let first = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    if !first || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        return Err(SnapshotError(format!(
            "source name {} is not letters, digits, '-', '_' and '.'",
            repr_str(name)
        )));
    }
    Ok(())
}

fn octal(mode: i64) -> String {
    if mode < 0 {
        format!("-{:o}", mode.unsigned_abs())
    } else {
        format!("{mode:o}")
    }
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Refuse a file list which would write outside the tree of a snapshot.
pub fn check_files(files: &[FileEntry]) -> Result<(), SnapshotError> {
    let paths: HashSet<&str> = files.iter().map(|e| e.path.as_str()).collect();
    let links: HashMap<&str, &str> = files
        .iter()
        .filter_map(|e| e.link.as_deref().map(|l| (e.path.as_str(), l)))
        .collect();
    if paths.len() != files.len() {
        return Err(SnapshotError("a path is listed twice".to_owned()));
    }
    for entry in files {
        let path = repr_str(&entry.path);
        if let Some(problem) = path_problem(&entry.path) {
            return Err(SnapshotError(format!("path {path} {problem}")));
        }
        if parents(&entry.path)
            .iter()
            .any(|p| paths.contains(p.as_str()))
        {
            return Err(SnapshotError(format!("path {path} is below another entry")));
        }
        if entry.link.is_none() == entry.sha256.is_none() {
            return Err(SnapshotError(format!(
                "{path} is neither a file nor a link"
            )));
        }
        if let Some(link) = &entry.link {
            if !stays_inside(&entry.path, &links) {
                return Err(SnapshotError(format!(
                    "link {path} points out of the tree: {}",
                    repr_str(link)
                )));
            }
        } else if !entry.sha256.as_deref().is_some_and(is_sha256) {
            return Err(SnapshotError(format!("{path} has no sha256 hash")));
        } else if entry.mode & !FILE_MODES != 0 {
            return Err(SnapshotError(format!(
                "{path} has mode {}; an upload takes only read and execute bits (setuid, setgid and sticky files need a client with the store mounted)",
                octal(entry.mode)
            )));
        }
    }
    Ok(())
}

/// Refuse a scan which cannot become a snapshot, see [`check_files`].
pub fn check_scan(scan: &Scan) -> Result<(), SnapshotError> {
    let hex = scan
        .commit
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !hex || !(scan.commit.len() == 40 || scan.commit.len() == 64) {
        return Err(SnapshotError(format!(
            "commit {} is not a git hash",
            repr_str(&scan.commit)
        )));
    }
    check_files(&scan.files)?;
    let paths: HashSet<&str> = scan.files.iter().map(|e| e.path.as_str()).collect();
    for (rel, mode) in &scan.dirs {
        let name = repr_str(rel);
        if let Some(problem) = path_problem(rel) {
            return Err(SnapshotError(format!("directory {name} {problem}")));
        }
        if paths.contains(rel.as_str()) || parents(rel).iter().any(|p| paths.contains(p.as_str())) {
            return Err(SnapshotError(format!(
                "directory {name} is or is below a file or link"
            )));
        }
        if mode & !DIR_MODES != 0 {
            return Err(SnapshotError(format!(
                "directory {name} has mode {}; an upload takes permission bits and setgid only",
                octal(*mode)
            )));
        }
    }
    Ok(())
}

/// The files of the latest snapshot of a source by the hash of their content;
/// empty without a latest snapshot or without its manifest.
fn known(parent: &Path) -> HashMap<String, Vec<PathBuf>> {
    let latest = parent.join(LATEST_LINK);
    let mut known: HashMap<String, Vec<PathBuf>> = HashMap::new();
    if !latest.is_dir() {
        return known;
    }
    let Ok(target) = latest.canonicalize() else {
        return known;
    };
    let Ok(text) = std::fs::read_to_string(manifest_path(&target)) else {
        return known;
    };
    let Ok(Json::Object(manifest)) = serde_json::from_str::<Json>(&text) else {
        return known;
    };
    for (rel, digest) in manifest {
        if path_problem(&rel).is_none()
            && let Some(digest) = digest.as_str()
        {
            known
                .entry(digest.to_owned())
                .or_default()
                .push(target.join(&rel));
        }
    }
    known
}

/// The paths of regular files whose content the latest snapshot lacks.
pub fn missing(store: &Path, name: &str, files: &[FileEntry]) -> Vec<String> {
    let known = known(&store.join("snapshots").join(name));
    files
        .iter()
        .filter(|e| e.sha256.as_ref().is_some_and(|s| !known.contains_key(s)))
        .map(|e| e.path.clone())
        .collect()
}

fn mkdtemp(parent: &Path, prefix: &str) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    loop {
        let path = parent.join(format!("{prefix}{}", token_hex(4)));
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

fn write_atomic(path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(".tmp-{}-{name}", token_hex(6)));
    std::fs::write(&tmp, data)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
    std::fs::rename(&tmp, path)
}

/// Copy a file of the latest snapshot, keeping its times; the hash of what was
/// written, None when it is gone.
fn copy_file(source: &Path, dst: &Path) -> std::io::Result<Option<String>> {
    let mut file = match File::open(source) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut out = File::options().write(true).create_new(true).open(dst)?;
    let digest = copy_hashed(&mut file, &mut out)?;
    let meta = file.metadata()?;
    let times = std::fs::FileTimes::new()
        .set_accessed(meta.accessed()?)
        .set_modified(meta.modified()?);
    out.set_times(times)?;
    Ok(Some(digest))
}

fn copy_hashed(source: &mut impl Read, out: &mut impl Write) -> std::io::Result<String> {
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; CHUNK];
    loop {
        let n = source.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
        out.write_all(&buffer[..n])?;
    }
    Ok(hex(&digest.finalize()))
}

/// Put a regular file into a snapshot being assembled; the hash of its content,
/// None for a file which is gone. A file of the latest snapshot with the same
/// content and mode is linked, one with another mode copied; else the content is
/// the file `files` names, renamed into place with `move_files`, else copied with
/// its times.
fn place(
    entry: &FileEntry,
    dst: &Path,
    known: &HashMap<String, Vec<PathBuf>>,
    files: &dyn Fn(&str) -> Result<PathBuf, UploadError>,
    move_files: bool,
) -> Result<Option<String>, UploadError> {
    let sha256 = entry.sha256.clone().unwrap_or_default();
    let candidates = known.get(&sha256).map(Vec::as_slice).unwrap_or_default();
    for candidate in candidates {
        if let Ok(meta) = std::fs::symlink_metadata(candidate)
            && i64::from(meta.mode() & 0o7777) == entry.mode
            && std::fs::hard_link(candidate, dst).is_ok()
        {
            return Ok(Some(sha256));
        }
    }
    let mut digest = None;
    for candidate in candidates {
        digest = copy_file(candidate, dst)?;
        if digest.is_some() {
            break;
        }
    }
    if digest.is_none() && !move_files {
        digest = copy_file(&files(&entry.path)?, dst)?;
    } else if digest.is_none() {
        let source = files(&entry.path)?;
        match std::fs::rename(&source, dst) {
            Ok(()) => digest = Some(sha256),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => digest = None,
            Err(e) => return Err(e.into()),
        }
    }
    if digest.is_some() {
        std::fs::set_permissions(
            dst,
            std::fs::Permissions::from_mode((entry.mode & 0o7777) as u32),
        )?;
    }
    Ok(digest)
}

/// The hash of the files of a tree as a snapshot holds them, `_tree_hash`: per
/// file in the order of `os.walk` its path, type, mode without the write bits,
/// and content or link target; a file which is gone is left out.
pub fn tree_hash(root: &Path, files: &[&str]) -> String {
    let mut sorted: Vec<&str> = files.to_vec();
    let key = |f: &str| -> (Vec<String>, String) {
        let mut parts: Vec<String> = pure_parts(f)
            .unwrap_or_default()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let name = parts.pop().unwrap_or_default();
        (parts, name)
    };
    sorted.sort_by_key(|f| key(f));
    let mut digest = Sha256::new();
    for name in sorted {
        let path = root.join(name);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let link = meta.file_type().is_symlink();
        let content = if link {
            match std::fs::read_link(&path) {
                Ok(target) => target.into_os_string().into_encoded_bytes(),
                Err(_) => continue,
            }
        } else {
            match std::fs::read(&path) {
                Ok(content) => content,
                Err(_) => continue,
            }
        };
        // a link has the mode 777, which Linux gives every link and macOS
        // would give the one of the umask, which no access reads
        let mode = if link {
            0o777
        } else {
            meta.mode() & 0o7777 & !0o222
        };
        digest.update(name.as_bytes());
        digest.update(b"\0");
        digest.update(if link { b"l" } else { b"f" });
        digest.update(format!("{mode:o}").as_bytes());
        digest.update(b"\0");
        digest.update(format!("{}", content.len()).as_bytes());
        digest.update(b"\0");
        digest.update(&content);
    }
    hex(&digest.finalize())
}

fn relative(store: &Path, path: &Path) -> String {
    path.strip_prefix(store)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

/// Write a scanned tree into `store/snapshots/<name>`, see the module: the files
/// the latest snapshot has are linked to it, the others renamed from the files
/// `files` names with `move_files` (an upload, on the file system of the store),
/// else copied with their times (a working tree).
pub fn assemble(
    store: &Path,
    name: &str,
    scan: &Scan,
    files: &dyn Fn(&str) -> Result<PathBuf, UploadError>,
    move_files: bool,
) -> Result<SourceProvenance, UploadError> {
    let parent = store.join("snapshots").join(name);
    std::fs::create_dir_all(&parent)?;
    let known = known(&parent);
    let tmp = mkdtemp(&parent, ".tmp-")?;
    let built = (|| -> Result<(PathBuf, String, BTreeMap<String, String>), UploadError> {
        let mut manifest = BTreeMap::new();
        for entry in &scan.files {
            let dst = tmp.join(&entry.path);
            if let Some(dir) = dst.parent() {
                std::fs::create_dir_all(dir)?;
            }
            if let Some(link) = &entry.link {
                symlink(link, &dst)?;
            } else if let Some(digest) = place(entry, &dst, &known, files, move_files)? {
                manifest.insert(entry.path.clone(), digest);
            }
        }
        for (rel, mode) in &scan.dirs {
            let dir = tmp.join(rel);
            if std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
                std::fs::set_permissions(
                    &dir,
                    std::fs::Permissions::from_mode((*mode as u32) | DIR_OWNER),
                )?;
            }
        }
        let paths: Vec<&str> = scan.files.iter().map(|e| e.path.as_str()).collect();
        let diff_sha256 = tree_hash(&tmp, &paths);
        let commit: String = scan.commit.chars().take(12).collect();
        let dirname = format!("{commit}-{}", &diff_sha256[..12]);
        let last = parent.join(&dirname);
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        if !last.is_dir()
            && let Err(e) = std::fs::rename(&tmp, &last)
            && !last.is_dir()
        {
            return Err(e.into());
        }
        Ok((last, diff_sha256, manifest))
    })();
    if tmp.exists() {
        remove_tree(&tmp);
    }
    let (last, diff_sha256, manifest) = built?;
    let dirname = last
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    if !manifest_path(&last).exists() {
        let object: serde_json::Map<String, Json> = manifest
            .into_iter()
            .map(|(k, v)| (k, Json::from(v)))
            .collect();
        let data = simrun_core::pyjson::dumps_indent(&Json::Object(object), 0);
        write_atomic(&manifest_path(&last), data.as_bytes(), 0o444)?;
    }
    let mut patch = None;
    if scan.dirty {
        let patch_path = parent.join(format!("{dirname}.patch"));
        if !patch_path.exists() {
            write_atomic(&patch_path, &scan.patch, 0o444)?;
        }
        patch = Some(relative(store, &patch_path));
    }
    let link = parent.join(format!(".tmp-link-{}", token_hex(6)));
    symlink(&dirname, &link)?;
    std::fs::rename(&link, parent.join(LATEST_LINK))?;
    Ok(SourceProvenance {
        name: name.to_owned(),
        branch: scan.branch.clone(),
        commit: scan.commit.clone(),
        dirty: scan.dirty,
        changed_files: scan.changed_files.clone(),
        diff_sha256,
        snapshot: relative(store, &last),
        patch,
        path: None,
        rest: indexmap::IndexMap::new(),
    })
}

/// Remove a tree, making its directories writable first (a snapshot is
/// read-only), as `shutil.rmtree(..., ignore_errors=True)`.
pub fn remove_tree(path: &Path) {
    fn writable(path: &Path) {
        if let Ok(meta) = std::fs::symlink_metadata(path)
            && meta.is_dir()
        {
            let _ = std::fs::set_permissions(
                path,
                std::fs::Permissions::from_mode((meta.mode() & 0o7777) | 0o700),
            );
            if let Ok(entries) = std::fs::read_dir(path) {
                for entry in entries.flatten() {
                    writable(&entry.path());
                }
            }
        }
    }
    if std::fs::remove_dir_all(path).is_ok() {
        return;
    }
    writable(path);
    let _ = std::fs::remove_dir_all(path);
}

/// Write a snapshot from a scan and a tar of the files the store lacks.
///
/// Every member of the tar is a regular file of the scan whose content has the
/// hash of the scan; it is extracted under a name of its own into a temporary
/// directory beside the snapshots of the name, and the snapshot assembled from
/// it and the latest snapshot.
pub fn upload(
    store: &Path,
    name: &str,
    scan: &Scan,
    archive: impl Read,
) -> Result<SourceProvenance, UploadError> {
    let parent = store.join("snapshots").join(name);
    std::fs::create_dir_all(&parent)?;
    let expected: HashMap<&str, &str> = scan
        .files
        .iter()
        .filter_map(|e| e.sha256.as_deref().map(|s| (e.path.as_str(), s)))
        .collect();
    let staging = mkdtemp(&parent, ".tmp-upload-")?;
    let result = (|| -> Result<SourceProvenance, UploadError> {
        let mut received: HashMap<String, PathBuf> = HashMap::new();
        let unreadable =
            |e: &dyn std::fmt::Display| SnapshotError(format!("the archive cannot be read: {e}"));
        let mut tar = tar::Archive::new(archive);
        for member in tar.entries().map_err(|e| unreadable(&e))? {
            let mut member = member.map_err(|e| unreadable(&e))?;
            let member_name = String::from_utf8_lossy(&member.path_bytes()).into_owned();
            let kind = member.header().entry_type();
            // the regular types of python's `tarfile`, a GNU sparse file among them
            if !(kind.is_file() || kind.is_contiguous() || kind.is_gnu_sparse()) {
                return Err(SnapshotError(format!(
                    "member {} is not a regular file",
                    repr_str(&member_name)
                ))
                .into());
            }
            let Some(digest) = expected
                .get(member_name.as_str())
                .filter(|_| !received.contains_key(&member_name))
            else {
                return Err(SnapshotError(format!(
                    "member {} is not a file of the scan or sent twice",
                    repr_str(&member_name)
                ))
                .into());
            };
            let dst = staging.join(received.len().to_string());
            let mut out = File::options().write(true).create_new(true).open(&dst)?;
            let written = copy_hashed(&mut member, &mut out).map_err(|e| unreadable(&e))?;
            if written != *digest {
                return Err(SnapshotError(format!(
                    "the content of {} does not match its hash: {CHANGED_DURING_UPLOAD}?",
                    repr_str(&member_name)
                ))
                .into());
            }
            let mtime = member.header().mtime().unwrap_or_default();
            let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime);
            out.set_times(
                std::fs::FileTimes::new()
                    .set_accessed(time)
                    .set_modified(time),
            )?;
            received.insert(member_name, dst);
        }
        let known = known(&parent);
        let mut lacking: Vec<&str> = expected
            .iter()
            .filter(|(path, digest)| {
                !received.contains_key(**path) && !known.contains_key(**digest)
            })
            .map(|(path, _)| *path)
            .collect();
        if !lacking.is_empty() {
            lacking.sort_unstable();
            lacking.truncate(5);
            return Err(MissingContent(format!(
                "the store lacks the content of {}; ask again which files are missing",
                lacking.join(", ")
            ))
            .into());
        }
        let content = |path: &str| -> Result<PathBuf, UploadError> {
            received.get(path).cloned().ok_or_else(|| {
                MissingContent(format!("the store lacks the content of {}", repr_str(path))).into()
            })
        };
        assemble(store, name, scan, &content, true)
    })();
    remove_tree(&staging);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, sha: Option<&str>, link: Option<&str>) -> FileEntry {
        FileEntry {
            path: path.to_owned(),
            mode: if link.is_some() { 0o777 } else { 0o444 },
            sha256: sha.map(str::to_owned),
            link: link.map(str::to_owned),
        }
    }

    fn sha(data: &[u8]) -> String {
        hex(&Sha256::digest(data))
    }

    #[test]
    fn the_checks_of_a_file_list() {
        let h = "a".repeat(64);
        let check = |files: Vec<FileEntry>| check_files(&files).err().map(|e| e.0);
        assert_eq!(check(vec![entry("a", Some(&h), None)]), None);
        assert_eq!(
            check(vec![entry("a", Some(&h), None), entry("a", Some(&h), None)]).unwrap(),
            "a path is listed twice"
        );
        assert_eq!(
            check(vec![entry("./a", Some(&h), None)]).unwrap(),
            "path './a' is not a plain relative path"
        );
        assert_eq!(
            check(vec![entry("/a", Some(&h), None)]).unwrap(),
            "path '/a' is not a plain relative path"
        );
        assert_eq!(
            check(vec![entry("x/../a", Some(&h), None)]).unwrap(),
            "path 'x/../a' has a component .. or .git"
        );
        assert_eq!(
            check(vec![
                entry("a", Some(&h), None),
                entry("a/b", Some(&h), None)
            ])
            .unwrap(),
            "path 'a/b' is below another entry"
        );
        assert_eq!(
            check(vec![entry("a", None, None)]).unwrap(),
            "'a' is neither a file nor a link"
        );
        assert_eq!(
            check(vec![entry("d/l", None, Some("../../x"))]).unwrap(),
            "link 'd/l' points out of the tree: '../../x'"
        );
        assert_eq!(check(vec![entry("d/l", None, Some("../x"))]), None);
        assert_eq!(
            check(vec![
                entry("d/l", None, Some("../x")),
                entry("x", None, Some("."))
            ]),
            None
        );
        assert_eq!(
            check(vec![
                entry("l", None, Some("m/../..")),
                entry("m", None, Some("."))
            ])
            .unwrap(),
            "link 'l' points out of the tree: 'm/../..'"
        );
        assert_eq!(
            check(vec![entry("a", Some("x"), None)]).unwrap(),
            "'a' has no sha256 hash"
        );
        let mut setuid = entry("a", Some(&h), None);
        setuid.mode = 0o4555;
        assert!(
            check(vec![setuid])
                .unwrap()
                .starts_with("'a' has mode 4555; an upload takes")
        );
        assert!(check_name("model").is_ok());
        assert_eq!(
            check_name(".x").unwrap_err().0,
            "source name '.x' is not letters, digits, '-', '_' and '.'"
        );
    }

    fn tar_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, data) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_mtime(1_700_000_000);
            header.set_cksum();
            builder.append_data(&mut header, name, *data).unwrap();
        }
        builder.into_inner().unwrap()
    }

    #[test]
    fn an_upload_takes_a_sparse_member() {
        // a file with holes, e.g. a data file git checked out sparse, which the
        // archive of the tar crate writes as a GNU sparse member by default
        let dir = tempfile::tempdir().unwrap();
        let holes = dir.path().join("holes.bin");
        let file = std::fs::File::create(&holes).unwrap();
        file.set_len(1 << 20).unwrap();
        std::os::unix::fs::FileExt::write_at(&file, b"end", (1 << 20) - 3).unwrap();
        drop(file);
        let data = std::fs::read(&holes).unwrap();
        let mut builder = tar::Builder::new(Vec::new());
        builder.append_path_with_name(&holes, "holes.bin").unwrap();
        let archive = builder.into_inner().unwrap();
        let store = dir.path().join("store");
        let files = vec![entry("holes.bin", Some(&sha(&data)), None)];
        let made = upload(&store, "m", &scan(files), &archive[..]).unwrap();
        let copied = std::fs::read(store.join(&made.snapshot).join("holes.bin")).unwrap();
        assert_eq!(copied, data);
    }

    fn scan(files: Vec<FileEntry>) -> Scan {
        Scan {
            branch: Some("main".into()),
            commit: "0123456789abcdef0123456789abcdef01234567".into(),
            dirty: true,
            changed_files: vec!["M a.txt".into()],
            patch: b"diff".to_vec(),
            files,
            dirs: vec![("d".into(), 0o755)],
        }
    }

    #[test]
    fn an_upload_links_what_the_latest_snapshot_has() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path();
        let a = sha(b"alpha");
        let b = sha(b"beta");
        let files = vec![
            entry("a.txt", Some(&a), None),
            entry("d/b.txt", Some(&b), None),
            entry("l", None, Some("a.txt")),
        ];
        assert_eq!(missing(store, "m", &files), ["a.txt", "d/b.txt"]);
        let first = upload(
            store,
            "m",
            &scan(files.clone()),
            &tar_of(&[("a.txt", b"alpha"), ("d/b.txt", b"beta")])[..],
        )
        .unwrap();
        assert!(first.snapshot.starts_with("snapshots/m/0123456789ab-"));
        assert_eq!(
            first.patch.as_deref(),
            Some(format!("{}.patch", first.snapshot).as_str())
        );
        let root = store.join(&first.snapshot);
        assert_eq!(std::fs::read(root.join("d/b.txt")).unwrap(), b"beta");
        assert_eq!(
            std::fs::read_link(root.join("l")).unwrap(),
            Path::new("a.txt")
        );
        assert_eq!(
            std::fs::metadata(root.join("a.txt")).unwrap().mode() & 0o777,
            0o444
        );
        let manifest = std::fs::read_to_string(manifest_path(&root)).unwrap();
        assert_eq!(
            manifest,
            format!("{{\n\"a.txt\": \"{a}\",\n\"d/b.txt\": \"{b}\"\n}}")
        );
        assert_eq!(missing(store, "m", &files), Vec::<String>::new());
        // a second snapshot with a changed file links the other one
        let c = sha(b"gamma");
        let changed = vec![
            entry("a.txt", Some(&a), None),
            entry("d/b.txt", Some(&c), None),
        ];
        let second = upload(
            store,
            "m",
            &scan(changed),
            &tar_of(&[("d/b.txt", b"gamma")])[..],
        )
        .unwrap();
        let other = store.join(&second.snapshot);
        assert_eq!(
            std::fs::metadata(other.join("a.txt")).unwrap().ino(),
            std::fs::metadata(root.join("a.txt")).unwrap().ino()
        );
        assert_eq!(
            std::fs::read_link(store.join("snapshots/m/latest")).unwrap(),
            Path::new(other.file_name().unwrap())
        );
        // a refusal
        let refused = upload(
            store,
            "m",
            &scan(vec![entry("x", Some(&sha(b"x")), None)]),
            &tar_of(&[])[..],
        )
        .unwrap_err();
        assert!(matches!(refused, UploadError::Missing(_)), "{refused}");
        let wrong = upload(
            store,
            "m",
            &scan(vec![entry("x", Some(&a), None)]),
            &tar_of(&[("x", b"no")])[..],
        )
        .unwrap_err();
        assert!(
            wrong
                .to_string()
                .ends_with("does not match its hash: it changed during the upload?"),
            "{wrong}"
        );
        let leftovers: Vec<_> = std::fs::read_dir(store.join("snapshots/m"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn a_scan_of_json() {
        let text = br#"{"branch": null, "commit": "0123456789abcdef0123456789abcdef01234567", "dirty": false, "changed_files": [], "patch": "ZGlmZg==", "files": [{"path": "a", "mode": 292, "sha256": null, "link": "b"}]}"#;
        let scan = parse_scan(text).unwrap();
        assert_eq!(scan.patch, b"diff");
        assert_eq!(scan.dirs, []);
        let error = parse_file_list(br#"[{"path": "a"}]"#).unwrap_err().0;
        assert!(
            error.starts_with(
                "3 validation errors for list[FileEntry]\n0.mode\n  Field required [type=missing]"
            ),
            "{error}"
        );
    }
}
