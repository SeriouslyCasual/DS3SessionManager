//! Steamworks access: who the player is connected to, and the state of each connection.
//!
//! # Technique
//!
//! (Documented by DS3ConnectionInfo; reimplemented here, no code copied.)
//! 1. Initialise the Steam API in **this** process using Dark Souls III's AppID
//!    (374320), so Steam treats this program as part of the running game.
//! 2. List Steam's "coplay" list ("recently played with") via
//!    `ISteamFriends::GetCoplayFriend`. DS3 adds players there when you meet
//!    them.
//! 3. Ask `ISteamNetworking::GetP2PSessionState` (Steam's older P2P API,
//!    which DS3 uses) about each candidate. Players with an active or
//!    connecting session are the game's current peers. The monitor adds
//!    candidates the coplay list misses: every blocked account and every
//!    Steam ID in the game's slots (`active_peers_with`).
//!
//! Why can a *second* program see the game's sessions? Valve doesn't document
//! it. Both programs talk to the same Steam client under the same AppID, and
//! Steam appears to share session state between them. It's an observed
//! behaviour, which the project's first experiment checks.
//!
//! Footprint: this module never touches the game process. It only talks to
//! the local Steam client through Steam's own library.
//!
//! # Rust concepts: FFI and `unsafe`
//!
//! Steam's library (`steam_api64.dll`) has a C interface. Calling C from Rust
//! is called **FFI** (Foreign Function Interface). The `steamworks-sys` crate
//! contains auto-generated Rust *declarations* of Steam's C functions, which
//! are imported as `sys`.
//!
//! The compiler can't verify what C code does with pointers, so every call is
//! wrapped in `unsafe { ... }`. That's the programmer promising the rules are followed,
//! and each block has a `// SAFETY:` comment saying why. `*mut T` is a *raw
//! pointer*: unlike `&T`, it can be null, it isn't checked by the borrow
//! checker, and using it requires `unsafe`.

use crate::model::{P2PState, SteamId};
use crate::view::AvatarImage;
use anyhow::{Result, bail};
use std::collections::HashSet;
use std::ffi::CStr;
use std::net::{Ipv4Addr, SocketAddrV4};
use steamworks_sys as sys;

/// Dark Souls III's Steam application ID.
pub const DS3_APP_ID: u32 = 374320;

/// Sets the environment variables Steam reads to pick the AppID.
///
/// # Safety
/// Must be called before any other thread is started (it calls
/// `std::env::set_var`).
pub unsafe fn set_app_id_env(app_id: u32) {
    let v = app_id.to_string();
    // SAFETY: the caller guarantees no other threads exist yet.
    unsafe {
        std::env::set_var("SteamAppId", &v);
        std::env::set_var("SteamGameId", &v);
    }
}

/// Largest avatar side accepted. Steam's medium avatar is 64x64; anything
/// far bigger means a wrong answer, not a picture.
const AVATAR_MAX_SIDE: u32 = 256;

/// Bytes needed for a `w` x `h` RGBA image, or `None` if a side is 0 or
/// above [`AVATAR_MAX_SIDE`].
fn avatar_len(w: u32, h: u32) -> Option<usize> {
    let ok = |s: u32| (1..=AVATAR_MAX_SIDE).contains(&s);
    (ok(w) && ok(h)).then(|| w as usize * h as usize * 4)
}

/// A live connection to the Steam client.
///
/// It holds the four Steam "interface" pointers the program uses. `Steam` is created
/// by `init()` and shuts the API down in `Drop`. Raw pointers are neither
/// `Send` nor `Sync`, so the compiler automatically stops this struct from
/// being moved to another thread. That suits Steam, which expects calls
/// from one thread.
pub struct Steam {
    friends: *mut sys::ISteamFriends,
    networking: *mut sys::ISteamNetworking,
    user: *mut sys::ISteamUser,
    // Image size and pixel access, for avatars.
    utils: *mut sys::ISteamUtils,
    // Steam IDs whose names have already been requested from Steam, so each is requested once.
    requested_names: HashSet<u64>,
    /// What reached this program's own Steam connection (`Inbox`).
    inbox: std::cell::RefCell<Inbox>,
}

