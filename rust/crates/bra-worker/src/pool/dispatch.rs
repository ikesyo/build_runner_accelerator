//! One lease controller for resident and concurrently initializing processes.
use crate::scheduling::InputQueue;
use bra_model::protocol::BuildResult;
use std::io;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

type Lease = (Range<usize>, Option<Instant>);

enum Event {
    Ready(usize),
    Failed(io::Error),
    Completed(usize, Range<usize>, Duration, Vec<BuildResult>),
}

/// A new process belongs to this batch until every lease and startup has
/// succeeded. The caller can then append all new processes in slot order.
pub(super) fn run<W: Send>(
    residents: &mut [W],
    slots: usize,
    total: usize,
    start: impl Fn() -> io::Result<W> + Sync,
    execute: impl Fn(&mut W, Range<usize>, Option<Instant>) -> io::Result<Vec<BuildResult>> + Sync,
) -> io::Result<(Vec<BuildResult>, Vec<W>)> {
    debug_assert!(slots > 0 && slots <= total);
    let active = residents.len().min(slots);
    thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        let mut senders = Vec::with_capacity(slots);
        let mut handles = Vec::with_capacity(slots);
        let mut existing = residents.iter_mut();
        for index in 0..slots {
            let resident = existing.next();
            let (sender, leases) = mpsc::sync_channel::<Lease>(1);
            senders.push(sender);
            let events = tx.clone();
            let context = bra_telemetry::capture();
            let start = &start;
            let execute = &execute;
            handles.push(thread::Builder::new().spawn_scoped(scope, move || {
                // Report panics even outside build_batch. Otherwise peers
                // waiting for leases keep the completion channel open.
                let result = catch_unwind(AssertUnwindSafe(|| {
                    let _context = bra_telemetry::attach(context);
                    let mut added = None;
                    let worker = match resident {
                        Some(worker) => worker,
                        None => {
                            let worker = added.insert(start()?);
                            let _ = events.send(Event::Ready(index));
                            worker
                        }
                    };
                    while let Ok((range, queued)) = leases.recv() {
                        let started = Instant::now();
                        let batch = execute(worker, range.clone(), queued)?;
                        if events
                            .send(Event::Completed(index, range, started.elapsed(), batch))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok::<_, io::Error>(added)
                }))
                .unwrap_or_else(|_| Err(io::Error::other("worker thread panicked")));
                if let Err(error) = &result {
                    let _ = events.send(Event::Failed(io::Error::new(
                        error.kind(),
                        error.to_string(),
                    )));
                }
                result
            })?);
        }
        drop(tx);
        let mut outcome = catch_unwind(AssertUnwindSafe(|| drive(total, active, &senders, rx)))
            .unwrap_or_else(|_| Err(io::Error::other("input controller panicked")));
        // A late startup failure must fail the build even if a resident
        // finished the last request before the failure event arrived.
        drop(senders);
        let mut added = Vec::new();
        for handle in handles {
            match handle
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("worker thread panicked")))
            {
                Ok(Some(worker)) => added.push(worker),
                Ok(None) => {}
                Err(error) if outcome.is_ok() => outcome = Err(error),
                Err(_) => {}
            }
        }
        outcome.map(|results| (results, added))
    })
}

