//! A run computed elsewhere, e.g. in the browser, taken into the store
//! (`POST /runs/import`), `simrun.service.run_import` of the python service.
//!
//! The archive is an uncompressed tar with the layout of a run in the store:
//! `run.json` at its top and the directories of the tasks below `tasks/<task>/`,
//! ended by a zero block. Its members are regular files and directories with
//! relative paths, no links; `run.json` is the record of a run which ended, and
//! every other member is below the directory of a task of its workflow. A pid
//! file of a process (`tasks/<task>/logs/<name>.pid`) is refused: the local
//! backend kills the processes the pid files of the store name when it starts.
//!
//! The body is spooled into a new directory below `runs/` (`.import-<random>`,
//! hidden, so no run), checked, its members written into it with the record,
//! whose identity is the caller's as a submission sets it, and the directory of
//! the run renamed into `runs/<id>` under the lock of the records, then indexed:
//! a run appears complete or not at all. The record keeps the backend which ran
//! the run (`backend`); an archive of the web app of simrun 0.6.1 and before
//! names none and is a run of the browser.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use futures_util::StreamExt;
use indexmap::IndexMap;
use serde_json::Value as Json;
use simrun_core::pyfmt::repr_str;
use simrun_core::store::{BROWSER_BACKEND, RECORD_FILE, RunRecord};

use super::{ApiError, Service, blocking, body, json_response};
use crate::auth::{Identity, IdentityKind, priority_of};
use crate::engine::run_dir;

/// The refusal of a body which is not a tar.
pub const NOT_A_TAR: &str = "the body is not a tar archive";
/// The media type of the body.
pub const TAR_MEDIA_TYPE: &str = "application/x-tar";
/// The prefix of the directory of an import below `runs/`.
pub const IMPORT_PREFIX: &str = ".import-";
const TASKS_DIR: &str = "tasks";
const BLOCK: u64 = 512;

/// A member of the archive.
#[derive(Debug, Clone)]
pub struct Member {
    /// Its name as the archive has it, a directory without its trailing slashes.
    name: String,
    /// The parts of its path, without `.`.
    parts: Vec<String>,
    /// A directory, else a regular file.
    dir: bool,
    /// The position of its content in the archive.
    position: u64,
    /// The bytes of its content.
    size: u64,
}

fn refused(detail: impl Into<String>) -> ApiError {
    ApiError::new(422, detail)
}

fn not_a_tar(_: impl std::fmt::Display) -> ApiError {
    refused(NOT_A_TAR)
}

/// A header of the archive: its name, its type flag, the position and the size
/// of its content.
struct Raw {
    name: String,
    flag: u8,
    position: u64,
    size: u64,
}

/// The headers of the archive, the extended headers applied as `tarfile` applies
/// them (a global PAX header is none of its members).
fn headers(path: &Path) -> Result<Vec<Raw>, ApiError> {
    let file = File::open(path).map_err(|e| ApiError::internal(&e))?;
    let mut archive = tar::Archive::new(file);
    let mut found = Vec::new();
    for entry in archive.entries_with_seek().map_err(not_a_tar)? {
        let entry = entry.map_err(not_a_tar)?;
        let flag = entry.header().as_bytes()[156];
        if entry.header().entry_type().is_pax_global_extensions() {
            continue;
        }
        found.push(Raw {
            name: String::from_utf8_lossy(&entry.path_bytes()).into_owned(),
            flag,
            position: entry.raw_file_position(),
            size: entry.size(),
        });
    }
    Ok(found)
}