/// Steam's callback number of `ValidateAuthTicketResponse_t`, the answer to
/// a ticket check: who owns the copy a player runs.
const VALIDATE_AUTH_TICKET: i32 = 143;

/// Validations kept until taken: the monitor takes them every poll, and a
/// command that never does (`probe`, a leave) keeps no more than this (the
/// newest are dropped past it).
const INBOX_CAP: usize = 256;

/// One ticket validation as Steam delivers it: the player, the result
/// (0 = OK) and the owner of the copy (the lender of a shared one). Read
/// as delivered; `lender.rs` decides what it means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Validation {
    pub player: u64,
    pub result: i32,
    pub owner: u64,
}

/// What reached this program's own Steam connection. This program runs
/// under the game's AppID, and Steam delivers the game's ticket validations
/// (callback 143) to its connection too, when a player joins. They tell who
/// owns each player's copy (`lender.rs`), so callbacks are taken one by one
/// (Steam's manual dispatch).
#[derive(Default)]
struct Inbox {
    /// Validations not yet taken by the monitor.
    validations: Vec<Validation>,
}

/// The fields of a `ValidateAuthTicketResponse_t` (20 bytes, packed: the
/// player's ID, the result, the owner's ID); `None` when `b` is shorter.
fn parse_validation(b: &[u8]) -> Option<Validation> {
    Some(Validation {
        player: u64::from_le_bytes(b.get(0..8)?.try_into().ok()?),
        result: i32::from_le_bytes(b.get(8..12)?.try_into().ok()?),
        owner: u64::from_le_bytes(b.get(12..20)?.try_into().ok()?),
    })
}

impl Steam {
    /// Initialise the Steam API. Call [`set_app_id_env`] first.
    // Steps:
    //   1. `SteamAPI_InitFlat` connects to the running Steam client. On failure,
    //      Steam writes a C string (bytes ending in 0) into a 1024-byte buffer.
    //      `CStr::from_ptr` reads up to that 0, and `to_string_lossy` turns it into
    //      Rust text.
    //   2. Fetch the interface pointers (the `_v018` suffixes are API versions).
    //   3. Check none are null before storing them. Never trust a C pointer blindly.
    // `bail!` (from anyhow) means "return this error now".
    pub fn init() -> Result<Self> {
        let mut err: sys::SteamErrMsg = [0; 1024];
        // SAFETY: FFI call with a valid, writable 1024-byte error buffer.
        let res = unsafe { sys::SteamAPI_InitFlat(&mut err) };
        if res != sys::ESteamAPIInitResult::k_ESteamAPIInitResult_OK {
            // SAFETY: Steam writes a NUL-terminated string into `err`.
            let msg = unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy();
            bail!("SteamAPI_InitFlat failed ({res:?}): {msg}. Is Steam running and logged in?");
        }
        // SAFETY: the accessors are valid after a successful init.
        let (friends, networking, user, utils) = unsafe {
            (
                sys::SteamAPI_SteamFriends_v018(),
                sys::SteamAPI_SteamNetworking_v006(),
                sys::SteamAPI_SteamUser_v023(),
                sys::SteamAPI_SteamUtils_v010(),
            )
        };
        if friends.is_null() || networking.is_null() || user.is_null() || utils.is_null() {
            // SAFETY: init succeeded, so shutdown is valid.
            unsafe { sys::SteamAPI_Shutdown() };
            bail!("Steam interfaces unavailable (friends/networking/user/utils returned null)");
        }
        // Callbacks are fetched by hand from here on (`Inbox`). Nothing in
        // this program registers a callback, so nothing else changes.
        // SAFETY: called once, after a successful init, as Steam requires.
        unsafe { sys::SteamAPI_ManualDispatch_Init() };
        Ok(Self {
            friends,
            networking,
            user,
            utils,
            requested_names: HashSet::new(),
            inbox: Default::default(),
        })
    }

