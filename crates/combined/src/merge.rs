//! Keeps one row for a song, album or artist that more than one account holds. The account
//! listed first wins, which is the listener's own server ahead of a streaming service.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use logic::matcher::{primary_artist, searchable_title};
use music::{Album, Playlist, SavedArtist, Track};

/// Two copies of a song may differ this much in length and still be one recording.
const SAME_LENGTH: Duration = Duration::from_secs(30);

/// Letters and digits only, lower case, so spacing, punctuation and case do not tell copies
/// apart.
pub fn fold(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn track_key(track: &Track) -> Option<String> {
    let artist = fold(&primary_artist(&track.artists));
    let title = fold(&searchable_title(&track.name, &track.artists));
    (!artist.is_empty() && !title.is_empty()).then(|| format!("{artist}\u{0}{title}"))
}

fn album_key(album: &Album) -> Option<String> {
    let artist = fold(&primary_artist(&album.artists));
    let name = fold(&album.name);
    (!name.is_empty()).then(|| format!("{artist}\u{0}{name}\u{0}{:?}", album.release_type))
}

/// Remembers what was kept, so later rows, even ones that arrive a page at a time, are checked
/// against everything before them.
#[derive(Default)]
pub struct Seen {
    tracks: HashMap<String, Vec<Duration>>,
    albums: HashSet<String>,
    artists: HashSet<String>,
    ids: HashSet<String>,
}

impl Seen {
    /// Whether `track` is new, remembering it when it is. A song with no artist or title is
    /// told apart by its id alone.
    pub fn track(&mut self, track: &Track) -> bool {
        if let Some(id) = &track.id
            && !self.ids.insert(id.clone())
        {
            return false;
        }
        let Some(key) = track_key(track) else {
            return true;
        };
        let lengths = self.tracks.entry(key).or_default();
        let known = !track.duration.is_zero()
            && lengths
                .iter()
                .any(|length| length.abs_diff(track.duration) <= SAME_LENGTH);
        let unknown_length = track.duration.is_zero() && !lengths.is_empty();
        if known || unknown_length {
            return false;
        }
        lengths.push(track.duration);
        true
    }

    pub fn album(&mut self, album: &Album) -> bool {
        match album_key(album) {
            Some(key) => self.albums.insert(key),
            None => self.ids.insert(album.id.clone()),
        }
    }

    pub fn artist(&mut self, artist: &SavedArtist) -> bool {
        match fold(&artist.name) {
            key if key.is_empty() => self.ids.insert(artist.id.clone()),
            key => self.artists.insert(key),
        }
    }

    /// Playlists are the listener's own lists on each account and are never merged, only kept
    /// apart by id.
    pub fn playlist(&mut self, playlist: &Playlist) -> bool {
        self.ids.insert(playlist.id.clone())
    }
}

pub fn tracks(lists: impl IntoIterator<Item = Vec<Track>>) -> Vec<Track> {
    let mut seen = Seen::default();
    lists
        .into_iter()
        .flatten()
        .filter(|track| seen.track(track))
        .collect()
}

pub fn albums(lists: impl IntoIterator<Item = Vec<Album>>) -> Vec<Album> {
    let mut seen = Seen::default();
    lists
        .into_iter()
        .flatten()
        .filter(|album| seen.album(album))
        .collect()
}

pub fn artists(lists: impl IntoIterator<Item = Vec<SavedArtist>>) -> Vec<SavedArtist> {
    let mut seen = Seen::default();
    lists
        .into_iter()
        .flatten()
        .filter(|artist| seen.artist(artist))
        .collect()
}

pub fn playlists(lists: impl IntoIterator<Item = Vec<Playlist>>) -> Vec<Playlist> {
    let mut seen = Seen::default();
    lists
        .into_iter()
        .flatten()
        .filter(|playlist| seen.playlist(playlist))
        .collect()
}

/// Takes one row from each list in turn, so a search answers with every account's best
/// matches near the top rather than one account's whole list first.
pub fn interleave<T>(lists: Vec<Vec<T>>) -> Vec<T> {
    let mut iters: Vec<_> = lists.into_iter().map(Vec::into_iter).collect();
    let mut out = Vec::new();
    loop {
        let mut any = false;
        for iter in &mut iters {
            if let Some(item) = iter.next() {
                out.push(item);
                any = true;
            }
        }
        if !any {
            return out;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str, name: &str, artists: &str, seconds: u64) -> Track {
        Track {
            id: Some(id.into()),
            name: name.into(),
            artists: artists.into(),
            duration: Duration::from_secs(seconds),
            ..Track::default()
        }
    }

    #[test]
    fn the_first_accounts_copy_of_a_song_is_kept() {
        let server = vec![song("subsonic|1", "Beat It", "Michael Jackson", 258)];
        let youtube = vec![
            song(
                "youtube|a",
                "Beat It (Official Video)",
                "Michael Jackson",
                260,
            ),
            song("youtube|b", "Billie Jean", "Michael Jackson", 294),
        ];
        let merged = tracks([server, youtube]);
        let ids: Vec<_> = merged.iter().filter_map(|t| t.id.as_deref()).collect();
        assert_eq!(ids, ["subsonic|1", "youtube|b"]);
    }

    #[test]
    fn a_much_longer_version_is_kept_apart() {
        let merged = tracks([
            vec![song("s|1", "Frailty", "Jane Remover", 200)],
            vec![song("y|1", "Frailty", "Jane Remover", 420)],
        ]);
        assert_eq!(merged.len(), 2);
    }

    #[test]
    fn interleave_takes_turns() {
        assert_eq!(
            interleave(vec![vec![1, 2, 3], vec![10], vec![20, 21]]),
            [1, 10, 20, 2, 21, 3]
        );
    }
}
