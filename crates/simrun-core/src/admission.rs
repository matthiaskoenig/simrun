//! The admission of the waiting tasks of one machine, `simrun.admission`: the
//! cores and the memory each task gets when it starts.
//!
//! The plan of a task is the most it can use (the processes its units and the
//! memory of the machine allow); the local backend admits the tasks which wait
//! with a share of what the running ones leave. The waiting tasks are admitted
//! in their order with their fewest cores until one does not fit, so a large
//! task is not passed by smaller ones forever; the cores left are then given
//! one by one to the admitted task whose work would end last
//! (`work_s / cores`), so independent tasks run side by side and the longest
//! one gets the most cores. A task whose work is not learned counts as the
//! largest learned work of the waiting tasks, so it is not starved, and the
//! tasks without learned work share equally.

use crate::planner::whole_gib;

/// The least work a task counts with, in CPU seconds: a task of no measurable
/// work (a resumed run) still shares the cores with the others.
pub const MIN_WORK_S: f64 = 1.0;

/// A task which waits for its cores.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    /// The fewest cores it runs with; its cores for a task of fixed cores.
    pub min_cores: i64,
    /// The most cores it can use, the processes of its plan.
    pub max_cores: i64,
    /// Its memory besides its processes in GiB.
    pub memory_base_gb: f64,
    /// The memory of one of its processes in GiB, 0 for a task whose memory
    /// does not grow with its cores.
    pub per_worker_gb: f64,
    /// The CPU seconds of its work as learned, None when unknown.
    pub work_s: Option<f64>,
}

impl Candidate {
    /// Its memory with a number of cores, whole GiB as a pod requests it.
    pub fn memory_gb(&self, cores: i64) -> i64 {
        whole_gib(self.memory_base_gb + self.per_worker_gb * cores as f64)
    }
}

/// What an admitted task gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grant {
    /// Its cores, the processes it runs.
    pub cores: i64,
    /// Its memory in whole GiB.
    pub memory_gb: i64,
}

/// The grants of the tasks admitted now, for the first `n` candidates.
///
/// `idle` says that no task holds cores: the first candidate is then admitted
/// even when its memory is more than the free memory, the whole machine is
/// its.
pub fn admit(
    free_cores: i64,
    free_memory_gb: f64,
    idle: bool,
    candidates: &[Candidate],
) -> Vec<Grant> {
    let mut cores_left = free_cores;
    let mut memory_left = free_memory_gb;
    let mut grants: Vec<Grant> = Vec::new();
    for candidate in candidates {
        let cores = candidate.min_cores.max(1);
        let memory = candidate.memory_gb(cores);
        let alone = idle && grants.is_empty();
        if cores > cores_left || (memory as f64 > memory_left && !alone) {
            break;
        }
        cores_left -= cores;
        memory_left -= memory as f64;
        grants.push(Grant {
            cores,
            memory_gb: memory,
        });
    }
    let known = candidates[..grants.len()]
        .iter()
        .filter_map(|c| c.work_s)
        .fold(None, |m: Option<f64>, w| Some(m.map_or(w, |m| m.max(w))));
    let work: Vec<f64> = candidates[..grants.len()]
        .iter()
        .map(|c| c.work_s.or(known).unwrap_or(MIN_WORK_S).max(MIN_WORK_S))
        .collect();
    while cores_left > 0 {
        let mut best: Option<(usize, f64)> = None;
        for (i, (grant, candidate)) in grants.iter().zip(candidates).enumerate() {
            if grant.cores >= candidate.max_cores {
                continue;
            }
            let more = candidate.memory_gb(grant.cores + 1) - grant.memory_gb;
            if more as f64 > memory_left {
                continue;
            }
            let end = work[i] / grant.cores as f64;
            if best.is_none_or(|(_, b)| end > b) {
                best = Some((i, end));
            }
        }
        let Some((i, _)) = best else { break };
        let memory = candidates[i].memory_gb(grants[i].cores + 1);
        memory_left -= (memory - grants[i].memory_gb) as f64;
        grants[i] = Grant {
            cores: grants[i].cores + 1,
            memory_gb: memory,
        };
        cores_left -= 1;
    }
    grants
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(min: i64, max: i64, work: Option<f64>) -> Candidate {
        Candidate {
            min_cores: min,
            max_cores: max,
            memory_base_gb: 0.5,
            per_worker_gb: 0.5,
            work_s: work,
        }
    }

    fn cores(grants: &[Grant]) -> Vec<i64> {
        grants.iter().map(|g| g.cores).collect()
    }

    #[test]
    fn a_task_alone_gets_what_it_can_use() {
        assert_eq!(cores(&admit(20, 64.0, true, &[task(1, 20, None)])), [20]);
        assert_eq!(cores(&admit(20, 64.0, true, &[task(1, 6, None)])), [6]);
    }

    #[test]
    fn tasks_without_learned_work_share_equally() {
        let tasks = [task(1, 20, None), task(1, 20, None), task(1, 20, None)];
        assert_eq!(cores(&admit(20, 64.0, true, &tasks)), [7, 7, 6]);
    }

    #[test]
    fn the_longest_work_gets_the_most_cores() {
        // the analyses of hctz: factory, simulate, uncertainty, report, credibility
        let tasks = [
            task(1, 1, Some(6.0)),
            task(1, 20, Some(8.6)),
            task(1, 20, Some(121.0)),
            task(1, 1, Some(17.0)),
            task(1, 20, Some(18.5)),
        ];
        assert_eq!(cores(&admit(20, 64.0, true, &tasks)), [1, 1, 14, 1, 3]);
    }

    #[test]
    fn unknown_work_counts_as_the_largest_learned() {
        let tasks = [task(1, 20, Some(10.0)), task(1, 20, None)];
        assert_eq!(cores(&admit(10, 64.0, true, &tasks)), [5, 5]);
    }

    #[test]
    fn the_first_task_which_does_not_fit_stops_the_admission() {
        let fixed = |cores| task(cores, cores, None);
        assert_eq!(
            cores(&admit(4, 64.0, false, &[fixed(2), fixed(3), fixed(1)])),
            [2]
        );
        assert_eq!(admit(0, 64.0, false, &[task(1, 4, None)]), []);
    }

    #[test]
    fn memory_limits_the_cores_and_the_admission() {
        // 0.5 + 0.5 per core: 2 GiB hold 3 cores
        assert_eq!(admit(8, 2.0, false, &[task(1, 8, None)])[0].cores, 3);
        let big = Candidate {
            per_worker_gb: 8.0,
            ..task(1, 8, None)
        };
        assert_eq!(admit(8, 4.0, false, std::slice::from_ref(&big)), []);
        // alone on the machine it starts anyway, with its fewest cores
        assert_eq!(
            admit(8, 4.0, true, &[big]),
            [Grant {
                cores: 1,
                memory_gb: 9
            }]
        );
    }
}
