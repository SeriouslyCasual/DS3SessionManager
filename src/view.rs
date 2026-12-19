//! What the monitor shows, as typed data: one [`Snapshot`] per poll.
//!
//! `monitor.rs` derives everything the live table needs into a `Snapshot`
//! (`monitor::snapshot`), then either prints it (`monitor::render`, the only
//! place that formats text) or hands it to a front end through
//! [`Control::snapshots`] (a [`Latest`] slot: only the newest is kept).
//! Nothing here formats: each value keeps its type, so a front end can
//! style every kind of row and alert its own way.
//!
//! Every type is `Clone + Send + Debug`, so a snapshot can cross to another
//! thread and be kept or logged there.

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::geo::NetKind;
use crate::history::Prior;
use crate::model::SteamId;
use crate::playerip::Source;
use crate::relay::{Detectors, Evidence, Role};
use crate::stats::Summary;

/// Where the monitor is in its run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    /// The game isn't running yet; the monitor checks once a second.
    #[default]
    WaitingForGame,
    /// Live: the snapshot holds the table.
    Running,
    /// The game exited; the monitor is stopping.
    GameExited,
}

/// Why a run could not go on, for the causes the user can do something
/// about. The monitor attaches it to the error where it arises
/// (`.context(StopCause::…)`), so a front end can tell the causes apart
/// (`error.downcast_ref::<StopCause>()`) and choose its own words; an error
/// without one is anything else. On the command line it is the error's
/// first line, with the detail under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopCause {
    /// The Steam client could not be reached: not running, or not signed in.
    NoSteam,
    /// Timing network packets needs administrator rights, and this process
    /// has none.
    NotElevated,
    /// The run's own file could not be opened or written.
    RunFile,
}

impl std::fmt::Display for StopCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            StopCause::NoSteam => "Steam could not be reached (is it running and signed in?)",
            StopCause::NotElevated => "ds3sm needs administrator rights to time network packets",
            StopCause::RunFile => "the run file could not be opened",
        })
    }
}

/// Everything one poll shows, in the table's order.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub phase: Phase,
    /// State of relay header reading (`on`, `off`, `paused (heavy traffic)`,
    /// `starting`).
    pub relay_header: &'static str,
    /// The lines above the table: home, your own connection, a recent
    /// common stall, a pending Ctrl+C.
    pub status: Vec<String>,
    /// Your own connection, as figures (the `status` lines hold the same
    /// as text).
    pub own: OwnConnection,
    /// One row per live Steam session.
    pub peers: Vec<PeerRow>,
    /// Players in a game slot with no Steam session, or leaving the world.
    #[cfg(feature = "game")]
    pub game_rows: Vec<GameRow>,
    /// Players in the game's connection list (proven for the game process)
    /// with no Steam session yet (none since their entry appeared) and no
    /// game slot (st `N`), sorted by
    /// Steam ID; the name once Steam gave it (`game` feature).
    #[cfg(feature = "game")]
    pub conn_rows: Vec<Who>,
    /// This player's session role (`game` feature; not in the table).
    #[cfg(feature = "game")]
    pub session_role: Option<crate::game::SessionRole>,
    /// The game's Recently Played With list, newest first (`game` feature;
    /// not in the table).
    #[cfg(feature = "game")]
    pub recent: Vec<RecentPlayer>,
    /// How this player joined the current world, and whether the game is
    /// searching for an invasion (`game` feature; not
    /// in the table).
    #[cfg(feature = "game")]
    pub join_method: Option<crate::game::JoinMethod>,
    #[cfg(feature = "game")]
    pub searching_invasion: Option<bool>,
    /// Accounts in the game's copy of this account's block list, and
    /// seconds until the game next refreshes it (`game` feature; not in
    /// the table; `None` when the list could not be read).
    #[cfg(feature = "game")]
    pub game_block_count: Option<usize>,
    #[cfg(feature = "game")]
    pub game_block_refresh_s: Option<f32>,
    /// Whether this monitor may write to and call into the game (`actions`
    /// feature: the guard passed at start and a switch is on).
    #[cfg(feature = "actions")]
    pub actions_on: bool,
    /// What the actions are doing, for an actions page (`actions` feature).
    #[cfg(feature = "actions")]
    pub actions: ActionsView,
    /// This run's "probably blocked you" marks that the player history does
    /// not keep (`blocked_me_keep` off), by Steam ID, with the name once
    /// Steam gave it: for the window's block page (`gui` feature; filled
    /// only for a front end).
    #[cfg(feature = "gui")]
    pub blocked_me_run: Vec<(Who, crate::blockedme::Mark)>,
    /// While waiting for the game: the Steam client is not running (the
    /// game cannot start without it).
    pub steam_missing: bool,
    /// Alerts and notes below the table, in display order.
    pub alerts: Vec<Alert>,
    /// The relay details of each relayed player.
    pub relays: Vec<RelayDetail>,
    /// steam.exe endpoints at game rate that no session claims (only while
    /// a player is relayed).
    pub unattributed_relay: Vec<UnclaimedRelay>,
    /// The game's own endpoints that no session claims.
    pub other_endpoints: Vec<OtherEndpoint>,
    /// A "leave session" in progress (`Command::Leave`).
    pub leaving: Option<LeaveView>,
    /// The thorough check (`Command::ThoroughCheck`): running, or its result
    /// for 60 s after it finished.
    pub check: Option<CheckView>,
    /// Temporary Steam blocks (`tempblock.rs`), by Steam ID.
    pub temp_blocks: Vec<TempBlockView>,
    /// The accounts this account has blocked on Steam, by Steam ID, each
    /// with its name once Steam gave it. For a front end's block page:
    /// filled only when one takes snapshots.
    pub steam_blocks: Arc<Vec<Who>>,
    /// The accounts in the game's copy of this account's block list
    /// (`None`: not read). Filled only for a front end.
    pub game_blocked: Option<Arc<HashSet<SteamId>>>,
    /// Why this run has no player history (`None`: it has one): the local
    /// block list and address blocks are then not enforced, and nothing is
    /// remembered. Set once at the run's start.
    pub history_off: Option<String>,
    /// The settings read only at the run's start, as this run took them
    /// (`None` until the game was found and they were read).
    pub started: Option<StartedWith>,
}

