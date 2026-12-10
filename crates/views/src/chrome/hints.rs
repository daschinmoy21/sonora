//! Keyboard hints in the manner of Vimium. A tap of Ctrl on its own labels everything on screen
//! that answers a click with a few letters, and typing a label clicks it. Holding Ctrl numbers
//! the sidebar's navigation rows, and Ctrl with a digit opens the row of that number.

use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    App, Bounds, Context, Entity, FontWeight, Global, Modifiers, ModifiersChangedEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, PlatformInput, Point,
    Render, SharedString, Subscription, Task, Window, anchored, deferred, div, point, px, size,
};
use ui::{ActiveTheme as _, Text};

use super::sidebar_left;

/// The letters labels are spelled from, the home row first since it is the quickest to reach.
const ALPHABET: &[u8] = b"sadfjklewcmpgh";
/// The longest press of Ctrl still taken as a tap, so a Ctrl held for a digit and let go
/// without one never raises the hints.
const TAP: Duration = Duration::from_millis(400);
/// How long Ctrl is held before the sidebar shows the numbers of its rows.
const HOLD: Duration = Duration::from_millis(300);
/// Above every dialog, menu and toast, which are deferred too.
const LAYER: usize = usize::MAX - 1;
/// How far a label stands in from the top left corner of what it clicks.
const NUDGE: Pixels = px(2.);
/// The padding inside a label.
const PAD_X: Pixels = px(4.);
const PAD_Y: Pixels = px(1.);

/// How wide a letter of a label stands against the label's text size, a little over the
/// widest capital so an estimate never runs short.
const GLYPH: f32 = 0.8;
/// How tall a label stands against its text size, the line height plus padding and border.
const LINE: f32 = 1.2;
/// How many times a label steps aside from the ones placed before it.
const STEPS: usize = 8;

/// One clickable thing on screen, the letters that click it and where its label stands.
struct Target {
    label: SharedString,
    bounds: Bounds<Pixels>,
    at: Point<Pixels>,
}

/// The hint mode and the Ctrl hold, shared by the root that draws the labels and the sidebar
/// that numbers its rows.
pub(crate) struct Hints {
    /// The labelled targets while hint mode is up, empty otherwise.
    targets: Vec<Target>,
    /// The letters typed so far toward a label.
    typed: String,
    /// When Ctrl went down on its own, cleared once it comes back up.
    pressed: Option<Instant>,
    /// Whether a click landed while Ctrl was held, which makes the release a Ctrl-click
    /// rather than a tap.
    clicked: bool,
    /// Whether Ctrl has been held long enough to number the sidebar.
    holding: bool,
    hold: Option<Task<()>>,
    _keys: Subscription,
}

struct Installed(Entity<Hints>);

impl Global for Installed {}

impl Hints {
    /// The one hints entity, made and set listening to the keyboard on first use.
    pub(crate) fn entity(cx: &mut App) -> Entity<Hints> {
        if let Some(installed) = cx.try_global::<Installed>() {
            return installed.0.clone();
        }
        let hints = cx.new(|cx| {
            let me: gpui::WeakEntity<Hints> = cx.entity().downgrade();
            let keys = cx.intercept_keystrokes(move |event, window, cx| {
                if let Some(hints) = me.upgrade() {
                    hints.update(cx, |hints, cx| hints.key(&event.keystroke, window, cx));
                }
            });
            Self {
                targets: Vec::new(),
                typed: String::new(),
                pressed: None,
                clicked: false,
                holding: false,
                hold: None,
                _keys: keys,
            }
        });
        cx.set_global(Installed(hints.clone()));
        hints
    }

    /// Whether the labels are up.
    pub(crate) fn active(&self) -> bool {
        !self.targets.is_empty()
    }

    /// Whether Ctrl is held long enough for the sidebar to show its row numbers.
    pub(crate) fn holding(&self) -> bool {
        self.holding && !self.active()
    }

