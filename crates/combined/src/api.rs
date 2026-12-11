//! Every signed-in account read as one library. Lists come from every account at once with one
//! row kept per song, album or artist; anything that names an id goes to the account the id
//! came from.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use futures::future::{BoxFuture, join_all};
use futures::stream::{FuturesUnordered, StreamExt as _};
use logic::matcher::{self, Target};
use music::combined::{join, split};
use music::{
    Album, AlbumCatalogue, AlbumDetail, Artist, ArtistCatalogue, ArtistProfile, CoverSize, Feed,
    Found, Genre, GenreDetail, GenreSection, HomeFeed, ImportedPlaylist, MediaKind, MusicApi, Page,
    Pages, Playlist, PlaylistDetail, PlaylistMembership, PlaylistPreview, RadioSeed, Report,
    SavedArtist, Shape, SmartPlaylist, SmartPlaylistUpdate, SmartRules, Track, TrackTags,
    UserDetail, UserProfile,
};
use tokio::sync::mpsc;

use crate::ids::Tag;
use crate::merge::{self, Seen};

/// How long an artist page waits on the other accounts for more of the same artist.
const ALSO_WAIT: Duration = Duration::from_secs(5);

/// One account open inside "All accounts".
#[derive(Clone)]
pub struct Member {
    pub slug: String,
    /// What the account is called where the listener sees it, such as "Navidrome".
    pub name: String,
    pub api: Arc<dyn MusicApi>,
    pub shape: Shape,
}

pub struct Merged {
    /// The accounts, the one whose copy of a song wins first.
    members: Vec<Member>,
    /// What the other accounts hold of an artist page that was opened, by its id, so the
    /// discography that replaces the overview keeps them.
    also: Mutex<HashMap<String, Vec<Album>>>,
}

impl Merged {
    pub fn new(members: Vec<Member>) -> Self {
        Self {
            members,
            also: Mutex::new(HashMap::new()),
        }
    }

    fn member(&self, slug: &str) -> Result<&Member> {
        self.members
            .iter()
            .find(|member| member.slug == slug)
            .ok_or_else(|| anyhow!("the account {slug} is not open in All accounts"))
    }