fn drive(
    total: usize,
    active: usize,
    senders: &[mpsc::SyncSender<Lease>],
    events: mpsc::Receiver<Event>,
) -> io::Result<Vec<BuildResult>> {
    let slots = senders.len();
    let mut queue = InputQueue::new(total);
    let mut ready = vec![false; slots];
    ready[..active].fill(true);
    let mut running = vec![None; slots];
    let mut results = std::iter::repeat_with(|| None)
        .take(total)
        .collect::<Vec<_>>();
    let mut finished = 0;
    while finished < total {
        for index in 0..slots {
            if ready[index]
                && running[index].is_none()
                && let Some(range) = queue.take(slots)
            {
                senders[index]
                    .send((range.clone(), bra_telemetry::enabled().then(Instant::now)))
                    .map_err(|_| io::Error::other("input worker disconnected"))?;
                running[index] = Some(range);
            }
        }
        let event = {
            let _wait = bra_telemetry::wall::Span::new("controller_wait");
            events
                .recv()
                .map_err(|_| io::Error::other("input completion channel disconnected"))?
        };
        match event {
            Event::Ready(index) => ready[index] = true,
            Event::Failed(error) => return Err(error),
            Event::Completed(index, range, elapsed, batch) => {
                if running[index].take() != Some(range.clone()) {
                    return Err(io::Error::other(
                        "input completion does not match its lease",
                    ));
                }
                if batch.len() != range.len() {
                    return Err(io::Error::other("input lease result count mismatch"));
                }
                for result in &batch {
                    if result.status != "success" && result.status != "not_triggered" {
                        return Err(io::Error::other(
                            result
                                .error
                                .clone()
                                .unwrap_or_else(|| "Builder failed".into()),
                        ));
                    }
                }
                queue.observe_results(elapsed, &batch);
                finished += range.len();
                for (index, result) in range.zip(batch) {
                    results[index] = Some(result);
                }
            }
        }
    }
    results
        .into_iter()
        .map(|result| result.ok_or_else(|| io::Error::other("input scheduler lost a result")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Barrier,
        atomic::{AtomicBool, Ordering},
    };

    fn success(range: Range<usize>) -> Vec<BuildResult> {
        range
            .map(|id| {
                serde_json::from_value(serde_json::json!({
                    "type": "build_result", "id": id, "status": "success",
                    "resolver_used": false
                }))
                .unwrap()
            })
            .collect()
    }

    #[test]
    fn resident_works_during_startup_and_results_stay_in_order() {
        let starting = Barrier::new(2);
        let joined = Barrier::new(2);
        let (results, added) = run(
            &mut [false],
            2,
            16,
            || {
                starting.wait();
                Ok(true)
            },
            |new, range, _| {
                if range.start == 0 {
                    assert!(!*new);
                    starting.wait();
                    joined.wait();
                } else if range.start == 1 {
                    assert!(*new);
                    joined.wait();
                }
                Ok(success(range))
            },
        )
        .unwrap();
        assert_eq!(added, vec![true]);
        assert_eq!(
            results.iter().map(|r| r.id).collect::<Vec<_>>(),
            (0..16).collect::<Vec<_>>()
        );
    }

    #[test]
    fn startup_failure_discards_results_even_if_resident_can_finish() {
        let finished = Barrier::new(2);
        let result = run(
            &mut [()],
            2,
            2,
            || {
                finished.wait();
                Err(io::Error::other("handshake rejected"))
            },
            |_, range, _| {
                if range.end == 2 {
                    finished.wait();
                }
                Ok(success(range))
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "handshake rejected");
    }

    #[test]
    fn lease_failure_joins_startup_and_drops_new_slot() {
        #[derive(Debug)]
        struct Slot<'a>(&'a AtomicBool);
        impl Drop for Slot<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = AtomicBool::new(false);
        let resident = AtomicBool::new(false);
        let mut workers = [Slot(&resident)];
        let gate = Barrier::new(2);
        let result = run(
            &mut workers,
            2,
            4,
            || {
                gate.wait();
                Ok(Slot(&dropped))
            },
            |_, range, _| {
                if range.start == 0 {
                    gate.wait();
                    return Err(io::Error::other("failed action"));
                }
                Ok(success(range))
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "failed action");
        assert!(dropped.load(Ordering::SeqCst));
        assert!(!resident.load(Ordering::SeqCst));
    }

    #[test]
    fn panic_or_invalid_result_aborts_pending_work() {
        for panic in [true, false] {
            let result = run(
                &mut [()],
                2,
                10,
                || Ok(()),
                |_, _, _| {
                    assert!(!panic, "worker panic");
                    Ok(Vec::new())
                },
            );
            assert!(result.is_err());
        }
    }
}