    /// Follows Ctrl going down and up, which times a tap and a hold.
    pub(crate) fn modifiers(&mut self, event: &ModifiersChangedEvent, cx: &mut Context<Self>) {
        let alone = event.modifiers == Modifiers::control();
        match (alone, self.pressed.is_some()) {
            (true, false) => {
                self.pressed = Some(Instant::now());
                self.clicked = false;
                self.hold = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(HOLD).await;
                    this.update(cx, |this, cx| {
                        if this.pressed.is_some() {
                            this.holding = true;
                            cx.notify();
                        }
                    })
                    .ok();
                }));
            }
            (false, true) => {
                self.pressed = None;
                self.hold = None;
                if std::mem::take(&mut self.holding) {
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    /// Notes a mouse press, so a Ctrl-click never raises the hints on release. A press while
    /// the labels are up takes them down, since what they point at may move.
    pub(crate) fn mouse_down(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        if event.modifiers.control {
            self.clicked = true;
        }
        if self.active() {
            self.close(cx);
        }
    }

    /// Answers a keystroke before anything else in the window hears it.
    fn key(&mut self, keystroke: &gpui::Keystroke, window: &mut Window, cx: &mut Context<Self>) {
        if self.active() {
            cx.stop_propagation();
            self.type_key(keystroke, window, cx);
            return;
        }
        let modifiers = keystroke.modifiers;
        // GPUI spells a clean press and release of Ctrl alone as the keystroke `control`.
        if keystroke.key == "control" && !modifiers.modified() {
            let quick = self.pressed.is_none_or(|at| at.elapsed() <= TAP);
            if quick && !std::mem::take(&mut self.clicked) {
                self.open(window, cx);
            }
            return;
        }
        if modifiers == Modifiers::control()
            && let Some(digit) = keystroke.key.parse::<usize>().ok().filter(|d| *d >= 1)
            && sidebar_left::open_nav(digit - 1, window, cx)
        {
            cx.stop_propagation();
        }
    }

    /// Takes one keystroke while the labels are up.
    fn type_key(
        &mut self,
        keystroke: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = keystroke.key.as_str();
        if keystroke.modifiers.modified() && key != "control" {
            return self.close(cx);
        }
        match key {
            "escape" | "control" => self.close(cx),
            "backspace" => {
                self.typed.pop();
                cx.notify();
            }
            _ if key.len() == 1 && ALPHABET.contains(&key.as_bytes()[0].to_ascii_lowercase()) => {
                let mut typed = self.typed.clone();
                typed.push(key.as_bytes()[0].to_ascii_lowercase() as char);
                if let Some(hit) = self.targets.iter().find(|t| *t.label == typed) {
                    let center = hit.bounds.center();
                    self.close(cx);
                    click(center, window, cx);
                    return;
                }
                if self.targets.iter().any(|t| t.label.starts_with(&typed)) {
                    self.typed = typed;
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    /// Labels everything clickable in the last frame.
    fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut found = window.clickable_bounds();
        // Read top to bottom, left to right, so the labels run in the order a page is read.
        found.sort_by(|a, b| {
            (a.origin.y, a.origin.x)
                .partial_cmp(&(b.origin.y, b.origin.x))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let text = cx.theme().text(Text::Tiny);
        let height = text * LINE + (PAD_Y + px(1.)) * 2.;
        let mut placed: Vec<Bounds<Pixels>> = Vec::new();
        self.targets = labels(found.len())
            .into_iter()
            .zip(found)
            .map(|(label, bounds)| {
                let width = text * GLYPH * label.len() as f32 + (PAD_X + px(1.)) * 2.;
                let mut spot =
                    Bounds::new(bounds.origin + point(NUDGE, NUDGE), size(width, height));
                // Labels of nested targets would sit on one another, so each steps right past
                // whatever it lands on.
                for _ in 0..STEPS {
                    let Some(over) = placed.iter().find(|other| other.intersects(&spot)) else {
                        break;
                    };
                    spot.origin.x = over.right() + px(1.);
                }
                placed.push(spot);
                Target {
                    label: label.into(),
                    bounds,
                    at: spot.origin,
                }
            })
            .collect();
        self.typed.clear();
        self.holding = false;
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.targets.clear();
        self.typed.clear();
        cx.notify();
    }
}

impl Render for Hints {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.active() {
            return div().into_any_element();
        }
        let theme = *cx.theme();
        let viewport = window.viewport_size();
        let typed = self.typed.clone();
        let labels = self
            .targets
            .iter()
            .filter(|target| target.label.starts_with(&typed))
            .map(|target| {
                let rest = target.label[typed.len()..].to_uppercase();
                div()
                    .absolute()
                    .left(target.at.x)
                    .top(target.at.y)
                    .flex()
                    .px(PAD_X)
                    .py(PAD_Y)
                    .rounded(theme.radius / 2.)
                    .bg(theme.primary)
                    .border_1()
                    .border_color(theme.primary_foreground.opacity(0.4))
                    .shadow_md()
                    .text_size(theme.text(Text::Tiny))
                    .font_weight(FontWeight::BOLD)
                    .line_height(gpui::relative(LINE))
                    .when(!typed.is_empty(), |this| {
                        this.child(
                            div()
                                .text_color(theme.primary_foreground.opacity(0.5))
                                .child(typed.to_uppercase()),
                        )
                    })
                    .child(div().text_color(theme.primary_foreground).child(rest))
            });

        deferred(
            anchored().position(point(px(0.), px(0.))).child(
                div()
                    .relative()
                    .w(viewport.width)
                    .h(viewport.height)
                    .children(labels),
            ),
        )
        .with_priority(LAYER)
        .into_any_element()
    }
}

/// Clicks at `center` as a pointer would, then puts the pointer back where it was so hover
/// follows the real mouse again. It runs after the keystroke that asked for it is done.
fn click(center: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let back = window.mouse_position();
    window.defer(cx, move |window, cx| {
        let none = Modifiers::default();
        let events = [
            PlatformInput::MouseMove(MouseMoveEvent {
                position: center,
                pressed_button: None,
                modifiers: none,
            }),
            PlatformInput::MouseDown(MouseDownEvent {
                button: MouseButton::Left,
                position: center,
                modifiers: none,
                click_count: 1,
                first_mouse: false,
            }),
            PlatformInput::MouseUp(MouseUpEvent {
                button: MouseButton::Left,
                position: center,
                modifiers: none,
                click_count: 1,
            }),
            PlatformInput::MouseMove(MouseMoveEvent {
                position: back,
                pressed_button: None,
                modifiers: none,
            }),
        ];
        for event in events {
            window.dispatch_event(event, cx);
        }
    });
}

/// `count` labels of equal length, none a prefix of another, spelled from `ALPHABET`.
fn labels(count: usize) -> Vec<String> {
    let base = ALPHABET.len();
    let mut length = 1;
    while base.pow(length) < count {
        length += 1;
    }
    (0..count)
        .map(|mut index| {
            let mut label = vec![0u8; length as usize];
            for slot in label.iter_mut().rev() {
                *slot = ALPHABET[index % base];
                index /= base;
            }
            String::from_utf8(label).unwrap_or_default()
        })
        .collect()
}
