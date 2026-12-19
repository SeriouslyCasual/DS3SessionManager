//! The thorough check inside the monitor (`Command::ThoroughCheck`).
//!
//! `baseline::burst` runs on a short-lived thread of its own (`ds3sm-check`),
//! never on the monitor thread or the `Prober` thread, so polling, the
//! table and the 1/s baseline carry on while it probes. One check at a time:
//! a second request while one runs is ignored. The result comes back over a
//! channel the monitor reads once per poll, and stays on screen for
//! [`SHOW_NS`].
//!
//! The thread has its own stop flag. [`CheckRunner::finish`] sets it and
//! joins the thread when the monitor stops (also on an error exit, through
//! `Drop`); the burst sees the flag within about 100 ms.
//!
//! The router's address is looked up on the check thread too
//! (`baseline::check_targets`), so the monitor thread never waits on it.

use crate::baseline::{self, BurstPlan, BurstResult, CheckVerdict};
use crate::geo::LatLon;
use crate::view::CheckView;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::thread::JoinHandle;

/// How long a finished check stays on screen.
pub const SHOW_NS: i128 = 60_000_000_000;

/// A check in flight: its thread, where its result arrives, and when it
/// started.
struct Job {
    thread: JoinHandle<()>,
    rx: Receiver<Vec<BurstResult>>,
    since_ns: i128,
}

/// The monitor's thorough check: at most one at a time.
#[derive(Default)]
pub struct CheckRunner {
    stop: Arc<AtomicBool>,
    job: Option<Job>,
    /// The latest finished check: results, conclusion, when it finished.
    last: Option<(Vec<BurstResult>, CheckVerdict, i128)>,
}

impl CheckRunner {
    /// Start a check: `current` is the baseline's relay, `candidates` the
    /// Valve relays Steam was seen talking to on 3478 (`baseline::
    /// pick_relays` picks up to three). False, and nothing started, while a
    /// check runs or if the thread can't be started.
    pub fn start(
        &mut self,
        current: Option<Ipv4Addr>,
        candidates: Vec<Ipv4Addr>,
        home: Option<LatLon>,
        t: i128,
    ) -> bool {
        if self.job.is_some() {
            return false;
        }
        let (tx, rx) = channel();
        let stop = Arc::clone(&self.stop);
        let spawned = std::thread::Builder::new()
            .name("ds3sm-check".into())
            .spawn(move || {
                let targets = baseline::check_targets(current, &candidates, home);
                // The monitor may have stopped meanwhile: nothing to send to.
                let _ = tx.send(baseline::burst(&targets, &BurstPlan::default(), &stop));
            });
        match spawned {
            Ok(thread) => {
                self.job = Some(Job {
                    thread,
                    rx,
                    since_ns: t,
                });
                true
            }
            Err(_) => false,
        }
    }

    /// Once per poll: the results and conclusion of a check that has just
    /// finished (for the event log), else `None`. Never blocks.
    pub fn poll(&mut self, t: i128) -> Option<(&[BurstResult], &CheckVerdict)> {
        let got = match self.job.as_ref()?.rx.try_recv() {
            Ok(results) => Some(results),
            Err(TryRecvError::Empty) => return None,
            // The thread ended without a result (it can't, short of a bug).
            Err(TryRecvError::Disconnected) => None,
        };
        if let Some(job) = self.job.take() {
            let _ = job.thread.join();
        }
        let results = got?;
        let verdict = baseline::conclude(&results);
        self.last = Some((results, verdict, t));
        self.last.as_ref().map(|(r, v, _)| (r.as_slice(), v))
    }

    /// What the snapshot shows at `t`: the running check, or the last one
    /// for [`SHOW_NS`] after it finished.
    pub fn view(&self, t: i128) -> Option<CheckView> {
        if let Some(j) = &self.job {
            return Some(CheckView::Running {
                since_ns: j.since_ns,
            });
        }
        self.last
            .as_ref()
            .filter(|(_, _, at)| t - at < SHOW_NS)
            .map(|(results, verdict, at)| CheckView::Done {
                results: results.clone(),
                verdict: verdict.clone(),
                at_ns: *at,
            })
    }

    /// Stop a running check and wait for its thread. Safe to call twice.
    pub fn finish(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(job) = self.job.take() {
            let _ = job.thread.join();
        }
    }
}

