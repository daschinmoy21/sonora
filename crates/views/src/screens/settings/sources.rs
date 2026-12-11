use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{AnyElement, App, Context, SharedString, div};
use i18n::t;
use state::Sonora;
use ui::{ActiveTheme as _, Button, MenuItem, Picker, tabular};

use super::SettingsView;

/// The key of the picker that adds an account to the playback sources.
const ADD_SOURCE: &str = "playback-source-add";

/// How a ranked source stands right now.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// Signed in and asked for every track.
    InUse,
    /// The service being browsed, which plays its own tracks anyway.
    Browsing,
    /// Ranked, but with no account signed in.
    Off,
    /// The local files, ranked before their library has loaded or with no folder added.
    NoLibrary,
}

/// One account that can be a playback source, by slug and the name the list shows. Only an
/// account with a sign-in stored can be added.
struct Candidate {
    slug: String,
    name: SharedString,
    addable: bool,
}

impl SettingsView {
    /// Every account a track could play from, then the local files. Accounts without a sign-in
    /// are listed too, so a ranked one that signed out keeps its name.
    fn source_candidates(&self, cx: &App) -> Vec<Candidate> {
        let session = self.session.read(cx);
        let mut candidates: Vec<Candidate> = session
            .providers()
            .filter(|info| info.stored || !info.spare)
            // All accounts is every account at once, not a source of its own
            .filter(|info| info.slug != music::combined::SLUG)
            .map(|info| {
                let label = crate::shared::account_label(&info).filter(|_| info.several);
                let name = match label {
                    Some(label) => t!(
                        "settings-provider-account",
                        provider = info.name,
                        account = &label
                    ),
                    None => SharedString::from(info.name),
                };
                Candidate {
                    slug: info.slug.to_owned(),
                    name,
                    addable: info.stored && !info.guest,
                }
            })
            .collect();
        candidates.push(Candidate {
            slug: session.local_slug().to_owned(),
            name: t!("common-local-files"),
            addable: true,
        });
        candidates
    }

    /// The name source `slug` goes by, or the slug itself for an account no longer stored.
    fn source_name(candidates: &[Candidate], slug: &str) -> SharedString {
        candidates
            .iter()
            .find(|candidate| candidate.slug == slug)
            .map(|candidate| candidate.name.clone())
            .unwrap_or_else(|| SharedString::from(slug.to_owned()))
    }

    fn source_standing(&self, slug: &str, cx: &App) -> Standing {
        let session = self.session.read(cx);
        if session.provider_slug() == Some(slug) {
            return Standing::Browsing;
        }
        match Sonora::global(cx).sources.read(cx).is_open(slug) {
            true => Standing::InUse,
            false if slug == session.local_slug() => Standing::NoLibrary,
            false => Standing::Off,
        }
    }

    /// Saves the ranked sources after `change` edits them. While "All accounts" is browsed the
    /// change starts from every account in their order, so moving one ranks them all as shown.
    fn change_sources(&mut self, change: impl FnOnce(&mut Vec<String>), cx: &mut Context<Self>) {
        let mut sources = Sonora::global(cx).sources.read(cx).order().to_vec();
        change(&mut sources);
        self.settings.update(cx, |settings, cx| {
            settings.set_playback_sources(sources, cx)
        });
    }