/// The start-only settings as a run took them: a front end compares them
/// with the settings file to tell that a change waits for the next run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StartedWith {
    /// Following Steam's TCP fallback (`tcp_fallback`, `--no-tcp`).
    pub tcp_fallback: bool,
    /// The game reader on (`read_game`, `--no-game`; `game` feature).
    #[cfg(feature = "game")]
    pub read_game: bool,
}

/// Your own connection over the last 30 s: the probes of your router and
/// of a Valve relay (`baseline.rs`), and the last time several players
/// stalled together.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OwnConnection {
    /// `None`: not probed (the baseline is off, or no probe yet).
    pub router: Option<ProbeView>,
    pub relay: Option<ProbeView>,
    /// The site code of the relay probed, when it is a known Valve site.
    pub relay_site: Option<&'static str>,
    /// Shown while it lasts and for 60 s after.
    pub stall: Option<StallView>,
}

/// The recent probes of one target.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProbeView {
    /// Typical answer time, ms (`None`: nothing answered).
    pub median_ms: Option<f64>,
    pub lost: usize,
    pub sent: usize,
    /// The newest probes one by one, oldest first (empty places first), so
    /// a front end that misses a poll still sees each probe.
    pub newest: [Option<ProbeSample>; ProbeView::NEWEST],
}

impl ProbeView {
    /// How many of the newest probes a snapshot carries (one is sent a
    /// second).
    pub const NEWEST: usize = 4;
}

/// One probe: when it was sent and how long its answer took.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProbeSample {
    pub at_ns: i128,
    /// `None`: no answer.
    pub ms: Option<f64>,
}

/// Several players stalling at the same moment, and what your own
/// connection did meanwhile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StallView {
    pub players: usize,
    /// Seconds since it began.
    pub secs_ago: i128,
    /// Still going on.
    pub active: bool,
    pub verdict: crate::baseline::Verdict,
}

/// A temporary Steam block and how far it has got.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TempBlockView {
    pub who: Who,
    pub state: crate::tempblock::Stage,
    /// When it reached that state.
    pub since_ns: i128,
}