    /// The account an id came from and the id it knows the thing by.
    fn owner<'a>(&self, id: &'a str) -> Result<(&Member, &'a str)> {
        let (slug, inner) = split(id).ok_or_else(|| anyhow!("{id} is not from All accounts"))?;
        Ok((self.member(slug)?, inner))
    }

    /// `act` on every account at once, each answer beside its account, in account order.
    async fn each<'a, T>(
        &'a self,
        act: impl Fn(&'a Member) -> BoxFuture<'a, Result<T>>,
    ) -> Vec<(&'a Member, Result<T>)> {
        let answers = join_all(self.members.iter().map(&act)).await;
        self.members.iter().zip(answers).collect()
    }

    /// The answers that came, tagged with their account. One that failed is logged and left
    /// out, so one account being down leaves the rest of the library standing. Only when every
    /// account failed is the first error passed on.
    fn gather<T: Tag>(answers: Vec<(&Member, Result<T>)>) -> Result<Vec<T>> {
        let mut first = None;
        let mut kept = Vec::new();
        for (member, answer) in answers {
            match answer {
                Ok(value) => kept.push(value.tag(&member.slug)),
                Err(error) => {
                    log::warn!("combined: {} did not answer: {error:#}", member.slug);
                    first.get_or_insert(error);
                }
            }
        }
        match (kept.is_empty(), first) {
            (true, Some(error)) => Err(error),
            _ => Ok(kept),
        }
    }

    /// Streams a listing from every account in turn, the first account's pages first, with
    /// rows another account already listed left out.
    fn paged<T, F>(&self, open: F, keep: fn(&mut Seen, &T) -> bool) -> Pages<T>
    where
        T: Tag + Send + 'static,
        F: Fn(Member) -> BoxFuture<'static, Result<Pages<T>>> + Send + Sync + 'static,
    {
        let (tx, rx) = mpsc::channel(4);
        let members = self.members.clone();
        tokio::spawn(async move {
            let mut seen = Seen::default();
            for member in members {
                let slug = member.slug.clone();
                let mut pages = match open(member).await {
                    Ok(pages) => pages,
                    Err(error) => {
                        log::warn!("combined: {slug} could not list: {error:#}");
                        continue;
                    }
                };
                while let Some(page) = pages.recv().await {
                    let page = match page {
                        Ok(page) => page,
                        Err(error) => {
                            log::warn!("combined: {slug} stopped listing: {error:#}");
                            break;
                        }
                    };
                    let items: Vec<T> = page
                        .items
                        .into_iter()
                        .map(|item| item.tag(&slug))
                        .filter(|item| keep(&mut seen, item))
                        .collect();
                    if items.is_empty() {
                        continue;
                    }
                    if tx.send(Ok(Page { total: None, items })).await.is_err() {
                        return;
                    }
                }
            }
        });
        rx
    }

    /// The copy of `track` on account `member`, for putting a song from one account into a
    /// playlist on another.
    async fn copy_on(&self, member: &Member, track_id: &str) -> Result<String> {
        let (owner, inner) = self.owner(track_id)?;
        if owner.slug == member.slug {
            return Ok(inner.to_owned());
        }
        let track = owner.api.track(inner).await?;
        let target = Target::of(&track);
        matcher::best(matcher::find(member.api.as_ref(), &target).await, &target)
            .and_then(|found| found.id)
            .ok_or_else(|| {
                anyhow!(
                    "{} by {} is not on {}",
                    track.name,
                    track.artists,
                    member.name
                )
            })
    }

    /// The same artist on the other accounts, matched by name, for filling out an artist page.
    async fn also(&self, own: &str, name: &str) -> Vec<(String, Artist)> {
        let wanted = merge::fold(name);
        if wanted.is_empty() {
            return Vec::new();
        }
        let lookups = self
            .members
            .iter()
            .filter(|member| member.slug != own)
            .map(|member| {
                let wanted = wanted.clone();
                async move {
                    let found = member.api.search_artists(name).await.ok()?;
                    let artist = found
                        .into_iter()
                        .find(|artist| merge::fold(&artist.name) == wanted)?;
                    let page = member.api.artist(&artist.id).await.ok()?;
                    Some((member.slug.clone(), page.tag(&member.slug)))
                }
            });
        let all = join_all(lookups);
        tokio::time::timeout(ALSO_WAIT, all)
            .await
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .collect()
    }
}

/// A sender that passes on what an account previews, tagged with that account.
fn relay<T: Tag + Send + 'static>(outer: mpsc::Sender<T>, slug: &str) -> mpsc::Sender<T> {
    let (tx, mut rx) = mpsc::channel::<T>(8);
    let slug = slug.to_owned();
    tokio::spawn(async move {
        while let Some(item) = rx.recv().await {
            if outer.send(item.tag(&slug)).await.is_err() {
                break;
            }
        }
    });
    tx
}

/// The last whole feed an account's home sends.
async fn whole_feed(api: Arc<dyn MusicApi>) -> Result<HomeFeed> {
    let mut feed: Feed = api.home_paged().await?;
    let mut last = None;
    while let Some(lot) = feed.recv().await {
        last = Some(lot?);
    }
    Ok(last.unwrap_or_default())
}

fn merge_feeds(feeds: &[Option<HomeFeed>]) -> HomeFeed {
    let feeds: Vec<&HomeFeed> = feeds.iter().flatten().collect();
    let quick: Vec<Vec<Track>> = feeds
        .iter()
        .filter_map(|feed| feed.quick_picks.clone())
        .collect();
    HomeFeed {
        listen_again: merge::interleave(
            feeds.iter().map(|feed| feed.listen_again.clone()).collect(),
        ),
        quick_picks: (!quick.is_empty()).then(|| merge::tracks([merge::interleave(quick)])),
        sections: feeds
            .iter()
            .flat_map(|feed| feed.sections.clone())
            .collect(),
    }
}

#[async_trait]
impl MusicApi for Merged {
    fn alive(&self) -> bool {
        self.members.iter().any(|member| member.api.alive())
    }

    fn cover_at(&self, cover: &str, size: CoverSize) -> Option<String> {
        self.members
            .iter()
            .find_map(|member| member.api.cover_at(cover, size))
    }

    fn cover_original(&self, cover: &str) -> Option<String> {
        self.members
            .iter()
            .find_map(|member| member.api.cover_original(cover))
    }

