//! The tests of the index, `tests/service/test_index.py` and `tests/test_store.py`.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Service, Submit};
use indexmap::IndexMap;
use simrun_core::store::{RunRecord, RunState, SourceProvenance, TaskState};
use simrun_core::time::Timestamp;
use simrun_core::workflow::{Priority, Workflow};
use simrun_service::index::{IndexedRunStore, RunFilter, RunIndex};
use simrun_service::store::RunStore;
use simrun_service::testing::FakeBackend;

fn record(run_id: &str) -> RunRecord {
    let workflow = Workflow::from_json(&serde_json::json!({
        "name": "demo",
        "tasks": [{"id": "squares", "type": "demo.squares", "settings": {"n": 4}}],
    }))
    .unwrap();
    RunRecord {
        id: run_id.into(),
        submitted_by: "mk".into(),
        owner: "mk".into(),
        agent: None,
        priority: Priority::Owner,
        group: Some("g1".into()),
        workflow,
        sources: vec![SourceProvenance {
            name: "model".into(),
            branch: Some("develop".into()),
            commit: "0".repeat(40),
            dirty: false,
            changed_files: Vec::new(),
            diff_sha256: "00".into(),
            snapshot: format!("snapshots/model/{run_id}"),
            patch: None,
            path: None,
            rest: IndexMap::new(),
        }],
        image: Some("localhost:5000/base:1".into()),
        reserve: None,
        state: RunState::Queued,
        tasks: IndexMap::from([("squares".into(), TaskState::Waiting)]),
        plans: IndexMap::new(),
        backend_name: Some(format!("simrun-{run_id}")),
        created: Timestamp::parse("2026-11-06T00:00:00Z").unwrap(),
        finished: None,
        message: None,
        built: None,
        oom_kills: IndexMap::new(),
        merge_pending: IndexMap::new(),
        pending_release: None,
        pending_cancel: false,
        pending_logs: false,
        local_commands: None,
        backend: Some("argo".into()),
        rest: IndexMap::new(),
    }
}

fn with(run_id: &str, change: impl FnOnce(&mut RunRecord)) -> RunRecord {
    let mut record = record(run_id);
    change(&mut record);
    record
}

fn ids(index: &RunIndex, filter: &RunFilter) -> Vec<String> {
    index
        .runs(filter)
        .unwrap()
        .into_iter()
        .map(|r| r.summary.id)
        .collect()
}

#[test]
fn write_updates_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let store =
        IndexedRunStore::new(dir.path().join("store"), dir.path().join("db.sqlite")).unwrap();
    let index = store.index();
    store.write(&record("a")).unwrap();
    store
        .write(&with("b", |r| {
            r.owner = "alice".into();
            r.agent = Some("alice-bot".into());
            r.group = Some("g2".into());
        }))
        .unwrap();
    store
        .write(&with("c", |r| r.state = RunState::Succeeded))
        .unwrap();
    store
        .write(&with("d", |r| {
            r.state = RunState::Failed;
            r.pending_release = Some("srv-02".into());
        }))
        .unwrap();
    store
        .write(&with("e", |r| {
            r.state = RunState::Cancelled;
            r.pending_cancel = true;
        }))
        .unwrap();
    // the runs the controller follows: not ended, or with a release or a
    // cancellation pending
    assert_eq!(index.live_ids().unwrap(), ["a", "b", "d", "e"]);
    assert_eq!(ids(index, &RunFilter::default()), ["a", "b", "c", "d", "e"]);
    let alice = RunFilter {
        owner: Some("alice".into()),
        ..RunFilter::default()
    };
    assert_eq!(ids(index, &alice), ["b"]);
    let bot = RunFilter {
        agent: Some("alice-bot".into()),
        ..RunFilter::default()
    };
    assert_eq!(ids(index, &bot), ["b"]);
    let g1 = RunFilter {
        group: Some("g1".into()),
        state: Some(RunState::Succeeded),
        ..RunFilter::default()
    };
    assert_eq!(ids(index, &g1), ["c"]);
    let b = index.runs(&alice).unwrap().remove(0);
    assert_eq!(b.summary.agent.as_deref(), Some("alice-bot"));
    assert_eq!(b.workflow, "demo");
    assert_eq!(b.snapshots, ["snapshots/model/b"]);
    assert!(!b.pending);
    let d = index
        .runs(&RunFilter::default())
        .unwrap()
        .into_iter()
        .find(|r| r.summary.id == "d")
        .unwrap();
    assert!(d.pending);
    store.forget("a").unwrap();
    assert_eq!(index.live_ids().unwrap(), ["b", "d", "e"]);
}

