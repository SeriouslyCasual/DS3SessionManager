//! The Connection page (mockup 4c): the user's own connection.
//!
//! From the top: a plain verdict with one line of explanation, four
//! figures (router, Valve relay, stalls, checks with no reply), the last
//! five minutes of answer times as a graph, the thorough check with its
//! last result, and folded at the bottom the technical lists (relayed
//! players, endpoints no session claims).
//!
//! The monitor probes the router and a Valve relay once a second
//! (`baseline.rs`) and hands the newest probes over with every snapshot
//! (`view::ProbeView::newest`). [`OwnHistory`] keeps five minutes of them,
//! the stalls of several players at once seen in that time, and the last
//! thorough check; the waker thread feeds it, so it stays whole while the
//! window is minimised. [`verdict`] and [`figures`] decide what is said,
//! with no drawing; [`show`] draws. The page changes nothing itself: the
//! button reports [`Action::ThoroughCheck`].
//!
//! No address is shown: a relay is named by its site, an endpoint by its
//! number in the list and the network that owns it.

use super::detail::{self, Action};
use super::icons::{self, Icon};
use super::parts::{self, ButtonKind};
use super::rows::OWN_LOSS_PCT;
use super::theme;
use crate::baseline::{BurstPlan, BurstResult, CheckVerdict, Target, Verdict as StallCause};
use crate::valve_data::Pop;
use crate::view::{
    CheckView, OtherEndpoint, OwnConnection, Phase, ProbeSample, ProbeView, Snapshot,
    UnclaimedRelay,
};
use eframe::egui::{
    self, Align, Color32, CornerRadius, Layout, Pos2, Rect, RichText, Sense, Stroke, StrokeKind,
    Ui, Vec2,
};
use std::collections::VecDeque;

/// One second, in the monitor's clock (ns).
const S: i128 = 1_000_000_000;
/// How far back the graph and the count of stalls go.
pub const HISTORY_NS: i128 = 300 * S;
/// A break in a line of the graph where no answer came for this long.
const BREAK_NS: i128 = 4 * S;
/// Two sightings of a stall whose starts lie this close are one stall (a
/// snapshot gives the start in whole seconds).
const SAME_STALL_NS: i128 = 5 * S;
/// The graph's height without its frame.
const GRAPH_H: f32 = 90.0;
/// The lowest value the graph's top line stands for, ms.
const GRAPH_TOP_MIN: f32 = 40.0;

// ---------------------------------------------------------------------------
// What is remembered
// ---------------------------------------------------------------------------

/// Several players stalling at the same moment, as the page remembers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stall {
    pub start_ns: i128,
    /// The last moment it was seen going on (the start, if it was first
    /// seen when already over).
    pub end_ns: i128,
    pub players: usize,
    pub cause: StallCause,
    pub active: bool,
}

/// A finished thorough check.
#[derive(Clone, Debug, PartialEq)]
pub struct Checked {
    pub results: Vec<BurstResult>,
    /// The Valve site of each result's relay, in the order of `results`
    /// (`None`: the router, or a relay at no listed site), found once when
    /// the check finished.
    pub sites: Vec<Option<Site>>,
    pub verdict: CheckVerdict,
    pub at_ns: i128,
}

/// A Valve relay site, as a check's result names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Site {
    pub code: &'static str,
    pub desc: &'static str,
}

impl Site {
    pub fn of(pop: &'static Pop) -> Self {
        Site {
            code: pop.code,
            desc: pop.desc,
        }
    }
}

impl Checked {
    /// A finished check, its relays' sites looked up by their addresses.
    pub fn new(results: Vec<BurstResult>, verdict: CheckVerdict, at_ns: i128) -> Self {
        let sites = results
            .iter()
            .map(|r| match r.target.kind {
                Target::Router => None,
                Target::Relay => crate::valve::site(r.target.ip).map(Site::of),
            })
            .collect();
        Checked {
            results,
            sites,
            verdict,
            at_ns,
        }
    }

    /// Each result with its relay's site.
    fn rows(&self) -> impl Iterator<Item = (&BurstResult, Option<Site>)> {
        self.results
            .iter()
            .enumerate()
            .map(|(i, r)| (r, self.sites.get(i).copied().flatten()))
    }
}

/// The last five minutes of the user's own connection, and the last
/// thorough check of this run of the window.
#[derive(Clone, Debug, Default)]
pub struct OwnHistory {
    router: VecDeque<ProbeSample>,
    relay: VecDeque<ProbeSample>,
    stalls: Vec<Stall>,
    /// A thorough check is running since then.
    running_since: Option<i128>,
    checked: Option<Checked>,
}

/// Add the probes of `probe` that are newer than the newest kept.
fn take(into: &mut VecDeque<ProbeSample>, probe: Option<&ProbeView>) {
    for sample in probe.into_iter().flat_map(|p| p.newest).flatten() {
        if into.back().is_none_or(|b| sample.at_ns > b.at_ns) {
            into.push_back(sample);
        }
    }
}

impl OwnHistory {
    /// Take in a snapshot that arrived at `now_ns` (the monitor's clock):
    /// its new probes, its stall, its check; then drop what is older than
    /// [`HISTORY_NS`].
    pub fn note(&mut self, s: &Snapshot, now_ns: i128) {
        if s.phase == Phase::Running {
            take(&mut self.router, s.own.router.as_ref());
            take(&mut self.relay, s.own.relay.as_ref());
            match &s.own.stall {
                Some(v) => {
                    let start = now_ns - v.secs_ago * S;
                    let known = self
                        .stalls
                        .last_mut()
                        .filter(|l| (l.start_ns - start).abs() <= SAME_STALL_NS);
                    match known {
                        Some(last) => {
                            last.players = last.players.max(v.players);
                            last.cause = v.verdict;
                            last.active = v.active;
                            if v.active {
                                last.end_ns = now_ns;
                            }
                        }
                        None => self.stalls.push(Stall {
                            start_ns: start,
                            end_ns: if v.active { now_ns } else { start },
                            players: v.players,
                            cause: v.verdict,
                            active: v.active,
                        }),
                    }
                }
                None => self.stall_over(),
            }
            match &s.check {
                Some(CheckView::Running { since_ns }) => self.running_since = Some(*since_ns),
                Some(CheckView::Done {
                    results,
                    verdict,
                    at_ns,
                }) => {
                    self.running_since = None;
                    if self.checked.as_ref().is_none_or(|c| c.at_ns != *at_ns) {
                        self.checked = Some(Checked::new(results.clone(), verdict.clone(), *at_ns));
                    }
                }
                None => self.running_since = None,
            }
        } else {
            self.running_since = None;
            self.stall_over();
        }
        let old = now_ns - HISTORY_NS;
        for kept in [&mut self.router, &mut self.relay] {
            while kept.front().is_some_and(|p| p.at_ns < old) {
                kept.pop_front();
            }
        }
        self.stalls.retain(|st| st.end_ns >= old);
    }

    fn stall_over(&mut self) {
        if let Some(last) = self.stalls.last_mut() {
            last.active = false;
        }
    }

