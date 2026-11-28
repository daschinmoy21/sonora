use std::collections::HashSet;

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, Pixels, ScrollHandle, SharedString, Window, div, px,
    relative, svg,
};
use i18n::t;
use router::{Destination, SettingsPage, navigate};
use state::{
    Sonora, Soulseek, SoulseekFile, SoulseekFolder, SoulseekFormat, SoulseekSearch, SoulseekStatus,
    SoulseekTransfer, SoulseekTransferState,
};
use ui::{
    ActiveTheme as _, Badge, Button, Field, Form, Input, Scrollbar, Scroller, Spinner, TabBar,
    Text, Vacancy, clock, spoken_heading, tabular,
};

use crate::chrome::Chrome;

/// How thick a download's progress bar is.
const BAR: Pixels = px(4.);
/// How wide a download's progress bar stands beside its name.
const BAR_WIDTH: Pixels = px(120.);
const MEGABYTE: u64 = 1_000_000;
const GIGABYTE: u64 = 1_000_000_000;
const BULLET: &str = " · ";

/// Which half of the page shows: what the search found, or what slskd is downloading.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Results,
    Downloads,
}

/// The Soulseek page: a search of the listener's slskd, its results as folders best first, and
/// the downloads slskd holds grouped by folder. Downloads land in the listener's library and
/// play from their server, so nothing here plays.
pub(crate) struct SoulseekView {
    soulseek: Entity<Soulseek>,
    query: Entity<Input>,
    /// The search text last put in the field, so a search started from a track fills it once
    /// and what the listener types afterwards stays.
    shown: String,
    tab: Tab,
    /// The folders whose files are listed, by `folder_key`.
    open: HashSet<String>,
    scrollbar: Entity<Scrollbar>,
}

impl SoulseekView {
    pub(crate) fn new(cx: &mut Context<Self>) -> Self {
        let soulseek = Sonora::global(cx).soulseek.clone();
        cx.observe(&soulseek, |this, soulseek, cx| {
            let text = soulseek
                .read(cx)
                .search()
                .map(|search| search.text.clone())
                .unwrap_or_default();
            if text != this.shown {
                this.shown = text.clone();
                this.tab = Tab::Results;
                this.open.clear();
                this.query.update(cx, |input, cx| input.set_text(text, cx));
            }
            cx.notify();
        })
        .detach();
        let chrome = Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
        let me = cx.entity_id();
        let query = cx.new(|cx| {
            Input::new("soulseek-search-hint", cx)
                .icon("icons/search.svg")
                .clearable()
        });
        let shown = soulseek
            .read(cx)
            .search()
            .map(|search| search.text.clone())
            .unwrap_or_default();
        query.update(cx, |input, cx| input.set_text(shown.clone(), cx));

        Self {
            soulseek,
            query,
            shown,
            tab: Tab::Results,
            open: HashSet::new(),
            scrollbar: cx.new(|_| Scrollbar::new(ScrollHandle::new()).watching(me)),
        }
    }

    /// Searches Soulseek for what the field holds.
    fn submit(&mut self, cx: &mut Context<Self>) {
        let text = self.query.read(cx).text().trim().to_owned();
        if text.is_empty() {
            return;
        }
        self.shown = text.clone();
        self.tab = Tab::Results;
        self.open.clear();
        self.soulseek
            .update(cx, |soulseek, cx| soulseek.start_search(&text, cx));
    }

    fn header(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let subtitle = t!("soulseek-subtitle");
        let problem = match self.soulseek.read(cx).status() {
            SoulseekStatus::Checking => Some((t!("soulseek-checking"), theme.muted_foreground)),
            SoulseekStatus::Disconnected => {
                Some((t!("soulseek-disconnected"), theme.status_warning))
            }
            SoulseekStatus::Failed(error) => Some((
                t!("soulseek-unreachable", error = error.as_str()),
                theme.status_error,
            )),
            SoulseekStatus::Unset | SoulseekStatus::Ready => None,
        };

        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(spoken_heading("soulseek-title", t!("nav-soulseek"), 1, cx))
            .child(
                div()
                    .id("soulseek-subtitle")
                    .role(Role::Paragraph)
                    .aria_label(subtitle.clone())
                    .text_color(theme.muted_foreground)
                    .child(subtitle),
            )
            .children(problem.map(|(text, color)| {
                div()
                    .id("soulseek-status")
                    .role(Role::Status)
                    .aria_label(text.clone())
                    .text_size(theme.text(Text::Small))
                    .text_color(color)
                    .child(text)
            }))
            .into_any_element()
    }

