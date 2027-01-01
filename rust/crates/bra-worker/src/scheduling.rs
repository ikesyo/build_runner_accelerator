//! Input granularity shared by ordinary and workspace dispatch.
use std::ops::Range;
use std::time::Duration;

// Limit estimated input work, never IPC or batch setup, to protect stragglers.
const LEASE_WORK_TARGET: Duration = Duration::from_secs(2);
// Cap a seeded queue's leases until the application observes its own timing.
const SEEDED_FIRST_LEASE_CAP: usize = 16;

#[derive(Default)]
pub struct InputQueue {
    next: usize,
    total: usize,
    batch: AdaptiveBatch,
    seeded_unobserved: bool,
}

impl InputQueue {
    pub fn new(total: usize) -> Self {
        Self::seeded(total, None)
    }

    pub fn seeded(total: usize, micros_per_input: Option<u128>) -> Self {
        Self {
            next: 0,
            total,
            batch: AdaptiveBatch { micros_per_input },
            seeded_unobserved: micros_per_input.is_some(),
        }
    }

    pub fn estimate(&self) -> Option<u128> {
        self.batch.micros_per_input
    }

    pub fn remaining(&self) -> usize {
        self.total - self.next
    }

    pub fn take(&mut self, workers: usize) -> Option<Range<usize>> {
        let mut size = self.batch.size(self.remaining(), workers);
        if self.seeded_unobserved {
            size = size.min(SEEDED_FIRST_LEASE_CAP);
        }
        if size == 0 {
            return None;
        }
        let range = self.next..self.next + size;
        self.next = range.end;
        Some(range)
    }

    pub fn observe(&mut self, elapsed: Duration, inputs: usize) {
        self.batch.observe(elapsed, inputs);
    }

    pub fn observe_results(
        &mut self,
        elapsed: Duration,
        results: &[bra_model::protocol::BuildResult],
    ) {
        // Use the slowest action, rather than hiding an outlier in a batch
        // average. Legacy diagnostic workers may omit timing; remain
        // conservative by falling back to their whole round-trip duration,
        // and keep any seeded lease cap in place until every result reports
        // per-action execution timing.
        let slowest = (!results.is_empty())
            .then(|| {
                results.iter().try_fold(0_u64, |maximum, result| {
                    result.execution_us.map(|micros| maximum.max(micros))
                })
            })
            .flatten();
        match slowest {
            Some(micros) => {
                self.seeded_unobserved = false;
                self.batch.observe(Duration::from_micros(micros), 1);
            }
            None => self.batch.observe(elapsed, results.len()),
        }
    }
}

/// Learn within one application, never across package/builder contexts. Start
/// with single-input probes; cheap work amortizes IPC in proportional batches, while
/// slow work and the tail retain fine-grained balancing.
#[derive(Default)]
pub(crate) struct AdaptiveBatch {
    micros_per_input: Option<u128>,
}

impl AdaptiveBatch {
    pub(crate) fn size(&self, remaining: usize, workers: usize) -> usize {
        if remaining == 0 {
            return 0;
        }
        let timed = self
            .micros_per_input
            .map(|micros| {
                (LEASE_WORK_TARGET.as_micros() / micros.max(1)).clamp(1, usize::MAX as u128)
                    as usize
            })
            .unwrap_or(1);
        timed.min((remaining / workers.max(1).saturating_mul(2)).max(1))
    }

