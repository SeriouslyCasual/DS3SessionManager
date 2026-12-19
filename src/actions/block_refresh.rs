//! `ds3sm-cli act block-refresh`: make the game re-read the Steam block list
//! now instead of within its 5-minute period.
//!
//! The game counts an f32 timer up at `block_list::TIMER` of the list's
//! owning object and re-reads Steam's block list when it reaches the
//! period. This action writes that one f32, setting it to [`LEAD_S`] below
//! the period, so the game's own code does the refresh about a second
//! later. No structure is edited and no game code is called. A value at
//! or above the period is never written: the game reaches the period by
//! its own counting.

use super::{Guarded, log};
use crate::ds3_layout::block_list as bl;
use crate::game::{BlockHeader, BlockObject, Game};
use crate::procwrite::Writer;
use anyhow::{Context, Result, bail};
use std::time::{Duration, Instant};

/// The action's name in the log.
const ACTION: &str = "block-refresh";
/// Seconds below the period the timer is set to.
const LEAD_S: f32 = 1.0;
/// How long the result is watched for after the first write.
const VERIFY_S: u64 = 5;
/// Time between verification reads.
const POLL: Duration = Duration::from_millis(100);
/// Writes in total when the game overwrites the value (`Verify::Lost`).
const MAX_WRITES: u32 = 3;

/// What to do with the timer as read.
#[derive(Clone, Debug, PartialEq)]
enum Plan {
    /// Write `value` to the timer.
    Write { value: f32 },
    /// Write nothing, for the reason given.
    Skip(String),
}

/// The decision from a validated header: the timer set to `period -
/// LEAD_S`, unless the game's own refresh is already due within the lead
/// (writing then would only move the timer back).
fn plan(h: &BlockHeader) -> Plan {
    let value = h.period - LEAD_S;
    // Unreachable with a validated header (period 300.0); kept so no
    // header can ever lead to a write at or above the period.
    if !(value.is_finite() && value >= 0.0 && value < h.period) {
        return Plan::Skip(format!("period {} s out of range", h.period));
    }
    if h.timer >= value {
        return Plan::Skip(format!(
            "refresh already due in {:.1} s",
            (h.period - h.timer).max(0.0)
        ));
    }
    Plan::Write { value }
}

/// One verification read after a write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verify {
    /// The timer is at or above the value written; `adopted` when strictly
    /// above, i.e. the game counted on from it.
    Pending { adopted: bool },
    /// The game reset the timer: it refreshed.
    Refreshed,
    /// The game overwrote the value: the timer went on from where it was.
    Lost,
    /// Below the value written, never seen adopted, and a refresh was
    /// possible by now: a lost write and a refresh can't be told apart.
    Unclear,
}

/// Classify one read of the timer after writing `written` over `before`
/// (the timer read just before the write; `plan` ensures `before <
/// written`). `adopted` says whether an earlier read since this write was
/// [`Verify::Pending`] with `adopted: true`; `since_write` is the wall time
/// since the write.
///
/// Facts used: between refreshes the timer only counts up, in game time,
/// which runs no faster than wall time; the write never moves it down.
///
/// - `now >= written`: pending (adopted if `now > written`: only the game
///   counting from our value puts it above, since a lost write continues
///   from `before < written`).
/// - `now < written` after an adopted read: refreshed. Once the game
///   counted from our value, only a reset brings the timer back below it.
/// - `now < before`: refreshed. A lost write leaves `before + elapsed >=
///   before`; only a reset goes lower.
/// - `before <= now < written` within [`LEAD_S`] of the write: lost. A
///   refresh needs the timer to climb from `written` to the period, at
///   least `LEAD_S` of game time and so of wall time; that case also shows
///   adopted reads first.
/// - Otherwise unclear: no adopted read was seen (our process was stalled)
///   and a reset to a value at or above `before` is possible when `before`
///   is small. Never retried, so a refresh is never repeated by mistake.
fn classify(before: f32, written: f32, now: f32, adopted: bool, since_write: Duration) -> Verify {
    if now >= written {
        Verify::Pending {
            adopted: now > written,
        }
    } else if adopted || now < before {
        Verify::Refreshed
    } else if since_write < Duration::from_secs_f32(LEAD_S) {
        Verify::Lost
    } else {
        Verify::Unclear
    }
}