/// Check that a zero block follows the last member, the end of the archive: a
/// cut archive is no archive.
fn check_end(path: &Path, raws: &[Raw]) -> Result<(), ApiError> {
    let end = raws.last().map_or(0, |last| {
        let size = if matches!(last.flag, b'0' | 0) && !last.name.ends_with('/') {
            last.size
        } else {
            0
        };
        last.position + size.div_ceil(BLOCK) * BLOCK
    });
    let mut file = File::open(path).map_err(|e| ApiError::internal(&e))?;
    file.seek(SeekFrom::Start(end))
        .map_err(|e| ApiError::internal(&e))?;
    let mut block = Vec::with_capacity(512);
    file.take(BLOCK)
        .read_to_end(&mut block)
        .map_err(|e| ApiError::internal(&e))?;
    if block.len() as u64 != BLOCK || block.iter().any(|b| *b != 0) {
        return Err(refused(NOT_A_TAR));
    }
    Ok(())
}

/// A member checked for its type and its path; None for the top directory.
fn member(raw: &Raw) -> Result<Option<Member>, ApiError> {
    // a regular file of the old format whose name ends with a slash is a
    // directory, as `tarfile` reads it
    let dir = match raw.flag {
        b'5' => true,
        0 if raw.name.ends_with('/') => true,
        b'0' | 0 => false,
        _ => {
            return Err(refused(format!(
                "member {} is not a regular file or a directory",
                repr_str(&raw.name)
            )));
        }
    };
    let name = if dir {
        raw.name.trim_end_matches('/').to_owned()
    } else {
        raw.name.clone()
    };
    let parts: Vec<String> = name
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .map(str::to_owned)
        .collect();
    let not_relative = || refused(format!("member {} is not a relative path", repr_str(&name)));
    if name.starts_with('/') || parts.iter().any(|p| p == "..") {
        return Err(not_relative());
    }
    if parts.is_empty() {
        return if dir { Ok(None) } else { Err(not_relative()) };
    }
    Ok(Some(Member {
        name,
        parts,
        dir,
        position: raw.position,
        size: if dir { 0 } else { raw.size },
    }))
}

/// The members of an archive, checked; a path is one file or one directory.
fn members(path: &Path) -> Result<Vec<Member>, ApiError> {
    let raws = headers(path)?;
    check_end(path, &raws)?;
    let mut kinds: IndexMap<Vec<String>, bool> = IndexMap::new();
    let mut found = Vec::new();
    for raw in &raws {
        let Some(member) = member(raw)? else {
            continue;
        };
        let clash = || {
            refused(format!(
                "member {} clashes with another member",
                repr_str(&member.name)
            ))
        };
        for depth in 1..member.parts.len() {
            if !*kinds.entry(member.parts[..depth].to_vec()).or_insert(true) {
                return Err(clash());
            }
        }
        if let Some(seen) = kinds.get(&member.parts)
            && (!*seen || !member.dir)
        {
            return Err(clash());
        }
        kinds.insert(member.parts.clone(), member.dir);
        found.push(member);
    }
    Ok(found)
}

/// Whether a text is a run id, `YYYYMMDD-HHMMSS-<6 hex>`.
fn is_run_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 22
        && bytes.iter().enumerate().all(|(i, b)| match i {
            8 | 15 => *b == b'-',
            0..8 | 9..15 => b.is_ascii_digit(),
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(b),
        })
}

