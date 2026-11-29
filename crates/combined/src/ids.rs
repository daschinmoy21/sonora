//! Puts an account in front of every id a model carries, so whatever the merged library hands
//! out finds its way back to the account it came from.

use std::sync::Arc;

use music::combined::join;
use music::{
    Album, AlbumCatalogue, AlbumDetail, Artist, ArtistCatalogue, ArtistRef, Contributor, Credit,
    Genre, GenreDetail, GenreItem, GenreSection, HomeFeed, ImportedPlaylist, Playlist,
    PlaylistDetail, PlaylistPreview, SavedArtist, Track, UserDetail, UserProfile,
};

/// A model whose ids are put in terms of the account `slug`.
pub trait Tag: Sized {
    fn tag(self, slug: &str) -> Self;
}

fn id(slug: &str, id: &mut String) {
    if !id.is_empty() {
        *id = join(slug, id);
    }
}

fn maybe(slug: &str, value: &mut Option<String>) {
    if let Some(value) = value {
        id(slug, value);
    }
}

impl<T: Tag> Tag for Vec<T> {
    fn tag(self, slug: &str) -> Self {
        self.into_iter().map(|item| item.tag(slug)).collect()
    }
}

impl<T: Tag> Tag for Option<T> {
    fn tag(self, slug: &str) -> Self {
        self.map(|item| item.tag(slug))
    }
}

impl Tag for ArtistRef {
    fn tag(mut self, slug: &str) -> Self {
        maybe(slug, &mut self.id);
        self
    }
}

impl Tag for Credit {
    fn tag(mut self, slug: &str) -> Self {
        maybe(slug, &mut self.id);
        self
    }
}

impl Tag for Contributor {
    fn tag(mut self, slug: &str) -> Self {
        id(slug, &mut self.id);
        self
    }
}

impl Tag for Track {
    fn tag(mut self, slug: &str) -> Self {
        maybe(slug, &mut self.id);
        maybe(slug, &mut self.album_id);
        self.artist_refs = self.artist_refs.tag(slug);
        self.credits = self.credits.tag(slug);
        self.added_by = self
            .added_by
            .map(|by| Arc::new(Contributor::clone(&by).tag(slug)));
        self
    }
}

impl Tag for Album {
    fn tag(mut self, slug: &str) -> Self {
        id(slug, &mut self.id);
        self.artist_refs = self.artist_refs.tag(slug);
        self
    }
}

impl Tag for Playlist {
    fn tag(mut self, slug: &str) -> Self {
        id(slug, &mut self.id);
        id(slug, &mut self.owner_id);
        self
    }
}

impl Tag for SavedArtist {
    fn tag(mut self, slug: &str) -> Self {
        id(slug, &mut self.id);
        self
    }
}

impl Tag for Genre {
    fn tag(mut self, slug: &str) -> Self {
        id(slug, &mut self.id);
        self
    }
}

impl Tag for GenreItem {
    fn tag(self, slug: &str) -> Self {
        match self {
            Self::Playlist(playlist) => Self::Playlist(playlist.tag(slug)),
            Self::Album(album) => Self::Album(album.tag(slug)),
            Self::Genre(genre) => Self::Genre(genre.tag(slug)),
            Self::Track(track) => Self::Track(track.tag(slug)),
            Self::Artist(artist) => Self::Artist(artist.tag(slug)),
        }
    }
}

impl Tag for GenreSection {
    fn tag(mut self, slug: &str) -> Self {
        self.items = self.items.tag(slug);
        self
    }
}

impl Tag for HomeFeed {
    fn tag(mut self, slug: &str) -> Self {
        self.listen_again = self.listen_again.tag(slug);
        self.quick_picks = self.quick_picks.tag(slug);
        self.sections = self.sections.tag(slug);
        self
    }
}

impl Tag for GenreDetail {
    fn tag(mut self, slug: &str) -> Self {
        self.sections = self.sections.tag(slug);
        self
    }
}

impl Tag for AlbumDetail {
    fn tag(mut self, slug: &str) -> Self {
        self.album = self.album.tag(slug);
        self.tracks = self.tracks.tag(slug);
        self
    }
}

impl Tag for AlbumCatalogue {
    fn tag(mut self, slug: &str) -> Self {
        self.also_like = self.also_like.tag(slug);
        self.similar = self.similar.tag(slug);
        self
    }
}

impl Tag for PlaylistDetail {
    fn tag(mut self, slug: &str) -> Self {
        self.playlist = self.playlist.tag(slug);
        self.tracks = self.tracks.tag(slug);
        maybe(slug, &mut self.continuation);
        self
    }
}

impl Tag for PlaylistPreview {
    fn tag(mut self, slug: &str) -> Self {
        self.playlist = self.playlist.tag(slug);
        self.tracks = self.tracks.tag(slug);
        self
    }
}

impl Tag for Artist {
    fn tag(mut self, slug: &str) -> Self {
        self.top_tracks = self.top_tracks.tag(slug);
        self.albums = self.albums.tag(slug);
        self
    }
}

impl Tag for ArtistCatalogue {
    fn tag(mut self, slug: &str) -> Self {
        self.albums = self.albums.tag(slug);
        self.top_tracks = self.top_tracks.tag(slug);
        self.appears_on = self.appears_on.tag(slug);
        self
    }
}

impl Tag for UserDetail {
    fn tag(mut self, slug: &str) -> Self {
        id(slug, &mut self.id);
        self.playlists = self.playlists.tag(slug);
        self
    }
}

impl Tag for UserProfile {
    fn tag(mut self, slug: &str) -> Self {
        id(slug, &mut self.id);
        self
    }
}

impl Tag for ImportedPlaylist {
    fn tag(mut self, slug: &str) -> Self {
        self.playlist = self.playlist.tag(slug);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_id_of_a_track_is_tagged() {
        let track = Track {
            id: Some("t1".into()),
            album_id: Some("a1".into()),
            artist_refs: vec![ArtistRef {
                name: "x".into(),
                id: Some("r1".into()),
                channel: false,
            }],
            ..Track::default()
        }
        .tag("youtube");
        assert_eq!(track.id.as_deref(), Some("youtube|t1"));
        assert_eq!(track.album_id.as_deref(), Some("youtube|a1"));
        assert_eq!(track.artist_refs[0].id.as_deref(), Some("youtube|r1"));
    }

    #[test]
    fn an_empty_id_stays_empty() {
        let playlist = Playlist::default().tag("subsonic");
        assert!(playlist.id.is_empty());
        assert!(playlist.owner_id.is_empty());
    }
}