/// How an attempt ended (the error cases are `Err`).
#[derive(Debug)]
enum Outcome {
    Skipped(String),
    Refreshed {
        ms: u128,
        before: usize,
        after: usize,
    },
    NotRefreshed {
        timer: Option<f32>,
    },
    /// Every write was overwritten by the game.
    Lost,
    Unclear {
        timer: f32,
    },
    /// The object moved or stopped validating after a write.
    Changed,
}

impl Outcome {
    /// The log text (no IDs or addresses).
    fn log_text(&self) -> String {
        match self {
            Outcome::Skipped(why) => format!("skipped: {why}"),
            Outcome::Refreshed { ms, before, after } => {
                format!("refreshed {ms} ms, count {before} -> {after}")
            }
            Outcome::NotRefreshed { .. } => format!("no refresh within {VERIFY_S} s"),
            Outcome::Lost => format!("write lost {MAX_WRITES} times, gave up"),
            Outcome::Unclear { .. } => "unclear: lost write or refresh".into(),
            Outcome::Changed => "unverified: object changed after the write".into(),
        }
    }

    /// One or two plain lines for the console.
    fn report(&self) -> String {
        match self {
            Outcome::Skipped(why) => format!("not written: {why}"),
            Outcome::Refreshed { ms, before, after } => format!(
                "refreshed after {ms} ms\nblock list in game: {before} -> {after} account(s)"
            ),
            Outcome::NotRefreshed { timer } => format!(
                "not refreshed within {VERIFY_S} s (timer now {})",
                timer.map_or("unreadable".into(), |t| format!("{t:.2} s"))
            ),
            Outcome::Lost => {
                format!("the game overwrote the timer each time ({MAX_WRITES} writes); gave up")
            }
            Outcome::Unclear { timer } => format!(
                "can't tell whether the write was lost or the game refreshed (timer now {timer:.2} s); not retried"
            ),
            Outcome::Changed => {
                "the block-list object moved or stopped validating after the write; result unknown"
                    .into()
            }
        }
    }
}

/// `ds3sm-cli act block-refresh`. Every attempt is logged.
pub fn run(guard: &Guarded) -> Result<()> {
    match attempt(guard) {
        Ok(outcome) => {
            log(ACTION, &outcome.log_text());
            println!("{}", outcome.report());
            Ok(())
        }
        Err(e) => {
            // The outer context only: inner errors can carry an address.
            log(ACTION, &format!("aborted: {e}"));
            Err(e)
        }
    }
}

/// The checks, the write and the verification. `Err` means nothing was
/// written by the failing step (or the write itself failed).
fn attempt(_: &Guarded) -> Result<Outcome> {
    let game = Game::attach().context("game not attached")?;
    let first = find(&game)?;
    // The count only: account IDs are never printed.
    println!(
        "block list in game: {} account(s), next refresh in {:.0} s",
        first.count,
        (first.header.period - first.header.timer).max(0.0)
    );
    if let Plan::Skip(why) = plan(&first.header) {
        return Ok(Outcome::Skipped(why));
    }

    let deadline = Instant::now() + Duration::from_secs(VERIFY_S);
    for _ in 0..MAX_WRITES {
        let (before, written) = match write_timer(&game, first.addr)? {
            Written::Done { before, value } => (before, value),
            Written::Skip(why) => return Ok(Outcome::Skipped(why)),
        };
        let written_at = Instant::now();
        let mut adopted = false;
        let mut timer = None;
        // The first read comes straight after the write.
        loop {
            match game.block_object() {
                Some(o) if o.addr != first.addr => return Ok(Outcome::Changed),
                Some(o) => {
                    let now = o.header.timer;
                    timer = Some(now);
                    match classify(before, written, now, adopted, written_at.elapsed()) {
                        Verify::Pending { adopted: a } => adopted |= a,
                        Verify::Refreshed => {
                            return Ok(Outcome::Refreshed {
                                ms: written_at.elapsed().as_millis(),
                                before: first.count,
                                after: o.count,
                            });
                        }
                        Verify::Lost => break,
                        Verify::Unclear => return Ok(Outcome::Unclear { timer: now }),
                    }
                }
                // Not readable this time (e.g. the list mid-append): read
                // again at the next poll.
                None => {}
            }
            if Instant::now() >= deadline {
                return Ok(Outcome::NotRefreshed { timer });
            }
            std::thread::sleep(POLL);
        }
    }
    Ok(Outcome::Lost)
}