    fn share_url(&self, kind: MediaKind, id: &str) -> Option<String> {
        let (member, inner) = self.owner(id).ok()?;
        member.api.share_url(kind, inner)
    }

    async fn profile(&self) -> Result<UserProfile> {
        let first = self.members.first().ok_or_else(|| anyhow!("no accounts"))?;
        let profile = first.api.profile().await.unwrap_or_default();
        Ok(UserProfile {
            id: music::combined::SLUG.to_owned(),
            display_name: crate::NAME.to_owned(),
            avatar: profile.avatar,
        })
    }

    async fn user(&self, user_id: &str) -> Result<UserDetail> {
        let (member, inner) = self.owner(user_id)?;
        Ok(member.api.user(inner).await?.tag(&member.slug))
    }

    /// The artist's page on its own account, with what the other accounts hold of the same
    /// artist added after it.
    async fn artist(&self, artist_id: &str) -> Result<Artist> {
        let (member, inner) = self.owner(artist_id)?;
        let mut page = member.api.artist(inner).await?.tag(&member.slug);
        let others = self.also(&member.slug, &page.name).await;
        if others.is_empty() {
            return Ok(page);
        }
        let extra: Vec<Album> = others
            .iter()
            .flat_map(|(_, other)| other.albums.clone())
            .collect();
        page.top_tracks = merge::tracks(
            std::iter::once(page.top_tracks)
                .chain(others.into_iter().map(|(_, other)| other.top_tracks)),
        );
        page.albums = merge::albums([page.albums, extra.clone()]);
        self.also
            .lock()
            .unwrap()
            .insert(artist_id.to_owned(), extra);
        Ok(page)
    }

    async fn artist_catalogue(&self, artist_id: &str, known: &[Track]) -> Result<ArtistCatalogue> {
        let (member, inner) = self.owner(artist_id)?;
        let mut catalogue = member
            .api
            .artist_catalogue(inner, known)
            .await?
            .tag(&member.slug);
        let extra = self.also.lock().unwrap().get(artist_id).cloned();
        if let Some(extra) = extra
            && !catalogue.albums.is_empty()
        {
            catalogue.albums = merge::albums([catalogue.albums, extra]);
        }
        Ok(catalogue)
    }

    async fn artist_tracks(&self, artist_id: &str) -> Result<Vec<Track>> {
        let (member, inner) = self.owner(artist_id)?;
        Ok(member.api.artist_tracks(inner).await?.tag(&member.slug))
    }

    async fn artist_profile(&self, artist_id: &str) -> Result<ArtistProfile> {
        let (member, inner) = self.owner(artist_id)?;
        member.api.artist_profile(inner).await
    }

    async fn artist_images(&self, ids: Vec<String>) -> Result<HashMap<String, String>> {
        let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
        for id in &ids {
            if let Some((slug, inner)) = split(id) {
                grouped
                    .entry(slug.to_owned())
                    .or_default()
                    .push(inner.to_owned());
            }
        }
        let mut images = HashMap::new();
        for (slug, inner) in grouped {
            let Ok(member) = self.member(&slug) else {
                continue;
            };
            match member.api.artist_images(inner).await {
                Ok(found) => images.extend(
                    found
                        .into_iter()
                        .map(|(id, image)| (join(&slug, &id), image)),
                ),
                Err(error) => log::debug!("combined: no artist images from {slug}: {error:#}"),
            }
        }
        Ok(images)
    }

    async fn saved_tracks(&self) -> Result<Vec<Track>> {
        let answers = self
            .each(|member| Box::pin(member.api.saved_tracks()))
            .await;
        Ok(merge::tracks(Self::gather(answers)?))
    }

    async fn saved_tracks_paged(&self) -> Result<Pages<Track>> {
        Ok(self.paged(
            |member| Box::pin(async move { member.api.saved_tracks_paged().await }),
            Seen::track,
        ))
    }

    /// Every song an account has: a server's whole catalog, and what a streaming account saved,
    /// since that is its library.
    async fn all_tracks(&self) -> Result<Vec<Track>> {
        let answers = self
            .each(|member| match member.shape {
                Shape::Catalog(_) => Box::pin(member.api.all_tracks()),
                Shape::Saved => Box::pin(member.api.saved_tracks()),
            })
            .await;
        Ok(merge::tracks(Self::gather(answers)?))
    }

