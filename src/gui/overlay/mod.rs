//! The in-game overlay: a small list of the players over the game.
//!
//! It is a window of ds3sm's own, shown from outside the game: click-through,
//! never activated, always on top only while the game is in front. Nothing
//! is loaded into the game, nothing of the game is read or changed here.
//!
//! The first rule is cost: the game keeps its direct path to the display
//! and its frame times. So
//! - while the overlay and the alert sounds are switched off nothing here
//!   runs at all (with a sound on, only the alerts are followed), and
//!   while there is nothing to show there is no window;
//! - it is redrawn only when what it shows changes ([`block::Block`]
//!   equality), and nothing on it changes by the clock;
//! - it is drawn on the processor, on a thread of low priority, and handed
//!   to Windows as one finished picture;
//! - it follows the game's window through Windows' own notifications, with
//!   no timer.
//!
//! Parts:
//! - `block.rs`: what is shown, as plain data;
//! - `model.rs`: a snapshot and the settings to a block (pure);
//! - `paint.rs`: a block to egui shapes, with the window's theme and icons;
//! - `raster.rs`: egui's shapes to pixels, on the processor;
//! - `window.rs`: the Windows side: the window, its place, its thread;
//! - `page.rs`: the Settings page's Overlay category;
//! - here: [`Renderer`] (a block to a picture) and [`Driver`], which the
//!   rest of the window talks to.

pub mod block;
pub mod model;
pub mod page;
pub mod paint;
pub mod raster;
pub mod window;

use super::sound::{self, Sound};
use crate::config::{OverlayLook, OverlaySettings, SoundSettings};
use crate::view::Snapshot;
use block::Block;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The shortest time between two sounds of one class: a ping that hovers
/// at its limit rings once.
const SOUND_EVERY: Duration = Duration::from_secs(5);

/// Draws blocks into pictures: the layout and the textures its shapes
/// refer to, kept between pictures.
pub struct Renderer {
    painter: paint::Painter,
    textures: raster::Textures,
}

impl Renderer {
    pub fn new() -> Self {
        Renderer {
            painter: paint::Painter::new(),
            textures: raster::Textures::default(),
        }
    }

    /// The picture of `block` with `look` at `pixels_per_point`. An empty
    /// block gives an empty picture.
    pub fn render(
        &mut self,
        block: &Block,
        look: &OverlayLook,
        pixels_per_point: f32,
    ) -> raster::Canvas {
        let mut painted = self.painter.paint(block, look, pixels_per_point);
        self.textures.take(&mut painted.textures);
        let mut canvas = raster::Canvas::new(painted.size[0], painted.size[1]);
        raster::draw(
            &mut canvas,
            &painted.primitives,
            &self.textures,
            painted.pixels_per_point,
        );
        canvas
    }
}

/// What the rest of the window holds of the overlay. Told each snapshot
/// and each change of the settings; decides what is shown and tells the
/// overlay's thread only when that changed. It also rings the alert
/// sounds, which go by the same alerts and work without the overlay.
#[derive(Default)]
pub struct Driver {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The overlay is switched on.
    on: bool,
    sounds: SoundSettings,
    /// When each class of sound last rang (safety, lag).
    rang: [Option<Instant>; 2],
    /// Hidden by the hotkey, until it is pressed again.
    hidden: bool,
    look: OverlayLook,
    tracker: model::Tracker,
    /// The overlay's thread: started when there is first something to
    /// show, ended when the overlay is switched off.
    thread: Option<window::Handle>,
    /// What the thread was last told to show.
    sent: Option<(Block, OverlayLook)>,
    /// The Settings page's Overlay category is open: with no player to
    /// list, the invented players of its preview are shown where the
    /// overlay sits (over the game, or on the primary monitor without one).
    preview: bool,
    /// The thread was told to use the primary monitor without a game.
    fallback: bool,
}

impl Driver {
    pub fn new() -> Self {
        Driver::default()
    }

