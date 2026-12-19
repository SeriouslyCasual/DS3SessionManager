//! The first-run card: what ds3sm reads, said once, before anything is
//! read. Until its button is pressed no monitor runs: nothing is watched
//! and the game is not opened. After that, monitoring starts by itself
//! with the window (`first_run_done` in the `[window]` table).

use super::data::Database;
use super::icons::{self, Icon};
use super::parts::{self, ButtonKind};
use super::settings;
use super::theme;
use crate::config::Settings;
use eframe::egui::{self, Ui};

/// The card's width.
const WIDTH: f32 = 440.0;
/// Width kept at the right of the switch row for its control.
#[cfg(feature = "game")]
const CONTROL: f32 = 110.0;

/// What ds3sm does on this PC, one line each, for this build and the card's
/// "Read the game" switch (`read_game`; a build without the game reader
/// has no switch and never reads).
fn promises(read_game: bool) -> Vec<&'static str> {
    let mut lines = vec![
        "Needs administrator rights to time network packets.",
        "Everything stays on this PC; nothing is uploaded.",
    ];
    if !cfg!(feature = "game") {
        lines.push(CHANGES);
    } else if read_game {
        lines.push("Reads the game's memory for characters, levels and equipment.");
        lines.push(
            "Shows the game's own item icons, read from your installed game's files. None are \
             part of ds3sm.",
        );
        lines.push(CHANGES);
    } else {
        lines.push(NETWORK_ONLY);
    }
    lines
}

/// What the build does to the game while it reads it; each build holds its
/// own line only. The block-list refresh is automatic and on by default
/// (Settings, Actions), so the line must not say "only when you ask".
#[cfg(feature = "actions")]
const CHANGES: &str = "Changes the game in two ways only: it leaves a session when you ask, and \
                       makes the game read its block list again when your Steam block list \
                       changes. Each can also be switched off in Settings, Actions.";
#[cfg(not(feature = "actions"))]
const CHANGES: &str = "This build cannot change the game.";

/// The card's line with "Read the game" off.
const NETWORK_ONLY: &str = "Network-only view: ds3sm neither reads nor changes the game.";

/// The line under the card's "Read the game" switch.
#[cfg(feature = "actions")]
const SWITCH_LINE: &str = "Governs reading the game and both game actions. Off gives the \
                           network-only view.";
#[cfg(all(feature = "game", not(feature = "actions")))]
const SWITCH_LINE: &str = "Off gives the network-only view.";

/// What the "Player places" row says about the database in use.
fn places_text(database: Database) -> &'static str {
    match database {
        Database::GeoLite => "From GeoLite2 City, in the geo folder.",
        Database::DbIp => {
            "From DB-IP City Lite, in the geo folder. GeoLite2 City is usually more accurate: \
             add it in Settings, Data."
        }
        Database::None => {
            "No database in the geo folder yet, so places are not shown. Settings, Data says \
             how to add one."
        }
    }
}

/// One line with a check mark in front.
fn check_line(ui: &mut Ui, text: &str) {
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = theme::GAP_S;
        icons::show(ui, Icon::Check, 16.0, theme::EMBER);
        ui.add(egui::Label::new(egui::RichText::new(text).color(theme::TEXT)).wrap());
    });
    ui.add_space(theme::GAP_S);
}

/// What drawing the card gave.
pub struct Shown {
    /// "Start monitoring" was pressed.
    pub start: bool,
    /// How much taller the page would have to be for the whole card to
    /// show without scrolling (points; 0 or less: it fits).
    pub short_by: f32,
}

/// Draw the card in the middle of `ui`. `settings` is changed in place (the
/// "Read the game" switch).
pub fn show(ui: &mut Ui, settings: &mut Settings, database: Database) -> Shown {
    // In builds without the game reader the card has no switch.
    let _ = &settings;
    let mut start = false;
    let out = egui::ScrollArea::vertical()
        .id_salt("first-run")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let width = WIDTH.min(ui.available_width() - 2.0 * theme::GAP_L);
            let side = ((ui.available_width() - width) / 2.0).max(0.0);
            ui.add_space(theme::GAP_XL);
            // A column of the card's width in the middle of the page.
            let top_left = ui.cursor().min + egui::vec2(side, 0.0);
            let column = egui::Rect::from_min_size(top_left, egui::vec2(width, 0.0));
            let builder = egui::UiBuilder::new()
                .max_rect(column)
                .layout(egui::Layout::top_down(egui::Align::Min));
            {
                ui.scope_builder(builder, |ui| {
                    parts::card(ui, |ui| {
                        ui.set_width(width - 2.0 * theme::GAP_L);
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.label(
                            egui::RichText::new("Before you start")
                                .font(theme::strong(theme::SIZE_HEADING)),
                        );
                        ui.add_space(theme::GAP_S);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(
                                    "ds3sm watches your own PC's Steam connections while Dark Souls III \
                                     runs. It shows who you are connected to, their ping and \
                                     whether the path is direct or relayed.",
                                )
                                .color(theme::MUTED),
                            )
                            .wrap(),
                        );
                        ui.add_space(theme::GAP_M);
                        #[cfg(feature = "game")]
                        let read_game = settings.read_game;
                        #[cfg(not(feature = "game"))]
                        let read_game = false;
                        for line in promises(read_game) {
                            check_line(ui, line);
                        }
                        #[cfg(feature = "game")]
                        settings::row(
                            ui,
                            "Read the game",
                            SWITCH_LINE,
                            None,
                            CONTROL,
                            |ui| {
                                parts::switch(ui, &mut settings.read_game, "Read the game");
                            },
                        );
                        settings::row(
                            ui,
                            "Player places",
                            places_text(database),
                            None,
                            0.0,
                            |_| {},
                        );
                        ui.add_space(theme::GAP_L);
                        let button =
                            parts::button(ui, ButtonKind::Primary, None, "Start monitoring");
                        start = button.clicked();
                        ui.add_space(theme::GAP_XS);
                    });
                });
            }
            ui.add_space(theme::GAP_XL);
        });
    Shown {
        start,
        short_by: out.content_size.y - out.inner_rect.height(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_card_says_what_this_build_does() {
        let game = cfg!(feature = "game");
        let actions = cfg!(feature = "actions");
        for read_game in [true, false] {
            let lines = promises(read_game);
            let says = |text: &str| lines.iter().any(|l| l.contains(text));
            assert!(lines[0].contains("administrator"));
            assert!(lines[1].contains("stays on this PC"));
            // Reading the game is named exactly when the build can and the
            // switch is on; the two changes exactly when it also has them.
            let reads = game && read_game;
            assert_eq!(says("game's memory"), reads, "{read_game}");
            assert_eq!(says("two ways only"), reads && actions, "{read_game}");
            assert_eq!(says("item icons"), reads, "{read_game}");
            // A build that cannot change the game says so while it reads.
            assert_eq!(
                says("cannot change the game"),
                !actions && (!game || read_game),
                "{read_game}"
            );
            // Off: the network-only view, and neither reading nor changes.
            assert_eq!(says("neither reads nor changes"), game && !read_game);
        }
        // The switch's line says it governs the actions too, where there
        // are any.
        #[cfg(feature = "game")]
        assert_eq!(SWITCH_LINE.contains("both game actions"), actions);
    }

    #[test]
    fn the_places_row_names_the_database() {
        assert!(places_text(Database::GeoLite).contains("GeoLite2 City"));
        assert!(places_text(Database::DbIp).starts_with("From DB-IP"));
        assert!(places_text(Database::None).contains("not shown"));
    }
}