    /// What the page shows before slskd is set up: where to set it up.
    fn unset(&self) -> AnyElement {
        Vacancy::new(t!("soulseek-unset"))
            .detail(t!("soulseek-unset-detail"))
            .icon("icons/download.svg")
            .spoken("soulseek-unset")
            .action(
                Button::new("soulseek-open-settings")
                    .outline()
                    .label(t!("soulseek-open-settings"))
                    .on_click(|_, _, cx| {
                        navigate(Destination::Settings(SettingsPage::Soulseek), cx)
                    }),
            )
            .into_any_element()
    }

    /// The search field and the button that runs it.
    fn search_field(&self, cx: &mut Context<Self>) -> AnyElement {
        let ready = matches!(self.soulseek.read(cx).status(), SoulseekStatus::Ready);
        let search = Button::new("soulseek-search")
            .flex_none()
            .primary()
            .label(t!("soulseek-search"))
            .disabled(!ready)
            .on_click(cx.listener(|this, _, _, cx| this.submit(cx)));

        Form::new("soulseek-search-form")
            .name(t!("soulseek-search"))
            .max_w(px(640.))
            .field(Field::new(&self.query, cx).end(search))
            .on_submit(cx.listener(|this, _, _, cx| this.submit(cx)))
            .into_any_element()
    }