/// A "leave session" in progress: Steam's peer-to-peer traffic is cut until
/// Steam lets go of the players (`leave.rs`).
#[derive(Clone, Debug)]
pub struct LeaveView {
    pub since_ns: i128,
    /// The players being cut, as they were when the leave started.
    pub peers: Vec<Who>,
}

/// The thorough check of your own connection (`baseline::burst`).
#[derive(Clone, Debug)]
pub enum CheckView {
    Running {
        since_ns: i128,
    },
    Done {
        results: Vec<crate::baseline::BurstResult>,
        verdict: crate::baseline::CheckVerdict,
        at_ns: i128,
    },
}

/// A player as alerts name them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Who {
    pub steam_id: SteamId,
    /// Steam persona name, once Steam has sent it.
    pub name: Option<String>,
}

/// Steam's session state, with the monitor's own "unseen" check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    Active,
    /// Active, but no UDP has arrived from the player for a while
    /// (`monitor::path_unseen`).
    Unseen,
    Connecting,
    /// Neither active nor connecting.
    Ended,
}

/// How the session travels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayKind {
    Direct,
    /// Relayed by the deciding detectors, relay endpoints not found.
    FlagOnly,
    /// Relayed, relay endpoints inferred from the traffic.
    Relayed,
    /// On Steam's TCP fallback: direct, measured from TCP.
    Tcp,
}

/// The loss column.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Loss {
    /// Share of connectivity checks with no reply, percent (`None` while
    /// unknown or held back on a shared relay endpoint).
    NoReply(Option<f64>),
    /// On the TCP fallback: share of outbound segments resent, percent.
    TcpResend(Option<f64>),
}

/// Labels added to the player's place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceTag {
    /// The address is a VPN, datacenter or satellite network's.
    Network(NetKind),
    /// The address has carried several players (a shared exit).
    SharedExit,
    /// The direct ping is far above the fiber bound for the distance.
    Inflated,
    /// The two GeoIP databases disagree.
    Uncertain,
}

/// A picture as raw pixels: `width * height` pixels, four bytes each (red,
/// green, blue, alpha). A player's Steam avatar is 64 by 64.
#[derive(Clone, PartialEq, Eq)]
pub struct AvatarImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

// The pixels would drown a log line: only the size is printed.
impl std::fmt::Debug for AvatarImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AvatarImage({}x{})", self.width, self.height)
    }
}

/// One table row: a live Steam session.
#[derive(Clone, Debug)]
pub struct PeerRow {
    pub steam_id: SteamId,
    pub name: Option<String>,
    pub state: SessionState,
    /// Blocked on Steam or by ds3sm (its list, a linked account, an
    /// address block).
    pub blocked: bool,
    pub relay: RelayKind,
    /// What each relay detector says.
    pub evidence: Evidence,
    /// RTT statistics, ms (from TCP on the fallback).
    pub rtt: Option<Summary>,
    /// Inbound stream jitter, ms.
    pub jitter_ms: Option<f64>,
    pub loss: Loss,
    pub pps_in: Option<f64>,
    pub pps_out: Option<f64>,
    /// The player's rough place: country and province/state.
    pub place: Option<String>,
    /// The same place with its names in full ("France, Île-de-France"), for
    /// a front end with the room for it (the command line keeps the short
    /// form, so a build without a window never reads this).
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub place_name: Option<String>,
    pub tags: Vec<PlaceTag>,
    /// The Valve relay in use (site code and city).
    pub relay_place: Option<String>,
    /// To the player's place.
    pub distance_km: Option<f64>,
    pub bound_ms: Option<f64>,
    /// Typical ping over the fiber bound.
    pub infl: Option<f64>,
    /// The typical ping is below the fiber bound: GeoIP's place can't be
    /// the player's.
    pub place_ruled_out: bool,
    /// The player's Steam avatar, once Steam has it. Filled only for a
    /// front end (the command line shows none).
    pub avatar: Option<Arc<AvatarImage>>,
    /// RTT samples taken for the player so far, UDP and TCP: goes up by one
    /// with each new sample, so a graph can tell a new sample from the
    /// same value again. For a front end (the command line doesn't read it).
    #[allow(dead_code)]
    pub rtt_seq: u64,
    /// Who owns the player's copy of the game, for a front end (the
    /// command line shows the shared-copy note below the table instead).
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub owner: OwnerState,
    /// The game's view of the player (`game` feature).
    #[cfg(feature = "game")]
    pub character: CharState,
}