    /// The stalls that began in the five minutes before `now_ns`, oldest
    /// first.
    pub fn stalls(&self, now_ns: i128) -> impl Iterator<Item = &Stall> {
        self.stalls
            .iter()
            .filter(move |st| st.end_ns >= now_ns - HISTORY_NS)
    }

    /// Since when a thorough check is running.
    pub fn running_since(&self) -> Option<i128> {
        self.running_since
    }

    /// The last finished thorough check.
    pub fn checked(&self) -> Option<&Checked> {
        self.checked.as_ref()
    }

    fn is_empty(&self) -> bool {
        self.router.is_empty() && self.relay.is_empty()
    }
}

// ---------------------------------------------------------------------------
// What the page says
// ---------------------------------------------------------------------------

/// What the monitor is doing, as far as the page cares.
#[derive(Clone, Copy, Debug)]
pub enum Watch<'a> {
    Starting,
    WaitingForGame,
    /// Waiting for the game, and the Steam client is not running.
    NoSteam,
    /// A session is being watched: the figures of the last 30 s.
    Running(&'a OwnConnection),
    GameClosed,
    /// The monitor stopped, and why (empty: no reason known).
    Stopped(&'a str),
}

/// The page's first two lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub title: String,
    pub text: String,
    /// Something is wrong with the connection.
    pub warn: bool,
}

/// One of the four figures under the verdict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Figure {
    /// The figure, or "–" when there is none.
    pub value: String,
    pub unit: &'static str,
    pub label: String,
    pub warn: bool,
}

/// How long ago, in the page's words.
pub(super) fn ago(ns: i128) -> String {
    let secs = ns.max(0) / S;
    match secs {
        0..=4 => "just now".into(),
        5..=89 => format!("{secs} s ago"),
        90..=5399 => format!("{} minutes ago", (secs + 30) / 60),
        _ => match (secs + 1800) / 3600 {
            1 => "1 hour ago".into(),
            h => format!("{h} hours ago"),
        },
    }
}

fn players(n: usize) -> String {
    if n == 1 {
        "1 player".into()
    } else {
        format!("{n} players")
    }
}

/// What the probes said during a stall, as a sentence.
fn cause_text(cause: StallCause) -> &'static str {
    match cause {
        StallCause::LocalNetwork => "Your local network (Wi-Fi, cable or router) stalled too.",
        StallCause::Internet => {
            "Your router was fine but the Valve relay stopped answering: your internet connection \
             or ISP."
        }
        StallCause::NotYou => {
            "Your router and the Valve relay answered normally, so it was likely not your \
             connection."
        }
        StallCause::ProbablyYou => "Several players at once usually means your side.",
    }
}

/// Lost and sent over both probes, and whether that is too many lost (the
/// footer's rule, `rows::foot_items`).
fn losing(own: &OwnConnection) -> (usize, usize, bool) {
    let (lost, sent) = own
        .router
        .iter()
        .chain(own.relay.iter())
        .fold((0, 0), |(l, n), p| (l + p.lost, n + p.sent));
    let over = sent > 0 && 100.0 * lost as f64 / sent as f64 > OWN_LOSS_PCT;
    (lost, sent, over)
}

fn over_limit(p: &ProbeView) -> bool {
    p.sent > 0 && 100.0 * p.lost as f64 / p.sent as f64 > OWN_LOSS_PCT
}

/// The verdict and its line of explanation.
pub fn verdict(watch: &Watch<'_>, history: &OwnHistory, now_ns: i128) -> Verdict {
    let say = |title: &str, text: String, warn: bool| Verdict {
        title: title.to_owned(),
        text,
        warn,
    };
    let own = match watch {
        Watch::Starting => {
            return say(
                "Starting…",
                "Your connection is checked while Dark Souls III runs.".into(),
                false,
            );
        }
        Watch::NoSteam => {
            return say(
                "Steam is not running",
                "Start Steam and sign in. Your connection is checked while Dark Souls III runs."
                    .into(),
                false,
            );
        }
        Watch::WaitingForGame => {
            return say(
                "Waiting for Dark Souls III",
                "ds3sm checks your router and a Valve relay once a second while the game runs."
                    .into(),
                false,
            );
        }
        Watch::GameClosed => {
            return say(
                "The game has closed",
                "The checks of your connection ended with it.".into(),
                false,
            );
        }
        Watch::Stopped(why) => {
            let text = if why.is_empty() {
                "Close ds3sm and start it again.".to_owned()
            } else {
                (*why).to_owned()
            };
            return say("Monitoring has stopped", text, false);
        }
        Watch::Running(own) => *own,
    };
    if let Some(st) = own.stall.filter(|st| st.active) {
        let title = match st.verdict {
            StallCause::LocalNetwork => "Your local network is stalling",
            StallCause::Internet => "Your internet connection is stalling",
            StallCause::NotYou => "Players are stalling, your connection answers",
            StallCause::ProbablyYou => "Your connection is probably stalling",
        };
        let text = format!(
            "{} are stalling together. {}",
            players(st.players),
            match st.verdict {
                StallCause::LocalNetwork =>
                    "Your local network (Wi-Fi, cable or router) is stalling too.",
                StallCause::Internet => {
                    "Your router is fine but the Valve relay has stopped answering: your internet \
                     connection or ISP."
                }
                StallCause::NotYou => {
                    "Your router and the Valve relay answer normally, so it is likely not your \
                     connection."
                }
                StallCause::ProbablyYou => "Several players at once usually means your side.",
            }
        );
        return say(title, text, st.verdict != StallCause::NotYou);
    }
    if own.router.is_none() && own.relay.is_none() {
        return say(
            "No checks of your connection yet",
            "The checks of your router and a Valve relay start a few seconds after the game does."
                .into(),
            false,
        );
    }
    if losing(own).2 {
        let relay_answers = own.relay.is_some_and(|p| !over_limit(&p));
        let text = match own.router.filter(over_limit) {
            Some(p) if p.median_ms.is_none() && relay_answers => format!(
                "Your router answered none of the last {} checks, while the Valve relay answers. \
                 Some routers never answer these checks.",
                p.sent
            ),
            Some(p) => format!(
                "{} of the last {} checks of your router got no reply: your local network \
                 (Wi-Fi, cable or router).",
                p.lost, p.sent
            ),
            None => {
                let (lost, sent) = own.relay.map_or((0, 0), |p| (p.lost, p.sent));
                format!(
                    "Your router answers, but {lost} of the last {sent} checks of the Valve relay \
                     got no reply: your internet connection or ISP, or the route to that relay."
                )
            }
        };
        return say("Your connection is unsteady", text, true);
    }
    let stalls: Vec<&Stall> = history.stalls(now_ns).collect();
    let text = match stalls.as_slice() {
        [] => "No stalls in the last 5 minutes.".to_owned(),
        [one] => {
            let secs = ((one.end_ns - one.start_ns + S / 2) / S).max(1);
            format!(
                "One stall in the last 5 minutes: {} at once for about {secs} s, {}. {} Nothing \
                 since.",
                players(one.players),
                ago(now_ns - one.start_ns),
                cause_text(one.cause)
            )
        }
        [.., last] => format!(
            "{} stalls in the last 5 minutes, the last {}. {}",
            stalls.len(),
            ago(now_ns - last.start_ns),
            cause_text(last.cause)
        ),
    };
    say("Your connection is steady", text, false)
}