    /// The ranked playback sources: a line saying what they do, one entry per source with its
    /// standing and the buttons that move or remove it, and a picker adding any account not
    /// ranked yet.
    pub(super) fn playback_sources(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let ranked = Sonora::global(cx).sources.read(cx).order().to_vec();
        let candidates = self.source_candidates(cx);
        let total = ranked.len();
        let entries: Vec<AnyElement> = ranked
            .iter()
            .enumerate()
            .map(|(index, slug)| {
                let name = Self::source_name(&candidates, slug);
                let standing = self.source_standing(slug, cx);
                self.playback_source_entry(index, total, slug, name, standing, cx)
            })
            .collect();
        let addable: Vec<MenuItem> = candidates
            .iter()
            .filter(|candidate| candidate.addable && !ranked.contains(&candidate.slug))
            .map(|candidate| {
                let slug = candidate.slug.clone();
                MenuItem::new(
                    SharedString::from(format!("playback-source-add-{slug}")),
                    candidate.name.clone(),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    let slug = slug.clone();
                    this.change_sources(|sources| sources.push(slug), cx);
                }))
            })
            .collect();
        let add = (!addable.is_empty()).then(|| {
            div().pt_2().flex().justify_end().child(
                Picker::plain(
                    ADD_SOURCE,
                    &self.popovers,
                    t!("settings-playback-sources-add"),
                )
                .name(t!("settings-playback-sources-add"))
                .width(Picker::WIDE)
                .items(addable),
            )
        });
        let all_accounts = self.session.read(cx).provider_slug() == Some(music::combined::SLUG);
        let explanation = match all_accounts {
            true => t!("settings-playback-sources-explanation-all-accounts"),
            false => t!("settings-playback-sources-explanation"),
        };

        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("playback-sources-explanation")
                    .role(Role::Paragraph)
                    .aria_label(explanation.clone())
                    .pb_2()
                    .text_size(theme.text(ui::Text::Small))
                    .text_color(theme.muted_foreground)
                    .child(explanation),
            )
            .child(
                div()
                    .id("playback-sources")
                    .role(Role::List)
                    .aria_label(t!("settings-group-playback-sources"))
                    .flex()
                    .flex_col()
                    .when(entries.is_empty(), |this| {
                        this.child(
                            div()
                                .h(theme.metrics.list_row)
                                .flex()
                                .items_center()
                                .text_color(theme.muted_foreground)
                                .child(t!("settings-playback-sources-empty")),
                        )
                    })
                    .children(entries),
            )
            .children(add)
            .into_any_element()
    }

    /// One ranked source: its place, its name, how it stands, and the buttons that move it up,
    /// down or out of the list.
    fn playback_source_entry(
        &self,
        index: usize,
        total: usize,
        slug: &str,
        name: SharedString,
        standing: Standing,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = *cx.theme();
        let status = match standing {
            Standing::InUse => t!("settings-playback-source-in-use"),
            Standing::Browsing => t!("settings-playback-source-browsing"),
            Standing::Off => t!("settings-playback-source-off"),
            Standing::NoLibrary => t!("settings-playback-source-no-library"),
        };
        let color = match standing {
            Standing::InUse => theme.foreground,
            Standing::Browsing | Standing::Off | Standing::NoLibrary => theme.muted_foreground,
        };
        let button = |action: &str, icon: &'static str, tooltip: &'static str| {
            Button::new(SharedString::from(format!(
                "playback-source-{action}-{slug}"
            )))
            .ghost()
            .small()
            .icon(icon)
            .tooltip(tooltip)
        };
        let up = {
            let slug = slug.to_owned();
            button("up", "icons/chevron-up.svg", "settings-playback-source-up")
                .disabled(index == 0)
                .on_click(cx.listener(move |this, _, _, cx| {
                    let slug = slug.clone();
                    this.change_sources(|sources| shift(sources, &slug, -1), cx);
                }))
        };
        let down = {
            let slug = slug.to_owned();
            button(
                "down",
                "icons/chevron-down.svg",
                "settings-playback-source-down",
            )
            .disabled(index + 1 == total)
            .on_click(cx.listener(move |this, _, _, cx| {
                let slug = slug.clone();
                this.change_sources(|sources| shift(sources, &slug, 1), cx);
            }))
        };
        // An account of All accounts stays a source while it is browsed, so it can only move.
        let remove = (!Sonora::global(cx).sources.read(cx).in_all_accounts(slug)).then(|| {
            let slug = slug.to_owned();
            button("remove", "icons/x.svg", "settings-playback-source-remove").on_click(
                cx.listener(move |this, _, _, cx| {
                    this.change_sources(|sources| sources.retain(|held| *held != slug), cx);
                }),
            )
        });

        div()
            .id(SharedString::from(format!("playback-source-{slug}")))
            .role(Role::ListItem)
            .aria_label(t!(
                "settings-playback-source-spoken",
                source = name.as_ref(),
                status = status.as_ref()
            ))
            .aria_position_in_set(index + 1)
            .aria_size_of_set(total)
            .h(theme.metrics.list_row)
            .flex()
            .items_center()
            .gap_3()
            .child(
                div()
                    .flex_none()
                    .font_features(tabular())
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from((index + 1).to_string())),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(color)
                    .child(name),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(theme.text(ui::Text::Small))
                    .text_color(theme.muted_foreground)
                    .child(status),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .child(up)
                    .child(down)
                    .children(remove),
            )
            .into_any_element()
    }
}

/// Moves `slug` one place up (`by` -1) or down (`by` 1) in `sources`, when there is room.
fn shift(sources: &mut [String], slug: &str, by: isize) {
    let Some(from) = sources.iter().position(|held| held == slug) else {
        return;
    };
    let Some(to) = from.checked_add_signed(by).filter(|to| *to < sources.len()) else {
        return;
    };
    sources.swap(from, to);
}