/// Who owns a live session's player's copy of the game, from Steam's own
/// answer to the player's ticket check (`lender.rs`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnerState {
    /// Not read (yet), or not found this session.
    Unknown,
    /// The player owns the game.
    OwnsGame,
    /// A Family Sharing copy lent by `lender` (its last known Steam name
    /// from the player history, when there is one); `remembered`: known
    /// only from the player history (an earlier run), no sighting this run.
    SharedBy { lender: Who, remembered: bool },
    /// Steam's ticket check failed with this result code (1-5, 7-9:
    /// `EAuthSessionResponse`, for example 2 no licence or expired, 3 VAC
    /// banned, 4 logged in elsewhere). Never 6, the normal end of an auth
    /// session.
    TicketFailed(i32),
}

/// The game's view of a live session's player (`game` feature).
#[cfg(feature = "game")]
#[derive(Clone, Debug)]
pub enum CharState {
    /// The game reader isn't attached.
    NotRead,
    /// No slot holds the player; whether one did this session.
    Unmatched { was_in_world: bool },
    /// The player's slot.
    InWorld(Box<crate::game::SessionPlayer>),
    /// The slot the game's connection list matches with the session while
    /// the slot reports another ID (`gameview::ConnMatch`; exact, shown
    /// with its own mark).
    Altered(Box<crate::game::SessionPlayer>),
    /// A slot paired with the session by timing: the game lists the player
    /// under another ID (`gameview::Pairing`; an inference, display only).
    Paired(Box<crate::game::SessionPlayer>),
}

/// A player the game has that the table has no session row for.
#[cfg(feature = "game")]
#[derive(Clone, Debug)]
pub struct GameRow {
    pub player: Box<crate::game::SessionPlayer>,
    /// `false`: in a slot with no Steam session and not paired with one by
    /// timing (st `G`); `true`: the session (the slot's own, or the one
    /// paired with it) just ended while the slot is still filled (st `L`).
    pub leaving: bool,
}

/// One entry of the game's Recently Played With list (`game` feature).
#[cfg(feature = "game")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentPlayer {
    pub name: String,
    /// The SteamID64 the game holds (`None` if its text doesn't parse).
    pub steam_id: Option<SteamId>,
    pub soul_level: u32,
    /// The game's covenant code (`game::covenant_name` gives the name).
    pub covenant: u8,
}

/// What the actions are doing, for a front end's actions page (`actions`
/// feature). No player's address or Steam ID in any of it.
#[cfg(feature = "actions")]
#[derive(Clone, Debug, PartialEq)]
pub struct ActionsView {
    /// The monitor's switches; `Err`: why the actions are off (the name
    /// check, an unreadable settings file). The default, before a monitor
    /// filled it in, is `Err` with an empty text.
    pub state: Result<crate::actions::Switches, String>,
    /// Why a leave would not go through the game right now (`None`: the
    /// game's leave is ready). Informational: `Command::Leave` is accepted
    /// either way. Read at most once a second.
    pub leave_not_ready: Option<String>,
    /// The game reader is off in this monitor (`read_game = false` or
    /// `--no-game`), so the actions are off whatever `state` says.
    pub reader_off: bool,
    /// A leave in progress goes through the game (false: the firewall's,
    /// or none in progress).
    pub leaving_by_game: bool,
    /// The newest block-list refresh of this run, automatic or by hand.
    pub last_refresh: Option<ActionResult>,
    /// The newest leave attempt of this run.
    pub last_leave: Option<ActionResult>,
}

#[cfg(feature = "actions")]
impl Default for ActionsView {
    fn default() -> Self {
        Self {
            state: Err(String::new()),
            leave_not_ready: None,
            reader_off: false,
            leaving_by_game: false,
            last_refresh: None,
            last_leave: None,
        }
    }
}

/// The outcome of the newest attempt of an action in this run (`actions`
/// feature).
#[cfg(feature = "actions")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionResult {
    /// When, as the monitor stamps events (wall time, ns since 1970).
    pub at_ns: i128,
    /// A plain sentence fragment to show as it is: `written`, `skipped:
    /// refresh already due in 0.4 s`, `through the game (role host,
    /// returned 1)`, `by the firewall: still joining`, `not left: not in
    /// a session`.
    pub text: String,
}

