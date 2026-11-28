//! Soulseek through the listener's own slskd: searching it, downloading folders into the
//! library their Navidrome server reads, and following those downloads.
//!
//! Soulseek never plays anything itself. Once a download lands, the sources are asked to rescan
//! and to look again for the tracks none of them held, so the next play of that track comes from
//! the listener's server through multi-source playback.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use gpui::{Context, Entity, EventEmitter, Task};
use logic::matcher::{self, Target};
use music::Track;
use soulseek::{Client, SearchState};
pub use soulseek::{Folder, Format, Login, Shared, Transfer, TransferState};

use crate::settings::AppSettings;
use crate::sources::Router;
use crate::{Io, Outcome, Toasts, join};

/// How often a running search is read while it collects answers.
const SEARCH_POLL: Duration = Duration::from_millis(1500);
/// How often downloads are read while any of them is still going.
const DOWNLOAD_POLL: Duration = Duration::from_secs(3);
/// How often downloads are read while none is going, to notice ones started elsewhere.
const IDLE_POLL: Duration = Duration::from_secs(60);
/// How long after a library rescan the sources are asked again, since a scan takes a while.
const SCAN_SETTLE: Duration = Duration::from_secs(45);

/// Where the slskd sign-in is kept, with the other account sign-ins.
fn login_path() -> std::path::PathBuf {
    music::credentials::dir("soulseek").join(music::credentials::FILE)
}

fn read_login() -> Option<Login> {
    let text = std::fs::read(login_path()).ok()?;
    serde_json::from_slice(&text).ok()
}

/// Whether slskd can be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SoulseekStatus {
    /// No slskd is set up.
    Unset,
    Checking,
    /// Signed in to slskd, which is connected to the Soulseek network.
    Ready,
    /// Signed in to slskd, but slskd itself is not on the Soulseek network.
    Disconnected,
    Failed(String),
}

/// A search the listener started, and what it found so far.
#[derive(Clone, Debug, Default)]
pub struct SoulseekSearch {
    pub text: String,
    pub searching: bool,
    pub folders: Vec<Folder>,
    /// Why the search ended without answers, when it failed.
    pub error: Option<String>,
    /// The track the search looks for, when it was started from one.
    pub wanted: Option<Track>,
    /// How many of the first folders hold the wanted track, which the ranking puts first.
    pub holding: usize,
}

pub enum SoulseekEvent {
    /// A search was started for a track, and the Soulseek page should show it.
    Show,
}

pub struct Soulseek {
    io: Io,
    settings: Entity<AppSettings>,
    router: Arc<Router>,
    client: Option<Arc<Client>>,
    server: Option<String>,
    username: Option<String>,
    status: SoulseekStatus,
    search: Option<SoulseekSearch>,
    search_task: Option<Task<()>>,
    downloads: Vec<Transfer>,
    poll_task: Option<Task<()>>,
    check_task: Option<Task<()>>,
    refresh_task: Option<Task<()>>,
}

impl EventEmitter<SoulseekEvent> for Soulseek {}

impl Soulseek {
    pub fn new(
        settings: Entity<AppSettings>,
        router: Arc<Router>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut soulseek = Self {
            io,
            settings,
            router,
            client: None,
            server: None,
            username: None,
            status: SoulseekStatus::Unset,
            search: None,
            search_task: None,
            downloads: Vec::new(),
            poll_task: None,
            check_task: None,
            refresh_task: None,
        };
        if let Some(login) = read_login() {
            soulseek.open(login, cx);
        }
        soulseek
    }

    pub fn status(&self) -> &SoulseekStatus {
        &self.status
    }

    /// The slskd address and username kept, never the password.
    pub fn account(&self) -> Option<(&str, &str)> {
        Some((self.server.as_deref()?, self.username.as_deref()?))
    }

    pub fn search(&self) -> Option<&SoulseekSearch> {
        self.search.as_ref()
    }

    pub fn downloads(&self) -> &[Transfer] {
        &self.downloads
    }

    /// Whether a track is picked and downloaded without asking, when one search result is
    /// plainly the one wanted.
    pub fn automatic(&self, cx: &gpui::App) -> bool {
        self.settings.read(cx).soulseek_automatic()
    }