/// The errors of a validation as `_errors` of the python service writes them:
/// `<loc>: <msg>`, the location without `body`, joined by `; `.
fn joined(error: &ApiError) -> String {
    let Json::Array(errors) = &error.detail else {
        return error.detail.as_str().unwrap_or_default().to_owned();
    };
    let texts: Vec<String> = errors
        .iter()
        .map(|e| {
            let loc: Vec<String> = e["loc"]
                .as_array()
                .map(|l| {
                    l.iter()
                        .skip(1)
                        .map(|p| p.as_str().map_or_else(|| p.to_string(), str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let msg = e["msg"].as_str().unwrap_or_default();
            if loc.is_empty() {
                msg.to_owned()
            } else {
                format!("{}: {msg}", loc.join("."))
            }
        })
        .collect();
    texts.join("; ")
}

/// The record of `run.json`, a run which ended.
fn record(text: &[u8]) -> Result<RunRecord, ApiError> {
    let value: Json =
        serde_json::from_slice(text).map_err(|_| refused(format!("{RECORD_FILE} is not JSON")))?;
    let mut record: RunRecord = body::model("RunRecord", Some(&value)).map_err(|e| {
        refused(format!(
            "{RECORD_FILE} is not a valid run record: {}",
            joined(&e)
        ))
    })?;
    // pydantic ignores the fields the record does not have
    record.rest = IndexMap::new();
    if !is_run_id(&record.id) {
        return Err(refused(format!(
            "run id {} is not of the form YYYYMMDD-HHMMSS-<6 hex>",
            repr_str(&record.id)
        )));
    }
    if !record.state.ended() {
        return Err(refused(format!(
            "run {} has not ended: it is {}",
            record.id,
            record.state.as_str()
        )));
    }
    if !record
        .tasks
        .keys()
        .eq(record.workflow.tasks.iter().map(|t| &t.id))
    {
        return Err(refused(format!(
            "the tasks of run {} are not the tasks of its workflow",
            record.id
        )));
    }
    Ok(record)
}

/// Check that every member is `run.json` or in the directory of a task, and no
/// pid file of a process.
#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "the pid files the local backends kill are `*.pid`, case-sensitive"
)]
fn check_places(members: &[Member], record: &RunRecord) -> Result<(), ApiError> {
    for member in members {
        let parts = &member.parts;
        let placed = (parts.len() == 1 && parts[0] == RECORD_FILE && !member.dir)
            || (parts.len() == 1 && parts[0] == TASKS_DIR && member.dir)
            || (parts.len() >= 2
                && parts[0] == TASKS_DIR
                && record.tasks.contains_key(&parts[1])
                && (parts.len() > 2 || member.dir));
        if !placed {
            return Err(refused(format!(
                "member {} is neither {RECORD_FILE} nor in the directory of a task of the run",
                repr_str(&member.name)
            )));
        }
        if parts.len() == 4 && parts[2] == "logs" && parts[3].ends_with(".pid") {
            return Err(refused(format!(
                "member {} is a pid file of a process",
                repr_str(&member.name)
            )));
        }
    }
    Ok(())
}

/// The content of a member.
fn content(archive: &Path, member: &Member) -> std::io::Result<std::io::Take<File>> {
    let mut file = File::open(archive)?;
    file.seek(SeekFrom::Start(member.position))?;
    Ok(file.take(member.size))
}

/// The record and the members of an archive of a run, checked.
///
/// # Errors
///
/// A 422 for an archive which is not a run which ended, see the module.
pub fn read_archive(archive: &Path) -> Result<(RunRecord, Vec<Member>), ApiError> {
    let members = members(archive)?;
    let found = members
        .iter()
        .find(|m| m.parts.len() == 1 && m.parts[0] == RECORD_FILE && !m.dir)
        .ok_or_else(|| refused(format!("the archive has no {RECORD_FILE}")))?;
    let mut text = Vec::new();
    content(archive, found)
        .and_then(|mut c| c.read_to_end(&mut text))
        .map_err(|e| ApiError::internal(&e))?;
    let record = record(&text)?;
    check_places(&members, &record)?;
    Ok((record, members))
}

/// Write the members of a checked archive into a new directory; the modes and
/// times of the members are not kept.
///
/// # Errors
///
/// The directory exists, or the file system failed (a 500).
pub fn extract(archive: &Path, members: &[Member], target: &Path) -> Result<(), ApiError> {
    let failed = |e: std::io::Error| ApiError::internal(&e);
    std::fs::create_dir(target).map_err(failed)?;
    for member in members {
        let path = member
            .parts
            .iter()
            .fold(target.to_path_buf(), |p, part| p.join(part));
        if member.dir {
            std::fs::create_dir_all(&path).map_err(failed)?;
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(failed)?;
        }
        let mut sink = File::create_new(&path).map_err(failed)?;
        let mut source = content(archive, member).map_err(failed)?;
        std::io::copy(&mut source, &mut sink).map_err(failed)?;
    }
    Ok(())
}

impl Service {
    /// Take a run computed elsewhere into the store: the archive checked, its
    /// members written into `work/run` with the record, whose identity is the
    /// caller's as a submission sets it and which nothing follows (no workflow,
    /// nothing pending), the directory renamed to the one of the run under the
    /// lock of the records and the run indexed after its record.
    ///
    /// # Errors
    ///
    /// A 422 for an archive which is not a run which ended, a 409 for a run the
    /// store has.
    pub fn import_run(
        &self,
        archive: &Path,
        work: &Path,
        identity: &Identity,
    ) -> Result<RunRecord, ApiError> {
        let (mut record, members) = read_archive(archive)?;
        let exists = || ApiError::new(409, format!("run {} exists", record.id));
        let target_dir = run_dir(self.engine.store(), &record.id);
        if target_dir.exists() {
            return Err(exists());
        }
        let target = work.join("run");
        extract(archive, &members, &target)?;
        record.submitted_by.clone_from(&identity.name);
        record.owner.clone_from(&identity.owner);
        record.agent = (identity.kind == IdentityKind::Agent).then(|| identity.name.clone());
        record.priority = priority_of(identity, &self.settings.owner);
        record.backend_name = None;
        // the web app is the one which uploads runs; its archives before 0.6.2 name no backend
        record
            .backend
            .get_or_insert_with(|| BROWSER_BACKEND.to_owned());
        record.merge_pending = IndexMap::new();
        record.pending_release = None;
        record.pending_cancel = false;
        record.pending_logs = false;
        std::fs::write(target.join(RECORD_FILE), record.to_json())
            .map_err(|e| ApiError::internal(&e))?;
        let mut moved: Result<(), ApiError> = Ok(());
        self.engine.with_lock(&mut || {
            moved = if target_dir.exists() {
                Err(exists())
            } else {
                std::fs::rename(&target, &target_dir)
                    .and_then(|()| self.engine.write_record(&record))
                    .map_err(|e| ApiError::internal(&e))
            };
        });
        moved?;
        crate::service_log::info(&format!(
            "run {} imported from {}",
            record.id, identity.name
        ));
        Ok(record)
    }
}

/// `POST /runs/import`: a run of an uncompressed tar (`application/x-tar`); 413
/// above `max_upload_bytes`, 422 for a body which is not the archive of a run
/// which ended, 409 for a run the store has, else 201 with its summary.
pub(super) async fn import_run(
    State(s): State<std::sync::Arc<Service>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let caller = s.caller(&headers)?;
    let limit = s.settings.max_upload_bytes;
    let too_large = || ApiError::new(413, format!("the body is larger than {limit} bytes"));
    if headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|n| n > limit)
    {
        return Err(too_large());
    }
    let media_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if media_type != TAR_MEDIA_TYPE {
        return Err(refused(format!("the body is not {TAR_MEDIA_TYPE}")));
    }
    let runs = s.engine.store().join("runs");
    std::fs::create_dir_all(&runs).map_err(|e| ApiError::internal(&e))?;
    let work = tempfile::Builder::new()
        .prefix(IMPORT_PREFIX)
        .tempdir_in(&runs)
        .map_err(|e| ApiError::internal(&e))?;
    let archive = work.path().join("archive.tar");
    let mut file = File::create_new(&archive).map_err(|e| ApiError::internal(&e))?;
    let mut size: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| ApiError::internal(&e))?;
        size += chunk.len() as u64;
        if size > limit {
            return Err(too_large());
        }
        file.write_all(&chunk).map_err(|e| ApiError::internal(&e))?;
    }
    drop(file);
    blocking(move || {
        let record = s.import_run(&archive, work.path(), &caller)?;
        drop(work);
        Ok(json_response(StatusCode::CREATED, &record.summary()))
    })
    .await
}
