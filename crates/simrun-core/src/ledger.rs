//! The unit ledger of a split task as a state machine over a store: units are
//! `pending`, `claimed` by a worker or `done`, and every transition is one
//! atomic rename of the store, as `simrun.ledger.Ledger` does on a directory.
//!
//! A store names a unit `<i>` in `pending` and `done` and `<i>@<worker>` in
//! `claimed`. Workers touch heartbeats, so that the claims of a worker which
//! died without releasing them are found by the age of its heartbeat
//! ([`Ledger::release_stale`]). The store of a directory (one `rename` per
//! transition, NFS >= 4.1) is `simrun-exec`'s; [`MemoryStore`] is the store of
//! the tests and of a browser.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Mutex;

use crate::pyfmt::repr_str;

/// The state of a unit, the directory of the store it is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    /// Not claimed.
    Pending,
    /// Claimed by a worker, `<i>@<worker>`.
    Claimed,
    /// Done.
    Done,
}

impl State {
    /// The name of the directory.
    pub fn dir(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Claimed => "claimed",
            Self::Done => "done",
        }
    }
}

/// The store of a ledger: names in three states, an atomic rename between
/// them and the heartbeats of the workers.
pub trait LedgerStore {
    /// The error of the store, e.g. `std::io::Error`.
    type Error: fmt::Debug + fmt::Display;

    /// The names in a state.
    fn names(&self, state: State) -> Result<Vec<String>, Self::Error>;

    /// Rename `from` to `to` atomically; `Ok(false)` when `from` does not
    /// exist (another worker took it, or a resent rename of NFS happened).
    fn rename(&self, from: (State, &str), to: (State, &str)) -> Result<bool, Self::Error>;

    /// Whether a name exists in a state.
    fn exists(&self, state: State, name: &str) -> Result<bool, Self::Error>;

    /// Touch the heartbeat of a worker, now; an error when its time was not
    /// set.
    fn heartbeat(&self, worker: &str) -> Result<(), Self::Error>;

    /// The time of the last heartbeat of a worker in seconds, `None` without
    /// one.
    fn beat(&self, worker: &str) -> Result<Option<f64>, Self::Error>;
}

/// An error of a transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerError<E> {
    /// A worker id which is empty or has `@` or `/`.
    InvalidWorker(String),
    /// A unit which is not claimed by the worker.
    NotClaimed {
        /// The unit.
        index: u64,
        /// The worker.
        worker: String,
    },
    /// A name of the store which is no unit.
    Malformed(String),
    /// The store failed.
    Store(E),
}

impl<E: fmt::Display> fmt::Display for LedgerError<E> {
    /// The messages of the `ValueError`s of `simrun.ledger`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidWorker(worker) => write!(f, "invalid worker id {}", repr_str(worker)),
            Self::NotClaimed { index, worker } => {
                write!(f, "unit {index} is not claimed by {worker}")
            }
            Self::Malformed(name) => write!(f, "no unit: {}", repr_str(name)),
            Self::Store(error) => write!(f, "{error}"),
        }
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for LedgerError<E> {}

/// The number of units per state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    /// Pending units.
    pub pending: u64,
    /// Claimed units.
    pub claimed: u64,
    /// Done units.
    pub done: u64,
    /// All units.
    pub total: u64,
}

/// Check a worker id: not empty, no `@`, no `/`.
///
/// # Errors
///
/// The id is invalid.
pub fn check_worker<E>(worker: &str) -> Result<(), LedgerError<E>> {
    if worker.is_empty() || worker.contains('@') || worker.contains('/') {
        return Err(LedgerError::InvalidWorker(worker.to_owned()));
    }
    Ok(())
}

fn index<E>(name: &str) -> Result<u64, LedgerError<E>> {
    name.parse()
        .map_err(|_| LedgerError::Malformed(name.to_owned()))
}

/// The ledger of `n_units` units over a store.
#[derive(Debug)]
pub struct Ledger<S> {
    store: S,
    n_units: u64,
    candidates: Option<Vec<u64>>,
    position: usize,
}