    fn tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let count = self.soulseek.read(cx).downloads().len();
        let downloads = match count {
            0 => t!("soulseek-tab-downloads"),
            count => t!("soulseek-tab-downloads-count", count = count),
        };
        let tab = |id: &'static str, label: SharedString, which: Tab, cx: &mut Context<Self>| {
            Button::new(id)
                .label(label)
                .small()
                .ghost()
                .selected(self.tab == which)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.tab = which;
                    cx.notify();
                }))
        };
        let results = tab(
            "soulseek-tab-results",
            t!("soulseek-tab-results"),
            Tab::Results,
            cx,
        );
        let downloads = tab("soulseek-tab-downloads", downloads, Tab::Downloads, cx);

        div()
            .flex()
            .child(
                TabBar::new("soulseek-tabs")
                    .name(t!("soulseek-views"))
                    .items([results, downloads]),
            )
            .into_any_element()
    }

    /// The search's progress, its error, and the folders it found.
    fn results(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let Some(search) = self.soulseek.read(cx).search().cloned() else {
            return Vacancy::new(t!("soulseek-idle"))
                .detail(t!("soulseek-idle-detail"))
                .icon("icons/search.svg")
                .spoken("soulseek-idle")
                .into_any_element();
        };
        let count = search.folders.len();
        let note = match search.searching {
            true => t!("soulseek-searching", text = search.text.as_str()),
            false => t!("soulseek-found", count = count, text = search.text.as_str()),
        };
        let line = (search.searching || count > 0).then(|| {
            div()
                .id("soulseek-progress")
                .role(Role::Status)
                .aria_label(note.clone())
                .flex()
                .items_center()
                .gap_2()
                .text_size(theme.text(Text::Small))
                .text_color(theme.muted_foreground)
                .when(search.searching, |this| {
                    this.child(Spinner::new("soulseek-spinner"))
                })
                .child(note)
        });
        let error = search.error.clone().map(|error| {
            let text = t!("soulseek-failed", error = error.as_str());
            div()
                .id("soulseek-error")
                .role(Role::Alert)
                .aria_label(text.clone())
                .text_color(theme.status_error)
                .child(text)
        });
        let empty = (!search.searching && count == 0 && search.error.is_none()).then(|| {
            Vacancy::new(t!("soulseek-empty"))
                .detail(t!("soulseek-empty-detail"))
                .icon("icons/search.svg")
                .spoken("soulseek-empty")
        });
        let rows: Vec<AnyElement> = search
            .folders
            .iter()
            .enumerate()
            .map(|(index, folder)| self.folder_row(&search, folder, (index, count), cx))
            .collect();

        div()
            .flex()
            .flex_col()
            .gap_3()
            .children(line)
            .children(error)
            .children(empty)
            .when(!rows.is_empty(), |this| {
                this.child(
                    div()
                        .id("soulseek-folders")
                        .role(Role::List)
                        .aria_label(t!("soulseek-tab-results"))
                        .flex()
                        .flex_col()
                        .children(rows),
                )
            })
            .into_any_element()
    }

    /// One folder a search found, at `place` among them: its name, who shares it and how it is
    /// encoded, with a button that lists its files and one that downloads it whole.
    fn folder_row(
        &self,
        search: &SoulseekSearch,
        folder: &SoulseekFolder,
        place: (usize, usize),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = *cx.theme();
        let key = folder_key(folder);
        let open = self.open.contains(&key);
        let has = place.0 < search.holding;
        let tracks = folder.audio().count();
        let mut facts = vec![
            folder.peer.username.clone(),
            format_summary(&folder.format, &folder.extension).to_string(),
            t!("count-tracks", count = tracks).to_string(),
            size(folder.size()).to_string(),
        ];
        let duration = folder.duration();
        if !duration.is_zero() {
            facts.push(ui::runtime(duration).to_string());
        }
        facts.push(match folder.peer.free_slot {
            true => t!("soulseek-free-slot").to_string(),
            false => t!("soulseek-queued-peer", count = folder.peer.queue).to_string(),
        });
        let details = facts.join(BULLET);
        let name = SharedString::from(folder.name().to_owned());
        let spoken = t!(
            "soulseek-folder-spoken",
            name = name.as_ref(),
            peer = folder.peer.username.as_str(),
            details = details.as_str()
        );
        let toggle = {
            let key = key.clone();
            Button::new(SharedString::from(format!("soulseek-files-{key}")))
                .ghost()
                .small()
                .icon(match open {
                    true => "icons/chevron-down.svg",
                    false => "icons/chevron-right.svg",
                })
                .tooltip(match open {
                    true => "soulseek-hide-files",
                    false => "soulseek-show-files",
                })
                .expanded(open)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.open.remove(&key) {
                        this.open.insert(key.clone());
                    }
                    cx.notify();
                }))
        };
        let download = {
            let folder = folder.clone();
            Button::new(SharedString::from(format!("soulseek-download-{key}")))
                .flex_none()
                .outline()
                .small()
                .icon("icons/download.svg")
                .label(t!("soulseek-download-folder"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.soulseek
                        .update(cx, |soulseek, cx| soulseek.download(&folder, cx));
                }))
        };
        let files = open.then(|| self.files(folder, &key, cx));

        div()
            .id(SharedString::from(format!("soulseek-folder-{key}")))
            .role(Role::ListItem)
            .aria_label(spoken)
            .aria_position_in_set(place.0 + 1)
            .aria_size_of_set(place.1)
            .flex()
            .flex_col()
            .py_2()
            .border_b_1()
            .border_color(theme.table_row_border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .min_h(theme.metrics.list_row)
                    .child(toggle)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .min_w_0()
                                    .child(div().min_w_0().truncate().child(name))
                                    .when(has, |this| {
                                        this.child(Badge::text(t!("soulseek-has-song")).flex_none())
                                    }),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(theme.text(Text::Small))
                                    .text_color(theme.muted_foreground)
                                    .child(details),
                            ),
                    )
                    .child(download),
            )
            .children(files)
            .into_any_element()
    }

    /// The audio files of an open folder, each with its length, size and a download of its own.
    fn files(&self, folder: &SoulseekFolder, key: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let audio: Vec<&SoulseekFile> = folder.audio().collect();
        let total = audio.len();
        let rows: Vec<AnyElement> = audio
            .into_iter()
            .enumerate()
            .map(|(index, file)| {
                let length = file.length.map(clock).unwrap_or_default();
                let bytes = size(file.size);
                let title = SharedString::from(file.title().to_owned());
                let spoken = t!(
                    "soulseek-file-spoken",
                    title = title.as_ref(),
                    length = length.as_ref(),
                    size = bytes.as_ref()
                );
                let download = {
                    let folder = folder.clone();
                    let filename = file.filename.clone();
                    Button::new(SharedString::from(format!(
                        "soulseek-download-{key}-{index}"
                    )))
                    .ghost()
                    .small()
                    .icon("icons/download.svg")
                    .tooltip("soulseek-download-file")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let filenames = [filename.clone()];
                        this.soulseek.update(cx, |soulseek, cx| {
                            soulseek.download_files(&folder, &filenames, cx)
                        });
                    }))
                };
                div()
                    .id(SharedString::from(format!("soulseek-file-{key}-{index}")))
                    .role(Role::ListItem)
                    .aria_label(spoken)
                    .aria_position_in_set(index + 1)
                    .aria_size_of_set(total)
                    .flex()
                    .items_center()
                    .gap_3()
                    .h(theme.metrics.control)
                    .text_size(theme.text(Text::Label))
                    .child(div().flex_1().min_w_0().truncate().child(title))
                    .child(
                        div()
                            .flex_none()
                            .font_features(tabular())
                            .text_color(theme.muted_foreground)
                            .child(length),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(64.))
                            .flex()
                            .justify_end()
                            .font_features(tabular())
                            .text_color(theme.muted_foreground)
                            .child(bytes),
                    )
                    .child(download)
                    .into_any_element()
            })
            .collect();

        div()
            .id(SharedString::from(format!("soulseek-files-list-{key}")))
            .role(Role::List)
            .aria_label(SharedString::from(folder.name().to_owned()))
            .flex()
            .flex_col()
            .pl(theme.metrics.control_small + theme.metrics.pad)
            .pt_1()
            .children(rows)
            .into_any_element()
    }

    /// What slskd holds, one group per folder with the running ones first.
    fn downloads(&self, cx: &mut Context<Self>) -> AnyElement {
        let transfers = self.soulseek.read(cx).downloads().to_vec();
        if transfers.is_empty() {
            return Vacancy::new(t!("soulseek-downloads-empty"))
                .detail(t!("soulseek-downloads-empty-detail"))
                .icon("icons/download.svg")
                .spoken("soulseek-downloads-empty")
                .into_any_element();
        }
        let groups = batches(
            transfers
                .iter()
                .map(|transfer| (transfer.username.as_str(), transfer.filename.as_str())),
            |index| !transfers[index].state.ended(),
        );
        let total = groups.len();
        let blocks: Vec<AnyElement> = groups
            .into_iter()
            .enumerate()
            .map(|(place, members)| {
                let members: Vec<&SoulseekTransfer> =
                    members.into_iter().map(|index| &transfers[index]).collect();
                self.batch(&members, (place, total), cx)
            })
            .collect();

        div()
            .id("soulseek-downloads")
            .role(Role::List)
            .aria_label(t!("soulseek-tab-downloads"))
            .flex()
            .flex_col()
            .gap_4()
            .children(blocks)
            .into_any_element()
    }

    /// One folder's downloads under its name and peer, with a button that clears the ended
    /// ones.
    fn batch(
        &self,
        members: &[&SoulseekTransfer],
        place: (usize, usize),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = *cx.theme();
        let Some(first) = members.first() else {
            return div().into_any_element();
        };
        let folder = SharedString::from(folder_name(&first.filename).to_owned());
        let peer = first.username.clone();
        let key = format!("{peer}-{}", folder_path(&first.filename));
        let done = members
            .iter()
            .filter(|transfer| transfer.state == SoulseekTransferState::Done)
            .count();
        let ended: Vec<SoulseekTransfer> = members
            .iter()
            .filter(|transfer| transfer.state.ended())
            .map(|transfer| (*transfer).clone())
            .collect();
        let progress = t!(
            "soulseek-group-progress",
            done = done,
            total = members.len()
        );
        let clear = (!ended.is_empty()).then(|| {
            Button::new(SharedString::from(format!("soulseek-clear-{key}")))
                .ghost()
                .small()
                .label(t!("soulseek-clear-ended"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.soulseek.update(cx, |soulseek, cx| {
                        for transfer in &ended {
                            soulseek.cancel(transfer, cx);
                        }
                    });
                }))
        });
        let count = members.len();
        let rows: Vec<AnyElement> = members
            .iter()
            .enumerate()
            .map(|(index, transfer)| self.transfer_row(transfer, (index, count), cx))
            .collect();

        div()
            .id(SharedString::from(format!("soulseek-batch-{key}")))
            .role(Role::ListItem)
            .aria_label(t!(
                "soulseek-folder-spoken",
                name = folder.as_ref(),
                peer = peer.as_str(),
                details = progress.as_ref()
            ))
            .aria_position_in_set(place.0 + 1)
            .aria_size_of_set(place.1)
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .min_h(theme.metrics.list_row)
                    .border_b_1()
                    .border_color(theme.table_row_border)
                    .child(
                        svg()
                            .path(icons::path("icons/folder-open.svg"))
                            .size(theme.metrics.control_small / 2.)
                            .flex_none()
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .child(folder),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(theme.text(Text::Small))
                                    .text_color(theme.muted_foreground)
                                    .child(format!("{peer}{BULLET}{progress}")),
                            ),
                    )
                    .children(clear),
            )
            .child(
                div()
                    .id(SharedString::from(format!("soulseek-batch-files-{key}")))
                    .role(Role::List)
                    .aria_label(progress)
                    .flex()
                    .flex_col()
                    .children(rows),
            )
            .into_any_element()
    }

    /// One file slskd is fetching or fetched: its name, where it stands, its progress while it
    /// downloads, and a button that cancels it or clears it once it ended.
    fn transfer_row(
        &self,
        transfer: &SoulseekTransfer,
        place: (usize, usize),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = *cx.theme();
        let state = state_label(transfer.state);
        let name = SharedString::from(transfer.name().to_owned());
        let color = match transfer.state {
            SoulseekTransferState::Failed => theme.status_error,
            SoulseekTransferState::Done => theme.status_success,
            _ => theme.muted_foreground,
        };
        let mut facts = vec![state.to_string()];
        if transfer.state == SoulseekTransferState::Downloading && transfer.speed > 0. {
            facts.push(speed(transfer.speed).to_string());
        }
        if !transfer.state.ended() || transfer.state == SoulseekTransferState::Done {
            facts.push(size(transfer.size).to_string());
        }
        let facts = facts.join(BULLET);
        let error = transfer
            .error
            .clone()
            .filter(|_| transfer.state == SoulseekTransferState::Failed);
        let downloading = transfer.state == SoulseekTransferState::Downloading;
        let (id, tooltip) = match transfer.state.ended() {
            true => ("clear", "soulseek-clear"),
            false => ("cancel", "soulseek-cancel"),
        };
        let cancel = {
            let transfer = transfer.clone();
            Button::new(SharedString::from(format!("soulseek-{id}-{}", transfer.id)))
                .ghost()
                .small()
                .icon("icons/x.svg")
                .tooltip(tooltip)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.soulseek
                        .update(cx, |soulseek, cx| soulseek.cancel(&transfer, cx));
                }))
        };

        div()
            .id(SharedString::from(format!(
                "soulseek-transfer-{}",
                transfer.id
            )))
            .role(Role::ListItem)
            .aria_label(t!(
                "soulseek-transfer-spoken",
                name = name.as_ref(),
                state = facts.as_str()
            ))
            .when_some(error.clone(), |this, error| this.aria_description(error))
            .aria_position_in_set(place.0 + 1)
            .aria_size_of_set(place.1)
            .flex()
            .flex_col()
            .py_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .min_h(theme.metrics.control)
                    .text_size(theme.text(Text::Label))
                    .child(div().flex_1().min_w_0().truncate().child(name))
                    .when(downloading, |this| {
                        this.child(
                            div()
                                .flex_none()
                                .w(BAR_WIDTH)
                                .h(BAR)
                                .rounded_full()
                                .bg(theme.secondary)
                                .child(
                                    div()
                                        .h_full()
                                        .w(relative(transfer.progress))
                                        .rounded_full()
                                        .bg(theme.progress_bar),
                                ),
                        )
                    })
                    .child(
                        div()
                            .flex_none()
                            .font_features(tabular())
                            .text_size(theme.text(Text::Small))
                            .text_color(color)
                            .child(facts),
                    )
                    .child(cancel),
            )
            .children(error.map(|error| {
                div()
                    .text_size(theme.text(Text::Small))
                    .text_color(theme.status_error)
                    .truncate()
                    .child(error)
            }))
            .into_any_element()
    }
}