/// The city of the Valve relay site with this code ("ord": "Chicago").
pub(super) fn city(code: &str) -> Option<&'static str> {
    crate::valve_data::POPS
        .iter()
        .find(|p| p.code == code)
        .map(|p| p.desc.split(" (").next().unwrap_or(p.desc))
}

/// The four figures: router, Valve relay, stalls, checks with no reply.
pub fn figures(watch: &Watch<'_>, history: &OwnHistory, now_ns: i128) -> [Figure; 4] {
    let own = match watch {
        Watch::Running(own) => Some(*own),
        _ => None,
    };
    let none = |label: String| Figure {
        value: "–".into(),
        unit: "",
        label,
        warn: false,
    };
    let probe = |p: Option<ProbeView>, label: String| match p {
        None => none(label),
        Some(p) => match p.median_ms {
            Some(ms) => Figure {
                value: format!("{ms:.0}"),
                unit: "ms",
                label,
                warn: false,
            },
            None => Figure {
                value: "no answer".into(),
                unit: "",
                label,
                warn: true,
            },
        },
    };
    let relay_label = match own.and_then(|o| o.relay_site).and_then(city) {
        Some(city) => format!("Valve relay, {city}"),
        None => "Valve relay".into(),
    };
    let stalls = history.stalls(now_ns).count();
    let no_reply = "Checks with no reply, last 30 s".to_owned();
    let lost = match own.map(losing) {
        Some((lost, sent, over)) if sent > 0 => {
            let pct = 100.0 * lost as f64 / sent as f64;
            Figure {
                value: if lost > 0 && pct < 1.0 {
                    "<1".into()
                } else {
                    format!("{pct:.0}")
                },
                unit: "%",
                label: no_reply,
                warn: over,
            }
        }
        _ => none(no_reply),
    };
    [
        probe(own.and_then(|o| o.router), "Router".into()),
        probe(own.and_then(|o| o.relay), relay_label),
        Figure {
            value: stalls.to_string(),
            unit: "",
            label: "Stalls, last 5 min".into(),
            warn: false,
        },
        lost,
    ]
}

/// A thorough check's conclusion in the page's words: whether it found
/// trouble on the user's side, a few words, and the full sentence.
pub fn check_words(v: &CheckVerdict) -> (bool, &'static str, String) {
    match v {
        CheckVerdict::NotYou => (
            false,
            "fine",
            "Your router and the Valve relays answered cleanly. If the game lags, it is likely \
             not your connection."
                .into(),
        ),
        CheckVerdict::LocalNetwork => (
            true,
            "trouble on your local network",
            "Your local network (Wi-Fi, cable or router) is losing or delaying packets. Fix that \
             first."
                .into(),
        ),
        CheckVerdict::Internet { relays: 1 } => (
            true,
            "trouble beyond your router",
            "Your router is fine but the Valve relay is not: your internet connection or ISP, or \
             the route to that relay."
                .into(),
        ),
        CheckVerdict::Internet { .. } => (
            true,
            "trouble beyond your router",
            "Your router is fine but every Valve relay tested is not: your internet connection \
             or ISP."
                .into(),
        ),
        CheckVerdict::Route(bad) => (
            false,
            "one route had trouble",
            format!(
                "Your router and the other relays are fine; only {} had trouble: that route, not \
                 your connection.",
                bad.join(", ")
            ),
        ),
        CheckVerdict::RouterOnly => (
            false,
            "local network fine, internet not checked",
            "Your local network is fine. No Valve relay was tested, so your internet connection \
             is unchecked."
                .into(),
        ),
        CheckVerdict::NoData => (
            false,
            "not enough answers",
            "Not enough answers to judge: nothing could be checked.".into(),
        ),
    }
}

/// How many checks of a thorough check got no reply, in words.
fn loss_words(results: &[BurstResult]) -> String {
    let (lost, sent) = results
        .iter()
        .fold((0, 0), |(l, n), r| (l + r.lost, n + r.sent));
    match lost {
        0 => format!("no loss in {sent} checks"),
        _ => format!("{lost} of {sent} checks got no reply"),
    }
}

/// The name of a thorough check's target: the router, or the relay's site
/// (`site`, from [`Checked::sites`]). Never an address.
fn target_name(r: &BurstResult, site: Option<Site>) -> String {
    match r.target.kind {
        Target::Router => "Router".into(),
        Target::Relay => match site {
            Some(site) => format!(
                "Valve relay, {} ({})",
                city(site.code).unwrap_or(site.desc),
                site.code
            ),
            None => "Valve relay".into(),
        },
    }
}

/// One row of the result table: the target and its seven figures.
fn result_cells(r: &BurstResult, site: Option<Site>) -> [String; 8] {
    let ms = |v: Option<f64>| v.map_or("–".to_owned(), |v| format!("{v:.1} ms"));
    let rate = f64::from(BurstPlan::default().rate_hz);
    let gap = match r.longest_loss_run {
        0 => "none".to_owned(),
        n => format!("{:.0} ms", f64::from(n) * 1000.0 / rate),
    };
    [
        target_name(r, site),
        r.sent.to_string(),
        match (r.sent, r.lost) {
            (0, _) => "–".into(),
            (_, 0) => "0".into(),
            _ => format!("{} ({:.1} %)", r.lost, r.loss_pct()),
        },
        ms(r.rtt.map(|s| s.median)),
        ms(r.rtt.map(|s| s.p95)),
        ms(r.rtt.map(|s| s.max)),
        ms(r.rtt.map(|s| s.ipdv)),
        gap,
    ]
}

// ---------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------

/// What the user has opened on the page.
#[derive(Clone, Copy, Debug, Default)]
pub struct State {
    advanced: bool,
}

/// What the page shows.
pub struct Page<'a> {
    pub watch: Watch<'a>,
    pub history: &'a OwnHistory,
    /// Now, on the monitor's clock.
    pub now_ns: i128,
    /// The state of telling relayed players apart (`Snapshot::relay_header`).
    pub relay_header: &'a str,
    pub unclaimed: &'a [UnclaimedRelay],
    pub other: &'a [OtherEndpoint],
    /// The check was asked for and the monitor has not said so yet.
    pub asked: bool,
    /// How this player joined the world they are in, as a sentence
    /// (`None`: their own world, or not known).
    pub joined: Option<&'a str>,
}

fn small(text: impl Into<String>) -> RichText {
    RichText::new(text)
        .size(theme::SIZE_SMALL + 0.5)
        .color(theme::MUTED)
}

