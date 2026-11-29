use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    App, Context, Div, Entity, MouseButton, MouseDownEvent, Pixels, Point, SharedString, Stateful,
    StyledText, Window, div,
};
use i18n::t;
use router::{Destination, Link, navigate};
use state::{Playback, QueuePosition, Sonora};
use ui::{
    ActiveTheme as _, Badge, InlineLink, InlineLinks, Perch, Pinnable, Sparkle, Tails as _,
    Tipped as _,
};

use crate::shared::pins::Pinned as _;
use crate::shared::transport::like;

/// Opens the track menu of the view that draws the details at the pointer's window position.
type OpenMenu<V> = fn(&mut V, Point<Pixels>, &mut Window, &mut Context<V>);

/// The playing track's title and artist links with its explicit badge and heart, the way the
/// player bar draws them beside its cover. A sparkle leads the title when smart shuffle
/// recommended the song. The fullscreen player draws the same block where the
/// bar has it, so the two read as one. `centered` keeps the title centred without moving the
/// heart into it, and a right click on the title calls `open_menu`. When a playback source
/// rather than the browsed service plays the track, a badge after the artists names it.
pub(crate) fn track_details<V: 'static>(
    track: Option<&music::Track>,
    playback: &Entity<Playback>,
    centered: bool,
    open_menu: OpenMenu<V>,
    cx: &mut Context<V>,
) -> gpui::Div {
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    let artists = theme.text(ui::Text::Small);
    let explicit = track.is_some_and(|track| track.explicit);
    let recommended = track.is_some()
        && playback
            .read(cx)
            .shown_queue(cx)
            .recommended(QueuePosition::Current, cx);
    let source = track.and_then(|track| source_badge("now-playing-source", track, playback, cx));
    let stats = track
        .and_then(|track| stream_stats(track, playback, cx))
        .map(|stats| stats_badge("now-playing-stats", stats));
    let title = match track {
        Some(track) => {
            let name = SharedString::from(track.name.clone());
            let text = StyledText::new(name.clone());
            let layout = text.layout().clone();
            div()
                .id("now-playing-track")
                .when_some(track.pin(), Pinnable::pin)
                .map(|this| match track.album_id.clone() {
                    Some(album_id) => this
                        .aria_label(name.clone())
                        .hover(|style| style.underline())
                        .link(Destination::Album(album_id.into())),
                    None => this.role(Role::Label).aria_value(name.clone()),
                })
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        window.prevent_default();
                        open_menu(this, event.position, window, cx);
                    }),
                )
                .child(text)
                .tip_clipped(name, layout, Perch::Above)
                .min_w_0()
                .truncate()
                .tails()
        }
        None => div()
            .id("now-playing-album")
            .role(Role::Status)
            .aria_label(t!("player-nothing-playing"))
            .child(t!("player-nothing-playing"))
            .min_w_0()
            .text_color(muted)
            .truncate(),
    };
    let actions = div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .when(explicit, |this| {
            this.child(div().flex_none().child(Badge::explicit()))
        })
        .child(like(track, playback, cx));
    let headline = match centered {
        true => {
            // Equal clearance on both sides keeps the title itself centered. Actions sit
            // outside its measured width and remain reachable even for a truncated title.
            let clearance = theme.metrics.control_small
                * match explicit {
                    true => 2.,
                    false => 1.,
                }
                + theme.metrics.pad;
            div().w_full().flex().justify_center().px(clearance).child(
                div()
                    .relative()
                    .flex()
                    .items_center()
                    .gap_1()
                    .min_w_0()
                    .min_h(theme.text(ui::Text::Body) * ui::LEADING)
                    .when(recommended, |this| this.child(Sparkle::new()))
                    .child(title)
                    .child(
                        actions
                            .absolute()
                            .left(gpui::relative(1.))
                            .ml(theme.metrics.pad * 0.5)
                            .top_0()
                            .bottom_0(),
                    ),
            )
        }
        // The row is one line of the title tall, so the heart beside it reaches past it rather
        // than pushing the artist line down.
        false => div()
            .w_full()
            .flex()
            .min_w_0()
            .items_center()
            .h(theme.text(ui::Text::Body) * ui::LEADING)
            .gap_1()
            .when(recommended, |this| this.child(Sparkle::new()))
            .child(title)
            .child(actions),
    };
    div()
        .flex()
        .flex_col()
        .line_height(gpui::relative(ui::LEADING))
        .gap(theme.metrics.pad / 2.)
        .when(centered, |this| this.items_center())
        .justify_center()
        .flex_1()
        .min_w_0()
        .child(headline)
        .when_some(track, |this, track| {
            let links = InlineLinks::new(
                "now-playing-artist",
                track.artist_refs.iter().map(|artist| {
                    InlineLink::new(artist.name.clone(), artist.id.clone().map(Into::into))
                }),
                track.artists.clone(),
                muted,
            )
            .text_size(artists)
            .when(centered, |this| this.justify_center())
            .truncate()
            .on_click(|id, cx| {
                navigate(Destination::Artist(id), cx);
            });
            match (source.is_some() || stats.is_some()).then_some(()) {
                None => this.child(links),
                Some(()) => this.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .when(centered, |this| this.justify_center())
                        .child(links)
                        .children(source)
                        .children(stats),
                ),
            }
        })
}