    async fn all_tracks_paged(&self) -> Result<Pages<Track>> {
        Ok(self.paged(
            |member| {
                Box::pin(async move {
                    match member.shape {
                        Shape::Catalog(_) => member.api.all_tracks_paged().await,
                        Shape::Saved => member.api.saved_tracks_paged().await,
                    }
                })
            },
            Seen::track,
        ))
    }

    async fn set_track_saved(&self, track_id: &str, saved: bool) -> Result<()> {
        let (member, inner) = self.owner(track_id)?;
        member.api.set_track_saved(inner, saved).await
    }

    async fn track_tags(&self, track_id: &str) -> Result<TrackTags> {
        let (member, inner) = self.owner(track_id)?;
        member.api.track_tags(inner).await
    }

    async fn set_track_tags(&self, track_id: &str, tags: TrackTags) -> Result<()> {
        let (member, inner) = self.owner(track_id)?;
        member.api.set_track_tags(inner, tags).await
    }

    async fn track(&self, track_id: &str) -> Result<Track> {
        let (member, inner) = self.owner(track_id)?;
        Ok(member.api.track(inner).await?.tag(&member.slug))
    }

    async fn tracks_by_id(&self, ids: &[String]) -> Result<HashMap<String, Track>> {
        let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
        for id in ids {
            if let Some((slug, inner)) = split(id) {
                grouped
                    .entry(slug.to_owned())
                    .or_default()
                    .push(inner.to_owned());
            }
        }
        let mut found = HashMap::new();
        for (slug, inner) in grouped {
            let Ok(member) = self.member(&slug) else {
                continue;
            };
            if let Ok(tracks) = member.api.tracks_by_id(&inner).await {
                found.extend(
                    tracks
                        .into_iter()
                        .map(|(id, track)| (join(&slug, &id), track.tag(&slug))),
                );
            }
        }
        Ok(found)
    }

    async fn delete_track_file(&self, track_id: &str) -> Result<()> {
        let (member, inner) = self.owner(track_id)?;
        member.api.delete_track_file(inner).await
    }

    async fn report(&self, track_id: &str, report: Report, position: Duration) -> Result<()> {
        let (member, inner) = self.owner(track_id)?;
        member.api.report(inner, report, position).await
    }

    async fn played(&self, track_id: &str, at: SystemTime) -> Result<()> {
        let (member, inner) = self.owner(track_id)?;
        member.api.played(inner, at).await
    }

    async fn report_play(&self, track_id: &str, playlist_id: Option<&str>) -> Result<()> {
        let (member, inner) = self.owner(track_id)?;
        let playlist = playlist_id
            .and_then(split)
            .filter(|(slug, _)| *slug == member.slug)
            .map(|(_, inner)| inner);
        member.api.report_play(inner, playlist).await
    }

    async fn recently_played(&self) -> Result<Vec<Track>> {
        let answers = self
            .each(|member| Box::pin(member.api.recently_played()))
            .await;
        Ok(merge::interleave(Self::gather(answers)?))
    }

    async fn playlists(&self) -> Result<Vec<Playlist>> {
        // A service's likes are its Songs page on its own, but here Songs holds every account's
        // songs, so they come first among its playlists instead.
        let answers = self
            .each(|member| {
                Box::pin(async move {
                    let (liked, playlists) =
                        futures::join!(member.api.liked_playlist(), member.api.playlists());
                    let mut playlists = playlists?;
                    playlists.splice(0..0, liked);
                    Ok(playlists)
                })
            })
            .await;
        Ok(merge::playlists(Self::gather(answers)?))
    }

    async fn playlist_snapshots(&self, ids: Vec<String>) -> Option<Vec<Playlist>> {
        let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
        for id in &ids {
            if let Some((slug, inner)) = split(id) {
                grouped
                    .entry(slug.to_owned())
                    .or_default()
                    .push(inner.to_owned());
            }
        }
        let mut snapshots = Vec::new();
        let mut any = false;
        for (slug, inner) in grouped {
            let Ok(member) = self.member(&slug) else {
                continue;
            };
            if let Some(found) = member.api.playlist_snapshots(inner).await {
                any = true;
                snapshots.extend(found.tag(&slug));
            }
        }
        any.then_some(snapshots)
    }

