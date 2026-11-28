//! What a search found, read as folders: a Soulseek peer shares albums as folders, so a result
//! the listener can act on is a folder of one peer, not a loose file.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;

/// One peer's answer to a search, as slskd hands it over.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Response {
    pub username: String,
    pub has_free_upload_slot: bool,
    pub queue_length: u32,
    /// Bytes a second, as the peer advertises it.
    pub upload_speed: u64,
    pub files: Vec<WireFile>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WireFile {
    pub filename: String,
    pub size: u64,
    pub extension: String,
    pub bit_rate: Option<u32>,
    pub bit_depth: Option<u32>,
    pub sample_rate: Option<u32>,
    /// Seconds.
    pub length: Option<u32>,
    pub is_locked: bool,
}

/// Who shares a folder and how soon they would send it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    pub username: String,
    pub free_slot: bool,
    pub queue: u32,
    /// Bytes a second.
    pub speed: u64,
}

/// One shared file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shared {
    /// The full path as the peer's share names it, which is what a download asks for.
    pub filename: String,
    pub size: u64,
    pub extension: String,
    pub bitrate: Option<u32>,
    pub bit_depth: Option<u32>,
    pub sample_rate: Option<u32>,
    pub length: Option<Duration>,
}

impl Shared {
    /// The file's own name, without the peer's folders.
    pub fn name(&self) -> &str {
        split(&self.filename).1
    }

    /// The name without its extension and a leading track number, which is how the title reads.
    pub fn title(&self) -> &str {
        let name = self.name();
        let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
        stem.trim_start_matches(|c: char| c.is_ascii_digit() || " .-_".contains(c))
            .trim()
    }

    pub fn is_audio(&self) -> bool {
        LOSSLESS.contains(&self.extension.as_str()) || LOSSY.contains(&self.extension.as_str())
    }

    fn is_artwork(&self) -> bool {
        matches!(self.extension.as_str(), "jpg" | "jpeg" | "png" | "webp")
    }

    fn lossless(&self) -> bool {
        LOSSLESS.contains(&self.extension.as_str())
            || (self.extension == "m4a" && self.bit_depth.is_some())
    }
}

/// How a folder's audio is encoded, taken from its best file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Lossless {
        bit_depth: Option<u32>,
        sample_rate: Option<u32>,
    },
    Lossy {
        bitrate: Option<u32>,
    },
}

/// One peer's folder, with the files a search found in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Folder {
    pub peer: Peer,
    /// The folder's full path in the peer's share.
    pub path: String,
    pub files: Vec<Shared>,
    pub format: Format,
    /// The most common extension among the audio files, such as `flac`.
    pub extension: String,
}

impl Folder {
    /// The folder's own name, which is usually "Artist - Album".
    pub fn name(&self) -> &str {
        split(&self.path).1
    }

    pub fn audio(&self) -> impl Iterator<Item = &Shared> {
        self.files.iter().filter(|file| file.is_audio())
    }

    pub fn size(&self) -> u64 {
        self.files.iter().map(|file| file.size).sum()
    }

    pub fn duration(&self) -> Duration {
        self.audio().filter_map(|file| file.length).sum()
    }

    /// The files a download of the whole folder asks for: its audio and its cover art.
    pub fn wanted(&self) -> Vec<(String, u64)> {
        self.files
            .iter()
            .filter(|file| file.is_audio() || file.is_artwork())
            .map(|file| (file.filename.clone(), file.size))
            .collect()
    }

    /// How good a pick the folder is on its own: the encoding first, then how soon the peer
    /// would send it. Whether it is the album that was asked for is the caller's to weigh.
    pub fn score(&self) -> i64 {
        let format = match self.format {
            Format::Lossless { bit_depth, .. } => {
                1_000 + i64::from(bit_depth.unwrap_or(16) > 16) * 50
            }
            Format::Lossy { bitrate } => i64::from(bitrate.unwrap_or(128).min(320)),
        };
        let slot = match self.peer.free_slot {
            true => 400,
            false => -(i64::from(self.peer.queue.min(200)) * 3),
        };
        // A peer below about 100 kB/s takes minutes per track.
        let speed = (self.peer.speed as f64 / 1_000.0).max(1.0).log2() as i64 * 15;
        format + slot + speed
    }
}