impl Render for SoulseekView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pad = cx.theme().metrics.inset;
        let unset = self.soulseek.read(cx).account().is_none();
        let body = match unset {
            true => self.unset(),
            false => div()
                .flex()
                .flex_col()
                .gap_4()
                .child(self.search_field(cx))
                .child(self.tabs(cx))
                .child(match self.tab {
                    Tab::Results => self.results(cx),
                    Tab::Downloads => self.downloads(cx),
                })
                .into_any_element(),
        };

        div().flex().flex_col().size_full().child(
            Scroller::new("soulseek-page", &self.scrollbar)
                .bottom_inset(Chrome::track_bottom(cx))
                .top_inset(Chrome::sheet_corners(cx).top_right)
                .py(pad)
                .px(pad + Chrome::margin(window, cx))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_6()
                        .child(self.header(cx))
                        .child(body),
                ),
        )
    }
}

/// What tells two folders apart: the peer sharing it and its path in their share.
fn folder_key(folder: &SoulseekFolder) -> String {
    format!("{}-{}", folder.peer.username, folder.path)
}

/// The folder part of a path in a peer's share, which may use either slash.
fn folder_path(filename: &str) -> &str {
    filename.rfind(['\\', '/']).map_or("", |at| &filename[..at])
}

/// The name of the folder a shared file sits in.
fn folder_name(filename: &str) -> &str {
    let path = folder_path(filename);
    path.rfind(['\\', '/']).map_or(path, |at| &path[at + 1..])
}