    /// Pump Steam callbacks by hand (Steam's manual dispatch) and keep the
    /// ticket validations that arrive (`Inbox`).
    // Steam answers some requests asynchronously (e.g. a player's name
    // arriving later). Pumping regularly lets those answers be processed:
    // the persona-name cache fills under manual dispatch too.
    pub fn run_callbacks(&self) {
        let mut inbox = self.inbox.borrow_mut();
        // SAFETY: Steam is initialised for the lifetime of `self` and manual
        // dispatch was switched on in `init`. Each message is read while it
        // is valid (before `FreeLastCallback`), within its stated length.
        unsafe {
            let pipe = sys::SteamAPI_GetHSteamPipe();
            sys::SteamAPI_ManualDispatch_RunFrame(pipe);
            let mut msg: sys::CallbackMsg_t = std::mem::zeroed();
            while sys::SteamAPI_ManualDispatch_GetNextCallback(pipe, &mut msg) {
                if msg.m_iCallback == VALIDATE_AUTH_TICKET
                    && !msg.m_pubParam.is_null()
                    && msg.m_cubParam >= 20
                {
                    let bytes = std::slice::from_raw_parts(msg.m_pubParam, 20);
                    if let Some(v) = parse_validation(bytes)
                        && inbox.validations.len() < INBOX_CAP
                    {
                        inbox.validations.push(v);
                    }
                }
                sys::SteamAPI_ManualDispatch_FreeLastCallback(pipe);
            }
        }
    }

    /// The ticket validations that reached this program's own Steam
    /// connection since the last call (`Inbox`).
    pub fn validations(&self) -> Vec<Validation> {
        std::mem::take(&mut self.inbox.borrow_mut().validations)
    }

    pub fn local_id(&self) -> SteamId {
        // SAFETY: `user` is a valid interface pointer.
        SteamId(unsafe { sys::SteamAPI_ISteamUser_GetSteamID(self.user) })
    }

    /// All players on the coplay list (any game, any age).
    // Steam exposes the list as "count" + "get item i". `.max(0)` guards
    // against a negative count, then `(0..n).map(...).collect()` builds a Vec by
    // calling GetCoplayFriend for each index.
    pub fn coplay_list(&self) -> Vec<SteamId> {
        // SAFETY: `friends` is a valid interface pointer.
        let n = unsafe { sys::SteamAPI_ISteamFriends_GetCoplayFriendCount(self.friends) };
        (0..n.max(0))
            .map(|i| {
                // SAFETY: index is within [0, count).
                SteamId(unsafe { sys::SteamAPI_ISteamFriends_GetCoplayFriend(self.friends, i) })
            })
            .collect()
    }

    /// `GetP2PSessionState` for one peer. `None` means Steam has no session
    /// with that peer for this AppID.
    // Steps:
    //   1. Make a zeroed `P2PSessionState_t` for Steam to fill in.
    //      `std::mem::zeroed()` is unsafe in general, but fine for a plain C struct
    //      of integers.
    //   2. Pass a pointer to it (`&mut st` coerces to `*mut`). `false` means
    //      "no session with this player".
    //   3. Convert into the friendlier `P2PState`: `u8` flags become `bool`, and
    //      an IP of 0 becomes `None` via `bool::then`, which gives `Some(...)` only
    //      if the condition is true.
    pub fn p2p_state(&self, id: SteamId) -> Option<P2PState> {
        // SAFETY: P2PSessionState_t is plain old data; zero is a valid value.
        let mut st: sys::P2PSessionState_t = unsafe { std::mem::zeroed() };
        // SAFETY: valid interface pointer and writable out-struct.
        let ok = unsafe {
            sys::SteamAPI_ISteamNetworking_GetP2PSessionState(self.networking, id.0, &mut st)
        };
        if !ok {
            return None;
        }
        // Steam reports the IP as a host-order integer, so Ipv4Addr::from(u32)
        // gives the dotted form directly. Checked live in E1.
        let remote = (st.m_nRemoteIP != 0)
            .then(|| SocketAddrV4::new(Ipv4Addr::from(st.m_nRemoteIP), st.m_nRemotePort));
        Some(P2PState {
            active: st.m_bConnectionActive != 0,
            connecting: st.m_bConnecting != 0,
            error: st.m_eP2PSessionError,
            using_relay: st.m_bUsingRelay != 0,
            bytes_queued: st.m_nBytesQueuedForSend,
            packets_queued: st.m_nPacketsQueuedForSend,
            remote,
        })
    }