    /// Take the settings (at the start and after each change) and show
    /// what they give for `snapshot`, the newest one.
    pub fn configure(
        &self,
        settings: &OverlaySettings,
        sounds: SoundSettings,
        snapshot: Option<&Snapshot>,
    ) {
        let mut state = self.lock();
        if state.on == settings.enabled && state.look == settings.look && state.sounds == sounds {
            return;
        }
        if !settings.enabled && !sounds.safety && !sounds.lag {
            // All off: no window, no thread, nothing remembered.
            let old = std::mem::take(&mut *state);
            state.preview = old.preview;
            drop(state);
            // Ends the thread (it waits for it), outside the lock.
            drop(old);
            return;
        }
        let ended = if settings.enabled {
            None
        } else {
            state.sent = None;
            state.hidden = false;
            state.fallback = false;
            state.thread.take()
        };
        state.on = settings.enabled;
        state.look = settings.look.clone();
        state.sounds = sounds;
        self.show(&mut state, snapshot);
        drop(state);
        drop(ended);
    }

    /// A new snapshot (`None`: nothing is monitored any more). Costs one
    /// lock while the overlay and the sounds are off.
    pub fn note(&self, snapshot: Option<&Snapshot>) {
        let mut state = self.lock();
        if state.on || state.sounds.safety || state.sounds.lag {
            self.show(&mut state, snapshot);
        }
    }

    /// The hotkey: hide the overlay, or show it again. Returns whether it
    /// is hidden now (`None`: the overlay is off, nothing changed).
    pub fn toggle_hidden(&self, snapshot: Option<&Snapshot>) -> Option<bool> {
        let mut state = self.lock();
        if !state.on {
            return None;
        }
        state.hidden = !state.hidden;
        self.show(&mut state, snapshot);
        Some(state.hidden)
    }

    /// The Settings page's Overlay category was opened or left (also: the
    /// window was minimised with it open).
    pub fn preview(&self, on: bool, snapshot: Option<&Snapshot>) {
        let mut state = self.lock();
        if state.preview == on {
            return;
        }
        state.preview = on;
        if state.on {
            self.show(&mut state, snapshot);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn show(&self, state: &mut State, snapshot: Option<&Snapshot>) {
        // Stepped while hidden too, so what was seen meanwhile is not
        // raised as new when the overlay returns.
        let now = Instant::now();
        let mut block = state.tracker.step(snapshot, &state.look, now);
        let news = state.tracker.take_news();
        for (i, wanted, sound) in [
            (0, news.safety && state.sounds.safety, Sound::Safety),
            (1, news.lag && state.sounds.lag, Sound::Lag),
        ] {
            let lately = state.rang[i].is_some_and(|at| now.duration_since(at) < SOUND_EVERY);
            if wanted && !lately {
                state.rang[i] = Some(now);
                sound::play(sound);
                // One at a time: the safety sound comes first.
                break;
            }
        }
        if !state.on {
            return;
        }
        if state.hidden {
            block = Block::default();
        } else if state.preview && block.rows.is_empty() {
            // Nobody to list while the look is being set: the page's
            // invented players, so every part of it can be seen in place.
            block = page::sample(&state.look);
        }
        if state
            .sent
            .as_ref()
            .is_some_and(|(b, l)| *b == block && *l == state.look)
        {
            return;
        }
        if state.thread.is_none() {
            if block.is_empty() {
                return;
            }
            // Made on the overlay's thread, with its first picture.
            let mut renderer: Option<Renderer> = None;
            state.thread = window::Handle::start(Box::new(move |block, look, pixels_per_point| {
                renderer
                    .get_or_insert_with(Renderer::new)
                    .render(block, look, pixels_per_point)
            }));
        }
        let Some(thread) = &state.thread else {
            return;
        };
        let mut alive = true;
        let fallback = state.preview;
        if state.fallback != fallback {
            alive = thread.send(window::Order::Fallback(fallback));
            state.fallback = fallback;
        }
        alive = alive
            && thread.send(window::Order::Show(
                block.clone(),
                Box::new(state.look.clone()),
            ));
        if alive {
            state.sent = Some((block, state.look.clone()));
        } else {
            // The thread has ended (a panic there): forgotten, so the next
            // snapshot starts a new one.
            state.thread = None;
            state.sent = None;
            state.fallback = false;
        }
    }
}

#[cfg(test)]
mod driver_tests {
    use super::*;

    #[test]
    fn a_thread_that_has_ended_is_forgotten() {
        let driver = Driver::new();
        {
            let mut state = driver.lock();
            state.on = true;
            state.thread = Some(window::Handle::ended());
        }
        // With the page open there is something to show: the preview.
        driver.preview(true, None);
        let state = driver.lock();
        assert!(state.thread.is_none() && state.sent.is_none() && !state.fallback);
    }
}