/// The figures side by side, wrapping where the window is narrow.
fn figure_row(ui: &mut Ui, figures: &[Figure]) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(34.0, theme::GAP_M);
        for f in figures {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(3.0, 1.0);
                let ink = if f.warn { theme::WARN } else { theme::TEXT };
                let figure = theme::number_strong(theme::SIZE_NUMBER);
                let height = ui.fonts_mut(|f| f.row_height(&figure));
                ui.horizontal(|ui| {
                    // Every figure's label on the same line, whatever the
                    // face its value is set in.
                    ui.set_min_height(height);
                    // Words ("no answer") in the text face, figures in the
                    // number face with equal-width digits.
                    if f.value.chars().any(|c| c.is_ascii_digit()) {
                        parts::number(ui, &f.value, figure, ink);
                    } else {
                        ui.label(
                            RichText::new(&f.value)
                                .font(theme::strong(theme::SIZE_HEADING))
                                .color(ink),
                        );
                    }
                    if !f.unit.is_empty() {
                        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                            ui.add_space(4.0);
                            ui.label(small(f.unit));
                        });
                    }
                });
                ui.label(small(&f.label));
            });
        }
    });
}

/// The value the graph's top line stands for: the first round figure with
/// room above the highest answer time.
fn graph_top(highest: f32) -> f32 {
    const STEPS: [f32; 12] = [
        40.0, 60.0, 80.0, 100.0, 150.0, 200.0, 300.0, 400.0, 600.0, 800.0, 1000.0, 1500.0,
    ];
    let wanted = (highest * 1.5).max(GRAPH_TOP_MIN);
    STEPS
        .into_iter()
        .find(|s| *s >= wanted)
        .unwrap_or_else(|| (wanted / 1000.0).ceil() * 1000.0)
}

/// A dashed line from `a` to `b` (level).
fn dashes(painter: &egui::Painter, a: Pos2, b: Pos2, stroke: Stroke) {
    let (dash, gap) = (3.0, 5.0);
    let mut x = a.x;
    while x < b.x {
        let end = (x + dash).min(b.x);
        painter.line_segment([Pos2::new(x, a.y), Pos2::new(end, a.y)], stroke);
        x += dash + gap;
    }
}

/// The answered sample of `samples` nearest to `at_ns`, within two seconds.
fn nearest(samples: &VecDeque<ProbeSample>, at_ns: i128) -> Option<ProbeSample> {
    samples
        .iter()
        .filter(|p| (p.at_ns - at_ns).abs() <= 2 * S)
        .min_by_key(|p| (p.at_ns - at_ns).abs())
        .copied()
}

/// What the graph marks besides its two lines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Marks {
    lost: bool,
    stalls: bool,
}

/// The last five minutes of answer times: time runs left to right and ends
/// at `now_ns`; the height is the answer time from 0 to a round figure
/// above the highest. A check with no reply is a tick at the bottom, a
/// stall a band over the whole height.
fn graph(ui: &mut Ui, history: &OwnHistory, now_ns: i128) -> Marks {
    let pad = theme::GAP_S;
    let size = Vec2::new(ui.available_width(), GRAPH_H + 2.0 * pad);
    let (frame, response) = ui.allocate_exact_size(size, Sense::hover());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Image,
            true,
            "Answer times of your router and the Valve relay over the last 5 minutes",
        )
    });
    let mut marks = Marks::default();
    if !ui.is_rect_visible(frame) {
        return marks;
    }
    let radius = CornerRadius::same(theme::RADIUS);
    let painter = ui.painter().with_clip_rect(frame);
    painter.rect_filled(frame, radius, theme::BAR);
    painter.rect_stroke(
        frame,
        radius,
        Stroke::new(1.0, theme::LINE),
        StrokeKind::Inside,
    );
    let rect = frame.shrink(pad);
    if history.is_empty() {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "No answer times yet",
            theme::text(theme::SIZE_SMALL + 0.5),
            theme::MUTED,
        );
        return marks;
    }
    let highest = history
        .router
        .iter()
        .chain(&history.relay)
        .filter_map(|p| p.ms)
        .fold(0.0, f64::max) as f32;
    let top = graph_top(highest);
    // The scale's figures at the left; the plot starts after the widest.
    let levels = [
        (1.0, format!("{top:.0} ms")),
        (0.5, format!("{:.0}", top / 2.0)),
    ]
    .map(|(share, label)| {
        let galley = painter.layout_no_wrap(label, theme::text(10.5), theme::MUTED);
        (share, galley)
    });
    let label_w = levels.iter().map(|(_, g)| g.size().x).fold(0.0, f32::max);
    let full = rect;
    let rect = Rect::from_min_max(
        Pos2::new(full.left() + 2.0 + label_w + theme::GAP_S, full.top()),
        full.max,
    );
    let x_of = |at_ns: i128| {
        let age = ((now_ns - at_ns) as f64 / HISTORY_NS as f64).clamp(0.0, 1.0) as f32;
        rect.right() - age * rect.width()
    };
    let y_of = |ms: f64| rect.bottom() - (ms as f32 / top).clamp(0.0, 1.0) * rect.height();

    // Stalls first, under everything else.
    for st in history.stalls(now_ns) {
        marks.stalls = true;
        let left = x_of(st.start_ns);
        let right = x_of(st.end_ns).max(left + 2.0);
        painter.rect_filled(
            Rect::from_min_max(Pos2::new(left, rect.top()), Pos2::new(right, rect.bottom())),
            0,
            theme::tint(theme::WARN, 0.22),
        );
    }
    // The scale: the top line and the one half-way.
    let grid = Stroke::new(1.0, theme::LINE);
    for (share, _) in &levels {
        let y = rect.bottom() - share * rect.height() + 0.5;
        dashes(
            &painter,
            Pos2::new(rect.left(), y),
            Pos2::new(rect.right(), y),
            grid,
        );
    }
    // The two lines: the router under the relay.
    for (samples, ink) in [
        (&history.router, theme::MUTED),
        (&history.relay, theme::TEXT),
    ] {
        let stroke = Stroke::new(1.4, ink);
        let mut run: Vec<Pos2> = Vec::new();
        let mut last_ns = i128::MIN / 2;
        let flush = |run: &mut Vec<Pos2>| match run.len() {
            0 => {}
            1 => {
                painter.circle_filled(run[0], 1.2, ink);
                run.clear();
            }
            _ => {
                painter.add(egui::Shape::line(std::mem::take(run), stroke));
            }
        };
        for p in samples {
            match p.ms {
                Some(ms) => {
                    if p.at_ns - last_ns > BREAK_NS {
                        flush(&mut run);
                    }
                    run.push(Pos2::new(x_of(p.at_ns), y_of(ms)));
                    last_ns = p.at_ns;
                }
                None => {
                    marks.lost = true;
                    let x = x_of(p.at_ns);
                    painter.line_segment(
                        [
                            Pos2::new(x, rect.bottom()),
                            Pos2::new(x, rect.bottom() - 7.0),
                        ],
                        Stroke::new(1.5, theme::WARN),
                    );
                }
            }
        }
        flush(&mut run);
    }
    // The scale's figures, at the left of the plot.
    for (share, galley) in levels {
        let y = rect.bottom() - share * rect.height() + 0.5;
        let pos = Pos2::new(full.left() + 2.0, y + 2.0);
        painter.galley(pos, galley, theme::MUTED);
    }
    // Under the pointer: the moment and both answer times.
    if let Some(pos) = response.hover_pos().filter(|p| rect.contains(*p)) {
        let age = f64::from((rect.right() - pos.x) / rect.width());
        let at_ns = now_ns - (age * HISTORY_NS as f64) as i128;
        painter.line_segment(
            [
                Pos2::new(pos.x, rect.top()),
                Pos2::new(pos.x, rect.bottom()),
            ],
            Stroke::new(1.0, theme::tint(theme::TEXT, 0.25)),
        );
        let value = |samples, name: &str| {
            nearest(samples, at_ns).map(|p| match p.ms {
                Some(ms) => format!("{name} {ms:.0} ms"),
                None => format!("{name} no reply"),
            })
        };
        let mut parts: Vec<String> = vec![ago(now_ns - at_ns)];
        parts.extend(value(&history.relay, "Valve relay"));
        parts.extend(value(&history.router, "router"));
        response.on_hover_text_at_pointer(parts.join(", "));
    }
    marks
}

