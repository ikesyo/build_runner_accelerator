//! Incremental readiness and indexed package-affinity selection.
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

type PriorityKey = (bool, Reverse<usize>, u32);
type Key = (bool, PriorityKey, Reverse<usize>, usize);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ReadyPriority {
    pub(super) successors: usize,
    pub(super) phase: u32,
}

#[derive(Default)]
struct Candidates {
    all: BTreeSet<Key>,
    packages: BTreeMap<String, BTreeSet<Key>>,
}

impl Candidates {
    fn insert(&mut self, package: &str, key: Key) {
        self.all.insert(key);
        self.packages.entry(package.into()).or_default().insert(key);
    }

    fn remove(&mut self, package: &str, key: &Key) {
        self.all.remove(key);
        let entries = self.packages.get_mut(package).expect("indexed package");
        entries.remove(key);
        if entries.is_empty() {
            self.packages.remove(package);
        }
    }

    fn choose(&self, package: Option<&str>) -> Option<Key> {
        let first = *self.all.first()?;
        // Participation wins over affinity; affinity wins over priority and remaining work.
        package
            .and_then(|package| self.packages.get(package))
            .and_then(BTreeSet::first)
            .copied()
            .filter(|key| key.0 == first.0)
            .or(Some(first))
    }
}

struct Entry {
    key: Key,
    package: String,
    owner: Option<usize>,
}

#[derive(Default)]
pub(super) struct ReadyInputs {
    priorities: Option<Vec<Option<ReadyPriority>>>,
    entries: BTreeMap<usize, Entry>,
    shared: Candidates,
    pinned: BTreeMap<usize, Candidates>,
}

impl ReadyInputs {
    pub(super) fn with_priorities(priorities: Vec<ReadyPriority>) -> Self {
        Self {
            priorities: Some(priorities.into_iter().map(Some).collect()),
            ..Self::default()
        }
    }

    /// Clears any unstarted priority for `index`. Call after `remove(index)`
    /// and before reinserting `index` so the next `insert` indexes the updated key.
    pub(super) fn mark_started(&mut self, index: usize) {
        debug_assert!(
            !self.entries.contains_key(&index),
            "mark_started must be called while index is removed"
        );
        if let Some(slot) = self
            .priorities
            .as_mut()
            .and_then(|priorities| priorities.get_mut(index))
        {
            slot.take();
        }
    }

    fn priority_key(&self, index: usize, active: bool) -> PriorityKey {
        if active {
            return (false, Reverse(0), 0);
        }
        let Some(priorities) = self.priorities.as_ref() else {
            return (false, Reverse(0), 0);
        };
        match priorities.get(index).copied().flatten() {
            Some(priority) => (false, Reverse(priority.successors), priority.phase),
            None => (true, Reverse(0), 0),
        }
    }

    pub(super) fn remove(&mut self, index: usize) {
        if let Some(entry) = self.entries.remove(&index) {
            match entry.owner {
                Some(owner) => self.pinned.get_mut(&owner).expect("indexed owner"),
                None => &mut self.shared,
            }
            .remove(&entry.package, &entry.key);
        }
    }

    pub(super) fn insert(
        &mut self,
        index: usize,
        package: &str,
        remaining: usize,
        in_flight: usize,
        owner: Option<usize>,
    ) {
        self.remove(index);
        if remaining == 0 || (owner.is_some() && in_flight > 0) {
            return;
        }
        let active = in_flight > 0;
        let key = (
            active,
            self.priority_key(index, active),
            Reverse(remaining),
            index,
        );
        match owner {
            Some(owner) => self.pinned.entry(owner).or_default(),
            None => &mut self.shared,
        }
        .insert(package, key);
        self.entries.insert(
            index,
            Entry {
                key,
                package: package.into(),
                owner,
            },
        );
    }

    pub(super) fn choose_matching(&self, worker: usize, package: Option<&str>) -> Option<usize> {
        let package = package?;
        let index = self.choose(worker, Some(package))?;
        (self.entries[&index].package == package).then_some(index)
    }

    pub(super) fn choose(&self, worker: usize, package: Option<&str>) -> Option<usize> {
        [
            self.shared.choose(package),
            self.pinned.get(&worker).and_then(|set| set.choose(package)),
        ]
        .into_iter()
        .flatten()
        .min_by_key(|key| {
            let entry = &self.entries[&key.3];
            (
                key.0,
                Some(entry.package.as_str()) != package,
                key.1,
                key.2,
                key.3,
            )
        })
        .map(|key| key.3)
    }
}

/// Process each dependency edge once, on application completion.
pub(super) struct ReadyApplications {
    pending: Vec<usize>,
    successors: Vec<Vec<usize>>,
    pub(super) newly_ready: VecDeque<usize>,
    pub(super) inputs: ReadyInputs,
}

