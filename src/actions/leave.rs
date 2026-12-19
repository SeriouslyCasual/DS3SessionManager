//! `ds3sm-cli act leave`: leave the current multiplayer session by calling the
//! game's own leave function once.
//!
//! The game has `bool leave(SprjSessionManager* this)` (Win64, one argument
//! in `rcx`). For session states 0, 2 and 5 it returns 0 and does nothing;
//! otherwise it sets the state to 7 (leaving) and tears the session down.
//! Its calling convention is a thread start routine's, so the function is
//! started directly as a new thread with the manager object as the
//! parameter (`proccall::Target::call_once`): no code stub, no allocation,
//! no write.
//! The firewall-based `ds3sm-cli leave` stays the read-only build's way out.
//!
//! The function is found by its call sites, never by a fixed address
//! (`Game::leave_function`). The result is verified by reading the session
//! role until it reaches "none".

use super::{Guarded, log};
use crate::game::{Game, SessionRole};
use crate::proccall::{self, CallResult};
use anyhow::{Context, Result};
use std::time::{Duration, Instant};

/// The action's name in the log.
const ACTION: &str = "leave";
/// How long the call's thread is waited for.
const CALL_WAIT: Duration = Duration::from_secs(3);
/// How long the session role is watched after the call.
const VERIFY_S: u64 = 15;
/// Time between verification reads.
const POLL: Duration = Duration::from_millis(100);

/// Whether leaving may be attempted: only as host or client (returned).
/// Otherwise the monitor falls back to the firewall leave, which never
/// touches the game. A loading screen does not refuse.
fn may_leave(role: Option<SessionRole>) -> Result<SessionRole, String> {
    match role {
        Some(r @ (SessionRole::Host | SessionRole::Client)) => Ok(r),
        Some(SessionRole::None) => Err("not in a session".into()),
        Some(SessionRole::Creating) => Err("still creating the session".into()),
        Some(SessionRole::Joining) => Err("still joining".into()),
        Some(SessionRole::Leaving) => Err("already leaving".into()),
        Some(r @ (SessionRole::Failed(_) | SessionRole::Unknown(_))) => {
            Err(format!("session state {}", r.label()))
        }
        None => Err("session state unreadable".into()),
    }
}

/// The game read before a call (steps 3 and 4): the leave function and
/// the session role.
pub struct Checked {
    func: u64,
    role: Option<SessionRole>,
}

/// Everything the call needs (step 5 passed).
pub struct Ready {
    func: u64,
    manager: u64,
    /// Host or client.
    pub role: SessionRole,
}

/// Steps 3 and 4: the function (resolved at attach; the error is "leave
/// function not found: <check>", no address), then the role. Shared by
/// `act leave` and the monitor.
pub fn check(game: &Game) -> Result<Checked> {
    let func = game.leave_function().map_err(anyhow::Error::msg)?;
    Ok(Checked {
        func: func.addr,
        role: game.session_role(),
    })
}

impl Checked {
    /// [`may_leave`] (`Ok(Err(why))`: refused), then step 5, the manager
    /// object read immediately before the call.
    pub fn ready(&self, game: &Game) -> Result<Result<Ready, String>> {
        let role = match may_leave(self.role) {
            Ok(role) => role,
            Err(why) => return Ok(Err(why)),
        };
        let manager = game
            .session_manager()
            .context("session manager not readable")?;
        Ok(Ok(Ready {
            func: self.func,
            manager,
            role,
        }))
    }
}

/// The role read again immediately before the call: still host or client,
/// or the call is not made (the session may have ended or begun leaving
/// since [`check`]; fail closed).
fn still_in_session(role: Option<SessionRole>) -> Result<(), String> {
    match role {
        Some(SessionRole::Host | SessionRole::Client) => Ok(()),
        other => Err(format!(
            "not called: session role changed to {} before the call",
            role_text(other)
        )),
    }
}

/// The session manager object and the role read again immediately before
/// the call: the role still host or client ([`still_in_session`], judged
/// first) and the object still the one the call passes (`ready`, read at
/// step 5), or the call is not made (fail closed).
fn still_ready(manager: Option<u64>, role: Option<SessionRole>, ready: u64) -> Result<(), String> {
    still_in_session(role)?;
    if manager != Some(ready) {
        return Err("not called: session manager changed before the call".into());
    }
    Ok(())
}

