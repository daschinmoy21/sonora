//! Scrolls the page from the keyboard as Vimium does: `j` and `k` a step, `d` and `u` half the
//! page, `g g` and `G` to either end, `h` and `l` sideways. Each is a turn of the wheel over the
//! page, so whatever scrolls there glides the way it does under a wheel, and a shelf that only
//! moves sideways lets an upward or downward one through to the page.

use gpui::{
    App, Bounds, Global, MouseMoveEvent, Pixels, PlatformInput, ScrollDelta, ScrollEvent,
    TouchPhase, Window, point, px,
};

/// How far a step of `j`, `k`, `h` or `l` goes, Vimium's own step.
const STEP: Pixels = px(60.);
/// Further than any page runs, so the glide stops it at the end.
const FAR: Pixels = px(1_000_000.);

/// Where the sheet the page lies on was drawn last.
struct Sheet(Bounds<Pixels>);

impl Global for Sheet {}

/// Notes where the sheet the page lies on was drawn, which the workspace does each frame it
/// lays the sheet out.
pub(crate) fn set_sheet(bounds: Bounds<Pixels>, cx: &mut App) {
    if cx
        .try_global::<Sheet>()
        .is_none_or(|sheet| sheet.0 != bounds)
    {
        cx.set_global(Sheet(bounds));
    }
}

/// Which way a key scrolls the page.
#[derive(Clone, Copy)]
pub(crate) enum Scroll {
    Down,
    Up,
    Left,
    Right,
    HalfDown,
    HalfUp,
    Top,
    Bottom,
}

/// Scrolls the page `by`. The wheel turns under the pointer while it rests on the page, so a
/// region inside it can be scrolled by pointing at it, and in the middle of the page otherwise.
/// The pointer is put back where it was afterwards, so hover follows the real mouse again.
pub(crate) fn scroll(by: Scroll, window: &mut Window, cx: &mut App) {
    let Some(sheet) = cx.try_global::<Sheet>().map(|sheet| sheet.0) else {
        return;
    };
    if sheet.size.width <= Pixels::ZERO || sheet.size.height <= Pixels::ZERO {
        return;
    }
    let half = sheet.size.height / 2.;
    // The offset runs negative as the content moves up or left, and the wheel adds to it.
    let (x, y) = match by {
        Scroll::Down => (Pixels::ZERO, -STEP),
        Scroll::Up => (Pixels::ZERO, STEP),
        Scroll::Left => (STEP, Pixels::ZERO),
        Scroll::Right => (-STEP, Pixels::ZERO),
        Scroll::HalfDown => (Pixels::ZERO, -half),
        Scroll::HalfUp => (Pixels::ZERO, half),
        Scroll::Top => (Pixels::ZERO, FAR),
        Scroll::Bottom => (Pixels::ZERO, -FAR),
    };
    // A wheel's notches, not a touchpad's exact pixels, which every region eases rather than
    // jumps by.
    let line = window.line_height();
    let delta = ScrollDelta::Lines(point(x / line, y / line));
    let back = window.mouse_position();
    let at = match sheet.contains(&back) {
        true => back,
        false => sheet.center(),
    };
    // The keystroke that asked is still being dispatched, so the wheel turns once it is done.
    window.defer(cx, move |window, cx| {
        let modifiers = window.modifiers();
        window.dispatch_event(
            PlatformInput::Scroll(ScrollEvent {
                position: at,
                delta,
                modifiers,
                touch_phase: TouchPhase::Moved,
                ..ScrollEvent::default()
            }),
            cx,
        );
        if at != back {
            window.dispatch_event(
                PlatformInput::MouseMove(MouseMoveEvent {
                    position: back,
                    pressed_button: None,
                    modifiers,
                }),
                cx,
            );
        }
    });
}