    /// Coplay peers that currently have an active or connecting P2P session,
    /// also asking Steam about `extra` accounts that may be missing from the
    /// coplay list, and returning which live ones were. In a live test a
    /// blocked player who had never been met unblocked was never on the
    /// coplay list (the game doesn't add a blocked player there), so ds3sm
    /// never asked Steam about them and read "no session" while the bypass
    /// let them into the world. Asking about every blocked account and every
    /// ID the game shows closes that.
    pub fn active_peers_with(
        &self,
        extra: &[SteamId],
    ) -> (Vec<(SteamId, P2PState)>, HashSet<SteamId>) {
        let me = self.local_id();
        let coplay: HashSet<SteamId> = self.coplay_list().into_iter().collect();
        let mut ids: Vec<SteamId> = coplay.iter().copied().collect();
        ids.extend(extra.iter().filter(|id| !coplay.contains(id)));
        ids.sort();
        ids.dedup();
        let live: Vec<(SteamId, P2PState)> = ids
            .into_iter()
            .filter(|id| *id != me && id.0 != 0)
            .filter_map(|id| self.p2p_state(id).map(|s| (id, s)))
            .filter(|(_, s)| s.active || s.connecting)
            .collect();
        let off = live
            .iter()
            .map(|(id, _)| *id)
            .filter(|id| !coplay.contains(id))
            .collect();
        (live, off)
    }

    /// The accounts this account has blocked on Steam (Steam's "ignored"
    /// friends, see [`Self::i_blocked`]).
    pub fn blocked_list(&self) -> Vec<SteamId> {
        use sys::EFriendFlags as F;
        let flags = (F::k_EFriendFlagBlocked.0
            | F::k_EFriendFlagIgnored.0
            | F::k_EFriendFlagIgnoredFriend.0) as std::os::raw::c_int;
        // SAFETY: valid interface pointer; plain integer arguments and results.
        let n = unsafe { sys::SteamAPI_ISteamFriends_GetFriendCount(self.friends, flags) };
        (0..n.max(0))
            .map(|i| {
                SteamId(unsafe {
                    sys::SteamAPI_ISteamFriends_GetFriendByIndex(self.friends, i, flags)
                })
            })
            .filter(|id| id.0 != 0)
            .collect()
    }

    /// Whether **this** account has blocked `id` on Steam. Steam calls a
    /// block "ignored" (`Ignored`, or `IgnoredFriend` for a blocked friend);
    /// `Blocked` is an older value kept for completeness. No Steam call says
    /// whether `id` has blocked this account.
    pub fn i_blocked(&self, id: SteamId) -> bool {
        use sys::EFriendRelationship as R;
        // SAFETY: valid interface pointer; returns a plain enum value.
        let r = unsafe { sys::SteamAPI_ISteamFriends_GetFriendRelationship(self.friends, id.0) };
        matches!(
            r,
            R::k_EFriendRelationshipIgnored
                | R::k_EFriendRelationshipIgnoredFriend
                | R::k_EFriendRelationshipBlocked
        )
    }