impl Drop for CheckRunner {
    fn drop(&mut self) {
        self.finish();
    }
}

/// The status lines for a check: one while it runs; when done, the
/// conclusion and one line per target (labels and site codes, never an
/// address).
pub fn status_lines(view: &CheckView, t: i128) -> Vec<String> {
    match view {
        CheckView::Running { since_ns } => vec![format!(
            "thorough check: testing your router and Steam's relays ({} s so far, about {} s in all)...",
            (t - since_ns) / 1_000_000_000,
            BurstPlan::default().secs
        )],
        CheckView::Done {
            results,
            verdict,
            at_ns,
        } => {
            let mut v = vec![format!(
                "thorough check ({} s ago): {}",
                (t - at_ns) / 1_000_000_000,
                verdict.text()
            )];
            v.extend(results.iter().map(|r| format!("  {}", r.line())));
            v
        }
    }
}

/// The `thorough_check` event's detail: the conclusion, then per target its
/// label, loss, p95 and longest loss run, on one line. No addresses.
pub fn log_detail(results: &[BurstResult], verdict: &CheckVerdict) -> String {
    let name = match verdict {
        CheckVerdict::LocalNetwork => "local_network",
        CheckVerdict::Internet { .. } => "internet",
        CheckVerdict::Route(_) => "route",
        CheckVerdict::NotYou => "not_you",
        CheckVerdict::RouterOnly => "router_only",
        CheckVerdict::NoData => "no_data",
    };
    let mut s = name.to_string();
    for r in results {
        let p95 = r.rtt.map_or("-".into(), |x| format!("{:.1}", x.p95));
        s.push_str(&format!(
            "; {} lost {}/{} p95 {p95} run {}",
            r.target.label(),
            r.lost,
            r.sent,
            r.longest_loss_run
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::baseline::{BurstTarget, Target};

    fn router(samples: &[Option<f64>]) -> BurstResult {
        BurstResult::from_samples(
            BurstTarget {
                kind: Target::Router,
                ip: Ipv4Addr::new(192, 168, 1, 1),
            },
            samples,
        )
    }

    #[test]
    fn detail_has_labels_and_counts_but_no_address() {
        let r = router(&[Some(1.5), None, Some(1.5)]);
        let d = log_detail(&[r], &CheckVerdict::NoData);
        assert_eq!(d, "no_data; router lost 1/3 p95 1.5 run 1");
        assert!(!d.contains("192.168"));
    }

    #[test]
    fn status_lines_while_running_and_when_done() {
        let s = 1_000_000_000;
        let running = status_lines(&CheckView::Running { since_ns: 0 }, 3 * s);
        assert_eq!(running.len(), 1);
        assert!(running[0].contains("3 s so far"), "{}", running[0]);
        let done = status_lines(
            &CheckView::Done {
                results: vec![router(&[Some(1.0); 20])],
                verdict: CheckVerdict::RouterOnly,
                at_ns: 0,
            },
            5 * s,
        );
        assert_eq!(done.len(), 2);
        assert!(done[0].starts_with("thorough check (5 s ago): your local network is fine"));
        assert!(done[1].starts_with("  router "), "{}", done[1]);
    }

    /// One check at a time; the result arrives through `poll`, stays for
    /// `SHOW_NS`, and `finish` joins the thread. The stop flag is set first,
    /// so the burst ends at once without sending a probe.
    #[test]
    fn one_at_a_time_and_shown_for_a_minute() {
        let mut c = CheckRunner::default();
        c.stop.store(true, Ordering::SeqCst);
        assert!(c.start(None, Vec::new(), None, 0));
        assert!(!c.start(None, Vec::new(), None, 0), "a second request");
        assert!(matches!(c.view(0), Some(CheckView::Running { .. })));
        let mut got = false;
        for _ in 0..500 {
            if c.poll(10).is_some() {
                got = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(got);
        assert!(matches!(
            c.view(10),
            Some(CheckView::Done { at_ns: 10, .. })
        ));
        assert!(c.view(10 + SHOW_NS).is_none());
        // Free again.
        assert!(c.start(None, Vec::new(), None, 20));
        c.finish();
        assert!(c.job.is_none());
    }
}