/// The process the call's handle names is the one the reader read: both
/// start times known and equal, or the call is not made (the game's process
/// ID may have been used again by another process; fail closed).
fn same_process(read: Option<u64>, call: Option<u64>) -> Result<(), String> {
    match (read, call) {
        (Some(r), Some(c)) if r == c => Ok(()),
        (Some(_), Some(_)) => Err("not called: the game's process changed before the call".into()),
        _ => Err("not called: the game's process start time is unreadable".into()),
    }
}

/// How the call ended, judged ([`judge`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Called {
    /// The function returned one of its documented values, 0 or 1.
    Returned(u8),
    /// The thread ended with any other code (the whole exit code): not a
    /// result the function gives, so not taken as one.
    Unexpected(u32),
    /// The thread was still running after the wait (left alone, never
    /// terminated).
    StillRunning,
    /// The game's process had ended when the wait was over: the exit code
    /// was the process's, and the call may have caused the end.
    ProcessExited,
}

/// [`Called`] from the thread's end. The function returns a byte (0 or 1)
/// in the low byte of the thread's exit code; the bytes above it are not
/// part of the result and may hold anything. Any other low byte is not a
/// value the function returns.
fn judge(r: CallResult) -> Called {
    match r {
        CallResult::Returned(code) if code as u8 <= 1 => Called::Returned(code as u8),
        CallResult::Returned(code) => Called::Unexpected(code),
        CallResult::StillRunning => Called::StillRunning,
        CallResult::ProcessExited => Called::ProcessExited,
    }
}

impl Called {
    /// The return value as text: `?` while the thread still ran.
    pub fn ret_text(self) -> String {
        match self {
            Called::Returned(b) => b.to_string(),
            Called::Unexpected(code) => format!("{code:#x} (unexpected)"),
            Called::StillRunning => "?".into(),
            Called::ProcessExited => "nothing (the game exited)".into(),
        }
    }
}

/// Step 7, the call, waiting up to `wait` for its thread ([`Called`]).
/// `act leave` waits [`CALL_WAIT`]; the monitor waits less, as its loop
/// must not stall, and follows the result by polling. The call's handle is
/// opened first; then the session manager and the role
/// are read once more ([`still_ready`]) and the handle's process is checked
/// to be the one read ([`same_process`]). An `Err` means the game was not
/// touched.
pub fn call(_: &Guarded, game: &Game, ready: &Ready, wait: Duration) -> Result<Called> {
    let target = proccall::Target::open(game.pid).context("call failed")?;
    let (manager, role) = game.session_manager_and_role();
    still_ready(manager, role, ready.manager).map_err(anyhow::Error::msg)?;
    same_process(game.created(), target.created()).map_err(anyhow::Error::msg)?;
    let r = target
        .call_once(ready.func, ready.manager, wait)
        .context("call failed")?;
    Ok(judge(r))
}

/// What the verification reads say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verify {
    /// The role reached "none": out of the session.
    Left,
    /// Every read so far was host or client.
    Unchanged,
    /// The role left host/client (leaving, failed, unreadable...) but has
    /// not reached "none" yet.
    Moving,
}

/// Classify one read after the call. `moved` says whether an earlier read
/// since the call was not host or client.
fn classify(role: Option<SessionRole>, moved: bool) -> Verify {
    match role {
        Some(SessionRole::None) => Verify::Left,
        Some(SessionRole::Host | SessionRole::Client) if !moved => Verify::Unchanged,
        _ => Verify::Moving,
    }
}

/// How an attempt ended (the error cases are `Err`).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Outcome {
    Refused(String),
    /// Out of the session `ms` after the call started.
    Left {
        ms: u128,
        ret: Called,
    },
    /// Left host/client but not out after [`VERIFY_S`].
    StillLeaving {
        ret: Called,
        role: Option<SessionRole>,
    },
    /// Host or client throughout: the function had no effect.
    Unchanged {
        ret: Called,
    },
    /// The game's process ended during the call: nothing to verify.
    GameExited,
}

fn role_text(role: Option<SessionRole>) -> String {
    role.map_or("unreadable".into(), SessionRole::label)
}

impl Outcome {
    /// The log text (no IDs or addresses).
    fn log_text(&self) -> String {
        match self {
            Outcome::Refused(why) => format!("refused: {why}"),
            Outcome::Left { ms, ret } => format!("left {ms} ms, returned {}", ret.ret_text()),
            Outcome::StillLeaving { .. } => format!("still leaving after {VERIFY_S} s"),
            Outcome::Unchanged { ret } => format!("no effect, returned {}", ret.ret_text()),
            Outcome::GameExited => "the game exited during the call".into(),
        }
    }