type Transition<T, S> = Result<T, LedgerError<<S as LedgerStore>::Error>>;

impl<S: LedgerStore> Ledger<S> {
    /// The ledger of a store of `n_units` units, which exists.
    pub fn new(store: S, n_units: u64) -> Self {
        Self {
            store,
            n_units,
            candidates: None,
            position: 0,
        }
    }

    /// The store.
    pub fn store(&self) -> &S {
        &self.store
    }

    /// The number of units.
    pub fn n_units(&self) -> u64 {
        self.n_units
    }

    fn names(&self, state: State) -> Transition<Vec<String>, S> {
        self.store.names(state).map_err(LedgerError::Store)
    }

    fn rename(&self, from: (State, &str), to: (State, &str)) -> Transition<bool, S> {
        self.store.rename(from, to).map_err(LedgerError::Store)
    }

    /// Claim the lowest pending unit, `None` when none is pending.
    ///
    /// The pending units are listed once and claimed in order; a listing
    /// which was passed by released units is listed afresh once.
    pub fn claim(&mut self, worker: &str) -> Transition<Option<u64>, S> {
        check_worker(worker)?;
        for fresh in [self.candidates.is_none(), true] {
            if self.candidates.is_none() {
                let mut candidates = self
                    .names(State::Pending)?
                    .iter()
                    .map(|n| index(n))
                    .collect::<Transition<Vec<u64>, S>>()?;
                candidates.sort_unstable();
                self.candidates = Some(candidates);
                self.position = 0;
            }
            let candidates = self.candidates.clone().unwrap_or_default();
            while self.position < candidates.len() {
                let unit = candidates[self.position];
                self.position += 1;
                let name = unit.to_string();
                let claimed = format!("{unit}@{worker}");
                if self.rename((State::Pending, &name), (State::Claimed, &claimed))? {
                    return Ok(Some(unit));
                }
                // Another worker won it, or a resent rename of ours (NFS) that
                // had happened answered ENOENT: then the claim is ours.
                if self
                    .store
                    .exists(State::Claimed, &claimed)
                    .map_err(LedgerError::Store)?
                {
                    return Ok(Some(unit));
                }
            }
            self.candidates = None;
            if fresh {
                return Ok(None);
            }
        }
        Ok(None)
    }

    /// Mark a unit claimed by `worker` as done.
    pub fn complete(&mut self, unit: u64, worker: &str) -> Transition<(), S> {
        check_worker(worker)?;
        let claimed = format!("{unit}@{worker}");
        if !self.rename((State::Claimed, &claimed), (State::Done, &unit.to_string()))? {
            return Err(LedgerError::NotClaimed {
                index: unit,
                worker: worker.to_owned(),
            });
        }
        Ok(())
    }

    /// Return a unit claimed by `worker` to pending.
    pub fn release(&mut self, unit: u64, worker: &str) -> Transition<(), S> {
        check_worker(worker)?;
        let claimed = format!("{unit}@{worker}");
        if !self.rename(
            (State::Claimed, &claimed),
            (State::Pending, &unit.to_string()),
        )? {
            return Err(LedgerError::NotClaimed {
                index: unit,
                worker: worker.to_owned(),
            });
        }
        self.candidates = None;
        Ok(())
    }