/// The line under the graph: what each mark means.
fn legend(ui: &mut Ui, marks: Marks) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(theme::GAP_L, theme::GAP_XS);
        ui.label(small("Last 5 minutes"));
        let item = |ui: &mut Ui, ink: Color32, upright: bool, text: &str, text_ink: Color32| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let (r, _) = ui.allocate_exact_size(Vec2::new(12.0, 12.0), Sense::hover());
                let c = r.center();
                let half = if upright {
                    Vec2::new(0.0, 4.5)
                } else {
                    Vec2::new(6.0, 0.0)
                };
                ui.painter()
                    .line_segment([c - half, c + half], Stroke::new(1.5, ink));
                ui.label(small(text).color(text_ink));
            });
        };
        item(ui, theme::TEXT, false, "Valve relay", theme::TEXT);
        item(ui, theme::MUTED, false, "Router", theme::MUTED);
        if marks.lost {
            item(ui, theme::WARN, true, "no reply", theme::MUTED);
        }
        if marks.stalls {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let (r, _) = ui.allocate_exact_size(Vec2::new(12.0, 12.0), Sense::hover());
                ui.painter().rect_filled(
                    r.shrink2(Vec2::new(2.0, 0.0)),
                    0,
                    theme::tint(theme::WARN, 0.4),
                );
                ui.label(small("players stalled together"));
            });
        }
    });
}

/// The thorough check: its button, what it is doing or last found.
fn check(ui: &mut Ui, page: &Page<'_>, out: &mut Vec<Action>) {
    let running = page.history.running_since();
    let watched = matches!(page.watch, Watch::Running(_));
    let secs = BurstPlan::default().secs;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(14.0, theme::GAP_S);
        let free = watched && running.is_none() && !page.asked;
        let pressed = ui
            .add_enabled_ui(free, |ui| {
                parts::button(ui, ButtonKind::Primary, None, "Am I lagging?")
            })
            .inner
            .clicked();
        if pressed {
            out.push(Action::ThoroughCheck);
        }
        let text = if let Some(since) = running {
            format!(
                "Checking your router and Valve relays: {} s of about {secs}.",
                ((page.now_ns - since) / S).clamp(0, secs as i128)
            )
        } else if page.asked {
            "Starting the check…".to_owned()
        } else if !watched {
            "Available while Dark Souls III is running.".to_owned()
        } else {
            match page.history.checked() {
                Some(c) => format!(
                    "A thorough check of your connection, about {secs} s. Last run {}:",
                    ago(page.now_ns - c.at_ns)
                ),
                None => {
                    format!(
                        "A thorough check of your connection: your router and up to three \
                         Valve relays, about {secs} s."
                    )
                }
            }
        };
        ui.label(RichText::new(text).color(theme::MUTED));
        if running.is_none()
            && !page.asked
            && watched
            && let Some(c) = page.history.checked()
        {
            summary(ui, c);
        }
    });
    let Some(c) = page.history.checked() else {
        return;
    };
    // Outside a session the summary has its own line.
    if !watched || running.is_some() || page.asked {
        ui.add_space(theme::GAP_S);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(theme::GAP_S, theme::GAP_XS);
            ui.label(
                RichText::new(format!("Last run {}:", ago(page.now_ns - c.at_ns)))
                    .color(theme::MUTED),
            );
            summary(ui, c);
        });
    }
    ui.add_space(theme::GAP_S);
    ui.add(egui::Label::new(RichText::new(check_words(&c.verdict).2).color(theme::TEXT)).wrap());
    ui.add_space(theme::GAP_S);
    results(ui, c);
}

/// A finished check in a few words, with its mark.
fn summary(ui: &mut Ui, c: &Checked) {
    let (trouble, short, _) = check_words(&c.verdict);
    let (icon, ink) = if trouble {
        (Icon::Alert, theme::WARN)
    } else {
        (Icon::Check, theme::TEXT)
    };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        icons::show(ui, icon, 15.0, ink);
        ui.label(RichText::new(format!("{short}, {}.", loss_words(&c.results))).color(ink));
    });
}

/// The Advanced section on telling relayed players apart: its heading and
/// its note, and the link that opens the section.
const RELAY_HEADER_HEADING: &str = "Relayed players";
const RELAY_HEADER_NOTE: &str =
    "Tells relayed players apart. It pauses by itself under heavy traffic.";
const ADVANCED_LINK: &str =
    "Advanced: relayed players, unclaimed endpoints, the game's other endpoints";

/// The titles of the result table and each column's share of the width.
const RESULT_COLUMNS: [(&str, f32); 8] = [
    ("Checked", 2.6),
    ("Checks", 0.8),
    ("No reply", 1.3),
    ("Typical", 1.1),
    ("95 % under", 1.2),
    ("Highest", 1.1),
    ("Jitter", 1.0),
    ("Longest gap", 1.2),
];
/// Below this width the table keeps its first five columns.
const RESULTS_NARROW: f32 = 620.0;
const RESULT_ROW: f32 = 26.0;