/// A session whose two directions take different paths (seen in two
/// sessions): one side's packets go straight to the
/// other, the other side's go through a relay, because one network drops
/// packets it didn't ask for. Each player's own ping then times a different
/// loop (once 242 ms direct at the other player's end, 272 ms relayed here), and
/// the side on the faster path is seen sooner by the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OneSided {
    /// Their packets arrive straight from their address; this PC's go
    /// through a relay.
    TheirsDirect,
    /// This PC's packets go straight to them; theirs arrive through a relay.
    YoursDirect,
}

/// Why a block applies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockedBy {
    Steam,
    /// ds3sm's own block list, with its note (may be empty).
    List {
        note: String,
    },
    /// Linked (one person) to `via`, an account on ds3sm's block list;
    /// `lender`: the link came from a shared lender.
    Linked {
        via: SteamId,
        lender: bool,
    },
    /// The player's address matches a blocked address hash.
    Address,
    /// Blocked back for the rest of the run: the player probably blocked
    /// this account (`blockedme.rs`, `block_back` in `ds3sm.toml`), after
    /// `attempts` short failed sessions.
    BlockedMe {
        attempts: u32,
    },
}

/// Why the player's GeoIP place isn't theirs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceCause {
    Network(NetKind),
    /// The ping is too low for that distance.
    PingRulesOut,
}

/// The numbers behind an inflated-ping alert.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InflDetail {
    pub min_ms: f64,
    pub bound_ms: f64,
    pub km: f64,
}

/// An alert or explanatory note below the table.
#[derive(Clone, Debug)]
pub enum Alert {
    /// Steam calls the session active, but no UDP has come for `secs`.
    Unseen { who: Who, secs: i128 },
    /// Explains `tcp` (some row is on the TCP fallback).
    TcpNote,
    /// Explains `via` and `yes*` (some row is relayed).
    RelayNote { deciding: Detectors },
    /// Explains `-` in the player column of a relayed row.
    PlaceUnknownNote,
    /// Shares its relay endpoint with another player.
    SharedRelay { who: Who },
    Blocked {
        who: Who,
        by: BlockedBy,
        /// Firewall rules in force against the player.
        rules: usize,
        /// The block was made while the player was connected: it applies
        /// once this session with them has ended, never as a kick.
        waiting: bool,
    },
    /// A returning player.
    MetBefore { who: Who, prior: Prior },
    OneSided {
        who: Who,
        path: OneSided,
        /// The relay's place, if known.
        relay: Option<String>,
        /// Typical ping, ms.
        ping_ms: Option<f64>,
    },
    /// The place can't be the player's; the ping still caps the distance.
    PlaceUntrusted {
        who: Who,
        cause: PlaceCause,
        cap_km: Option<f64>,
    },
    /// The place is uncertain: (database, place) for the database in use
    /// and for the other one. Either the two disagree and the first's place
    /// is shown, or (`filled`) the first knows only the country and the
    /// second's fuller place is shown.
    PlacesDisagree {
        who: Who,
        first: (&'static str, String),
        second: (&'static str, String),
        filled: bool,
    },
    /// The address has carried this many different players.
    SharedExit { who: Who, players: usize },
    InflatedPing {
        who: Who,
        detail: Option<InflDetail>,
    },
    /// The player has probably blocked this account: `attempts` sessions in
    /// a row ended within seconds with no game data (`blockedme.rs`).
    /// Shown while the player has a live or very recent session;
    /// `blocked_back`: blocked for the rest of the run.
    ProbablyBlockedYou {
        who: Who,
        attempts: u32,
        blocked_back: bool,
    },
    /// In game slot `slot` with no Steam session; `unreadable`: its ID
    /// doesn't read as a Steam ID (`game` feature).
    #[cfg(feature = "game")]
    GameOnly {
        name: String,
        /// For the window's row (the console names the player).
        #[cfg_attr(not(feature = "gui"), allow(dead_code))]
        slot: u64,
        unreadable: bool,
    },
    /// A blocked ID in a game slot with no Steam session (`game` feature).
    #[cfg(feature = "game")]
    BlockedIdInGame { name: String, slot: u64 },
    /// The player's slot reports another ID than the account the game's
    /// connection list names for it (`game` feature; possibly spoofed).
    /// `reported`: the ID the slot reports, when it reads (it may be some
    /// other person's real account).
    #[cfg(feature = "game")]
    IdMismatch { who: Who, reported: Option<SteamId> },
    /// Connected, never loaded by the game, almost none of their data
    /// arriving, for `secs` (`game` feature).
    #[cfg(feature = "game")]
    Invisible { who: Who, secs: i128 },
    /// The player's copy of the game is lent by `lender` (Family Sharing);
    /// `remembered`: from an earlier run only.
    SharedCopy {
        who: Who,
        lender: Who,
        remembered: bool,
    },
}

/// A Valve relay site.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelaySite {
    pub code: &'static str,
    pub desc: &'static str,
    /// In Valve's own address range (`false`: partner-hosted).
    pub valve_hosted: bool,
}

/// GeoIP's answer for a relay server (Valve's, so the city is shown).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayGeoIp {
    pub country: Option<String>,
    pub city: Option<String>,
}

