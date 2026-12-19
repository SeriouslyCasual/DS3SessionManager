//! The window's icons: our own outline drawings, kept as text and drawn as
//! lines. No icon library and no image files.
//!
//! # How an icon is stored
//!
//! Each icon is drawn on a 24 × 24 grid and written as a short *path*: the
//! notation of SVG's `<path d="...">` (`M` move, `L` line, `H`/`V`
//! horizontal/vertical line, `C`/`S` curves, `A` arc, `Z` close; lower case
//! means "relative to the current point"), plus two shorthands of ours:
//! `O cx cy r` (a circle) and `R x y w h r` (a rectangle with rounded
//! corners). [`parse`] turns a path into polylines once, at first use;
//! [`paint`] scales them into a rectangle and strokes them.
//!
//! Only this notation's subset is understood; a path that uses anything
//! else fails the unit test below, not the running program.

use super::theme;
use eframe::egui::{self, Color32, Pos2, Rect, Stroke, Vec2};
use std::sync::OnceLock;

/// The grid an icon is drawn on.
const GRID: f32 = 24.0;
/// Straight pieces a full circle is drawn with (fewer for an arc's share).
const CIRCLE_STEPS: usize = 24;
/// Straight pieces a curve is drawn with.
const CURVE_STEPS: usize = 10;

/// Declares the [`Icon`] enum and each icon's path together, so an icon
/// can't exist without its drawing.
macro_rules! icons {
    ($($name:ident => $path:literal,)*) => {
        /// An icon of the window.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Icon { $($name,)* }

        impl Icon {
            /// Every icon, in declaration order.
            pub const ALL: &'static [Icon] = &[$(Icon::$name,)*];

            /// The icon's drawing in the notation described above.
            const fn path(self) -> &'static str {
                match self { $(Icon::$name => $path,)* }
            }

            /// The icon's name, for test messages.
            #[cfg_attr(not(test), allow(dead_code))]
            pub const fn name(self) -> &'static str {
                match self { $(Icon::$name => stringify!($name),)* }
            }
        }
    };
}

icons! {
    Dots => "O 5 12 1 O 12 12 1 O 19 12 1",
    // A cog: six teeth on a wheel with a hole.
    Gear => "M9.7 5.4L10.2 2.7L13.8 2.7L14.3 5.4L16.6 6.7L19.2 5.8L21 8.9L18.9 10.7L18.9 13.3L21 15.1L19.2 18.2L16.6 17.3L14.3 18.6L13.8 21.3L10.2 21.3L9.7 18.6L7.4 17.3L4.8 18.2L3 15.1L5.1 13.3L5.1 10.7L3 8.9L4.8 5.8L7.4 6.7z O 12 12 3",
    Close => "M6 6l12 12M18 6L6 18",
    Minimise => "M6 12h12",
    Maximise => "R 6 6 12 12 1",
    Restore => "R 6 8 10 10 1 M9 8V6h9v9h-2",
    Chevron => "M9 6l6 6-6 6",
    Down => "M6 9l6 6 6-6",
    Search => "O 11 11 6 M20 20l-4.5-4.5",
    Alert => "M12 4l9 16H3z M12 10v4M12 17v.5",
    Wave => "M2 12h4l2-6 4 12 3-9 2 3h5",
    Copy => "R 8 8 12 12 2 M16 8V6a2 2 0 0 0-2-2H6a2 2 0 0 0-2 2v8a2 2 0 0 0 2 2h2",
    Block => "O 12 12 8 M6.5 6.5l11 11",
    Clock => "O 12 12 8 M12 8v4l3 2",
    Note => "M5 4h14v12l-4 4H5z M8 9h8M8 13h5",
    Tag => "M4 4h7l9 9-7 7-9-9z O 8.5 8.5 1",
    User => "O 12 8 4 M4 21c1-4 4-6 8-6s7 2 8 6",
    Link => "M10 14a4 4 0 0 0 6 0l3-3a4 4 0 0 0-6-6l-1 1 M14 10a4 4 0 0 0-6 0l-3 3a4 4 0 0 0 6 6l1-1",
    Check => "M5 12l5 5 9-10",
    Leave => "M14 4h5v16h-5 M4 12h11M11 8l4 4-4 4",
    Panel => "R 4 5 16 14 2 M14 5v14",
    // Sides and covenants: our own stand-ins, not the game's art.
    Phantom => "M6 21V10a6 6 0 0 1 12 0v11l-3-2-3 2-3-2z M10 10.5v1.5M14 10.5v1.5",
    Invader => "M2 12s4-6 10-6 10 6 10 6-4 6-10 6S2 12 2 12z O 12 12 2.5",
    Mad => "M12 3l8 5v8l-8 5-8-5V8z M12 9v6",
    Shield => "M12 3l7 3v6c0 4-3 7-7 9-4-2-7-5-7-9V6z",
    // The host's.
    Crown => "M3 8l5 4 4-7 4 7 5-4-1.5 10h-15z",
    // Kept for a later use.
    Flame => "M12 3c1 4 5 5 5 10a5 5 0 0 1-10 0c0-2 1-3 2-4 0 2 1 3 2 3 1-3-1-5 1-9z",
    Sword => "M12 3v13M8 16h8M12 16v5",
    // Equipment kinds: shown where the game's own picture of an item is
    // not available (`gameicons.rs`). A shield uses `Shield`.
    Helm => "M5 19v-8a7 7 0 0 1 14 0v8h-5v-6h-4v6z",
    Chest => "M8 4l4 2 4-2 4 3-2 4v9H6v-9L4 7z",
    Gauntlet => "M8 20v-7l-2-3V6h2v3h1V4h2v5h1V4h2v5h1V6h2v5l-1 3v6z",
    Leggings => "M7 4h10l1 16h-4l-2-10-2 10H6z",
    Ring => "O 12 14 6 M9 6l3-3 3 3-3 3z",
}