/// What a thorough check measured, one line per target. Plain rows: there
/// is nothing to select.
fn results(ui: &mut Ui, checked: &Checked) {
    let results = &checked.results;
    let width = ui.available_width();
    let shown = if width < RESULTS_NARROW {
        5
    } else {
        RESULT_COLUMNS.len()
    };
    let columns = &RESULT_COLUMNS[..shown];
    let total: f32 = columns.iter().map(|(_, w)| w).sum();
    let height = RESULT_ROW * (results.len() + 1) as f32;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter().with_clip_rect(rect);
    let line = Stroke::new(1.0, theme::LINE);
    let write = |row: usize, cells: &[String], ink: Color32, font: egui::FontId| {
        let y = rect.top() + RESULT_ROW * (row as f32 + 0.5);
        let mut x = rect.left();
        for (i, (cell, (_, share))) in cells.iter().zip(columns).enumerate() {
            let w = width * share / total;
            let clip = Rect::from_min_size(
                Pos2::new(x, y - RESULT_ROW / 2.0),
                Vec2::new(w - theme::GAP_S, RESULT_ROW),
            );
            let (pos, align) = if i == 0 {
                (Pos2::new(x, y), egui::Align2::LEFT_CENTER)
            } else {
                (Pos2::new(clip.right(), y), egui::Align2::RIGHT_CENTER)
            };
            painter
                .with_clip_rect(clip.intersect(rect))
                .text(pos, align, cell, font.clone(), ink);
            x += w;
        }
        let bottom = rect.top() + RESULT_ROW * (row as f32 + 1.0);
        painter.line_segment(
            [
                Pos2::new(rect.left(), bottom),
                Pos2::new(rect.right(), bottom),
            ],
            line,
        );
    };
    let titles: Vec<String> = columns.iter().map(|(t, _)| (*t).to_owned()).collect();
    write(0, &titles, theme::MUTED, theme::text(theme::SIZE_SMALL));
    for (i, (r, site)) in checked.rows().enumerate() {
        let cells = result_cells(r, site);
        let font = theme::text(theme::SIZE_SMALL + 1.0);
        write(i + 1, &cells[..shown], theme::TEXT, font);
    }
}