/// Groups what a search found into folders, best first by [`Folder::score`]. Locked files, which
/// a peer only sends to friends, are left out, and so is a folder with no audio in it.
pub fn folders(responses: &[Response]) -> Vec<Folder> {
    let mut grouped: BTreeMap<(String, String), (Peer, Vec<Shared>)> = BTreeMap::new();
    for response in responses {
        let peer = Peer {
            username: response.username.clone(),
            free_slot: response.has_free_upload_slot,
            queue: response.queue_length,
            speed: response.upload_speed,
        };
        for file in response.files.iter().filter(|file| !file.is_locked) {
            let (path, name) = split(&file.filename);
            let extension = match file.extension.trim() {
                "" => name.rsplit_once('.').map_or("", |(_, ext)| ext),
                given => given,
            }
            .to_ascii_lowercase();
            let shared = Shared {
                filename: file.filename.clone(),
                size: file.size,
                extension,
                bitrate: file.bit_rate,
                bit_depth: file.bit_depth,
                sample_rate: file.sample_rate,
                length: file
                    .length
                    .map(|seconds| Duration::from_secs(u64::from(seconds))),
            };
            grouped
                .entry((response.username.clone(), path.to_owned()))
                .or_insert_with(|| (peer.clone(), Vec::new()))
                .1
                .push(shared);
        }
    }
    let mut folders: Vec<Folder> = grouped
        .into_iter()
        .filter_map(|((_, path), (peer, mut files))| {
            files.sort_by(|a, b| a.filename.cmp(&b.filename));
            let format = format_of(&files)?;
            let extension = common_extension(&files);
            Some(Folder {
                peer,
                path,
                files,
                format,
                extension,
            })
        })
        .collect();
    folders.sort_by_key(|folder| std::cmp::Reverse(folder.score()));
    folders
}

fn format_of(files: &[Shared]) -> Option<Format> {
    let audio: Vec<&Shared> = files.iter().filter(|file| file.is_audio()).collect();
    if audio.is_empty() {
        return None;
    }
    // A folder is called lossless only when all of its audio is.
    if audio.iter().all(|file| file.lossless()) {
        let best = audio
            .iter()
            .max_by_key(|file| (file.bit_depth, file.sample_rate))?;
        return Some(Format::Lossless {
            bit_depth: best.bit_depth,
            sample_rate: best.sample_rate,
        });
    }
    let bitrate = audio.iter().filter_map(|file| file.bitrate).min();
    Some(Format::Lossy { bitrate })
}

fn common_extension(files: &[Shared]) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for file in files.iter().filter(|file| file.is_audio()) {
        *counts.entry(file.extension.as_str()).or_default() += 1;
    }
    counts
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(extension, _)| extension.to_owned())
        .unwrap_or_default()
}

/// Splits a share path into its folder and its last part. Peers on Windows use `\`, others `/`.
pub(crate) fn split(path: &str) -> (&str, &str) {
    match path.rfind(['\\', '/']) {
        Some(at) => (&path[..at], &path[at + 1..]),
        None => ("", path),
    }
}

const LOSSLESS: &[&str] = &["flac", "alac", "wav", "aiff", "aif", "ape", "wv", "dsf"];
const LOSSY: &[&str] = &["mp3", "ogg", "opus", "m4a", "aac", "wma"];

#[cfg(test)]
mod tests {
    use super::*;

    fn file(filename: &str, size: u64) -> WireFile {
        WireFile {
            filename: filename.to_owned(),
            size,
            length: Some(200),
            ..WireFile::default()
        }
    }

    fn peer(name: &str, free: bool, queue: u32, files: Vec<WireFile>) -> Response {
        Response {
            username: name.to_owned(),
            has_free_upload_slot: free,
            queue_length: queue,
            upload_speed: 2_000_000,
            files,
        }
    }

    #[test]
    fn files_group_into_one_folder_per_peer_and_path() {
        let responses = [
            peer(
                "a",
                true,
                0,
                vec![
                    file("Music\\Jane Remover - Frailty\\01 goldfish.flac", 30),
                    file("Music\\Jane Remover - Frailty\\02 Frailty.flac", 40),
                    file("Music\\Jane Remover - Frailty\\cover.jpg", 1),
                    file("Music\\Other\\notes.txt", 1),
                ],
            ),
            peer("b", true, 0, vec![file("share/Frailty/01 goldfish.mp3", 9)]),
        ];
        let found = folders(&responses);
        assert_eq!(found.len(), 2);
        let flac = &found[0];
        assert_eq!(flac.name(), "Jane Remover - Frailty");
        assert_eq!(flac.audio().count(), 2);
        assert_eq!(flac.extension, "flac");
        assert!(matches!(flac.format, Format::Lossless { .. }));
        assert_eq!(flac.wanted().len(), 3);
        assert_eq!(flac.files[0].title(), "goldfish");
        assert_eq!(found[1].name(), "Frailty");
    }

    #[test]
    fn lossless_from_a_free_peer_ranks_first() {
        let lossy_free = peer(
            "mp3",
            true,
            0,
            vec![WireFile {
                bit_rate: Some(320),
                ..file("a\\x.mp3", 1)
            }],
        );
        let flac_queued = peer("queued", false, 40, vec![file("b\\x.flac", 1)]);
        let flac_free = peer("free", true, 0, vec![file("c\\x.flac", 1)]);
        let found = folders(&[lossy_free, flac_queued, flac_free]);
        let order: Vec<&str> = found
            .iter()
            .map(|folder| folder.peer.username.as_str())
            .collect();
        assert_eq!(order, ["free", "queued", "mp3"]);
    }

    #[test]
    fn locked_files_and_folders_without_audio_are_left_out() {
        let responses = [peer(
            "a",
            true,
            0,
            vec![
                WireFile {
                    is_locked: true,
                    ..file("a\\x.flac", 1)
                },
                file("b\\scan.png", 1),
            ],
        )];
        assert!(folders(&responses).is_empty());
    }
}