/// One stroke of an icon: points on the 24-grid, joined in order.
#[derive(Clone, Debug, PartialEq)]
pub struct Polyline {
    pub points: Vec<Pos2>,
    /// The last point joins the first.
    pub closed: bool,
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// Splits a path into command letters and numbers. A number ends at a
/// space, a comma, a letter, a second `.` or a `-` that isn't an exponent's,
/// as in SVG (`M4 12h11`, `l2.1-2.1`, `v.5`).
fn tokens(path: &str) -> Result<Vec<Token>, String> {
    let mut out = Vec::new();
    let mut num = String::new();
    let flush = |num: &mut String, out: &mut Vec<Token>| -> Result<(), String> {
        if !num.is_empty() {
            let v: f32 = num.parse().map_err(|_| format!("bad number `{num}`"))?;
            out.push(Token::Num(v));
            num.clear();
        }
        Ok(())
    };
    for c in path.chars() {
        match c {
            '0'..='9' => num.push(c),
            '.' => {
                if num.contains('.') {
                    flush(&mut num, &mut out)?;
                }
                num.push(c);
            }
            '-' => {
                flush(&mut num, &mut out)?;
                num.push(c);
            }
            ' ' | ',' => flush(&mut num, &mut out)?,
            c if c.is_ascii_alphabetic() => {
                flush(&mut num, &mut out)?;
                out.push(Token::Cmd(c));
            }
            c => return Err(format!("unexpected `{c}`")),
        }
    }
    flush(&mut num, &mut out)?;
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Token {
    Cmd(char),
    Num(f32),
}

/// Turn a path into polylines on the 24-grid.
pub fn parse(path: &str) -> Result<Vec<Polyline>, String> {
    let toks = tokens(path)?;
    let mut i = 0;
    // The next `N` numbers, as an array.
    let take = |n: usize, cmd: char, i: &mut usize| -> Result<Vec<f32>, String> {
        let mut v = Vec::with_capacity(n);
        for _ in 0..n {
            match toks.get(*i) {
                Some(Token::Num(x)) => v.push(*x),
                _ => return Err(format!("`{cmd}` needs {n} numbers")),
            }
            *i += 1;
        }
        Ok(v)
    };
    let mut done: Vec<Polyline> = Vec::new();
    let mut cur: Vec<Pos2> = Vec::new(); // the polyline being drawn
    let mut at = Pos2::ZERO; // the current point
    let mut last_ctrl: Option<Pos2> = None; // for `S`: the previous curve's second handle
    let mut cmd = ' ';
    fn finish(cur: &mut Vec<Pos2>, done: &mut Vec<Polyline>, closed: bool) {
        if cur.len() > 1 {
            done.push(Polyline {
                points: std::mem::take(cur),
                closed,
            });
        } else {
            cur.clear();
        }
    }
    while i < toks.len() {
        // A letter starts a command; numbers alone repeat the last one
        // (after `M`, as lines).
        if let Token::Cmd(c) = toks[i] {
            cmd = c;
            i += 1;
        } else if cmd == 'M' {
            cmd = 'L';
        } else if cmd == 'm' {
            cmd = 'l';
        } else if matches!(cmd, ' ' | 'Z' | 'z') {
            return Err("a number where a command is expected".into());
        }
        let rel = cmd.is_ascii_lowercase();
        let base = if rel { at.to_vec2() } else { Vec2::ZERO };
        let mut ctrl = None;
        match cmd.to_ascii_uppercase() {
            'M' => {
                let v = take(2, cmd, &mut i)?;
                finish(&mut cur, &mut done, false);
                at = Pos2::new(v[0], v[1]) + base;
                cur.push(at);
            }
            'L' => {
                let v = take(2, cmd, &mut i)?;
                at = Pos2::new(v[0], v[1]) + base;
                cur.push(at);
            }
            'H' => {
                let v = take(1, cmd, &mut i)?;
                at.x = v[0] + base.x;
                cur.push(at);
            }
            'V' => {
                let v = take(1, cmd, &mut i)?;
                at.y = v[0] + base.y;
                cur.push(at);
            }
            'C' | 'S' => {
                let smooth = cmd.eq_ignore_ascii_case(&'S');
                let v = take(if smooth { 4 } else { 6 }, cmd, &mut i)?;
                let p = |k: usize| Pos2::new(v[k], v[k + 1]) + base;
                // `S` mirrors the previous curve's second handle.
                let (c1, c2, end) = if smooth {
                    let c1 = last_ctrl.map_or(at, |c| at + (at - c));
                    (c1, p(0), p(2))
                } else {
                    (p(0), p(2), p(4))
                };
                for s in 1..=CURVE_STEPS {
                    let t = s as f32 / CURVE_STEPS as f32;
                    let u = 1.0 - t;
                    let x = u * u * u * at.to_vec2()
                        + 3.0 * u * u * t * c1.to_vec2()
                        + 3.0 * u * t * t * c2.to_vec2()
                        + t * t * t * end.to_vec2();
                    cur.push(x.to_pos2());
                }
                at = end;
                ctrl = Some(c2);
            }
            'A' => {
                let v = take(7, cmd, &mut i)?;
                if (v[0] - v[1]).abs() > 1e-3 {
                    return Err("only circular arcs are supported".into());
                }
                let end = Pos2::new(v[5], v[6]) + base;
                arc(&mut cur, at, end, v[0], v[3] != 0.0, v[4] != 0.0);
                at = end;
            }
            'Z' => {
                let start = cur.first().copied();
                finish(&mut cur, &mut done, true);
                // Drawing may go on from the start point.
                if let Some(s) = start {
                    at = s;
                    cur.push(at);
                }
            }
            'O' => {
                let v = take(3, cmd, &mut i)?;
                finish(&mut cur, &mut done, false);
                let (c, r) = (Pos2::new(v[0], v[1]), v[2]);
                let points = (0..CIRCLE_STEPS)
                    .map(|s| {
                        let a = s as f32 / CIRCLE_STEPS as f32 * std::f32::consts::TAU;
                        c + r * Vec2::new(a.cos(), a.sin())
                    })
                    .collect();
                done.push(Polyline {
                    points,
                    closed: true,
                });
            }
            'R' => {
                let v = take(5, cmd, &mut i)?;
                finish(&mut cur, &mut done, false);
                done.push(round_rect(v[0], v[1], v[2], v[3], v[4]));
            }
            other => return Err(format!("unsupported command `{other}`")),
        }
        last_ctrl = ctrl;
    }
    finish(&mut cur, &mut done, false);
    Ok(done)
}

/// Append a circular arc of radius `r` from `from` to `to` (SVG's `A` with
/// equal radii): `large` picks the longer way round, `sweep` the clockwise
/// one on screen.
fn arc(out: &mut Vec<Pos2>, from: Pos2, to: Pos2, r: f32, large: bool, sweep: bool) {
    let chord = to - from;
    let half = chord.length() / 2.0;
    if half < 1e-4 {
        return;
    }
    // A radius too small to span the chord grows to fit, as in SVG.
    let r = r.max(half);
    let mid = from + chord / 2.0;
    // The centre sits on the chord's perpendicular; which side depends on
    // the two flags.
    let up = (r * r - half * half).max(0.0).sqrt();
    let perp = Vec2::new(-chord.y, chord.x) / (2.0 * half);
    let centre = if large == sweep {
        mid - perp * up
    } else {
        mid + perp * up
    };
    let a0 = (from - centre).angle();
    let mut da = (to - centre).angle() - a0;
    let tau = std::f32::consts::TAU;
    if sweep && da < 0.0 {
        da += tau;
    } else if !sweep && da > 0.0 {
        da -= tau;
    }
    let steps = ((da.abs() / tau * CIRCLE_STEPS as f32).ceil() as usize).max(2);
    for s in 1..=steps {
        let a = a0 + da * s as f32 / steps as f32;
        out.push(centre + r * Vec2::new(a.cos(), a.sin()));
    }
}

/// A rectangle with corners of radius `r`, as one closed polyline.
fn round_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Polyline {
    let r = r.min(w / 2.0).min(h / 2.0);
    let mut points = Vec::new();
    if r <= 0.0 {
        points.extend([
            Pos2::new(x, y),
            Pos2::new(x + w, y),
            Pos2::new(x + w, y + h),
            Pos2::new(x, y + h),
        ]);
    } else {
        // Clockwise from the top edge's left end; each corner is an arc.
        let corners = [
            (Pos2::new(x + w - r, y), Pos2::new(x + w, y + r)),
            (Pos2::new(x + w, y + h - r), Pos2::new(x + w - r, y + h)),
            (Pos2::new(x + r, y + h), Pos2::new(x, y + h - r)),
            (Pos2::new(x, y + r), Pos2::new(x + r, y)),
        ];
        for (from, to) in corners {
            points.push(from);
            arc(&mut points, from, to, r, false, true);
        }
    }
    Polyline {
        points,
        closed: true,
    }
}

// ---------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------

/// Every icon's polylines, parsed once.
fn shapes(icon: Icon) -> &'static [Polyline] {
    static ALL: OnceLock<Vec<Vec<Polyline>>> = OnceLock::new();
    let all = ALL.get_or_init(|| {
        Icon::ALL
            .iter()
            // The unit test parses every icon, so a failure can't ship;
            // an icon that failed anyway is drawn as nothing.
            .map(|i| parse(i.path()).unwrap_or_default())
            .collect()
    });
    &all[icon as usize]
}

/// Draw `icon` in `color`, scaled to fill `rect` (a square).
pub fn paint(painter: &egui::Painter, rect: Rect, icon: Icon, color: Color32) {
    let scale = rect.width().min(rect.height()) / GRID;
    let stroke = Stroke::new(theme::ICON_STROKE * scale.max(0.75), color);
    let origin = rect.center() - Vec2::splat(GRID * scale / 2.0);
    for line in shapes(icon) {
        let points: Vec<Pos2> = line
            .points
            .iter()
            .map(|p| origin + p.to_vec2() * scale)
            .collect();
        if line.closed {
            painter.add(egui::Shape::closed_line(points, stroke));
        } else {
            painter.add(egui::Shape::line(points, stroke));
        }
    }
}

/// An icon as a part of a layout: takes a `size` × `size` square.
pub fn show(ui: &mut egui::Ui, icon: Icon, size: f32, color: Color32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        paint(ui.painter(), rect, icon, color);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_parses_and_stays_on_the_grid() {
        for &icon in Icon::ALL {
            let lines = parse(icon.path()).unwrap_or_else(|e| panic!("{}: {e}", icon.name()));
            assert!(!lines.is_empty(), "{}", icon.name());
            for l in &lines {
                assert!(l.points.len() >= 2, "{}", icon.name());
                for p in &l.points {
                    assert!(
                        (0.0..=GRID).contains(&p.x) && (0.0..=GRID).contains(&p.y),
                        "{}: {p:?} is off the grid",
                        icon.name()
                    );
                }
            }
        }
    }

    #[test]
    fn numbers_split_as_in_svg() {
        assert_eq!(
            tokens("M4 12h11l2.1-2.1v.5").unwrap(),
            vec![
                Token::Cmd('M'),
                Token::Num(4.0),
                Token::Num(12.0),
                Token::Cmd('h'),
                Token::Num(11.0),
                Token::Cmd('l'),
                Token::Num(2.1),
                Token::Num(-2.1),
                Token::Cmd('v'),
                Token::Num(0.5),
            ]
        );
        assert_eq!(
            tokens("1.5.5").unwrap(),
            vec![Token::Num(1.5), Token::Num(0.5)]
        );
    }

    #[test]
    fn lines_relative_and_absolute() {
        let l = parse("M6 6l12 12M18 6L6 18").unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(
            l[0].points,
            vec![Pos2::new(6.0, 6.0), Pos2::new(18.0, 18.0)]
        );
        assert_eq!(
            l[1].points,
            vec![Pos2::new(18.0, 6.0), Pos2::new(6.0, 18.0)]
        );
        assert!(!l[0].closed);
        // H, V and Z.
        let l = parse("M5 4h14v12H5z").unwrap();
        assert_eq!(l.len(), 1);
        assert!(l[0].closed);
        assert_eq!(l[0].points.last(), Some(&Pos2::new(5.0, 16.0)));
    }

    #[test]
    fn an_arc_ends_at_its_end_point_and_keeps_its_radius() {
        // A half circle of radius 6 from (6,10) to (18,10), over the top.
        let l = parse("M6 10a6 6 0 0 1 12 0").unwrap();
        let pts = &l[0].points;
        let end = pts.last().unwrap();
        assert!((end.x - 18.0).abs() < 1e-3 && (end.y - 10.0).abs() < 1e-3);
        let centre = Pos2::new(12.0, 10.0);
        for p in pts {
            assert!(((*p - centre).length() - 6.0).abs() < 1e-3, "{p:?}");
            // Sweep 1 from left to right goes over the top (smaller y).
            assert!(p.y <= 10.0 + 1e-3, "{p:?}");
        }
    }

    #[test]
    fn a_curve_ends_at_its_end_point() {
        let l = parse("M4 21c1-4 4-6 8-6s7 2 8 6").unwrap();
        assert_eq!(l.len(), 1);
        let end = l[0].points.last().unwrap();
        assert!((end.x - 20.0).abs() < 1e-3 && (end.y - 21.0).abs() < 1e-3);
    }

    #[test]
    fn what_is_not_understood_is_an_error() {
        for bad in [
            "M1 2 Q3 4 5 6",
            "M1",
            "5 5",
            "M1 2 a4 2 0 0 0 6 0",
            "M1 2 #",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn circle_and_rectangle_shorthands() {
        let l = parse("O 12 12 8 R 6 6 12 12 0").unwrap();
        assert_eq!(l.len(), 2);
        assert!(l.iter().all(|p| p.closed));
        assert_eq!(l[0].points.len(), CIRCLE_STEPS);
        assert_eq!(l[1].points.len(), 4);
        // Rounded: every point stays inside the rectangle.
        let r = round_rect(4.0, 5.0, 16.0, 14.0, 2.0);
        for p in &r.points {
            assert!((4.0 - 1e-3..=20.0 + 1e-3).contains(&p.x), "{p:?}");
            assert!((5.0 - 1e-3..=19.0 + 1e-3).contains(&p.y), "{p:?}");
        }
    }
}