#[test]
fn rebuilt_from_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let plain = RunStore::new(dir.path().join("store"));
    plain.write(&record("a")).unwrap();
    plain
        .write(&with("b", |r| r.state = RunState::Succeeded))
        .unwrap();
    std::fs::create_dir_all(dir.path().join("store/runs/broken")).unwrap();
    std::fs::write(dir.path().join("store/runs/broken/run.json"), "{").unwrap();
    std::fs::create_dir_all(dir.path().join("store/runs/.trash")).unwrap();
    let index = RunIndex::open(dir.path().join("db.sqlite")).unwrap();
    index.put(&record("gone")).unwrap();
    let store = IndexedRunStore::with_index(dir.path().join("store"), index);
    store.rebuild().unwrap();
    assert_eq!(ids(store.index(), &RunFilter::default()), ["a", "b"]);
    assert_eq!(store.index().live_ids().unwrap(), ["a"]);
    // the record which cannot be read is tried again
    std::fs::write(
        dir.path().join("store/runs/broken/run.json"),
        with("broken", |_| {}).to_json(),
    )
    .unwrap();
    assert_eq!(store.reindex(), [] as [std::string::String; 0]);
    assert_eq!(store.index().live_ids().unwrap(), ["a", "broken"]);
}

#[test]
fn the_record_is_written_before_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let index = RunIndex::open(dir.path().join("db.sqlite")).unwrap();
    std::fs::write(dir.path().join("file"), "").unwrap();
    // the root of the store is a file: the record cannot be written
    let store = IndexedRunStore::with_index(dir.path().join("file"), index);
    assert!(store.write(&record("x")).is_err());
    assert_eq!(
        store.index().runs(&RunFilter::default()).unwrap(),
        [] as [simrun_service::index::IndexedRun; 0]
    );
}

#[test]
fn an_index_of_an_earlier_version_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let con = rusqlite::Connection::open(&db).unwrap();
    con.execute("CREATE TABLE runs (id TEXT PRIMARY KEY, state TEXT)", [])
        .unwrap();
    con.execute("INSERT INTO runs VALUES ('old', 'queued')", [])
        .unwrap();
    drop(con);
    let index = RunIndex::open(&db).unwrap();
    assert_eq!(index.live_ids().unwrap(), [] as [std::string::String; 0]);
    index.put(&record("a")).unwrap();
    assert_eq!(index.live_ids().unwrap(), ["a"]);
}

#[test]
fn reconcile_reads_only_the_live_runs() {
    let dir = tempfile::tempdir().unwrap();
    let service = Service::new(dir.path());
    let ended = service.submit_default().id;
    let live = service.submit_default().id;
    service.backend.finish(&service.name(&ended));
    service.reconcile();
    assert_eq!(service.state(&ended), RunState::Succeeded);
    // the record of the ended run says queued behind the back of the index: the
    // controller would make it succeeded if it read it
    let mut changed = service.read(&ended);
    changed.state = RunState::Queued;
    service.store.plain().write(&changed).unwrap();
    service.reconcile();
    assert_eq!(service.state(&ended), RunState::Queued);
    assert_eq!(service.state(&live), RunState::Queued);
}

