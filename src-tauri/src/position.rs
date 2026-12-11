//! Where the main window appears when Clipster is summoned.
//!
//! Windows' own `Win+V` opens next to the caret, so an always-centered window
//! is a long trip for the eyes and the mouse — and on a multi-monitor desk
//! "the center of the screen" is often a different screen entirely. By default
//! Clipster opens just below the spot the paste will land in: the text
//! insertion point when the focused app reports one (see [`crate::caret`]),
//! and the mouse pointer when it does not. Centering stays available as a
//! setting.
//!
//! All arithmetic here is in physical (device) pixels, which is what Tauri's
//! cursor and monitor APIs report. Mixed-DPI desks need no special casing
//! beyond [`rescale`], which converts the window's current physical size to the
//! size it will have once Windows re-scales it for the target monitor.

use tauri::{AppHandle, Manager, PhysicalPosition, Runtime, WebviewWindow};

use crate::caret::CaretService;
use crate::db::DbState;

/// Gap between the anchor and the nearest edge of the window, in logical
/// pixels. Large enough that the window never opens directly over the caret or
/// under the pointer (which would swallow the first click), small enough to
/// still read as "attached to" whatever summoned it.
const ANCHOR_GAP: f64 = 12.0;

/// How long to wait for the focused app to report its caret before giving up
/// and opening next to the pointer instead.
///
/// Reading the caret is normally a few milliseconds (see [`crate::caret`]), but
/// it is a cross-process query: a busy or hung app must never hold up the
/// window the user just asked for.
const CARET_BUDGET: std::time::Duration = std::time::Duration::from_millis(150);

/// A rectangle in physical pixels, mirroring a monitor's work area: the screen
/// minus the taskbar and any other reserved edges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    fn bottom(self) -> i32 {
        self.y + self.height
    }

    fn center_x(self) -> i32 {
        self.x + self.width / 2
    }
}

/// The zero-sized anchor a bare point makes, used when the only thing we know
/// is where the mouse pointer is.
pub fn point_anchor(x: i32, y: i32) -> Rect {
    Rect {
        x,
        y,
        width: 0,
        height: 0,
    }
}

/// Top-left corner for a `window`-sized window opened just below `anchor`, kept
/// inside `area`.
///
/// The window is centered horizontally on the anchor and sits `gap` pixels
/// below it — the shape of a context menu, which is what "below my cursor"
/// means in practice. Anchoring on a *rect* rather than a point is what keeps a
/// caret anchor readable: the window clears the whole line being typed instead
/// of covering it from the caret's top edge down.
///
/// When the window would hang off the bottom of the work area it flips above
/// the anchor instead, and as a last resort it is clamped to the work area so
/// no edge is ever off-screen.
///
/// All values are physical pixels in virtual-screen coordinates, so `area.x` /
/// `area.y` are negative for monitors placed left of or above the primary one.
pub fn place_near_anchor(anchor: Rect, window: (i32, i32), area: Rect, gap: i32) -> (i32, i32) {
    let (width, height) = window;

    let below = anchor.bottom() + gap;
    let above = anchor.y - gap - height;
    // Flip above the anchor only when the window both overflows the bottom
    // edge and genuinely fits above; otherwise clamping below looks less
    // broken than a window pinned to the top edge with the caret behind it.
    let y = if below + height > area.bottom() && above >= area.y {
        above
    } else {
        below
    };

    (
        clamp_axis(anchor.center_x() - width / 2, width, area.x, area.width),
        clamp_axis(y, height, area.y, area.height),
    )
}

/// Clamp `start` so that a `span`-long window stays within `extent` pixels of
/// `origin`. A window larger than the work area is pinned to the origin rather
/// than pushed off the opposite edge.
fn clamp_axis(start: i32, span: i32, origin: i32, extent: i32) -> i32 {
    let max = origin + (extent - span).max(0);
    start.clamp(origin, max)
}