    /// A new playlist goes on the account listed first, which is the listener's own server
    /// when they have one.
    async fn create_playlist(&self, name: &str) -> Result<String> {
        let first = self.members.first().ok_or_else(|| anyhow!("no accounts"))?;
        Ok(join(&first.slug, &first.api.create_playlist(name).await?))
    }

    async fn rename_playlist(&self, playlist_id: &str, name: &str) -> Result<()> {
        let (member, inner) = self.owner(playlist_id)?;
        member.api.rename_playlist(inner, name).await
    }

    async fn delete_playlist(&self, playlist_id: &str) -> Result<()> {
        let (member, inner) = self.owner(playlist_id)?;
        member.api.delete_playlist(inner).await
    }

    async fn remove_playlist_from_library(&self, playlist_id: &str) -> Result<()> {
        let (member, inner) = self.owner(playlist_id)?;
        member.api.remove_playlist_from_library(inner).await
    }

    async fn add_playlist_to_library(&self, playlist_id: &str) -> Result<()> {
        let (member, inner) = self.owner(playlist_id)?;
        member.api.add_playlist_to_library(inner).await
    }

    async fn set_in_library(&self, kind: MediaKind, id: &str, present: bool) -> Result<()> {
        let (member, inner) = self.owner(id)?;
        member.api.set_in_library(kind, inner, present).await
    }

    async fn set_playlist_public(&self, playlist_id: &str, public: bool) -> Result<()> {
        let (member, inner) = self.owner(playlist_id)?;
        member.api.set_playlist_public(inner, public).await
    }

    async fn set_playlist_cover(&self, playlist_id: &str, image: Option<&[u8]>) -> Result<()> {
        let (member, inner) = self.owner(playlist_id)?;
        member.api.set_playlist_cover(inner, image).await
    }

    async fn edit_playlist_appearance(
        &self,
        playlist_id: &str,
        name: Option<&str>,
        image: Option<&[u8]>,
    ) -> Result<Option<String>> {
        let (member, inner) = self.owner(playlist_id)?;
        member
            .api
            .edit_playlist_appearance(inner, name, image)
            .await
    }

    async fn smart_playlist(&self, playlist_id: &str) -> Result<SmartPlaylist> {
        let (member, inner) = self.owner(playlist_id)?;
        member.api.smart_playlist(inner).await
    }

    async fn create_smart_playlist(&self, name: &str, rules: &SmartRules) -> Result<String> {
        let member = self.members.first().ok_or_else(|| anyhow!("no accounts"))?;
        Ok(join(
            &member.slug,
            &member.api.create_smart_playlist(name, rules).await?,
        ))
    }

    async fn update_smart_playlist(
        &self,
        playlist_id: &str,
        update: SmartPlaylistUpdate,
    ) -> Result<SmartPlaylist> {
        let (member, inner) = self.owner(playlist_id)?;
        member.api.update_smart_playlist(inner, update).await
    }