/// Groups downloads, given as peer and filename, by the peer and folder they come from, in the
/// order each folder first shows. Groups holding a download for which `running` holds come
/// first. Each group lists the indices of its downloads.
fn batches<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a str)>,
    running: impl Fn(usize) -> bool,
) -> Vec<Vec<usize>> {
    let mut keys: Vec<(&str, &str)> = Vec::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (index, (peer, filename)) in entries.into_iter().enumerate() {
        let key = (peer, folder_path(filename));
        match keys.iter().position(|held| *held == key) {
            Some(at) => groups[at].push(index),
            None => {
                keys.push(key);
                groups.push(vec![index]);
            }
        }
    }
    groups.sort_by_key(|group| !group.iter().any(|index| running(*index)));
    groups
}

/// How a folder is encoded, such as "FLAC 24/44.1" or "MP3 320".
fn format_summary(format: &SoulseekFormat, extension: &str) -> SharedString {
    let name = extension.to_uppercase();
    match *format {
        SoulseekFormat::Lossless {
            bit_depth: Some(depth),
            sample_rate: Some(rate),
        } => t!(
            "soulseek-format-lossless",
            format = name.as_str(),
            depth = depth,
            rate = kilohertz(rate)
        ),
        SoulseekFormat::Lossy {
            bitrate: Some(bitrate),
        } => t!(
            "soulseek-format-lossy",
            format = name.as_str(),
            bitrate = bitrate
        ),
        _ => t!("soulseek-format-plain", format = name.as_str()),
    }
}