    /// Free every unit claimed by `worker`, as a restarted worker does; the
    /// units released, sorted.
    pub fn release_all(&mut self, worker: &str) -> Transition<Vec<u64>, S> {
        check_worker(worker)?;
        let suffix = format!("@{worker}");
        let mut released = Vec::new();
        for name in self.names(State::Claimed)? {
            if let Some(unit) = name.strip_suffix(&suffix) {
                let unit = index(unit)?;
                match self.release(unit, worker) {
                    Ok(()) => released.push(unit),
                    Err(LedgerError::NotClaimed { .. }) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        released.sort_unstable();
        Ok(released)
    }

    /// Touch the heartbeat of `worker`.
    pub fn heartbeat(&self, worker: &str) -> Transition<(), S> {
        check_worker(worker)?;
        self.store.heartbeat(worker).map_err(LedgerError::Store)
    }

    /// Return the claims of workers without a recent heartbeat to pending.
    ///
    /// The heartbeat of `reference` is touched and its time is "now"; a claim
    /// of another worker which has no heartbeat or one older than
    /// `now - stale_s` is released. The claims of `reference` are never
    /// released. The units released, sorted.
    pub fn release_stale(&mut self, stale_s: f64, reference: &str) -> Transition<Vec<u64>, S> {
        self.heartbeat(reference)?;
        let now = self
            .store
            .beat(reference)
            .map_err(LedgerError::Store)?
            .unwrap_or(f64::INFINITY);
        let mut beats: BTreeMap<String, Option<f64>> = BTreeMap::new();
        let mut released = Vec::new();
        for name in self.names(State::Claimed)? {
            let (unit, worker) = name.split_once('@').unwrap_or((name.as_str(), ""));
            if worker == reference {
                continue;
            }
            if !beats.contains_key(worker) {
                let beat = self.store.beat(worker).map_err(LedgerError::Store)?;
                beats.insert(worker.to_owned(), beat);
            }
            if let Some(Some(beat)) = beats.get(worker)
                && *beat >= now - stale_s
            {
                continue;
            }
            // completed, released or released by another reference meanwhile
            if self.rename((State::Claimed, &name), (State::Pending, unit))? {
                released.push(index(unit)?);
            }
        }
        if !released.is_empty() {
            self.candidates = None;
        }
        released.sort_unstable();
        Ok(released)
    }

    /// The number of units per state.
    pub fn counts(&self) -> Transition<Counts, S> {
        Ok(Counts {
            pending: self.names(State::Pending)?.len() as u64,
            claimed: self.names(State::Claimed)?.len() as u64,
            done: self.names(State::Done)?.len() as u64,
            total: self.n_units,
        })
    }

    /// The claimed units by worker, the units sorted.
    pub fn claims(&self) -> Transition<BTreeMap<String, Vec<u64>>, S> {
        let mut claims: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        for name in self.names(State::Claimed)? {
            let (unit, worker) = name.split_once('@').unwrap_or((name.as_str(), ""));
            claims
                .entry(worker.to_owned())
                .or_default()
                .push(index(unit)?);
        }
        for units in claims.values_mut() {
            units.sort_unstable();
        }
        Ok(claims)
    }

    /// Whether every unit is done.
    pub fn complete_ledger(&self) -> Transition<bool, S> {
        Ok(self.names(State::Done)?.len() as u64 == self.n_units)
    }

    /// The units not done, sorted.
    pub fn missing(&self) -> Transition<Vec<u64>, S> {
        let done = self
            .names(State::Done)?
            .iter()
            .map(|n| index(n))
            .collect::<Transition<BTreeSet<u64>, S>>()?;
        Ok((0..self.n_units).filter(|i| !done.contains(i)).collect())
    }
}

/// The ledger in memory, with a clock the caller sets ([`MemoryStore::set_now`]).
#[derive(Debug, Default)]
pub struct MemoryStore {
    inner: Mutex<Memory>,
}

#[derive(Debug, Default)]
struct Memory {
    names: BTreeMap<State, BTreeSet<String>>,
    beats: BTreeMap<String, f64>,
    now: f64,
}

/// The error of a memory store, which has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoError;

impl fmt::Display for NoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("no error")
    }
}

impl MemoryStore {
    /// A store with `n_units` pending units.
    pub fn new(n_units: u64) -> Self {
        let store = Self::default();
        {
            let mut memory = store
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            memory.names.insert(
                State::Pending,
                (0..n_units).map(|i| i.to_string()).collect(),
            );
        }
        store
    }

    /// Set the clock of the heartbeats, in seconds.
    pub fn set_now(&self, now: f64) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .now = now;
    }

    /// Set the time of the heartbeat of a worker, as an old file would have.
    pub fn set_beat(&self, worker: &str, time: f64) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .beats
            .insert(worker.to_owned(), time);
    }
}

impl LedgerStore for MemoryStore {
    type Error = NoError;