    /// Adds a song to a playlist, finding the playlist's account's own copy of it when the song
    /// came from another account.
    async fn add_track_to_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        let (member, inner) = self.owner(playlist_id)?;
        let copy = self.copy_on(member, track_id).await?;
        member.api.add_track_to_playlist(inner, &copy).await
    }

    async fn add_tracks_to_playlist(&self, playlist_id: &str, track_ids: &[String]) -> Result<()> {
        let (member, inner) = self.owner(playlist_id)?;
        let mut copies = Vec::with_capacity(track_ids.len());
        let mut missing = Vec::new();
        for track_id in track_ids {
            match self.copy_on(member, track_id).await {
                Ok(copy) => copies.push(copy),
                Err(error) => missing.push(format!("{error:#}")),
            }
        }
        if !copies.is_empty() {
            member.api.add_tracks_to_playlist(inner, &copies).await?;
        }
        match missing.as_slice() {
            [] => Ok(()),
            [one] => bail!("{one}"),
            many => bail!("{} songs are not on {}", many.len(), member.name),
        }
    }

    async fn remove_track_from_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        let (member, inner) = self.owner(playlist_id)?;
        let (_, track) = self.owner(track_id)?;
        member.api.remove_track_from_playlist(inner, track).await
    }

    async fn reorder_playlist(
        &self,
        playlist_id: &str,
        seen: &[String],
        wanted: &[String],
    ) -> Result<()> {
        let (member, inner) = self.owner(playlist_id)?;
        let own = |ids: &[String]| -> Vec<String> {
            ids.iter()
                .map(|id| split(id).map_or(id.as_str(), |(_, inner)| inner).to_owned())
                .collect()
        };
        member
            .api
            .reorder_playlist(inner, &own(seen), &own(wanted))
            .await
    }

    async fn import_playlist(&self, _path: &Path) -> Result<ImportedPlaylist> {
        bail!("playlist files go into Offline, not All accounts")
    }

    async fn export_playlist(&self, playlist_id: &str, path: &Path) -> Result<()> {
        let (member, inner) = self.owner(playlist_id)?;
        member.api.export_playlist(inner, path).await
    }

    async fn saved_albums(&self) -> Result<Vec<Album>> {
        let answers = self
            .each(|member| Box::pin(member.api.saved_albums()))
            .await;
        Ok(merge::albums(Self::gather(answers)?))
    }

    async fn all_albums(&self) -> Result<Vec<Album>> {
        let answers = self
            .each(|member| match member.shape {
                Shape::Catalog(_) => Box::pin(member.api.all_albums()),
                Shape::Saved => Box::pin(member.api.saved_albums()),
            })
            .await;
        Ok(merge::albums(Self::gather(answers)?))
    }

    async fn saved_albums_paged(&self) -> Result<Pages<Album>> {
        Ok(self.paged(
            |member| Box::pin(async move { member.api.saved_albums_paged().await }),
            Seen::album,
        ))
    }

    async fn all_albums_paged(&self) -> Result<Pages<Album>> {
        Ok(self.paged(
            |member| {
                Box::pin(async move {
                    match member.shape {
                        Shape::Catalog(_) => member.api.all_albums_paged().await,
                        Shape::Saved => member.api.saved_albums_paged().await,
                    }
                })
            },
            Seen::album,
        ))
    }

    async fn set_album_saved(&self, album_id: &str, saved: bool) -> Result<()> {
        let (member, inner) = self.owner(album_id)?;
        member.api.set_album_saved(inner, saved).await
    }

    async fn saved_artists(&self) -> Result<Vec<SavedArtist>> {
        let answers = self
            .each(|member| Box::pin(member.api.saved_artists()))
            .await;
        Ok(merge::artists(Self::gather(answers)?))
    }

    async fn all_artists(&self) -> Result<Vec<SavedArtist>> {
        let answers = self
            .each(|member| match member.shape {
                Shape::Catalog(_) => Box::pin(member.api.all_artists()),
                Shape::Saved => Box::pin(member.api.saved_artists()),
            })
            .await;
        Ok(merge::artists(Self::gather(answers)?))
    }

    async fn saved_artists_paged(&self) -> Result<Pages<SavedArtist>> {
        Ok(self.paged(
            |member| Box::pin(async move { member.api.saved_artists_paged().await }),
            Seen::artist,
        ))
    }

    async fn all_artists_paged(&self) -> Result<Pages<SavedArtist>> {
        Ok(self.paged(
            |member| {
                Box::pin(async move {
                    match member.shape {
                        Shape::Catalog(_) => member.api.all_artists_paged().await,
                        Shape::Saved => member.api.saved_artists_paged().await,
                    }
                })
            },
            Seen::artist,
        ))
    }

    async fn set_artist_saved(&self, artist_id: &str, saved: bool) -> Result<()> {
        let (member, inner) = self.owner(artist_id)?;
        member.api.set_artist_saved(inner, saved).await
    }

    async fn album(&self, album_id: &str) -> Result<AlbumDetail> {
        let (member, inner) = self.owner(album_id)?;
        Ok(member.api.album(inner).await?.tag(&member.slug))
    }

    async fn song_album(&self, album_id: &str) -> Result<Option<Album>> {
        let (member, inner) = self.owner(album_id)?;
        Ok(member.api.song_album(inner).await?.tag(&member.slug))
    }

    async fn album_tracks(&self, album_id: &str) -> Result<Vec<Track>> {
        let (member, inner) = self.owner(album_id)?;
        Ok(member.api.album_tracks(inner).await?.tag(&member.slug))
    }

    async fn album_catalogue(
        &self,
        album_id: &str,
        artist_id: Option<&str>,
    ) -> Result<AlbumCatalogue> {
        let (member, inner) = self.owner(album_id)?;
        let artist = artist_id
            .and_then(split)
            .filter(|(slug, _)| *slug == member.slug)
            .map(|(_, inner)| inner);
        Ok(member
            .api
            .album_catalogue(inner, artist)
            .await?
            .tag(&member.slug))
    }

    async fn playlist(&self, playlist_id: &str) -> Result<PlaylistDetail> {
        let (member, inner) = self.owner(playlist_id)?;
        Ok(member.api.playlist(inner).await?.tag(&member.slug))
    }

    async fn playlist_with_preview(
        &self,
        playlist_id: &str,
        preview: mpsc::Sender<PlaylistPreview>,
    ) -> Result<PlaylistDetail> {
        let (member, inner) = self.owner(playlist_id)?;
        let preview = relay(preview, &member.slug);
        Ok(member
            .api
            .playlist_with_preview(inner, preview)
            .await?
            .tag(&member.slug))
    }

    async fn playlist_continuation(
        &self,
        continuation: &str,
    ) -> Result<(Vec<Track>, Option<String>)> {
        let (member, inner) = self.owner(continuation)?;
        let (tracks, next) = member.api.playlist_continuation(inner).await?;
        Ok((
            tracks.tag(&member.slug),
            next.map(|next| join(&member.slug, &next)),
        ))
    }

    async fn playlist_tracks(&self, playlist_id: &str) -> Result<Vec<Track>> {
        let (member, inner) = self.owner(playlist_id)?;
        Ok(member.api.playlist_tracks(inner).await?.tag(&member.slug))
    }

    async fn playlist_covers(&self, playlist_id: &str, wanted: usize) -> Result<Vec<String>> {
        let (member, inner) = self.owner(playlist_id)?;
        member.api.playlist_covers(inner, wanted).await
    }

    async fn playlist_memberships(
        &self,
        requests: &[(String, usize)],
    ) -> Vec<Result<PlaylistMembership>> {
        let reads = requests.iter().map(|(id, wanted)| async move {
            let (member, inner) = self.owner(id)?;
            let mut answers = member
                .api
                .playlist_memberships(&[(inner.to_owned(), *wanted)])
                .await;
            let membership = answers
                .pop()
                .ok_or_else(|| anyhow!("{} said nothing of {id}", member.slug))??;
            Ok(PlaylistMembership {
                tracks: membership
                    .tracks
                    .into_iter()
                    .map(|track| join(&member.slug, &track))
                    .collect(),
                ..membership
            })
        });
        join_all(reads).await
    }

    async fn track_radio(
        &self,
        track_id: &str,
        from: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>)> {
        let (member, inner) = self.owner(track_id)?;
        let from = from.and_then(split).map(|(_, inner)| inner);
        let (tracks, next) = member.api.track_radio(inner, from).await?;
        Ok((
            tracks.tag(&member.slug),
            next.map(|next| join(&member.slug, &next)),
        ))
    }

    async fn collection_radio(
        &self,
        seed: RadioSeed,
        id: &str,
        from: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>)> {
        let (member, inner) = self.owner(id)?;
        let from = from.and_then(split).map(|(_, inner)| inner);
        let (tracks, next) = member.api.collection_radio(seed, inner, from).await?;
        Ok((
            tracks.tag(&member.slug),
            next.map(|next| join(&member.slug, &next)),
        ))
    }

    async fn search(&self, query: &str) -> Result<Vec<Track>> {
        let answers = self.each(|member| Box::pin(member.api.search(query))).await;
        Ok(merge::tracks([merge::interleave(Self::gather(answers)?)]))
    }

    async fn rescan(&self) -> Result<()> {
        for member in &self.members {
            if let Err(error) = member.api.rescan().await {
                log::debug!("combined: {} cannot rescan: {error:#}", member.slug);
            }
        }
        Ok(())
    }

    async fn search_albums(&self, query: &str) -> Result<Vec<Album>> {
        let answers = self
            .each(|member| Box::pin(member.api.search_albums(query)))
            .await;
        Ok(merge::albums([merge::interleave(Self::gather(answers)?)]))
    }

    async fn search_playlists(&self, query: &str) -> Result<Vec<Playlist>> {
        let answers = self
            .each(|member| Box::pin(member.api.search_playlists(query)))
            .await;
        Ok(merge::interleave(Self::gather(answers)?))
    }

    async fn search_artists(&self, query: &str) -> Result<Vec<SavedArtist>> {
        let answers = self
            .each(|member| Box::pin(member.api.search_artists(query)))
            .await;
        Ok(merge::artists([merge::interleave(Self::gather(answers)?)]))
    }

    /// Every account's own combined search at once, each kind merged with the accounts taking
    /// turns.
    async fn search_all(&self, query: &str) -> Found {
        let found = join_all(
            self.members
                .iter()
                .map(|member| member.api.search_all(query)),
        )
        .await;
        let mut tracks = Vec::new();
        let mut albums = Vec::new();
        let mut playlists = Vec::new();
        let mut artists = Vec::new();
        for (member, found) in self.members.iter().zip(found) {
            tracks.push((member, found.tracks));
            albums.push((member, found.albums));
            playlists.push((member, found.playlists));
            artists.push((member, found.artists));
        }
        Found {
            tracks: Self::gather(tracks).map(|lists| merge::tracks([merge::interleave(lists)])),
            albums: Self::gather(albums).map(|lists| merge::albums([merge::interleave(lists)])),
            playlists: Self::gather(playlists).map(merge::interleave),
            artists: Self::gather(artists).map(|lists| merge::artists([merge::interleave(lists)])),
        }
    }

    async fn home(&self) -> Result<HomeFeed> {
        let feeds = join_all(
            self.members
                .iter()
                .map(|member| whole_feed(member.api.clone())),
        )
        .await;
        let feeds: Vec<Option<HomeFeed>> = self
            .members
            .iter()
            .zip(feeds)
            .map(|(member, feed)| feed.ok().map(|feed| feed.tag(&member.slug)))
            .collect();
        Ok(merge_feeds(&feeds))
    }

    /// Each account's home as it arrives, laid out in account order, so the page fills in
    /// as the slower accounts answer.
    async fn home_paged(&self) -> Result<Feed> {
        let (tx, rx) = mpsc::channel(4);
        let members = self.members.clone();
        tokio::spawn(async move {
            let mut feeds: Vec<Option<HomeFeed>> = vec![None; members.len()];
            let mut pending: FuturesUnordered<_> = members
                .iter()
                .enumerate()
                .map(|(index, member)| {
                    let api = member.api.clone();
                    async move { (index, whole_feed(api).await) }
                })
                .collect();
            while let Some((index, feed)) = pending.next().await {
                match feed {
                    Ok(feed) => feeds[index] = Some(feed.tag(&members[index].slug)),
                    Err(error) => {
                        log::warn!("combined: no home from {}: {error:#}", members[index].slug);
                        continue;
                    }
                }
                if tx.send(Ok(merge_feeds(&feeds))).await.is_err() {
                    return;
                }
            }
        });
        Ok(rx)
    }

    async fn genres(&self) -> Result<Vec<Genre>> {
        let answers = self.each(|member| Box::pin(member.api.genres())).await;
        Ok(Self::gather(answers)?.into_iter().flatten().collect())
    }

    async fn genre(&self, genre_id: &str) -> Result<GenreDetail> {
        let (member, inner) = self.owner(genre_id)?;
        Ok(member.api.genre(inner).await?.tag(&member.slug))
    }

    async fn genre_with_preview(
        &self,
        id: &str,
        title: Option<&str>,
        preview: mpsc::Sender<GenreDetail>,
    ) -> Result<GenreDetail> {
        let (member, inner) = self.owner(id)?;
        let preview = relay(preview, &member.slug);
        Ok(member
            .api
            .genre_with_preview(inner, title, preview)
            .await?
            .tag(&member.slug))
    }

    async fn genre_cover(&self, genre_id: &str) -> Result<Option<String>> {
        let (member, inner) = self.owner(genre_id)?;
        member.api.genre_cover(inner).await
    }

    async fn name_home_playlists(&self, sections: Vec<GenreSection>) -> Vec<GenreSection> {
        sections
    }
}