/// A sample rate in kilohertz, with a decimal only where it has one: 44.1, 48, 96.
fn kilohertz(rate: u32) -> String {
    match rate % 1000 {
        0 => (rate / 1000).to_string(),
        _ => format!("{:.1}", rate as f64 / 1000.),
    }
}

/// A size in bytes as a short label: gigabytes to one decimal from a gigabyte up, megabytes
/// below, to one decimal under ten, and whole kilobytes under one.
fn size(bytes: u64) -> SharedString {
    let mut args = i18n::FluentArgs::new();
    match bytes {
        bytes if bytes >= GIGABYTE => {
            args.set("value", format!("{:.1}", bytes as f64 / GIGABYTE as f64));
            i18n::lookup("unit-gb", Some(&args))
        }
        bytes if bytes < MEGABYTE => t!("soulseek-size-kb", value = bytes.div_ceil(1000) as i64),
        bytes if bytes < 10 * MEGABYTE => {
            args.set("value", format!("{:.1}", bytes as f64 / MEGABYTE as f64));
            i18n::lookup("unit-mb", Some(&args))
        }
        bytes => {
            args.set("value", (bytes / MEGABYTE) as i64);
            i18n::lookup("unit-mb", Some(&args))
        }
    }
}

/// A download speed in bytes a second, as megabytes or kilobytes a second.
fn speed(bytes: f32) -> SharedString {
    match bytes >= MEGABYTE as f32 {
        true => t!(
            "soulseek-speed-mb",
            value = format!("{:.1}", bytes / MEGABYTE as f32)
        ),
        false => t!("soulseek-speed-kb", value = (bytes / 1000.).round() as i64),
    }
}