/// Convert a physical window size measured at `from_scale` to the physical size
/// the same window will have at `to_scale`.
///
/// Moving a window between monitors of different DPI makes Windows re-scale it,
/// so placement has to be computed against the size it will end up with, not
/// the size it has right now. Nonsensical scale factors fall back to the input
/// size rather than producing a zero-sized window.
pub fn rescale(size: (u32, u32), from_scale: f64, to_scale: f64) -> (i32, i32) {
    let fallback = (size.0 as i32, size.1 as i32);
    if !(from_scale.is_finite() && to_scale.is_finite()) || from_scale <= 0.0 || to_scale <= 0.0 {
        return fallback;
    }
    let factor = to_scale / from_scale;
    (
        (size.0 as f64 * factor).round() as i32,
        (size.1 as f64 * factor).round() as i32,
    )
}

/// Position the main window according to the user's preference, immediately
/// before it is shown.
///
/// Best-effort throughout: if the anchor or monitor can't be read, the window
/// simply opens where it already is, which is no worse than the fixed-position
/// behavior this replaces.
pub fn place<R: Runtime>(app: &AppHandle<R>, win: &WebviewWindow<R>) {
    let at_cursor = app
        .try_state::<DbState>()
        .map(|db| db.window_at_cursor().unwrap_or(true))
        .unwrap_or(true);

    if at_cursor {
        if let Err(e) = move_to_anchor(app, win) {
            eprintln!("clipster: could not place the window: {e}");
        }
    } else if let Err(e) = win.center() {
        eprintln!("clipster: could not center the window: {e}");
    }
}

/// Where the window should attach itself: the caret of the app the user was
/// just typing in, or the mouse pointer when that app reports no caret (a
/// canvas, a game, the desktop — or simply an app with nothing focused).
///
/// Must be called while Clipster's own window is still hidden, or the "focused
/// app" is Clipster itself.
fn anchor<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<Rect> {
    let caret = app
        .try_state::<CaretService>()
        .and_then(|svc| svc.anchor(crate::focus::captured(app), CARET_BUDGET));
    if let Some(rect) = caret {
        return Ok(rect);
    }
    let cursor = app.cursor_position()?;
    Ok(point_anchor(
        cursor.x.round() as i32,
        cursor.y.round() as i32,
    ))
}