/// The block-list object, found and validated (step 3).
fn find(game: &Game) -> Result<BlockObject> {
    game.block_object()
        .context("block list not found in the game")
}

/// One guarded write without the verification, for the monitor
/// (`monitor/hooks_actions.rs`): the steps of [`attempt`] up to the write
/// (find, [`plan`], [`write_timer`]), returning at once. The monitor must
/// not wait, and its own once-a-second read of the list shows the result
/// (the `game_block_list <count> refresh` event).
pub fn write_once(_: &Guarded, game: &Game) -> Result<Written> {
    let first = find(game)?;
    if let Plan::Skip(why) = plan(&first.header) {
        return Ok(Written::Skip(why));
    }
    write_timer(game, first.addr)
}

/// The result of one guarded write.
pub enum Written {
    /// `value` was written over the timer `before`.
    Done { before: f32, value: f32 },
    /// The fresh read says not to write.
    Skip(String),
}

/// Open a writer, re-read and re-validate the object (same address, still
/// validates, plan still says write) and write the timer; the writer is
/// dropped on return. Any failed check aborts without writing.
fn write_timer(game: &Game, addr: u64) -> Result<Written> {
    let writer = Writer::open(game.pid).context("write handle not opened")?;
    let fresh: BlockObject = match game.block_object() {
        Some(o) if o.addr == addr => o,
        _ => bail!("object changed"),
    };
    let value = match plan(&fresh.header) {
        Plan::Write { value } => value,
        Plan::Skip(why) => return Ok(Written::Skip(why)),
    };
    let at = addr
        .checked_add(bl::TIMER as u64)
        .context("timer address out of range")?;
    writer
        .write(at, &value.to_le_bytes())
        .context("timer write failed")?;
    drop(writer);
    Ok(Written::Done {
        before: fresh.header.timer,
        value,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A validated-shape header with `timer`; the list fields are unused by
    /// the decision.
    fn header(timer: f32) -> BlockHeader {
        let mut b = [0u8; bl::HEADER];
        let begin = 0x1_0000_0040u64;
        b[bl::BEGIN..bl::BEGIN + 8].copy_from_slice(&begin.to_le_bytes());
        b[bl::END..bl::END + 8].copy_from_slice(&begin.to_le_bytes());
        b[bl::CAP_END..bl::CAP_END + 8].copy_from_slice(&(begin + 16_000).to_le_bytes());
        b[bl::CAPACITY_FIELD..bl::CAPACITY_FIELD + 4].copy_from_slice(&bl::CAPACITY.to_le_bytes());
        b[bl::TIMER..bl::TIMER + 4].copy_from_slice(&timer.to_le_bytes());
        b[bl::PERIOD..bl::PERIOD + 4].copy_from_slice(&bl::PERIOD_S.to_le_bytes());
        crate::game::decode_block_list(&b, 0x1_0000_0000).expect("valid header")
    }

    #[test]
    fn plan_writes_just_under_the_period() {
        assert_eq!(plan(&header(0.0)), Plan::Write { value: 299.0 });
        assert_eq!(plan(&header(120.5)), Plan::Write { value: 299.0 });
        assert_eq!(plan(&header(298.99)), Plan::Write { value: 299.0 });
    }

    #[test]
    fn plan_skips_when_the_refresh_is_already_due() {
        for t in [299.0, 299.5, 300.0, 304.9] {
            assert!(
                matches!(plan(&header(t)), Plan::Skip(ref s) if s.starts_with("refresh already due")),
                "{t}"
            );
        }
        assert_eq!(
            plan(&header(299.5)),
            Plan::Skip("refresh already due in 0.5 s".into())
        );
        assert_eq!(
            plan(&header(302.0)),
            Plan::Skip("refresh already due in 0.0 s".into())
        );
    }

    #[test]
    fn written_values_stay_below_the_period_across_the_validated_range() {
        let max = bl::PERIOD_S + bl::TIMER_SLACK_S;
        let mut t = 0.0f32;
        while t <= max {
            let h = header(t);
            if let Plan::Write { value } = plan(&h) {
                assert!(value.is_finite() && value >= 0.0 && value < h.period, "{t}");
                assert!(h.timer < value, "{t}");
            }
            t += 0.25;
        }
    }

    #[test]
    fn plan_never_writes_for_a_bad_period() {
        let mut h = header(10.0);
        for p in [0.5, f32::NAN, f32::INFINITY] {
            h.period = p;
            assert!(matches!(plan(&h), Plan::Skip(_)), "{p}");
        }
    }

    const W: f32 = 299.0;
    const SOON: Duration = Duration::from_millis(50);
    const LATE: Duration = Duration::from_secs(2);

    #[test]
    fn taken_writes_are_pending_until_the_reset() {
        assert_eq!(
            classify(120.0, W, W, false, SOON),
            Verify::Pending { adopted: false }
        );
        assert_eq!(
            classify(120.0, W, 299.4, false, LATE),
            Verify::Pending { adopted: true }
        );
        // After an adopted read, any value below the write is the reset,
        // even one above `before`.
        assert_eq!(classify(0.2, W, 0.6, true, LATE), Verify::Refreshed);
        assert_eq!(classify(120.0, W, 0.4, true, LATE), Verify::Refreshed);
    }

    #[test]
    fn a_timer_below_its_old_value_is_a_reset() {
        assert_eq!(classify(120.0, W, 0.5, false, LATE), Verify::Refreshed);
        assert_eq!(classify(120.0, W, 119.9, false, SOON), Verify::Refreshed);
    }

    #[test]
    fn a_timer_counting_on_from_its_old_value_is_a_lost_write() {
        assert_eq!(classify(120.0, W, 120.0, false, SOON), Verify::Lost);
        assert_eq!(classify(120.0, W, 120.1, false, SOON), Verify::Lost);
        // Small `before`: still lost within the lead (no refresh possible).
        assert_eq!(classify(0.2, W, 0.3, false, SOON), Verify::Lost);
    }

    #[test]
    fn a_late_first_sighting_with_a_small_timer_is_unclear() {
        // Never seen adopted and over LEAD_S since the write: 1.5 could be
        // 0.2 + 1.3 s (lost) or 1.5 s after a reset.
        assert_eq!(classify(0.2, W, 1.5, false, LATE), Verify::Unclear);
    }

    #[test]
    fn log_texts_carry_no_numbers_but_counts_and_times() {
        let r = Outcome::Refreshed {
            ms: 1040,
            before: 3,
            after: 4,
        };
        assert_eq!(r.log_text(), "refreshed 1040 ms, count 3 -> 4");
        assert_eq!(
            Outcome::NotRefreshed { timer: Some(304.0) }.log_text(),
            "no refresh within 5 s"
        );
        assert_eq!(
            Outcome::Skipped("refresh already due in 0.5 s".into()).log_text(),
            "skipped: refresh already due in 0.5 s"
        );
    }
}