    /// One plain line for the console.
    fn report(&self) -> String {
        match self {
            Outcome::Refused(why) => format!("not called: {why}"),
            Outcome::Left { ms, ret } => format!(
                "left the session {ms} ms after the call (function returned {})",
                ret.ret_text()
            ),
            Outcome::StillLeaving { ret, role } => format!(
                "not out of the session after {VERIFY_S} s (role now {}; function returned {})",
                role_text(*role),
                ret.ret_text()
            ),
            Outcome::Unchanged { ret } => format!(
                "no effect: still in the session after {VERIFY_S} s (function returned {})",
                ret.ret_text()
            ),
            Outcome::GameExited => {
                "the game exited during the call; it may have been caused by the call".into()
            }
        }
    }
}

/// `ds3sm-cli act leave`. Every attempt is logged.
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

/// The checks, the call and the verification. `Err` before the call means
/// the game was not touched.
fn attempt(guard: &Guarded) -> Result<Outcome> {
    let game = Game::attach().context("game not attached")?;
    let checked = check(&game)?;
    let ready = match checked.ready(&game)? {
        Ok(ready) => ready,
        Err(why) => return Ok(Outcome::Refused(why)),
    };
    let players = game
        .counts()
        .map_or("unknown".into(), |(p, _)| p.to_string());
    println!(
        "calling the game's leave function: role {}, {players} player(s) in the world",
        ready.role.label()
    );

    let started = Instant::now();
    let ret = call(guard, &game, &ready, CALL_WAIT)?;
    match ret {
        Called::ProcessExited => return Ok(Outcome::GameExited),
        Called::StillRunning => println!(
            "the call's thread was still running after {} s (left alone)",
            CALL_WAIT.as_secs()
        ),
        Called::Unexpected(code) => {
            println!("the call ended with {code:#x}, not a value the function returns")
        }
        Called::Returned(_) => {}
    }

    let deadline = started + Duration::from_secs(VERIFY_S);
    let mut moved = false;
    loop {
        let role = game.session_role();
        match classify(role, moved) {
            Verify::Left => {
                return Ok(Outcome::Left {
                    ms: started.elapsed().as_millis(),
                    ret,
                });
            }
            Verify::Unchanged => {}
            Verify::Moving => moved = true,
        }
        if Instant::now() >= deadline {
            return Ok(if moved {
                Outcome::StillLeaving { ret, role }
            } else {
                Outcome::Unchanged { ret }
            });
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaving_is_allowed_only_as_host_or_client() {
        for role in [SessionRole::Host, SessionRole::Client] {
            assert_eq!(may_leave(Some(role)), Ok(role), "{role:?}");
        }
        let refused = |role| may_leave(role).unwrap_err();
        assert_eq!(refused(Some(SessionRole::None)), "not in a session");
        assert_eq!(refused(Some(SessionRole::Joining)), "still joining");
        assert_eq!(refused(Some(SessionRole::Leaving)), "already leaving");
        assert!(refused(Some(SessionRole::Creating)).contains("creating"));
        assert_eq!(
            refused(Some(SessionRole::Failed(8))),
            "session state failed (leave)"
        );
        assert_eq!(refused(Some(SessionRole::Unknown(42))), "session state ?42");
        assert_eq!(refused(None), "session state unreadable");
    }

    #[test]
    fn a_loading_screen_does_not_refuse() {
        // Only the role decides: nothing about the loading state is read or
        // asked.
        assert_eq!(may_leave(Some(SessionRole::Host)), Ok(SessionRole::Host));
        assert_eq!(
            still_ready(
                Some(0x7FF0_1234_5000),
                Some(SessionRole::Client),
                0x7FF0_1234_5000
            ),
            Ok(())
        );
    }

    #[test]
    fn the_call_needs_host_or_client_right_before_it() {
        use SessionRole as R;
        assert_eq!(still_in_session(Some(R::Host)), Ok(()));
        assert_eq!(still_in_session(Some(R::Client)), Ok(()));
        for role in [
            Some(R::None),
            Some(R::Leaving),
            Some(R::Joining),
            Some(R::Failed(8)),
            None,
        ] {
            let e = still_in_session(role).unwrap_err();
            assert!(e.starts_with("not called: "), "{e}");
        }
    }

    #[test]
    fn the_call_needs_the_same_session_manager_right_before_it() {
        use SessionRole as R;
        const SM: u64 = 0x7FF0_1234_5000;
        assert_eq!(still_ready(Some(SM), Some(R::Host), SM), Ok(()));
        assert_eq!(still_ready(Some(SM), Some(R::Client), SM), Ok(()));
        let moved = "not called: session manager changed before the call";
        for manager in [None, Some(SM + 0x10), Some(0)] {
            assert_eq!(still_ready(manager, Some(R::Host), SM), Err(moved.into()));
        }
        // The role is judged first, as before.
        assert_eq!(
            still_ready(Some(SM + 0x10), Some(R::Leaving), SM).unwrap_err(),
            "not called: session role changed to leaving before the call"
        );
        assert!(
            still_ready(None, None, SM)
                .unwrap_err()
                .contains("role changed to unreadable")
        );
    }

    #[test]
    fn the_call_needs_the_same_process_as_the_reads() {
        assert_eq!(same_process(Some(42), Some(42)), Ok(()));
        // The ID used again by a later process.
        assert_eq!(
            same_process(Some(42), Some(43)),
            Err("not called: the game's process changed before the call".into())
        );
        for (read, call) in [(None, Some(42)), (Some(42), None), (None, None)] {
            assert_eq!(
                same_process(read, call),
                Err("not called: the game's process start time is unreadable".into())
            );
        }
    }

    #[test]
    fn only_0_and_1_count_as_the_function_s_result() {
        assert_eq!(judge(CallResult::Returned(0)), Called::Returned(0));
        assert_eq!(judge(CallResult::Returned(1)), Called::Returned(1));
        // Only the low byte is the result: what lies above it is ignored.
        assert_eq!(judge(CallResult::Returned(0x101)), Called::Returned(1));
        assert_eq!(judge(CallResult::Returned(0x7F00)), Called::Returned(0));
        // An access violation's code, whose low byte is 5; a plain 2.
        for code in [0xC000_0005, 2] {
            assert_eq!(judge(CallResult::Returned(code)), Called::Unexpected(code));
        }
        assert_eq!(judge(CallResult::StillRunning), Called::StillRunning);
        assert_eq!(judge(CallResult::ProcessExited), Called::ProcessExited);
        assert_eq!(
            Called::Unexpected(0xC000_0005).ret_text(),
            "0xc0000005 (unexpected)"
        );
        assert_eq!(Called::StillRunning.ret_text(), "?");
    }

    #[test]
    fn reads_after_the_call_are_classified() {
        use SessionRole as R;
        assert_eq!(classify(Some(R::None), false), Verify::Left);
        assert_eq!(classify(Some(R::None), true), Verify::Left);
        assert_eq!(classify(Some(R::Host), false), Verify::Unchanged);
        assert_eq!(classify(Some(R::Client), false), Verify::Unchanged);
        assert_eq!(classify(Some(R::Leaving), false), Verify::Moving);
        assert_eq!(classify(Some(R::Failed(8)), false), Verify::Moving);
        assert_eq!(classify(None, false), Verify::Moving);
        // Back to host after leaving was seen: still not unchanged.
        assert_eq!(classify(Some(R::Host), true), Verify::Moving);
    }

    #[test]
    fn log_texts_carry_no_ids_or_addresses() {
        assert_eq!(
            Outcome::Left {
                ms: 420,
                ret: Called::Returned(1)
            }
            .log_text(),
            "left 420 ms, returned 1"
        );
        assert_eq!(
            Outcome::StillLeaving {
                ret: Called::Returned(1),
                role: Some(SessionRole::Leaving)
            }
            .log_text(),
            "still leaving after 15 s"
        );
        assert_eq!(
            Outcome::Unchanged {
                ret: Called::Returned(0)
            }
            .log_text(),
            "no effect, returned 0"
        );
        assert_eq!(
            Outcome::Unchanged {
                ret: Called::StillRunning
            }
            .log_text(),
            "no effect, returned ?"
        );
        assert_eq!(
            Outcome::GameExited.log_text(),
            "the game exited during the call"
        );
        assert_eq!(
            Outcome::Refused("still joining".into()).log_text(),
            "refused: still joining"
        );
    }
}