/// Move `win` so it opens just below the caret (or the pointer), on whichever
/// monitor that anchor is on.
fn move_to_anchor<R: Runtime>(app: &AppHandle<R>, win: &WebviewWindow<R>) -> tauri::Result<()> {
    let anchor = anchor(app)?;
    let (focus_x, focus_y) = (anchor.center_x() as f64, anchor.y as f64);
    // `monitor_from_point` returns `None` when the anchor sits in a gap
    // between mismatched monitors; the primary monitor is a sane stand-in.
    let monitor = match app.monitor_from_point(focus_x, focus_y)? {
        Some(monitor) => monitor,
        None => match app.primary_monitor()? {
            Some(monitor) => monitor,
            None => return Ok(()),
        },
    };

    let target_scale = monitor.scale_factor();
    let outer = win.outer_size()?;
    let size = rescale(
        (outer.width, outer.height),
        win.scale_factor()?,
        target_scale,
    );

    let work_area = monitor.work_area();
    let area = Rect {
        x: work_area.position.x,
        y: work_area.position.y,
        width: work_area.size.width as i32,
        height: work_area.size.height as i32,
    };

    let gap = (ANCHOR_GAP * target_scale).round() as i32;
    let (x, y) = place_near_anchor(anchor, size, area, gap);
    win.set_position(PhysicalPosition::new(x, y))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1920x1080 primary monitor with a 40px taskbar along the bottom.
    const PRIMARY: Rect = Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1040,
    };

    const WINDOW: (i32, i32) = (880, 560);
    const GAP: i32 = 12;

    #[test]
    fn window_is_centered_on_the_cursor_and_sits_below_it() {
        let (x, y) = place_near_anchor(point_anchor(960, 300), WINDOW, PRIMARY, GAP);
        assert_eq!(x, 960 - 440);
        assert_eq!(y, 300 + GAP);
    }

    #[test]
    fn window_is_clamped_to_the_left_and_right_edges() {
        // Pointer hard against the left edge: the window would start at -440.
        let (left, _) = place_near_anchor(point_anchor(0, 300), WINDOW, PRIMARY, GAP);
        assert_eq!(left, PRIMARY.x);

        // Pointer hard against the right edge: the right edge is flush.
        let (right, _) = place_near_anchor(point_anchor(1919, 300), WINDOW, PRIMARY, GAP);
        assert_eq!(right, PRIMARY.width - WINDOW.0);
        assert_eq!(right + WINDOW.0, PRIMARY.x + PRIMARY.width);
    }

    #[test]
    fn window_flips_above_the_cursor_when_it_does_not_fit_below() {
        // 900px down leaves only 140px of work area below the pointer.
        let (_, y) = place_near_anchor(point_anchor(960, 900), WINDOW, PRIMARY, GAP);
        assert_eq!(y, 900 - GAP - WINDOW.1);
        assert!(y >= PRIMARY.y);
    }

    #[test]
    fn window_stays_below_the_cursor_when_it_fits_below() {
        // Just fits: the bottom edge lands exactly on the work-area bottom.
        let cursor_y = PRIMARY.bottom() - WINDOW.1 - GAP;
        let (_, y) = place_near_anchor(point_anchor(960, cursor_y), WINDOW, PRIMARY, GAP);
        assert_eq!(y, cursor_y + GAP);
        assert_eq!(y + WINDOW.1, PRIMARY.bottom());
    }

    /// A caret is a thin, tall rect: one pixel wide and one line high.
    const fn caret(x: i32, y: i32) -> Rect {
        Rect {
            x,
            y,
            width: 1,
            height: 25,
        }
    }

    #[test]
    fn window_clears_the_whole_line_the_caret_sits_on() {
        // Anchoring on the caret's *bottom* is what keeps the line the user is
        // typing on visible; anchoring on its top would cover it.
        let line = caret(700, 300);
        let (x, y) = place_near_anchor(line, WINDOW, PRIMARY, GAP);
        assert_eq!(y, 300 + 25 + GAP);
        assert!(y > line.bottom());
        // Centered on the caret, which for a 1px-wide rect is the caret itself.
        assert_eq!(x, 700 - 440);
    }

    #[test]
    fn window_flipped_above_the_caret_never_covers_it() {
        // Typing near the bottom of the screen: the window has to go above,
        // and must clear the top of the caret, not merely its bottom.
        let line = caret(700, 900);
        let (_, y) = place_near_anchor(line, WINDOW, PRIMARY, GAP);
        assert_eq!(y, 900 - GAP - WINDOW.1);
        assert!(y + WINDOW.1 < line.y);
        assert!(y >= PRIMARY.y);
    }

    #[test]
    fn wide_anchors_are_centered_on_their_middle() {
        // A focused text field rather than a caret: 400px wide starting at 600,
        // so the window centers on 800.
        let field = Rect {
            x: 600,
            y: 300,
            width: 400,
            height: 40,
        };
        let (x, y) = place_near_anchor(field, WINDOW, PRIMARY, GAP);
        assert_eq!(x, 800 - WINDOW.0 / 2);
        assert_eq!(y, 300 + 40 + GAP);
    }

    #[test]
    fn a_point_anchor_places_exactly_as_a_bare_pointer_did() {
        // point_anchor is a zero-sized rect, so "below the bottom edge" and
        // "below the point" are the same thing — the pointer path is unchanged.
        let (x, y) = place_near_anchor(point_anchor(960, 300), WINDOW, PRIMARY, GAP);
        assert_eq!((x, y), (960 - WINDOW.0 / 2, 300 + GAP));
    }

    #[test]
    fn window_is_clamped_when_it_fits_neither_below_nor_above() {
        // Pointer near the bottom of a work area too short for a flip.
        let short = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 600,
        };
        let (_, y) = place_near_anchor(point_anchor(960, 560), WINDOW, short, GAP);
        assert_eq!(y, short.bottom() - WINDOW.1);
        assert!(y >= short.y);
    }

    #[test]
    fn taskbar_inset_is_respected_on_every_edge() {
        // Taskbar on the left, so the work area starts at x = 60.
        let inset = Rect {
            x: 60,
            y: 0,
            width: 1860,
            height: 1080,
        };
        let (x, _) = place_near_anchor(point_anchor(60, 300), WINDOW, inset, GAP);
        assert_eq!(x, inset.x);

        let (x, _) = place_near_anchor(point_anchor(1919, 300), WINDOW, inset, GAP);
        assert_eq!(x + WINDOW.0, inset.x + inset.width);
    }

    #[test]
    fn secondary_monitor_left_of_primary_keeps_negative_coordinates() {
        // A monitor placed to the left of the primary has a negative origin;
        // clamping must not drag the window back onto the primary screen.
        let left_monitor = Rect {
            x: -1920,
            y: 0,
            width: 1920,
            height: 1040,
        };
        let (x, y) = place_near_anchor(point_anchor(-1900, 300), WINDOW, left_monitor, GAP);
        assert_eq!(x, left_monitor.x);
        assert_eq!(y, 312);

        let (x, _) = place_near_anchor(point_anchor(-960, 300), WINDOW, left_monitor, GAP);
        assert_eq!(x, -960 - 440);
    }

    #[test]
    fn secondary_monitor_above_primary_keeps_negative_coordinates() {
        let top_monitor = Rect {
            x: 0,
            y: -1080,
            width: 1920,
            height: 1080,
        };
        // Pointer near the bottom of the upper monitor: flips above.
        let (_, y) = place_near_anchor(point_anchor(960, -100), WINDOW, top_monitor, GAP);
        assert_eq!(y, -100 - GAP - WINDOW.1);
        assert!(y >= top_monitor.y);
    }

    #[test]
    fn window_larger_than_the_work_area_is_pinned_to_the_origin() {
        let tiny = Rect {
            x: 100,
            y: 50,
            width: 400,
            height: 300,
        };
        let (x, y) = place_near_anchor(point_anchor(300, 200), WINDOW, tiny, GAP);
        assert_eq!((x, y), (tiny.x, tiny.y));
    }

    #[test]
    fn rescale_converts_between_monitor_scale_factors() {
        // 880x560 logical at 100% moving to a 150% monitor.
        assert_eq!(rescale((880, 560), 1.0, 1.5), (1320, 840));
        // ...and back again.
        assert_eq!(rescale((1320, 840), 1.5, 1.0), (880, 560));
        // Same scale factor is a no-op.
        assert_eq!(rescale((880, 560), 1.25, 1.25), (880, 560));
    }

    #[test]
    fn rescale_falls_back_on_nonsensical_scale_factors() {
        assert_eq!(rescale((880, 560), 0.0, 1.5), (880, 560));
        assert_eq!(rescale((880, 560), 1.0, 0.0), (880, 560));
        assert_eq!(rescale((880, 560), f64::NAN, 1.0), (880, 560));
        assert_eq!(rescale((880, 560), 1.0, f64::INFINITY), (880, 560));
    }

    #[test]
    fn placement_on_a_high_dpi_monitor_uses_the_rescaled_size() {
        // 880x560 at 100% becomes 1320x840 on a 150% 2560x1440 monitor whose
        // work area starts at x = 1920 (it sits right of the primary).
        let hidpi = Rect {
            x: 1920,
            y: 0,
            width: 2560,
            height: 1380,
        };
        let size = rescale((880, 560), 1.0, 1.5);
        let gap = (ANCHOR_GAP * 1.5).round() as i32;
        let (x, y) = place_near_anchor(point_anchor(3200, 400), size, hidpi, gap);
        assert_eq!(x, 3200 - size.0 / 2);
        assert_eq!(y, 400 + gap);
        assert!(x >= hidpi.x && x + size.0 <= hidpi.x + hidpi.width);
        assert!(y >= hidpi.y && y + size.1 <= hidpi.bottom());
    }
}