/// Where a relay server is.
#[derive(Clone, Debug, PartialEq)]
pub struct RelayPlace {
    pub site: Option<RelaySite>,
    pub geoip: Option<RelayGeoIp>,
    pub distance_km: Option<f64>,
    pub bound_ms: Option<f64>,
}

/// One relay endpoint counted for a player.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RelayEndpoint {
    pub endpoint: SocketAddrV4,
    pub role: Role,
    /// Steam's reported remote.
    pub steam_remote: bool,
    pub site: Option<&'static str>,
    pub pps_in: f64,
    pub pps_out: f64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    /// Bytes minus the relay headers (in, out), for a wrapped endpoint.
    pub payload: Option<(u64, u64)>,
}

/// A relayed player's relay server and endpoints.
#[derive(Clone, Debug)]
pub struct RelayDetail {
    pub who: Who,
    pub relay_ip: Ipv4Addr,
    /// `None`: not placed yet.
    pub place: Option<RelayPlace>,
    pub evidence: Evidence,
    /// How the player was linked for the location lookup, once linked.
    pub link: Option<Source>,
    pub endpoints: Vec<RelayEndpoint>,
}

/// A steam.exe endpoint at game rate that no session claims.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UnclaimedRelay {
    /// `None` when it may be a player's address (hidden).
    pub endpoint: Option<SocketAddrV4>,
    pub pps_in: f64,
    pub pps_out: f64,
    pub rtt: Option<Summary>,
}

/// One of the game's endpoints that no session claims.
#[derive(Clone, Debug, PartialEq)]
pub struct OtherEndpoint {
    /// `None` when it may be a player's address (hidden).
    pub endpoint: Option<SocketAddrV4>,
    pub pkts_in: u64,
    pub pkts_out: u64,
    pub max_gap_ms: f64,
    /// The network owning the address (ASN, organisation), when the ASN
    /// database is loaded.
    pub owner: Option<(u32, Option<String>)>,
}

/// A request from a front end to the running monitor, read once per poll
/// and logged as a `command` event when carried out. `Block` and `Unblock`
/// need the player history (else `command_unhandled`); `Leave` needs an
/// elevated terminal and a live player, and is ignored while a leave runs;
/// `ThoroughCheck` is ignored while a check runs (`command_ignored`);
/// `TempBlock` is ignored when the Steam profile can't be opened;
/// `ReloadSettings` is always carried out (`settings_reloaded` says what
/// changed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
// Sent by a front end; the command-line monitor never builds one.
#[cfg_attr(not(all(feature = "gui", feature = "actions")), allow(dead_code))]
pub enum Command {
    /// Leave the current session.
    Leave,
    /// Add a player to ds3sm's block list.
    Block(SteamId),
    /// Remove a player from ds3sm's block list.
    Unblock(SteamId),
    /// Clear the list of players who blocked this account.
    ClearBlockedMe,
    /// Run a one-off thorough check.
    ThoroughCheck,
    /// Start a temporary Steam block of a player (as `ds3sm-cli block temp`):
    /// record it and open the player's Steam profile.
    TempBlock(SteamId),
    /// The settings file was changed: read it again and follow what can
    /// change in a running monitor (block enforcement, block-back, kept
    /// marks, the borderless window, the highest refresh rate, the home
    /// location, finding shared copies). The rest of the file is read at the next start.
    ReloadSettings,
    /// Make the game re-read the Steam block list now (`actions` feature):
    /// one guarded write, as the automatic refresh makes, at most one per
    /// 10 s; also when the automatic refresh is switched off. The outcome
    /// shows in `ActionsView::last_refresh`.
    #[cfg(feature = "actions")]
    RefreshBlockList,
}