#[test]
fn list_filters_in_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let service = Service::new(dir.path());
    let a = service
        .submit(Submit {
            group: Some("g1".into()),
            ..Submit::default()
        })
        .id;
    let b = service
        .submit(Submit {
            token: "t-alice-bot",
            group: Some("g2".into()),
            ..Submit::default()
        })
        .id;
    // the records are gone, the list comes from the index
    for run_id in [&a, &b] {
        std::fs::remove_file(service.run_dir(run_id).join("run.json")).unwrap();
    }
    let alice = RunFilter {
        owner: Some("alice".into()),
        ..RunFilter::default()
    };
    let listed = service.store.index().runs(&alice).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].summary.id, b);
    assert_eq!(listed[0].summary.agent.as_deref(), Some("alice-bot"));
    assert_eq!(listed[0].summary.priority, Priority::Agent);
    assert_eq!(listed[0].summary.state, RunState::Queued);
    let mut all = vec![a, b];
    all.sort();
    assert_eq!(ids(service.store.index(), &RunFilter::default()), all);
}

#[test]
fn index_is_rebuilt_at_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(FakeBackend::default());
    let (run_id, db) = {
        let service = Service::with_backend(dir.path(), Arc::clone(&backend));
        let run_id = service
            .submit(Submit {
                group: Some("g1".into()),
                ..Submit::default()
            })
            .id;
        (run_id, service.db.clone())
    };
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(db.with_file_name(format!("resources.sqlite{suffix}")));
    }
    // the same backend: the workflow of the run still exists for the controller
    let restarted = Service::with_backend(dir.path(), backend);
    let g1 = RunFilter {
        group: Some("g1".into()),
        ..RunFilter::default()
    };
    assert_eq!(
        ids(restarted.store.index(), &g1),
        std::slice::from_ref(&run_id)
    );
    assert_eq!(restarted.store.index().live_ids().unwrap(), [run_id]);
}

#[test]
fn a_failed_index_write_is_retried() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let db = dir.path().join("db").join("resources.sqlite");
    let service = Service::new(dir.path());
    // the index of the store waits a short time for a lock of the file
    let index = RunIndex::with_timeout(&db, Duration::from_millis(50)).unwrap();
    let store = IndexedRunStore::with_index(&root, index);
    let locker = rusqlite::Connection::open(&db).unwrap();
    locker.execute_batch("BEGIN EXCLUSIVE").unwrap();
    // the record is written, the caller goes on
    let run_id = "20261129-120000-abcdef";
    store.write(&record(run_id)).unwrap();
    assert_eq!(store.read(run_id).unwrap().state, RunState::Queued);
    assert_eq!(store.reindex(), [run_id]); // still locked: followed besides the index
    locker.execute_batch("COMMIT").unwrap();
    assert!(
        store
            .index()
            .runs(&RunFilter::default())
            .unwrap()
            .iter()
            .all(|r| r.summary.id != run_id)
    );
    // the next poll indexes the run from its record
    assert_eq!(store.reindex(), [] as [std::string::String; 0]);
    let found = store.index().runs(&RunFilter::default()).unwrap();
    assert!(found.iter().any(|r| r.summary.id == run_id));
    drop(service);
}

#[test]
fn the_controller_follows_a_run_whose_index_row_cannot_be_written() {
    let dir = tempfile::tempdir().unwrap();
    let service = Service::new(dir.path());
    let run_id = service.submit_default().id;
    let name = service.name(&run_id);
    service.store.index().remove(&run_id).unwrap();
    service.store.mark_unindexed(&run_id);
    service.backend.start(&name);
    service
        .backend
        .set_node(&name, "squares-merge", "Succeeded");
    service.reconcile();
    assert_eq!(service.state(&run_id), RunState::Succeeded);
    let (run,) = {
        let runs = service.store.index().runs(&RunFilter::default()).unwrap();
        assert_eq!(runs.len(), 1);
        (runs[0].clone(),)
    };
    assert_eq!(
        (run.summary.id, run.summary.state),
        (run_id, RunState::Succeeded)
    );
}

