//! The local backend of simrun, `simrun.service.local_backend`: the tasks of a run
//! as processes on this machine (the harness of `simrun-exec` for every task, the
//! python harness of a run's venv through its bridge), cores shared across runs,
//! the coordinator of a split task merges, retries of a stop, pid files and orphans.