    pub(crate) fn observe(&mut self, elapsed: Duration, inputs: usize) {
        let sample = elapsed.as_micros() / inputs.max(1) as u128;
        self.micros_per_input = Some(match self.micros_per_input {
            // React immediately to expensive work; decay warm-up costs quickly.
            Some(previous) if sample < previous => (previous + 3 * sample) / 4,
            _ => sample,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(micros: Option<u64>) -> bra_model::protocol::BuildResult {
        serde_json::from_value(serde_json::json!({
            "type": "build_result", "id": 0, "status": "success",
            "resolver_used": false, "execution_us": micros
        }))
        .unwrap()
    }

    #[test]
    fn probes_balance_stragglers_and_cheap_batches_leave_a_parallel_tail() {
        let mut batch = AdaptiveBatch::default();
        assert_eq!(batch.size(100, 3), 1);
        batch.observe(Duration::from_millis(1), 1);
        assert_eq!(batch.size(100, 3), 16);
        assert_eq!(batch.size(26_000, 2), 2000);
        assert_eq!(batch.size(12, 3), 2);
        assert_eq!(batch.size(9, 3), 1);
        assert_eq!(batch.size(6, 3), 1);
        assert_eq!(batch.size(0, 3), 0);
        batch.observe(Duration::from_secs(2), 1);
        assert_eq!(batch.size(100, 3), 1);
    }

    #[test]
    fn amortizes_worker_latency_but_reverts_to_probes_after_expensive_work() {
        let mut inputs = InputQueue::new(240);
        assert_eq!(inputs.take(3), Some(0..1));
        inputs.observe_results(Duration::from_secs(5), &[result(Some(15_000))]);
        assert_eq!(inputs.take(3), Some(1..40));
        // A straggler in an otherwise cheap batch must shrink the next lease.
        let mut results: Vec<_> = (0..39).map(|_| result(Some(15_000))).collect();
        results[10] = result(Some(16_000_000));
        inputs.observe_results(Duration::from_secs(17), &results);
        assert_eq!(inputs.take(3), Some(40..41));
    }

    #[test]
    fn analyzer_costs_amortize_setup_and_slow_inputs_remain_individual() {
        let mut batch = AdaptiveBatch::default();
        batch.observe(Duration::from_millis(150), 1);
        assert_eq!(batch.size(3000, 8), 13);
        batch.observe(Duration::from_millis(200), 1);
        assert_eq!(batch.size(3000, 8), 10);
        batch.observe(Duration::from_secs(16), 1);
        assert_eq!(batch.size(3000, 8), 1);
    }

    #[test]
    fn large_phases_with_action_timings_amortize_setup_cost() {
        for total in [3163, 26_000] {
            for workers in [2, 8] {
                for overhead_ms in [129, 5000] {
                    let mut queue = InputQueue::new(total);
                    let mut next = 0;
                    let mut leases = 0;
                    while let Some(range) = queue.take(workers) {
                        assert_eq!(range.start, next);
                        next = range.end;
                        leases += 1;
                        // Model the reported fixed batch cost plus real input work.
                        queue.observe_results(
                            Duration::from_millis(overhead_ms + 2 * range.len() as u64),
                            &(0..range.len())
                                .map(|_| result(Some(2000)))
                                .collect::<Vec<_>>(),
                        );
                    }
                    assert_eq!(next, total);
                    assert_eq!(queue.remaining(), 0);
                    assert!(
                        leases < 150,
                        "{total} inputs, {workers} workers: {leases} leases"
                    );
                }
            }
        }
    }

    #[test]
    fn absent_action_timings_use_conservative_round_trip_cost() {
        let mut queue = InputQueue::new(1000);
        queue.observe_results(Duration::from_secs(16), &[result(None)]);
        assert_eq!(queue.take(2), Some(0..1));
    }

    #[test]
    fn seeded_queue_caps_initial_leases_lifts_after_observe_and_shrinks_on_slow_work() {
        // Seeded queue with a cheap hint caps leases at 16 until observed.
        let mut seeded = InputQueue::seeded(1000, Some(100));
        assert_eq!(seeded.estimate(), Some(100));
        assert_eq!(seeded.take(2), Some(0..16));
        // Concurrent leases before any observation remain capped at 16.
        assert_eq!(seeded.take(2), Some(16..32));

        // Fallback elapsed timing (missing or partial execution_us, empty
        // results, or direct observe) must not lift the 16-input seeded cap.
        seeded.observe_results(Duration::from_micros(100), &[result(None)]);
        assert_eq!(seeded.take(2), Some(32..48));
        seeded.observe_results(
            Duration::from_micros(200),
            &[result(Some(100)), result(None)],
        );
        assert_eq!(seeded.take(2), Some(48..64));
        seeded.observe_results(Duration::from_micros(100), &[]);
        assert_eq!(seeded.take(2), Some(64..80));
        seeded.observe(Duration::from_micros(100), 1);
        assert_eq!(seeded.take(2), Some(80..96));

        // Observing a batch where every result reports execution_us lifts the
        // 16-input cap to the normal formula.
        seeded.observe_results(
            Duration::from_millis(5),
            &[result(Some(100)), result(Some(100))],
        );
        assert_eq!(seeded.estimate(), Some(100));
        let next = seeded.take(2).expect("next lease");
        assert_eq!(next, 96..322);

        // An expensive observation immediately shrinks the next lease.
        seeded.observe_results(Duration::from_secs(3), &[result(Some(2_000_000))]);
        assert_eq!(seeded.estimate(), Some(2_000_000));
        assert_eq!(seeded.take(2), Some(322..323));

        // Seeded with None matches unseeded behavior.
        let mut unseeded = InputQueue::seeded(1000, None);
        assert_eq!(unseeded.estimate(), None);
        assert_eq!(unseeded.take(2), Some(0..1));
        unseeded.observe_results(Duration::from_millis(5), &[result(Some(100))]);
        assert_eq!(unseeded.estimate(), Some(100));
        assert_eq!(unseeded.take(2), Some(1..250));
    }
}