/// A small "from …" badge naming the playback source that serves `track`, when it is the track
/// playing here and a source rather than its own service plays it. Screen readers hear it as a
/// label.
pub(crate) fn source_badge(
    id: &'static str,
    track: &music::Track,
    playback: &Entity<Playback>,
    cx: &App,
) -> Option<Stateful<Div>> {
    let track_id = track.id.as_deref()?;
    let current = playback.read(cx).track()?;
    if current.id.as_deref() != Some(track_id) {
        return None;
    }
    let source = Sonora::global(cx).sources.read(cx).serving(track_id)?;
    Some(
        div()
            .id(id)
            .role(Role::Label)
            .aria_label(t!("player-playing-from-spoken", source = source))
            .flex_none()
            .child(Badge::text(t!("player-playing-from", source = source))),
    )
}

/// What the stats for nerds say of the track playing, in a short form for a badge and a long one
/// for a line or a tooltip. `None` while the setting is off, nothing is playing, or the engine
/// has not opened the track yet.
pub(crate) struct StreamStats {
    /// "FLAC 24/96" or "AAC 256".
    pub short: SharedString,
    /// "FLAC · 24-bit · 96 kHz · Stereo · Hi-Res Lossless".
    pub long: SharedString,
}

pub(crate) fn stream_stats(
    track: &music::Track,
    playback: &Entity<Playback>,
    cx: &App,
) -> Option<StreamStats> {
    use music::Encoding;
    let sonora = Sonora::global(cx);
    if !sonora.settings.read(cx).stream_stats() {
        return None;
    }
    let playback = playback.read(cx);
    let current = playback.track()?;
    if current.id.is_none() || current.id != track.id {
        return None;
    }
    let signal = playback.track_signal()??;
    let khz = |rate: u32| {
        let value = f64::from(rate) / 1000.;
        match value.fract() == 0. {
            true => format!("{value:.0}"),
            false => format!("{value}"),
        }
    };
    let rate = signal.rate;
    let (codec, depth, kbps) = match signal.encoding {
        Some(Encoding::Flac { depth, .. }) => (Some(t!("stats-codec-flac")), Some(depth), None),
        Some(Encoding::Alac { depth }) => (Some(t!("signal-path-codec-alac")), Some(depth), None),
        Some(Encoding::Pcm { depth }) => (Some(t!("signal-path-codec-pcm")), Some(depth), None),
        Some(Encoding::Aac { kbps }) => (Some(t!("stats-codec-aac")), None, Some(kbps)),
        Some(Encoding::Vorbis { kbps }) => (Some(t!("stats-codec-vorbis")), None, Some(kbps)),
        Some(Encoding::Mp3 { kbps }) => (Some(t!("stats-codec-mp3")), None, Some(kbps)),
        Some(Encoding::Opus { kbps }) => (Some(t!("stats-codec-opus")), None, Some(kbps)),
        Some(Encoding::Other) | None => (None, None, None),
    };
    let tier = match (depth, kbps) {
        (Some(depth), _) if depth > 16 || rate > 48_000 => Some(t!("stats-tier-hires")),
        (Some(_), _) => Some(t!("stats-tier-lossless")),
        (None, Some(kbps)) if kbps >= 256 => Some(t!("stats-tier-high")),
        (None, Some(kbps)) if kbps > 80 => Some(t!("stats-tier-medium")),
        (None, Some(_)) => Some(t!("stats-tier-low")),
        _ => None,
    };
    let short = match (&codec, depth, kbps) {
        (Some(codec), Some(depth), _) => format!("{codec} {depth}/{}", khz(rate)),
        (Some(codec), None, Some(kbps)) => format!("{codec} {kbps}"),
        _ => t!("unit-khz", value = f64::from(rate) / 1000.).to_string(),
    };
    let channels = match signal.channels {
        1 => t!("stats-mono"),
        2 => t!("stats-stereo"),
        count => t!("stats-channels", count = i64::from(count)),
    };
    let output = sonora
        .outputs
        .read(cx)
        .current()
        .map(|stream| stream.format.rate)
        .filter(|output| *output != rate && !signal.direct)
        .map(|output| {
            t!(
                "stats-output",
                rate = t!("unit-khz", value = f64::from(output) / 1000.).to_string()
            )
        });
    let parts: Vec<SharedString> = codec
        .into_iter()
        .chain(depth.map(|depth| t!("stats-bits", depth = i64::from(depth))))
        .chain(kbps.map(|kbps| t!("unit-kbps", value = i64::from(kbps))))
        .chain([t!("unit-khz", value = f64::from(rate) / 1000.), channels])
        .chain(tier)
        .chain(output)
        .collect();
    let long = parts
        .iter()
        .map(|part| part.as_ref())
        .collect::<Vec<&str>>()
        .join(" · ");
    Some(StreamStats {
        short: short.into(),
        long: long.into(),
    })
}

/// The short stats badge, which names the whole of them to a screen reader and in its tooltip.
pub(crate) fn stats_badge(id: &'static str, stats: StreamStats) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Label)
        .aria_label(t!("stats-spoken", stats = stats.long.to_string()))
        .flex_none()
        .child(Badge::text(stats.short))
        .tip_label(stats.long, Perch::Above)
}