    fn names(&self, state: State) -> Result<Vec<String>, NoError> {
        let memory = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(memory
            .names
            .get(&state)
            .map(|n| n.iter().cloned().collect())
            .unwrap_or_default())
    }

    fn rename(&self, from: (State, &str), to: (State, &str)) -> Result<bool, NoError> {
        let mut memory = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !memory.names.entry(from.0).or_default().remove(from.1) {
            return Ok(false);
        }
        memory
            .names
            .entry(to.0)
            .or_default()
            .insert(to.1.to_owned());
        Ok(true)
    }

    fn exists(&self, state: State, name: &str) -> Result<bool, NoError> {
        let memory = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(memory.names.get(&state).is_some_and(|n| n.contains(name)))
    }

    fn heartbeat(&self, worker: &str) -> Result<(), NoError> {
        let mut memory = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = memory.now;
        memory.beats.insert(worker.to_owned(), now);
        Ok(())
    }

    fn beat(&self, worker: &str) -> Result<Option<f64>, NoError> {
        Ok(self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .beats
            .get(worker)
            .copied())
    }
}

#[cfg(test)]
mod tests {
    //! The tests of `tests/test_ledger.py` on the memory store.
    use super::*;

    fn ledger(n: u64) -> Ledger<MemoryStore> {
        Ledger::new(MemoryStore::new(n), n)
    }

    #[test]
    fn claim_order() {
        let mut l = ledger(3);
        let claims: Vec<_> = (0..4).map(|_| l.claim("w").unwrap()).collect();
        assert_eq!(claims, [Some(0), Some(1), Some(2), None]);
    }

    #[test]
    fn complete_and_counts() {
        let mut l = ledger(3);
        assert_eq!(l.claim("w").unwrap(), Some(0));
        l.complete(0, "w").unwrap();
        assert_eq!(l.claim("w").unwrap(), Some(1));
        assert_eq!(
            l.counts().unwrap(),
            Counts {
                pending: 1,
                claimed: 1,
                done: 1,
                total: 3
            }
        );
        assert!(!l.complete_ledger().unwrap());
        assert_eq!(l.missing().unwrap(), [1, 2]);
    }

    #[test]
    fn complete_unclaimed_and_invalid_workers() {
        let mut l = ledger(2);
        assert_eq!(
            l.complete(0, "w").unwrap_err().to_string(),
            "unit 0 is not claimed by w"
        );
        for worker in ["", "a@b", "a/b"] {
            assert_eq!(
                l.claim(worker).unwrap_err().to_string(),
                format!("invalid worker id {}", repr_str(worker))
            );
        }
    }

    #[test]
    fn release_all_returns_own_claims_only() {
        let mut l = ledger(4);
        l.claim("a").unwrap();
        l.claim("b").unwrap();
        l.claim("a").unwrap();
        assert_eq!(l.release_all("a").unwrap(), [0, 2]);
        assert_eq!(
            l.claims().unwrap(),
            BTreeMap::from([("b".to_owned(), vec![1])])
        );
        // released units are claimed again
        assert_eq!(l.claim("c").unwrap(), Some(0));
    }

    #[test]
    fn zero_units() {
        let mut l = ledger(0);
        assert_eq!(l.claim("w").unwrap(), None);
        assert!(l.complete_ledger().unwrap());
    }

    #[test]
    fn release_stale() {
        let mut l = ledger(4);
        l.store().set_now(1000.0);
        l.claim("live").unwrap();
        l.claim("dead").unwrap();
        l.claim("silent").unwrap();
        l.claim("coordinator").unwrap();
        l.heartbeat("live").unwrap();
        l.store().set_beat("dead", 100.0);
        assert_eq!(l.release_stale(60.0, "coordinator").unwrap(), [1, 2]);
        assert_eq!(
            l.claims().unwrap(),
            BTreeMap::from([
                ("coordinator".to_owned(), vec![3]),
                ("live".to_owned(), vec![0])
            ])
        );
        assert_eq!(l.claim("coordinator").unwrap(), Some(1));
    }
}