#[test]
fn a_record_which_cannot_be_read_at_the_start_is_followed() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(FakeBackend::default());
    let (run_id, path) = {
        let service = Service::with_backend(dir.path(), Arc::clone(&backend));
        let run_id = service.submit_default().id;
        (run_id.clone(), service.run_dir(&run_id).join("run.json"))
    };
    let good = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, "{").unwrap();
    let restarted = Service::with_backend(dir.path(), backend);
    restarted.reconcile();
    restarted.reconcile();
    assert_eq!(
        restarted.store.index().runs(&RunFilter::default()).unwrap(),
        [] as [simrun_service::index::IndexedRun; 0]
    );
    std::fs::write(&path, good).unwrap();
    restarted.reconcile();
    assert_eq!(restarted.store.index().live_ids().unwrap(), [run_id]);
}

#[test]
fn reindex_does_not_rewrite_the_record() {
    let dir = tempfile::tempdir().unwrap();
    let store =
        IndexedRunStore::new(dir.path().join("store"), dir.path().join("index.db")).unwrap();
    store.plain().write(&record("r1")).unwrap();
    store.mark_unindexed("r1");
    let path = store.run_dir("r1").join("run.json");
    let before = std::fs::metadata(&path).unwrap().modified().unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(store.reindex(), [] as [std::string::String; 0]);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        before
    );
    assert_eq!(store.index().live_ids().unwrap(), ["r1"]);
}

#[test]
fn any_unended() {
    let dir = tempfile::tempdir().unwrap();
    let index = RunIndex::open(dir.path().join("index.sqlite")).unwrap();
    assert!(!index.any_unended().unwrap());
    index
        .put(&with("a", |r| r.state = RunState::Succeeded))
        .unwrap();
    index
        .put(&with("b", |r| r.state = RunState::Cancelled))
        .unwrap();
    assert!(!index.any_unended().unwrap());
    index
        .put(&with("c", |r| r.state = RunState::Queued))
        .unwrap();
    assert!(index.any_unended().unwrap());
}

#[test]
fn record_round_trip_and_unknown_runs() {
    // tests/test_store.py
    let dir = tempfile::tempdir().unwrap();
    let store = RunStore::new(dir.path());
    let run_id = store.new_run_id();
    let parts: Vec<&str> = run_id.split('-').collect();
    assert_eq!((parts.len(), parts[2].len()), (3, 6));
    let mut written = record(&run_id);
    written
        .plans
        .insert("t".into(), serde_json::json!({"k": 1}));
    store.write(&written).unwrap();
    assert_eq!(store.read(&run_id).unwrap(), written);
    let all: Vec<RunRecord> = store.iter_records().map(Result::unwrap).collect();
    assert_eq!(all, [written]);
    let leftovers = std::fs::read_dir(store.run_dir(&run_id))
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".tmp")
        })
        .count();
    assert_eq!(leftovers, 0);
    assert!(store.read("nope").unwrap_err().is_not_found());
    assert_eq!(
        store.task_dir("r1", "t"),
        dir.path().join("runs").join("r1").join("tasks").join("t")
    );
}

#[test]
fn the_summary_of_the_index_names_the_backend_and_reads_a_row_without_one() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite");
    let index = RunIndex::open(&db).unwrap();
    index
        .put(&with("a", |r| r.backend = Some("browser".into())))
        .unwrap();
    index.put(&with("b", |r| r.backend = None)).unwrap();
    let backend = |index: &RunIndex, id: &str| {
        index
            .runs(&RunFilter::default())
            .unwrap()
            .into_iter()
            .find(|r| r.summary.id == id)
            .unwrap()
            .summary
            .backend
    };
    assert_eq!(backend(&index, "a").as_deref(), Some("browser"));
    assert_eq!(backend(&index, "b"), None);
    // a row of simrun 0.6.1 and before: its summary has no backend
    let con = rusqlite::Connection::open(&db).unwrap();
    let summary: String = con
        .query_row("SELECT summary FROM runs WHERE id = 'a'", [], |row| {
            row.get(0)
        })
        .unwrap();
    let old = summary.replace(",\"backend\":\"browser\"", "");
    assert_ne!(old, summary);
    con.execute("UPDATE runs SET summary = ?1 WHERE id = 'a'", [&old])
        .unwrap();
    drop(con);
    assert_eq!(backend(&index, "a"), None);
}