impl Command {
    /// The name logged for the command, with its player if any.
    pub fn log_detail(self) -> String {
        match self {
            Command::Leave => "leave".into(),
            Command::Block(id) => format!("block {id}"),
            Command::Unblock(id) => format!("unblock {id}"),
            Command::ClearBlockedMe => "clear_blocked_me".into(),
            Command::ThoroughCheck => "thorough_check".into(),
            Command::TempBlock(id) => format!("temp_block {id}"),
            Command::ReloadSettings => "reload_settings".into(),
            #[cfg(feature = "actions")]
            Command::RefreshBlockList => "refresh_block_list".into(),
        }
    }
}

/// How a caller steers a monitor run (`monitor::run`).
///
/// The command line uses [`Control::default`]: its own stop flag (set by
/// Ctrl+C pressed twice or by closing the console), no snapshot sink (the
/// table is printed) and no commands. A front end keeps a clone of `stop`
/// and of a [`Latest`] slot for snapshots, and passes the `Receiver` half
/// of a channel for commands.
#[derive(Default)]
pub struct Control {
    pub stop: Arc<AtomicBool>,
    pub snapshots: Option<Latest>,
    pub commands: Option<Receiver<Command>>,
}

/// The newest snapshot, shared between the monitor and a front end. The
/// monitor replaces it every poll ([`put`](Self::put), which never
/// blocks); a front end takes it when it is ready to draw, so a slow or
/// paused front end costs one snapshot of memory, never a growing queue.
/// Clones share the slot.
#[derive(Clone, Default)]
pub struct Latest(Arc<(Mutex<Option<Snapshot>>, Condvar)>);

// Read by a front end; the command-line monitor only puts.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
impl Latest {
    /// Replace whatever is waiting with `snap`, and wake a waiting reader.
    pub fn put(&self, snap: Snapshot) {
        let (slot, ready) = &*self.0;
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(snap);
        ready.notify_all();
    }

    /// The newest snapshot not taken yet, if any.
    pub fn take(&self) -> Option<Snapshot> {
        let (slot, _) = &*self.0;
        slot.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Like [`take`](Self::take), waiting up to `timeout` for one to come.
    pub fn wait(&self, timeout: Duration) -> Option<Snapshot> {
        let (slot, ready) = &*self.0;
        let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        let (mut guard, _) = ready
            .wait_timeout_while(guard, timeout, |s| s.is_none())
            .unwrap_or_else(|e| e.into_inner());
        guard.take()
    }
}

#[cfg(test)]
mod tests {
    use super::{Latest, Phase, Snapshot};
    use std::time::Duration;

    fn frame(phase: Phase) -> Snapshot {
        Snapshot {
            phase,
            ..Default::default()
        }
    }

    /// A front end that falls behind gets the newest frame, once; nothing
    /// queues up behind it.
    #[test]
    fn only_the_newest_snapshot_is_kept() {
        let slot = Latest::default();
        let reader = slot.clone();
        assert!(reader.take().is_none());
        slot.put(frame(Phase::Running));
        slot.put(frame(Phase::GameExited));
        assert!(matches!(
            reader.take().map(|s| s.phase),
            Some(Phase::GameExited)
        ));
        assert!(reader.take().is_none());
        assert!(reader.wait(Duration::from_millis(1)).is_none());
        let writer = slot.clone();
        let t = std::thread::spawn(move || writer.put(frame(Phase::Running)));
        assert!(matches!(
            reader.wait(Duration::from_secs(5)).map(|s| s.phase),
            Some(Phase::Running)
        ));
        t.join().unwrap();
    }
}