    /// Persona name if Steam has it cached. Asks Steam to fetch it otherwise
    /// (the name shows up on a later poll once callbacks have run).
    // Steam returns "[unknown]" (or an empty string) until it has the name
    // cached. In that case the name is requested once with RequestUserInformation; a later poll
    // will find the name. `HashSet::insert` returns true only the first time an
    // item is added, which is a neat "do this once" check.
    pub fn persona(&mut self, id: SteamId) -> Option<String> {
        // SAFETY: valid interface pointer; Steam returns a NUL-terminated
        // UTF-8 string owned by Steam, which is copied immediately.
        let name = unsafe {
            let p = sys::SteamAPI_ISteamFriends_GetFriendPersonaName(self.friends, id.0);
            (!p.is_null()).then(|| CStr::from_ptr(p).to_string_lossy().into_owned())
        };
        match name {
            Some(n) if !n.is_empty() && n != "[unknown]" => Some(n),
            _ => {
                if self.requested_names.insert(id.0) {
                    // `false` = name and avatar (`true` would fetch the name
                    // only). Still one small request to the local Steam
                    // client per new player, which fetches the avatar too.
                    // SAFETY: valid interface pointer.
                    unsafe {
                        sys::SteamAPI_ISteamFriends_RequestUserInformation(
                            self.friends,
                            id.0,
                            false,
                        )
                    };
                }
                None
            }
        }
    }

    /// The player's medium Steam avatar (64x64), if Steam has it.
    // Steps:
    //   1. `GetMediumFriendAvatar` gives an image handle: 0 = no avatar
    //      (or no data yet), -1 = still loading (Steam starts the download
    //      itself, so a later call finds it). Both give `None`.
    //   2. `GetImageSize` gives the size, checked by `avatar_len` before
    //      any buffer is made.
    //   3. `GetImageRGBA` copies the pixels into a buffer of exactly that size.
    // Avatars come through the local Steam client like names
    // (`persona` asks for both); ds3sm makes no network request of its own.
    pub fn avatar(&self, id: SteamId) -> Option<AvatarImage> {
        // SAFETY: valid interface pointer; plain integer argument and result.
        let image =
            unsafe { sys::SteamAPI_ISteamFriends_GetMediumFriendAvatar(self.friends, id.0) };
        if image <= 0 {
            return None;
        }
        let (mut width, mut height) = (0u32, 0u32);
        // SAFETY: valid interface pointer; both out-pointers are writable u32s.
        let sized = unsafe {
            sys::SteamAPI_ISteamUtils_GetImageSize(self.utils, image, &mut width, &mut height)
        };
        let len = avatar_len(width, height).filter(|_| sized)?;
        let mut rgba = vec![0u8; len];
        // SAFETY: `rgba` is writable for `len` bytes, and `len` (at most
        // 256 * 256 * 4) fits in a C int.
        let copied = unsafe {
            sys::SteamAPI_ISteamUtils_GetImageRGBA(
                self.utils,
                image,
                rgba.as_mut_ptr(),
                len as std::os::raw::c_int,
            )
        };
        copied.then_some(AvatarImage {
            width,
            height,
            rgba,
        })
    }
}

// `Drop` is Rust's destructor: it runs automatically when a `Steam` value goes
// out of scope, even if the function exits early with an error. So Steam is
// always shut down cleanly.
impl Drop for Steam {
    fn drop(&mut self) {
        // SAFETY: Steam was initialised by `init`.
        unsafe { sys::SteamAPI_Shutdown() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ticket_validation_is_twenty_packed_bytes() {
        let mut b = Vec::new();
        b.extend(76561198000000001u64.to_le_bytes());
        b.extend(0i32.to_le_bytes());
        b.extend(76561197960287930u64.to_le_bytes());
        assert_eq!(
            parse_validation(&b),
            Some(Validation {
                player: 76561198000000001,
                result: 0,
                owner: 76561197960287930,
            })
        );
        assert_eq!(parse_validation(&b[..19]), None);
    }

    #[test]
    fn avatar_sizes_are_capped() {
        assert_eq!(avatar_len(64, 64), Some(64 * 64 * 4));
        assert_eq!(avatar_len(256, 256), Some(256 * 256 * 4));
        assert_eq!(avatar_len(0, 64), None);
        assert_eq!(avatar_len(64, 257), None);
        assert_eq!(avatar_len(u32::MAX, u32::MAX), None);
    }
}