/// A number with a space between thousands.
fn spaced(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

/// The technical lists, folded until asked for.
fn advanced(ui: &mut Ui, state: &mut State, page: &Page<'_>) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(rect, 0, theme::LINE);
    ui.add_space(theme::GAP_S + 2.0);
    let label = if state.advanced {
        "Hide advanced"
    } else {
        ADVANCED_LINK
    };
    if parts::link(ui, label).clicked() {
        state.advanced = !state.advanced;
    }
    if !state.advanced {
        return;
    }
    let watched = matches!(page.watch, Watch::Running(_));
    ui.scope(|ui| {
        ui.set_max_width(ui.available_width().min(560.0));
        detail::heading(ui, RELAY_HEADER_HEADING);
        let reading = if watched && !page.relay_header.is_empty() {
            page.relay_header
        } else {
            "not running"
        };
        detail::fact(ui, "State", reading);
        detail::muted(ui, RELAY_HEADER_NOTE);

        detail::heading(ui, "Unclaimed relay endpoints");
        if page.unclaimed.is_empty() {
            detail::muted(ui, "None.");
        }
        for (i, e) in page.unclaimed.iter().enumerate() {
            let ping = e.rtt.map_or(String::new(), |s| {
                format!(", ping {:.0} ms (95 % under {:.0})", s.median, s.p95)
            });
            let label = format!("Endpoint {}", i + 1);
            detail::fact(
                ui,
                &label,
                &format!("in {:.0}/s, out {:.0}/s{ping}", e.pps_in, e.pps_out),
            );
        }
        detail::muted(
            ui,
            "Steam's own endpoints carrying traffic at the game's rate that no session claims. \
             Listed only while a player is relayed.",
        );

        detail::heading(ui, "The game's other endpoints");
        if page.other.is_empty() {
            detail::muted(ui, "None.");
        }
        // Two lines each: the label (number and owner) across the column,
        // the figures under it, so neither is ever cut.
        for (i, e) in page.other.iter().enumerate() {
            ui.add(
                egui::Label::new(
                    RichText::new(other_label(i, e))
                        .size(theme::SIZE_SMALL + 1.0)
                        .color(theme::TEXT),
                )
                .wrap(),
            );
            detail::muted(ui, &other_figures(e));
            ui.add_space(theme::GAP_XS);
        }
        detail::muted(
            ui,
            "Endpoints the game itself talks to that belong to no session.",
        );
    });
}

/// The label of the game's other endpoint number `i` (from 0): its number,
/// then the network that owns it.
fn other_label(i: usize, e: &OtherEndpoint) -> String {
    let owner = match &e.owner {
        Some((asn, Some(org))) => format!(", {org} (AS{asn})"),
        Some((asn, None)) => format!(", AS{asn}"),
        None => String::new(),
    };
    format!("Endpoint {}{owner}", i + 1)
}

/// The figures of one of the game's other endpoints, for the line under
/// its label.
fn other_figures(e: &OtherEndpoint) -> String {
    format!(
        "{} packets in, {} out, longest gap {:.0} ms",
        spaced(e.pkts_in),
        spaced(e.pkts_out),
        e.max_gap_ms
    )
}

/// Draw the page. Returns what the user asked for.
pub fn show(ui: &mut Ui, state: &mut State, page: &Page<'_>) -> Vec<Action> {
    let mut out = Vec::new();
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // Room for the scroll bar beside the graph's right edge.
            ui.set_max_width(ui.available_width() - theme::GAP_S);
            let v = verdict(&page.watch, page.history, page.now_ns);
            ui.add_space(theme::GAP_XS);
            let ink = if v.warn { theme::WARN } else { theme::TEXT };
            ui.add(
                egui::Label::new(RichText::new(&v.title).font(theme::strong(22.0)).color(ink))
                    .wrap(),
            );
            ui.add_space(2.0);
            ui.add(egui::Label::new(RichText::new(&v.text).color(theme::MUTED)).wrap());
            ui.add_space(theme::GAP_L);
            figure_row(ui, &figures(&page.watch, page.history, page.now_ns));
            if let Some(joined) = page.joined {
                ui.add_space(theme::GAP_S);
                ui.add(egui::Label::new(small(joined)).wrap());
            }
            ui.add_space(theme::GAP_L);
            let marks = graph(ui, page.history, page.now_ns);
            ui.add_space(6.0);
            legend(ui, marks);
            ui.add_space(theme::GAP_L + 2.0);
            check(ui, page, &mut out);
            ui.add_space(theme::GAP_L);
            advanced(ui, state, page);
            ui.add_space(theme::GAP_L);
        });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::baseline::BurstTarget;
    use crate::view::StallView;
    use std::net::Ipv4Addr;

    fn probe(ms: Option<f64>, lost: usize, newest: &[(i128, Option<f64>)]) -> Option<ProbeView> {
        let mut places = [None; ProbeView::NEWEST];
        let start = ProbeView::NEWEST - newest.len();
        for (place, (at, ms)) in places[start..].iter_mut().zip(newest) {
            *place = Some(ProbeSample {
                at_ns: at * S,
                ms: *ms,
            });
        }
        Some(ProbeView {
            median_ms: ms,
            lost,
            sent: 30,
            newest: places,
        })
    }

    fn running(own: OwnConnection) -> Snapshot {
        Snapshot {
            phase: Phase::Running,
            own,
            ..Snapshot::default()
        }
    }

    fn steady() -> OwnConnection {
        OwnConnection {
            router: probe(Some(1.2), 0, &[]),
            relay: probe(Some(18.4), 0, &[]),
            relay_site: Some("ord"),
            stall: None,
        }
    }

    fn stall(secs_ago: i128, active: bool, verdict: StallCause) -> Option<StallView> {
        Some(StallView {
            players: 3,
            secs_ago,
            active,
            verdict,
        })
    }

    #[test]
    fn each_probe_is_kept_once_and_for_five_minutes() {
        let mut h = OwnHistory::default();
        let mut own = steady();
        own.relay = probe(Some(18.0), 0, &[(10, Some(18.0)), (11, None)]);
        h.note(&running(own.clone()), 11 * S);
        // The next snapshot repeats one probe and brings one new.
        own.relay = probe(Some(18.0), 0, &[(11, None), (12, Some(19.0))]);
        h.note(&running(own.clone()), 12 * S);
        h.note(&running(own.clone()), 12 * S);
        let kept: Vec<(i128, Option<f64>)> = h.relay.iter().map(|p| (p.at_ns / S, p.ms)).collect();
        assert_eq!(kept, [(10, Some(18.0)), (11, None), (12, Some(19.0))]);
        assert!(h.router.is_empty());
        // Five minutes on, with nothing new, only the last is left; a
        // little later none.
        own.relay = probe(Some(18.0), 0, &[]);
        h.note(&running(own.clone()), 311 * S + 1);
        assert_eq!(h.relay.len(), 1);
        h.note(&running(own), 313 * S);
        assert!(h.is_empty());
    }

    #[test]
    fn a_stall_seen_over_many_snapshots_is_one_stall() {
        let mut h = OwnHistory::default();
        let mut own = steady();
        own.stall = stall(1, true, StallCause::LocalNetwork);
        h.note(&running(own.clone()), 101 * S);
        own.stall = stall(3, true, StallCause::LocalNetwork);
        h.note(&running(own.clone()), 103 * S + S / 2);
        own.stall = stall(20, false, StallCause::LocalNetwork);
        h.note(&running(own.clone()), 120 * S);
        assert_eq!(h.stalls(120 * S).count(), 1);
        let st = h.stalls[0];
        assert_eq!(
            (st.start_ns, st.end_ns, st.active),
            (100 * S, 103 * S + S / 2, false)
        );
        // Another one, a minute later, is a second stall.
        own.stall = stall(0, true, StallCause::NotYou);
        h.note(&running(own.clone()), 180 * S);
        assert_eq!(h.stalls(180 * S).count(), 2);
        assert!(h.stalls[1].active);
        // Gone from the snapshot: over. Out of the five minutes: forgotten.
        own.stall = None;
        h.note(&running(own.clone()), 182 * S);
        assert!(!h.stalls[1].active);
        h.note(&running(own), 420 * S);
        assert_eq!(h.stalls(420 * S).count(), 1);
    }

    #[test]
    fn the_last_check_is_kept_after_the_snapshot_drops_it() {
        let mut h = OwnHistory::default();
        let mut s = running(steady());
        s.check = Some(CheckView::Running { since_ns: 5 * S });
        h.note(&s, 6 * S);
        assert_eq!(h.running_since(), Some(5 * S));
        assert!(h.checked().is_none());
        s.check = Some(CheckView::Done {
            results: Vec::new(),
            verdict: CheckVerdict::NotYou,
            at_ns: 15 * S,
        });
        h.note(&s, 16 * S);
        s.check = None;
        h.note(&s, 90 * S);
        assert_eq!(h.running_since(), None);
        assert_eq!(h.checked().map(|c| c.at_ns), Some(15 * S));
        // Nor does the game closing take it away.
        s.phase = Phase::GameExited;
        h.note(&s, 95 * S);
        assert!(h.checked().is_some());
    }

    #[test]
    fn the_verdict_follows_the_footers_rule_and_names_the_cause() {
        let h = OwnHistory::default();
        let own = steady();
        let v = verdict(&Watch::Running(&own), &h, 0);
        assert_eq!(v.title, "Your connection is steady");
        assert_eq!(v.text, "No stalls in the last 5 minutes.");
        assert!(!v.warn);

        // One lost of sixty is under the footer's limit, six of sixty over.
        let mut own = steady();
        own.relay = probe(Some(18.0), 1, &[]);
        assert!(!verdict(&Watch::Running(&own), &h, 0).warn);
        own.relay = probe(Some(74.0), 6, &[]);
        let v = verdict(&Watch::Running(&own), &h, 0);
        assert_eq!(v.title, "Your connection is unsteady");
        assert!(
            v.text
                .contains("6 of the last 30 checks of the Valve relay")
        );
        let foot = super::super::rows::foot_items(&own);
        assert_eq!((foot[0].value.as_str(), foot[0].warn), ("unsteady", true));

        // The router's own loss names the local network; a router that
        // never answers beside a relay that does is said as it is.
        own.router = probe(Some(3.0), 4, &[]);
        let v = verdict(&Watch::Running(&own), &h, 0);
        assert!(v.text.contains("4 of the last 30 checks of your router"));
        own.router = probe(None, 30, &[]);
        own.relay = probe(Some(18.0), 0, &[]);
        let v = verdict(&Watch::Running(&own), &h, 0);
        assert!(v.warn && v.text.contains("Some routers never answer"));

        // A stall going on leads, and says whose side it is.
        let mut own = steady();
        own.stall = stall(2, true, StallCause::NotYou);
        let v = verdict(&Watch::Running(&own), &h, 0);
        assert_eq!(v.title, "Players are stalling, your connection answers");
        assert!(!v.warn && v.text.starts_with("3 players are stalling together."));
        own.stall = stall(2, true, StallCause::LocalNetwork);
        assert!(verdict(&Watch::Running(&own), &h, 0).warn);

        // Nothing probed yet, and the states with no session.
        let none = OwnConnection::default();
        let v = verdict(&Watch::Running(&none), &h, 0);
        assert_eq!(v.title, "No checks of your connection yet");
        assert_eq!(
            verdict(&Watch::WaitingForGame, &h, 0).title,
            "Waiting for Dark Souls III"
        );
        assert_eq!(
            verdict(&Watch::Stopped("Steam is not running"), &h, 0).text,
            "Steam is not running"
        );
        assert_eq!(
            verdict(&Watch::Stopped(""), &h, 0).text,
            "Close ds3sm and start it again."
        );
    }

    #[test]
    fn a_steady_verdict_recalls_the_stalls_of_the_last_five_minutes() {
        let mut h = OwnHistory::default();
        let mut own = steady();
        own.stall = stall(0, true, StallCause::LocalNetwork);
        h.note(&running(own.clone()), 100 * S);
        h.note(&running(own.clone()), 102 * S);
        own.stall = None;
        h.note(&running(own.clone()), 104 * S);
        let v = verdict(&Watch::Running(&own), &h, 220 * S);
        assert_eq!(
            v.text,
            "One stall in the last 5 minutes: 3 players at once for about 2 s, 2 minutes ago. \
             Your local network (Wi-Fi, cable or router) stalled too. Nothing since."
        );
        assert_eq!(figures(&Watch::Running(&own), &h, 220 * S)[2].value, "1");
        own.stall = stall(0, false, StallCause::NotYou);
        h.note(&running(own.clone()), 200 * S);
        own.stall = None;
        let v = verdict(&Watch::Running(&own), &h, 220 * S);
        assert!(
            v.text
                .starts_with("2 stalls in the last 5 minutes, the last 20 s ago.")
        );
    }

    #[test]
    fn the_figures_name_the_relay_by_its_city_and_never_guess() {
        let h = OwnHistory::default();
        let mut own = steady();
        let f = figures(&Watch::Running(&own), &h, 0);
        assert_eq!((f[0].value.as_str(), f[0].unit), ("1", "ms"));
        assert_eq!(f[1].label, "Valve relay, Chicago");
        assert_eq!((f[1].value.as_str(), f[2].value.as_str()), ("18", "0"));
        assert_eq!(
            (f[3].value.as_str(), f[3].unit, f[3].warn),
            ("0", "%", false)
        );
        own.relay = probe(None, 30, &[]);
        own.relay_site = None;
        let f = figures(&Watch::Running(&own), &h, 0);
        assert_eq!((f[1].value.as_str(), f[1].warn), ("no answer", true));
        assert_eq!(f[1].label, "Valve relay");
        assert_eq!((f[3].value.as_str(), f[3].warn), ("50", true));
        own.relay = probe(Some(18.0), 0, &[]);
        own.router = Some(ProbeView {
            median_ms: Some(1.0),
            lost: 1,
            sent: 300,
            newest: [None; ProbeView::NEWEST],
        });
        assert_eq!(figures(&Watch::Running(&own), &h, 0)[3].value, "<1");
        // With no session there is nothing to show but the stalls seen.
        let f = figures(&Watch::GameClosed, &h, 0);
        assert_eq!(
            [
                f[0].value.as_str(),
                f[1].value.as_str(),
                f[3].value.as_str()
            ],
            ["–", "–", "–"]
        );
        assert_eq!(f[1].label, "Valve relay");
    }

    #[test]
    fn a_check_result_is_worded_without_an_address() {
        let target = |kind, ip| BurstTarget { kind, ip };
        let clean: Vec<Option<f64>> = (0..200).map(|k| Some(1.0 + f64::from(k % 3))).collect();
        let mut holed = clean.clone();
        for s in &mut holed[40..44] {
            *s = None;
        }
        let results = vec![
            BurstResult::from_samples(target(Target::Router, Ipv4Addr::new(192, 0, 2, 1)), &holed),
            BurstResult::from_samples(
                target(Target::Relay, Ipv4Addr::new(198, 51, 100, 9)),
                &clean,
            ),
            BurstResult::from_samples(target(Target::Relay, Ipv4Addr::new(198, 51, 100, 10)), &[]),
        ];
        assert_eq!(loss_words(&results), "4 of 400 checks got no reply");
        assert_eq!(loss_words(&results[1..2]), "no loss in 200 checks");
        let cells = result_cells(&results[0], None);
        assert_eq!(cells[0], "Router");
        assert_eq!((cells[1].as_str(), cells[2].as_str()), ("200", "4 (2.0 %)"));
        // Four in a row at 20 a second: a hole of 200 ms.
        assert_eq!(cells[7], "200 ms");
        assert_eq!(result_cells(&results[1], None)[0], "Valve relay");
        assert_eq!(result_cells(&results[1], None)[7], "none");
        let untested = result_cells(&results[2], None);
        assert_eq!((untested[2].as_str(), untested[3].as_str()), ("–", "–"));
        // A relay is named by the site kept with the check.
        let ord = crate::valve_data::POPS
            .iter()
            .find(|p| p.code == "ord")
            .map(Site::of);
        assert_eq!(
            result_cells(&results[1], ord)[0],
            "Valve relay, Chicago (ord)"
        );
        let checked = Checked::new(results.clone(), CheckVerdict::NotYou, 0);
        assert_eq!(checked.sites, [None, None, None]);
        for (r, site) in checked.rows() {
            for cell in result_cells(r, site) {
                assert!(!cell.contains("192.") && !cell.contains("198."), "{cell}");
            }
        }
        let verdict = crate::baseline::conclude(&results);
        assert_eq!(verdict, CheckVerdict::LocalNetwork);
        let (trouble, short, full) = check_words(&verdict);
        assert!(trouble && short == "trouble on your local network");
        assert!(full.starts_with("Your local network"));
        assert!(!check_words(&CheckVerdict::NotYou).0);
    }

    /// An endpoint in the documentation range, port `port`.
    fn ep(c: u8, port: u16) -> Option<std::net::SocketAddrV4> {
        Some(std::net::SocketAddrV4::new(
            Ipv4Addr::new(198, 51, 100, c),
            port,
        ))
    }

    /// Two of the game's other endpoints, the second with its address
    /// hidden.
    fn other_endpoints() -> [OtherEndpoint; 2] {
        let other = |endpoint, owner| OtherEndpoint {
            endpoint,
            pkts_in: 10,
            pkts_out: 12,
            max_gap_ms: 240.0,
            owner,
        };
        [
            other(
                ep(90, 27017),
                Some((32590, Some("Valve Corporation".into()))),
            ),
            other(None, Some((64500, None))),
        ]
    }

    #[test]
    fn no_address_is_shown() {
        let other = other_endpoints();
        assert_eq!(
            other_label(0, &other[0]),
            "Endpoint 1, Valve Corporation (AS32590)"
        );
        assert_eq!(other_label(1, &other[1]), "Endpoint 2, AS64500");
    }

    #[test]
    fn the_small_helpers_hold() {
        assert_eq!(ago(2 * S), "just now");
        assert_eq!(ago(40 * S), "40 s ago");
        assert_eq!(ago(120 * S), "2 minutes ago");
        assert_eq!(ago(3600 * S), "60 minutes ago");
        assert_eq!(ago(2 * 3600 * S), "2 hours ago");
        assert_eq!(graph_top(0.0), 40.0);
        assert_eq!(graph_top(18.0), 40.0);
        assert_eq!(graph_top(74.0), 150.0);
        assert_eq!(graph_top(5000.0), 8000.0);
        assert_eq!(spaced(1_204), "1 204");
        assert_eq!(spaced(12), "12");
        assert_eq!(spaced(1_000_000), "1 000 000");
        assert_eq!(city("ord"), Some("Chicago"));
        assert_eq!(city("nowhere"), None);
        let samples: VecDeque<ProbeSample> = [(10, Some(5.0)), (11, None), (20, Some(6.0))]
            .into_iter()
            .map(|(at, ms)| ProbeSample { at_ns: at * S, ms })
            .collect();
        assert_eq!(nearest(&samples, 19 * S).and_then(|p| p.ms), Some(6.0));
        assert_eq!(nearest(&samples, 11 * S + 1).map(|p| p.ms), Some(None));
        assert!(nearest(&samples, 15 * S).is_none());
    }
}