impl ReadyApplications {
    pub(super) fn new(dependencies: &[Vec<usize>], phase: &[usize]) -> Self {
        Self::with_priorities(dependencies, phase, None)
    }

    pub(super) fn with_priorities(
        dependencies: &[Vec<usize>],
        phase: &[usize],
        priorities: Option<Vec<ReadyPriority>>,
    ) -> Self {
        let mut queue = Self {
            pending: vec![0; dependencies.len()],
            successors: vec![Vec::new(); dependencies.len()],
            newly_ready: VecDeque::new(),
            inputs: priorities
                .map(ReadyInputs::with_priorities)
                .unwrap_or_default(),
        };
        for &index in phase {
            queue.pending[index] = dependencies[index].len();
            for &dependency in &dependencies[index] {
                queue.successors[dependency].push(index);
            }
            if queue.pending[index] == 0 {
                queue.newly_ready.push_back(index);
            }
        }
        queue
    }

    pub(super) fn finish(&mut self, index: usize) {
        for &successor in &self.successors[index] {
            self.pending[successor] -= 1;
            if self.pending[successor] == 0 {
                self.newly_ready.push_back(successor);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_preserves_participation_affinity_and_worker_pinning() {
        let mut ready = ReadyInputs::default();
        ready.insert(0, "a", 20, 1, None);
        ready.insert(1, "b", 2, 0, None);
        ready.insert(2, "c", 5, 0, None);
        assert_eq!(ready.choose(0, Some("a")), Some(2));
        assert_eq!(ready.choose(0, Some("b")), Some(1));
        ready.insert(3, "a", 10, 0, Some(1));
        assert_eq!(ready.choose(0, Some("a")), Some(2));
        assert_eq!(ready.choose(1, Some("a")), Some(3));
        ready.insert(3, "a", 9, 1, Some(1));
        assert_eq!(ready.choose(1, Some("a")), Some(2));
        ready.remove(1);
        ready.remove(2);
        assert_eq!(ready.choose(0, Some("b")), Some(0));
        ready.remove(0);
        assert_eq!(ready.choose(0, None), None);
    }

    // Each ready entry has one input left, so sending it removes the entry.
    fn dispatch_round(
        ready: &mut ReadyInputs,
        packages: &[Option<&str>],
        passes: &[bool],
    ) -> Vec<(usize, usize)> {
        let mut running = vec![false; packages.len()];
        let mut sends = Vec::new();
        for &matching_only in passes {
            for (worker, &package) in packages.iter().enumerate() {
                if running[worker] {
                    continue;
                }
                let selected = if matching_only {
                    ready.choose_matching(worker, package)
                } else {
                    ready.choose(worker, package)
                };
                if let Some(index) = selected {
                    ready.remove(index);
                    running[worker] = true;
                    sends.push((worker, index));
                }
            }
        }
        sends
    }

    fn two_applications() -> ReadyInputs {
        let mut ready = ReadyInputs::default();
        ready.insert(0, "a", 1, 0, None);
        ready.insert(1, "b", 1, 0, None);
        ready
    }

    #[test]
    fn warm_worker_chooses_before_cold_worker() {
        let packages = [None, Some("a")];
        assert_eq!(
            dispatch_round(&mut two_applications(), &packages, &[false]),
            [(0, 0), (1, 1)]
        );
        assert_eq!(
            dispatch_round(&mut two_applications(), &packages, &[true, false]),
            [(1, 0), (0, 1)]
        );
    }

    #[test]
    fn warm_workers_compete_for_one_input() {
        assert_eq!(
            dispatch_round(&mut two_applications(), &[Some("a"); 2], &[true, false]),
            [(0, 0), (1, 1)]
        );
    }

    #[test]
    fn lone_worker_defers_staffed_match() {
        let mut ready = two_applications();
        ready.insert(0, "a", 1, 1, None);
        assert_eq!(ready.choose_matching(0, Some("a")), None);
        assert_eq!(
            dispatch_round(&mut ready, &[Some("a")], &[true, false]),
            [(0, 1)]
        );
    }

    #[test]
    fn pinned_match_is_visible_only_to_owner() {
        let mut ready = ReadyInputs::default();
        ready.insert(0, "a", 1, 0, Some(1));
        assert_eq!(ready.choose(0, Some("a")), None);
        assert_eq!(
            dispatch_round(&mut ready, &[Some("a"); 2], &[true, false]),
            [(1, 0)]
        );
    }

    #[test]
    fn reinserted_match_defers_to_unstaffed_application() {
        // A has several inputs: the first warm worker's lease reinserts it
        // as staffed, so the second warm worker's matching pass yields to
        // unstaffed B and only the general pass assigns B to it.
        let mut ready = ReadyInputs::default();
        ready.insert(0, "a", 3, 0, None);
        ready.insert(1, "b", 1, 0, None);
        assert_eq!(ready.choose_matching(0, Some("a")), Some(0));
        ready.remove(0);
        ready.insert(0, "a", 2, 1, None);
        assert_eq!(ready.choose_matching(1, Some("a")), None);
        assert_eq!(ready.choose(1, Some("a")), Some(1));
    }

    #[test]
    fn unmatched_workers_fill_available_slots() {
        assert_eq!(
            dispatch_round(&mut two_applications(), &[Some("c"), None], &[true, false]),
            [(0, 0), (1, 1)]
        );
    }

    #[test]
    fn configured_priority_orders_unstarted_apps_while_preserving_affinity_and_active_order() {
        let priorities = vec![
            ReadyPriority {
                successors: 1,
                phase: 1,
            },
            ReadyPriority {
                successors: 3,
                phase: 2,
            },
            ReadyPriority {
                successors: 3,
                phase: 0,
            },
            ReadyPriority {
                successors: 0,
                phase: 3,
            },
            ReadyPriority {
                successors: 5,
                phase: 0,
            },
        ];
        let mut ready = ReadyInputs::with_priorities(priorities.clone());
        ready.insert(0, "a", 20, 0, None);
        ready.insert(1, "b", 10, 0, None);
        ready.insert(2, "c", 1, 0, None);
        ready.insert(3, "d", 50, 0, None);

        // Unstarted apps order by descending successor count, then ascending phase,
        // before remaining work.
        assert_eq!(ready.choose(0, None), Some(2));
        ready.remove(2);
        assert_eq!(ready.choose(0, None), Some(1));

        // Package affinity retains precedence over priority for unstarted apps.
        assert_eq!(ready.choose(0, Some("d")), Some(3));
        assert_eq!(ready.choose(0, Some("a")), Some(0));

        // Pinned and shared candidates use the same priority and affinity ordering.
        ready.insert(4, "b", 1, 0, Some(1));
        assert_eq!(ready.choose(1, Some("b")), Some(4));
        assert_eq!(ready.choose(0, Some("b")), Some(1));
        assert_eq!(ready.choose(1, Some("d")), Some(3));

        // Active apps ignore configured priority and keep remaining-work ordering.
        let mut active = ReadyInputs::with_priorities(priorities);
        active.insert(0, "a", 20, 1, None);
        active.insert(2, "c", 1, 1, None);
        assert_eq!(active.choose(0, None), Some(0));
        assert_eq!(active.choose(0, Some("c")), Some(2));

        // ReadyApplications::with_priorities wires priority once per application,
        // while ReadyApplications::new keeps the default gate-off ordering.
        let mut prioritized_queue = ReadyApplications::with_priorities(
            &[vec![], vec![]],
            &[0, 1],
            Some(vec![
                ReadyPriority {
                    successors: 0,
                    phase: 1,
                },
                ReadyPriority {
                    successors: 2,
                    phase: 1,
                },
            ]),
        );
        prioritized_queue.inputs.insert(0, "a", 10, 0, None);
        prioritized_queue.inputs.insert(1, "b", 1, 0, None);
        assert_eq!(prioritized_queue.inputs.choose(0, None), Some(1));

        let mut default_queue = ReadyApplications::new(&[vec![], vec![]], &[0, 1]);
        default_queue.inputs.insert(0, "a", 10, 0, None);
        default_queue.inputs.insert(1, "b", 1, 0, None);
        assert_eq!(default_queue.inputs.choose(0, None), Some(0));
    }

    #[test]
    fn started_non_inflight_app_yields_to_unstarted_but_keeps_affinity_and_remaining_order() {
        let mut ready = ReadyInputs::with_priorities(vec![
            ReadyPriority {
                successors: 5,
                phase: 0,
            },
            ReadyPriority {
                successors: 0,
                phase: 3,
            },
            ReadyPriority {
                successors: 4,
                phase: 0,
            },
        ]);
        ready.insert(0, "a", 20, 0, None);
        ready.insert(1, "b", 1, 0, None);
        ready.insert(2, "c", 10, 0, None);
        assert_eq!(ready.choose(0, None), Some(0));

        // After first dispatch and lease completion back to in_flight == 0,
        // app 0 no longer competes as unstarted against app 1 or app 2.
        ready.remove(0);
        ready.mark_started(0);
        ready.insert(0, "a", 15, 0, None);
        assert_eq!(ready.choose(0, None), Some(2));
        // Affinity still prefers resumed app 0 for a warm worker on package "a".
        assert_eq!(ready.choose(0, Some("a")), Some(0));

        // Once app 2 is also started and resumed, unstarted app 1 still wins
        // without affinity, and resumed apps fall back to remaining-work order.
        ready.remove(2);
        ready.mark_started(2);
        ready.insert(2, "c", 10, 0, None);
        assert_eq!(ready.choose(0, None), Some(1));
        ready.remove(1);
        assert_eq!(ready.choose(0, None), Some(0));
    }
}