    /// Checks `login` against slskd and keeps it when slskd accepts it.
    pub fn connect(&mut self, login: Login, cx: &mut Context<Self>) {
        self.status = SoulseekStatus::Checking;
        cx.notify();
        let client = Arc::new(Client::new(login.clone()));
        let io = self.io.clone();
        self.check_task = Some(cx.spawn(async move |this, cx| {
            let checked = join(io.spawn(async move { client.check().await })).await;
            this.update(cx, |this, cx| match checked {
                Ok(_) => {
                    let saved = serde_json::to_vec(&login)
                        .map_err(anyhow::Error::from)
                        .and_then(|bytes| music::credentials::write(&login_path(), &bytes));
                    if let Err(error) = saved {
                        log::warn!("soulseek: cannot keep the slskd sign-in: {error:#}");
                    }
                    this.open(login, cx);
                }
                Err(error) => {
                    this.status = SoulseekStatus::Failed(format!("{error:#}"));
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    /// Forgets the slskd sign-in.
    pub fn forget(&mut self, cx: &mut Context<Self>) {
        music::credentials::remove(&login_path());
        self.client = None;
        self.server = None;
        self.username = None;
        self.status = SoulseekStatus::Unset;
        self.search = None;
        self.search_task = None;
        self.downloads.clear();
        self.poll_task = None;
        cx.notify();
    }

    fn open(&mut self, login: Login, cx: &mut Context<Self>) {
        self.server = Some(login.server.clone());
        self.username = Some(login.username.clone());
        let client = Arc::new(Client::new(login));
        self.client = Some(client.clone());
        self.status = SoulseekStatus::Checking;
        let io = self.io.clone();
        self.check_task = Some(cx.spawn(async move |this, cx| {
            let checked = join(io.spawn(async move { client.check().await })).await;
            this.update(cx, |this, cx| {
                this.status = match checked {
                    Ok(true) => SoulseekStatus::Ready,
                    Ok(false) => SoulseekStatus::Disconnected,
                    Err(error) => SoulseekStatus::Failed(format!("{error:#}")),
                };
                cx.notify();
            })
            .ok();
        }));
        self.poll(cx);
        cx.notify();
    }

    /// Searches Soulseek for `text`, replacing the search before it.
    pub fn start_search(&mut self, text: &str, cx: &mut Context<Self>) {
        self.search_for(text.trim().to_owned(), None, cx);
    }

    /// Looks for `track` on Soulseek, by its album when it has one so the whole album comes
    /// with it. With automatic picks on, the best folder holding the track is downloaded at
    /// once; otherwise the Soulseek page is shown to choose from.
    pub fn find_track(&mut self, track: &Track, cx: &mut Context<Self>) {
        let target = Target::of(track);
        let artist = matcher::primary_artist(&target.artist);
        let what = match target.album.as_deref() {
            Some(album) if !album.trim().is_empty() => matcher::searchable_title(album, ""),
            _ => matcher::searchable_title(&target.title, &target.artist),
        };
        let text = format!("{artist} {what}").trim().to_owned();
        self.search_for(text, Some(track.clone()), cx);
        if !self.automatic(cx) {
            cx.emit(SoulseekEvent::Show);
        }
    }

    /// Looks for an album on Soulseek and shows the Soulseek page to choose a folder from.
    pub fn find_album(&mut self, artist: &str, album: &str, cx: &mut Context<Self>) {
        let artist = matcher::primary_artist(artist);
        let what = matcher::searchable_title(album, "");
        let text = format!("{artist} {what}").trim().to_owned();
        self.search_for(text, None, cx);
        cx.emit(SoulseekEvent::Show);
    }

    fn search_for(&mut self, text: String, wanted: Option<Track>, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        if text.is_empty() {
            return;
        }
        self.search = Some(SoulseekSearch {
            text: text.clone(),
            searching: true,
            folders: Vec::new(),
            error: None,
            wanted,
            holding: 0,
        });
        cx.notify();
        let io = self.io.clone();
        self.search_task = Some(cx.spawn(async move |this, cx| {
            let started = {
                let client = client.clone();
                let text = text.clone();
                join(io.spawn(async move { client.start_search(&text).await })).await
            };
            let id = match started {
                Ok(id) => id,
                Err(error) => {
                    this.update(cx, |this, cx| this.search_failed(error, cx))
                        .ok();
                    return;
                }
            };
            loop {
                cx.background_executor().timer(SEARCH_POLL).await;
                let read = {
                    let client = client.clone();
                    let id = id.clone();
                    join(io.spawn(async move { client.search(&id).await })).await
                };
                let done = match read {
                    Ok(search) => {
                        let done = search.state() != SearchState::Searching;
                        let folders = soulseek::folders(&search.responses);
                        let kept = this
                            .update(cx, |this, cx| this.found(folders, done, cx))
                            .is_ok();
                        done || !kept
                    }
                    Err(error) => {
                        this.update(cx, |this, cx| this.search_failed(error, cx))
                            .ok();
                        true
                    }
                };
                if done {
                    break;
                }
            }
            let client = client.clone();
            io.spawn(async move { client.forget_search(&id).await.ok() });
        }));
    }

    fn found(&mut self, mut folders: Vec<Folder>, done: bool, cx: &mut Context<Self>) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        if let Some(track) = &search.wanted {
            rank_for(&mut folders, track);
            search.holding = folders
                .iter()
                .take_while(|folder| holds(folder, track))
                .count();
        }
        search.folders = folders;
        search.searching = !done;
        let pick = match (done, &search.wanted) {
            (true, Some(track)) if self.settings.read(cx).soulseek_automatic() => {
                Some((track.clone(), search.folders.first().cloned()))
            }
            _ => None,
        };
        cx.notify();
        match pick {
            Some((track, Some(folder))) if holds(&folder, &track) => {
                log::info!(
                    "soulseek: picked {} from {} for {}",
                    folder.name(),
                    folder.peer.username,
                    track.name
                );
                self.download(&folder, cx);
            }
            Some((track, _)) => {
                Toasts::about(Outcome::Failed, "toast-soulseek-no-pick", track.name, cx);
                cx.emit(SoulseekEvent::Show);
            }
            None => {}
        }
    }

    fn search_failed(&mut self, error: anyhow::Error, cx: &mut Context<Self>) {
        log::warn!("soulseek: search failed: {error:#}");
        if let Some(search) = self.search.as_mut() {
            search.searching = false;
            search.error = Some(format!("{error:#}"));
        }
        cx.notify();
    }

    /// Downloads a whole folder, its audio and cover art, into the library.
    pub fn download(&mut self, folder: &Folder, cx: &mut Context<Self>) {
        self.request(
            folder.peer.username.clone(),
            folder.wanted(),
            folder.name().to_owned(),
            cx,
        );
    }

    /// Downloads some files of a folder.
    pub fn download_files(
        &mut self,
        folder: &Folder,
        filenames: &[String],
        cx: &mut Context<Self>,
    ) {
        let files = folder
            .files
            .iter()
            .filter(|file| filenames.contains(&file.filename))
            .map(|file| (file.filename.clone(), file.size))
            .collect();
        self.request(
            folder.peer.username.clone(),
            files,
            folder.name().to_owned(),
            cx,
        );
    }

    fn request(
        &mut self,
        username: String,
        files: Vec<(String, u64)>,
        name: String,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self.client.clone() else {
            return;
        };
        if files.is_empty() {
            return;
        }
        let work = async move { client.download(&username, &files).await };
        let task = Io::global(cx).load(
            work,
            move |this: &mut Self, done: Result<()>, cx| match done {
                Ok(()) => {
                    Toasts::about(Outcome::Done, "toast-soulseek-queued", name, cx);
                    this.poll(cx);
                }
                Err(error) => {
                    log::warn!("soulseek: cannot queue {name}: {error:#}");
                    Toasts::with_detail(
                        Outcome::Failed,
                        "toast-soulseek-failed",
                        Some(name.into()),
                        format!("{error:#}"),
                        cx,
                    );
                }
            },
            cx,
        );
        task.detach();
    }

    /// Stops a download, or clears it from the list once it has ended.
    pub fn cancel(&mut self, transfer: &Transfer, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let (username, id) = (transfer.username.clone(), transfer.id.clone());
        self.downloads.retain(|held| held.id != id);
        cx.notify();
        let work = async move { client.cancel(&username, &id).await };
        Io::global(cx)
            .load(
                work,
                |_: &mut Self, done: Result<()>, _| {
                    if let Err(error) = done {
                        log::warn!("soulseek: cannot cancel a download: {error:#}");
                    }
                },
                cx,
            )
            .detach();
    }

    /// Reads the downloads now and then keeps reading them, quickly while any is going.
    fn poll(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let io = self.io.clone();
        self.poll_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let read = {
                    let client = client.clone();
                    join(io.spawn(async move { client.downloads().await })).await
                };
                let busy = match read {
                    Ok(downloads) => this
                        .update(cx, |this, cx| this.take_downloads(downloads, cx))
                        .ok(),
                    Err(error) => {
                        log::debug!("soulseek: cannot read downloads: {error:#}");
                        Some(false)
                    }
                };
                let Some(busy) = busy else {
                    return;
                };
                let wait = match busy {
                    true => DOWNLOAD_POLL,
                    false => IDLE_POLL,
                };
                cx.background_executor().timer(wait).await;
            }
        }));
    }

    /// Keeps the downloads just read and answers whether any is still going. A download that
    /// finished since the last read makes the sources look at their libraries again.
    fn take_downloads(&mut self, downloads: Vec<Transfer>, cx: &mut Context<Self>) -> bool {
        let landed = downloads.iter().any(|transfer| {
            transfer.state == TransferState::Done
                && self
                    .downloads
                    .iter()
                    .any(|held| held.id == transfer.id && held.state != TransferState::Done)
        });
        let busy = downloads.iter().any(|transfer| !transfer.state.ended());
        if downloads != self.downloads {
            self.downloads = downloads;
            cx.notify();
        }
        if landed {
            self.refresh_sources(cx);
        }
        busy
    }

    /// Asks the sources to rescan, and once the scan has had time, to look again for what they
    /// did not hold, so a finished download plays from the listener's server.
    fn refresh_sources(&mut self, cx: &mut Context<Self>) {
        let router = self.router.clone();
        let io = self.io.clone();
        self.refresh_task = Some(cx.spawn(async move |_, cx| {
            let first = router.clone();
            io.spawn(async move { first.refresh_libraries().await })
                .await
                .ok();
            cx.background_executor().timer(SCAN_SETTLE).await;
            router.forget_missing();
        }));
    }
}

/// Puts the folders that hold `track` first, keeping their order otherwise.
fn rank_for(folders: &mut [Folder], track: &Track) {
    folders.sort_by_key(|folder| !holds(folder, track));
}

/// Whether one of the folder's audio files reads as `track`.
fn holds(folder: &Folder, track: &Track) -> bool {
    let wanted = Target::of(track);
    folder.audio().any(|file| {
        let candidate = Target {
            title: file.title().to_owned(),
            // Files are often named "Artist - Title", which the artist lets the matcher read.
            artist: wanted.artist.clone(),
            duration: file.length.map(|length| length.as_secs() as u32),
            ..Target::default()
        };
        matcher::score(&candidate, &wanted).is_some()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use soulseek::{Format, Peer, Shared};

    fn folder(files: &[(&str, u64)]) -> Folder {
        Folder {
            peer: Peer {
                username: "peer".into(),
                free_slot: true,
                queue: 0,
                speed: 1_000_000,
            },
            path: "Music\\Jane Remover - Frailty".into(),
            files: files
                .iter()
                .map(|(name, seconds)| Shared {
                    filename: format!("Music\\Jane Remover - Frailty\\{name}"),
                    size: 1,
                    extension: name.rsplit('.').next().unwrap_or_default().into(),
                    bitrate: None,
                    bit_depth: Some(16),
                    sample_rate: Some(44_100),
                    length: Some(Duration::from_secs(*seconds)),
                })
                .collect(),
            format: Format::Lossless {
                bit_depth: Some(16),
                sample_rate: Some(44_100),
            },
            extension: "flac".into(),
        }
    }

    fn track(name: &str, seconds: u64) -> Track {
        Track {
            id: Some("yt".into()),
            name: name.into(),
            artists: "Jane Remover".into(),
            album: "Frailty".into(),
            duration: Duration::from_secs(seconds),
            playable: true,
            ..Track::default()
        }
    }

    #[test]
    fn a_folder_holds_a_track_named_in_its_files() {
        let album = folder(&[
            ("01 Jane Remover - goldfish.flac", 181),
            ("02. Frailty.flac", 240),
            ("cover.jpg", 0),
        ]);
        assert!(holds(&album, &track("goldfish", 182)));
        assert!(holds(&album, &track("Frailty", 241)));
        assert!(!holds(&album, &track("Contingency Song", 200)));
        // The right title at a length far from the one wanted is another recording.
        assert!(!holds(&album, &track("goldfish", 600)));
    }

    #[test]
    fn folders_holding_the_track_come_first() {
        let other = folder(&[("01 Something Else.flac", 100)]);
        let right = folder(&[("03 goldfish.flac", 181)]);
        let mut folders = vec![other.clone(), right.clone()];
        rank_for(&mut folders, &track("goldfish", 181));
        assert_eq!(folders, vec![right, other]);
    }
}