fn state_label(state: SoulseekTransferState) -> SharedString {
    match state {
        SoulseekTransferState::Queued => t!("soulseek-state-queued"),
        SoulseekTransferState::Downloading => t!("soulseek-state-downloading"),
        SoulseekTransferState::Done => t!("soulseek-state-done"),
        SoulseekTransferState::Failed => t!("soulseek-state-failed"),
        SoulseekTransferState::Cancelled => t!("soulseek-state-cancelled"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_group_by_peer_and_folder() {
        let entries = [
            ("ann", "Music\\Jane Remover - Frailty\\01 goldfish.flac"),
            ("bob", "Music\\Jane Remover - Frailty\\01 goldfish.flac"),
            ("ann", "Music\\Jane Remover - Frailty\\02 Frailty.flac"),
            ("ann", "Music/Other/01 song.mp3"),
        ];
        // only the third download still runs, so its folder leads
        let groups = batches(entries, |index| index == 3);
        assert_eq!(groups, vec![vec![3], vec![0, 2], vec![1]]);
    }

    #[test]
    fn a_file_names_its_folder() {
        assert_eq!(
            folder_name("Music\\Jane Remover - Frailty\\01 goldfish.flac"),
            "Jane Remover - Frailty"
        );
        assert_eq!(folder_name("Music/Album/01.mp3"), "Album");
        assert_eq!(folder_name("lonely.flac"), "");
    }

    #[test]
    fn sample_rates_read_in_kilohertz() {
        assert_eq!(kilohertz(44_100), "44.1");
        assert_eq!(kilohertz(48_000), "48");
        assert_eq!(kilohertz(96_000), "96");
        assert_eq!(kilohertz(88_200), "88.2");
    }

    #[test]
    fn formats_read_as_codec_and_quality() {
        let flac = SoulseekFormat::Lossless {
            bit_depth: Some(24),
            sample_rate: Some(44_100),
        };
        let mp3 = SoulseekFormat::Lossy { bitrate: Some(320) };
        let unknown = SoulseekFormat::Lossy { bitrate: None };
        assert_eq!(format_summary(&flac, "flac").as_ref(), "FLAC 24/44.1");
        assert_eq!(format_summary(&mp3, "mp3").as_ref(), "MP3 320");
        assert_eq!(format_summary(&unknown, "ogg").as_ref(), "OGG");
    }
}
