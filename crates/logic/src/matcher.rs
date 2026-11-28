//! Whether one provider's track is the same recording as another's, and what to ask a provider's
//! search for in the first place. Multi-source playback leans on it to play a track picked on one
//! service from a copy another service holds.
//!
//! Both of its failure modes are silent. Too loose, and the wrong recording plays under the right
//! title: a cover, a remix, an hour-long loop. Too strict, and the source the listener ranked
//! first is never used. So a title is taken apart into the title proper, which must agree; the
//! version markers (remix, live, acoustic), which must agree in both directions; and the
//! packaging (the film, "Official Audio"), which only ever breaks a tie. Artist and duration are
//! then checked against that.

use std::collections::BTreeSet;
use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Duration;

use music::{MusicApi, Track};
use regex::Regex;
use unicode_normalization::UnicodeNormalization;

/// The recording being looked for, or a candidate for it, as much of it as is known.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Target {
    pub title: String,
    pub artist: String,
    /// Runtime in whole seconds, `None` when unknown.
    pub duration: Option<u32>,
    pub album: Option<String>,
    /// `Some(true)` only when the provider says the track is explicit. Providers that do not
    /// report the flag say `false`, so a `false` is never read as "clean".
    pub explicit: Option<bool>,
    pub isrc: Option<String>,
    /// A music video's runtime carries visual intros and outros the audio release lacks.
    pub video: bool,
}

impl Target {
    pub fn of(track: &Track) -> Self {
        let seconds = track.duration.as_secs() as u32;
        Self {
            title: track.name.clone(),
            artist: track.artists.clone(),
            duration: (seconds > 0).then_some(seconds),
            album: Some(track.album.clone()).filter(|album| !album.trim().is_empty()),
            explicit: track.explicit.then_some(true),
            isrc: track.isrc.as_deref().and_then(isrc_key),
            video: false,
        }
    }
}

// ── Asking ──────────────────────────────────────────────────────────────────────────────────

/// What to put to a provider's search box, best query first. The raw title is not one of them:
/// its packaging is words a catalogue has never stored. The second query drops the artist, for
/// catalogues that credit the composer instead of the singer, and a kana title gets a third in
/// the other script.
pub fn queries(target: &Target) -> Vec<String> {
    let title = searchable_title(&target.title, &target.artist);
    if title.trim().is_empty() {
        return Vec::new();
    }
    let artist = primary_artist(&target.artist);
    let mut out = match artist.is_empty() {
        true => vec![title.clone()],
        false => vec![format!("{title} {artist}"), title.clone()],
    };
    let latin = romaji_of(&title).trim().to_owned();
    let other = Some(latin)
        .filter(|latin| {
            !latin.is_empty()
                && *latin != title
                && latin
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == ' ')
        })
        .or_else(|| {
            script_mates(&target.title)
                .into_iter()
                .find(|mate| !mate.trim().is_empty() && *mate != title)
        });
    out.extend(other);
    dedup(out)
}

/// Where a library would file the track when its title search finds nothing: the album with the
/// artist, then the artist alone. A self-hosted library often holds a title in a spelling no
/// title query asks for.
pub fn fallback_queries(target: &Target) -> Vec<String> {
    let artist = Some(primary_artist(&target.artist)).filter(|artist| !artist.is_empty());
    let album = target
        .album
        .as_deref()
        .map(|album| searchable_title(album, ""))
        .filter(|album| !album.trim().is_empty());
    let mut out = Vec::new();
    if let Some(album) = album {
        out.push(match &artist {
            Some(artist) => format!("{album} {artist}"),
            None => album,
        });
    }
    out.extend(artist);
    dedup(out)
}

/// The title with the packaging taken off and the version markers kept.
pub fn searchable_title(title: &str, artist: &str) -> String {
    let parts = parse_title(title, artist);
    parts
        .words
        .into_iter()
        .chain(parts.versions)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The first credited artist, who a catalogue most likely files the track under.
pub fn primary_artist(artist: &str) -> String {
    let normalized = normalize(artist);
    let primary = ARTIST_SEPARATORS
        .split(&normalized)
        .next()
        .unwrap_or("")
        .trim()
        .to_owned();
    match YOUTUBE_TYPE_LABELS.contains(&primary.as_str()) {
        true => String::new(),
        false => primary,
    }
}

/// Whether both credits name at least one of the same artists.
pub fn shares_artist(wanted: &str, got: &str) -> bool {
    let want = artist_names(wanted);
    let have = artist_names(got);
    !want.is_empty()
        && !have.is_empty()
        && want.iter().any(|w| have.iter().any(|h| same_artist(w, h)))
}

/// Searches `api` for `target`, title queries first and then the album and artist, and answers
/// every copy it holds, most confident first. Stops at the first query that finds one.
pub async fn find(api: &dyn MusicApi, target: &Target) -> Vec<Track> {
    if target.title.trim().is_empty() || target.video {
        return Vec::new();
    }
    for query in queries(target).into_iter().chain(fallback_queries(target)) {
        let Ok(candidates) = api.search(&query).await else {
            continue;
        };
        let found = ranked(candidates, target);
        if !found.is_empty() {
            return found;
        }
    }
    Vec::new()
}

// ── Judging ─────────────────────────────────────────────────────────────────────────────────

/// The best of `candidates` that is genuinely `target`. Best, not first: a search answers the
/// single, the album cut and a sped-up edit in whatever order its engine likes.
pub fn best(candidates: Vec<Track>, target: &Target) -> Option<Track> {
    ranked(candidates, target).into_iter().next()
}

/// Every candidate that really is `target`, most confident first. When some candidates carry
/// the requested artist, the ones that do not are dropped, so a runtime-identical cover never
/// wins a tie.
pub fn ranked(candidates: Vec<Track>, target: &Target) -> Vec<Track> {
    let mut scored: Vec<(Track, i32, bool)> = candidates
        .into_iter()
        .filter_map(|candidate| {
            let listing = Target::of(&candidate);
            let points = score(&listing, target)?;
            let credited = artist_score(&target.artist, &listing.artist).is_some();
            Some((candidate, points, credited))
        })
        .collect();
    if scored.iter().any(|(_, _, credited)| *credited) {
        scored.retain(|(_, _, credited)| *credited);
    }
    scored.sort_by_key(|(_, points, _)| std::cmp::Reverse(*points));
    scored.into_iter().map(|(track, _, _)| track).collect()
}

/// How confident this is that `candidate` is the recording `target`, or `None` when it is not.
pub fn score(candidate: &Target, target: &Target) -> Option<i32> {
    // One recording code is one recording, whatever the two listings call it.
    if let (Some(want), Some(have)) = (&target.isrc, &candidate.isrc)
        && want == have
    {
        return Some(BASE + ISRC_EXACT);
    }
    let wanted = parse_title(&target.title, &target.artist);
    let got = parse_title(&candidate.title, &candidate.artist);
    if wanted.core.is_empty() || got.core.is_empty() {
        return None;
    }
    let title_match = wanted.core == got.core
        || romaji_of(&wanted.core) == romaji_of(&got.core)
        || is_translation_match(&wanted, &got)
        || shares_native_title(
            &target.title,
            &target.artist,
            &candidate.title,
            &candidate.artist,
        )
        || (len(&wanted.core) > 3
            && len(&got.core) > 3
            && (wanted.core.contains(&got.core) || got.core.contains(&wanted.core)));
    if !title_match {
        return None;
    }

    // Markers on the release rather than the row: a wanted take found on the album completes the
    // row, and the no-vocal takes count from the album in both directions.
    let album_marks = album_version_markers(candidate.album.as_deref());
    let mut effective = got.versions.clone();
    for mark in &album_marks {
        if NOVOCAL_TAKES.contains(&mark.as_str()) || wanted.versions.contains(mark) {
            effective.insert(mark.clone());
        }
    }
    if wanted.versions != effective {
        return None;
    }

    let credited = artist_score(&target.artist, &candidate.artist);
    let duration = duration_score(target.duration, candidate.duration, credited.is_some())?;
    // Credits that name different people can describe one recording from different ends, the
    // writer on one service and the singer on another. Only a runtime agreeing to the second
    // may vouch for that, and it still scores below any properly credited copy.
    let artist = match credited {
        Some(points) => points,
        None if !target.video && within_seconds(candidate, target, CREDIT_OVERRIDE_SEC) => {
            CREDITS_DISAGREE
        }
        None => return None,
    };
    let explicit = explicit_score(target.explicit, candidate.explicit)?;
    Some(
        BASE + artist
            + duration
            + album_score(target.album.as_deref(), candidate.album.as_deref())
            + explicit
            + context_score(&wanted, &got),
    )
}

/// Whether both state a runtime, and they agree to within `seconds`.
pub fn within_seconds(candidate: &Target, target: &Target, seconds: u32) -> bool {
    match (target.duration, candidate.duration) {
        (Some(want), Some(got)) => want.abs_diff(got) <= seconds,
        _ => false,
    }
}

/// Whether two runtimes are too far apart to be one recording.
pub fn severe_mismatch(expected: Duration, actual: Duration) -> bool {
    !expected.is_zero()
        && !actual.is_zero()
        && expected.as_secs().abs_diff(actual.as_secs()) > DURATION_LIMIT_SEC as u64
}

// ── Title ───────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TitleParts {
    /// The title proper, lowercased, one entry per word.
    words: Vec<String>,
    /// `words` with everything but letters and digits removed: what identity is compared on.
    core: String,
    /// Markers of a different take of the same song.
    versions: BTreeSet<String>,
    /// Words dropped with the packaging. A tie-break, never a veto.
    context: HashSet<String>,
    /// Whole bracketed asides, letters and digits only.
    asides: HashSet<String>,
}

fn parse_title(raw: &str, artist: &str) -> TitleParts {
    let mut versions = BTreeSet::new();
    let mut context = HashSet::new();
    let mut asides = HashSet::new();
    let mut text = strip_pt_featuring(&normalize(raw));

    for _ in 0..BRACKET_PASSES {
        if !BRACKETED.is_match(&text) {
            break;
        }
        text = BRACKETED
            .replace_all(&text, |captures: &regex::Captures| {
                let inner = &captures[1];
                asides.insert(alnum(inner));
                classify(inner, &mut versions, &mut context);
                " ".to_owned()
            })
            .into_owned();
    }
    // An unbalanced bracket, a title truncated mid-aside, takes the rest of the line with it.
    if let Some(open) = text.find(['(', '[']) {
        classify(&text[open..], &mut versions, &mut context);
        text.truncate(open);
    }

    // "Paniyon Sa - Satyamev Jayate", "Song | Official Video". The head is normally the title,
    // but "Artist - Title" inverts it, and a native-script head with a Latin tail is a
    // transliteration that catalogues file under the tail.
    for _ in 0..DASH_PASSES {
        let Some(dash) = DASH.find(&text) else {
            break;
        };
        let head = text[..dash.start()].to_owned();
        let tail = text[dash.end()..].to_owned();
        text = if is_artist_name(&head, artist)
            || (!has_filing_latin(&head)
                && has_filing_latin(&tail)
                && !is_artist_name(&tail, artist))
        {
            classify(&head, &mut versions, &mut context);
            tail
        } else {
            classify(&tail, &mut versions, &mut context);
            head
        };
    }

    // A feat. credit belongs to the artist wherever a catalogue prints it.
    text = FEATURING.replace_all(&text, " ").into_owned();

    let mut words: Vec<String> = split_words(&text)
        .into_iter()
        .filter(|word| !JOINING_WORDS.contains(&word.as_str()))
        .collect();
    // "Paniyon Sa Full Song", "Kizuna No Kiseki Instrumental": a trailing label printed without
    // brackets. Never stripped to nothing, so a track called "Song" keeps its name.
    while words.len() > 1 {
        let last = words.last().map(String::as_str).unwrap_or_default();
        if TRAILING_NOISE.contains(&last) {
            words.pop();
        } else if TRAILING_TAKES.contains(&last) {
            versions.insert(last.to_owned());
            words.pop();
        } else {
            break;
        }
    }

    // CJK titles have no spaces, so they keep their raw character run.
    let core = match text.chars().any(is_cjk) {
        true => text
            .chars()
            .filter(|c| {
                !c.is_whitespace() && !c.is_ascii_punctuation() && !"・～〜ー-".contains(*c)
            })
            .collect(),
        false => words.concat(),
    };
    TitleParts {
        words,
        core,
        versions,
        context,
        asides,
    }
}

/// Files a dropped segment under versions when it names a take, else under context.
fn classify(segment: &str, versions: &mut BTreeSet<String>, context: &mut HashSet<String>) {
    let words = split_words(segment);
    if words.is_empty() || NEUTRAL_SEGMENTS.contains(&words.concat().as_str()) {
        return;
    }
    let marks: Vec<&String> = words
        .iter()
        .filter(|word| VERSION_WORDS.contains(&word.as_str()))
        .collect();
    if !marks.is_empty() {
        versions.extend(marks.into_iter().cloned());
        return;
    }
    context.extend(words.into_iter().filter(|word| {
        (len(word) > 2 || word.chars().any(is_cjk)) && !NOISE_WORDS.contains(&word.as_str())
    }));
}

/// A guest credit printed in Portuguese, "(part. Clara Lima)", is a feat. credit. The dot tells
/// it from an English "Part of Me", and a numeral after it is still the title ("Part. 2").
fn strip_pt_featuring(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(found) = PT_PART.find(rest) {
        let after = &rest[found.end()..];
        let dotted = found.as_str().contains('.') && !found.as_str().contains("esp");
        if dotted && starts_with_number(after) {
            out.push_str(&rest[..found.end()]);
            rest = after;
            continue;
        }
        out.push_str(&rest[..found.start()]);
        out.push(' ');
        let end = after.find([')', ']']).map_or(after.len(), |at| at + 1);
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn starts_with_number(text: &str) -> bool {
    if text.starts_with(|c: char| c.is_ascii_digit()) {
        return true;
    }
    let word: String = text.chars().take_while(|c| c.is_alphanumeric()).collect();
    (!word.is_empty() && word.chars().all(|c| matches!(c, 'i' | 'v' | 'x')))
        || NUMBER_WORDS.contains(&word.as_str())
}

fn is_translation_match(wanted: &TitleParts, got: &TitleParts) -> bool {
    let native = |core: &str| core.chars().any(is_cjk) && !has_filing_latin(core);
    let crossed = (native(&wanted.core) && has_filing_latin(&got.core))
        || (native(&got.core) && has_filing_latin(&wanted.core));
    crossed && (wanted.asides.contains(&got.core) || got.asides.contains(&wanted.core))
}

/// Whether `text` is nothing but words of `artist`: the "Artist - Title" upload shape.
fn is_artist_name(text: &str, artist: &str) -> bool {
    if artist.trim().is_empty() {
        return false;
    }
    let words = split_words(text);
    if words.is_empty() {
        return false;
    }
    let credited: HashSet<String> = split_words(&normalize(artist)).into_iter().collect();
    words.iter().all(|word| credited.contains(word))
}

/// NFKC and lowercase, so full-width letters fold to ASCII and CJK brackets to parentheses.
fn normalize(text: &str) -> String {
    let folded: String = text.nfkc().collect::<String>().to_lowercase();
    folded
        .replace('&', " and ")
        .chars()
        .map(|c| match c {
            '「' | '『' | '【' | '〈' | '《' | '〔' | '［' | '｛' => '(',
            '」' | '』' | '】' | '〉' | '》' | '〕' | '］' | '｝' => ')',
            other => other,
        })
        .collect()
}

/// Latin that actually files the track, rather than a lone take marker or packaging word.
fn has_filing_latin(text: &str) -> bool {
    split_words(text).iter().any(|word| {
        word.chars()
            .any(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && !VERSION_WORDS.contains(&word.as_str())
            && !NOISE_WORDS.contains(&word.as_str())
            && !TRAILING_NOISE.contains(&word.as_str())
            && !JOINING_WORDS.contains(&word.as_str())
    })
}

/// A title's own core and, when a dash joins a native-script title to a romanised one, each
/// side's. Limited to that shape: "Paniyon Sa - Satyamev Jayate" is a song and its film.
fn core_alternatives(raw: &str, artist: &str) -> HashSet<String> {
    let own = parse_title(raw, artist).core;
    let text = normalize(raw);
    let Some(dash) = DASH.find(&text) else {
        return HashSet::from([own]);
    };
    let head = parse_title(&text[..dash.start()], artist).core;
    let tail = parse_title(&text[dash.end()..], artist).core;
    if head.is_empty() || tail.is_empty() || has_non_latin(&head) == has_non_latin(&tail) {
        return HashSet::from([own]);
    }
    HashSet::from([own, head, tail])
}

fn has_non_latin(text: &str) -> bool {
    text.chars()
        .any(|c| c.is_alphabetic() && c as u32 > LAST_LATIN_LETTER)
}

fn shares_native_title(
    wanted_title: &str,
    wanted_artist: &str,
    got_title: &str,
    got_artist: &str,
) -> bool {
    let wanted = core_alternatives(wanted_title, wanted_artist);
    let got = core_alternatives(got_title, got_artist);
    if wanted.len() < 2 && got.len() < 2 {
        return false;
    }
    wanted
        .iter()
        .any(|core| !core.is_empty() && got.contains(core))
}

/// Both spellings when a dash joins one word in two scripts ("コイコガレ - koikogare").
fn script_mates(raw: &str) -> Vec<String> {
    let text = normalize(raw);
    let Some(dash) = DASH.find(&text) else {
        return Vec::new();
    };
    let head = searchable_title(&text[..dash.start()], "");
    let tail = searchable_title(&text[dash.end()..], "");
    if head.trim().is_empty() || tail.trim().is_empty() || head == tail {
        return Vec::new();
    }
    match romaji_of(&head) == tail || romaji_of(&tail) == head {
        true => vec![head, tail],
        false => Vec::new(),
    }
}

/// Hepburn romanisation of kana. Kanji, Latin and digits pass through: kanji has no reading to
/// compute, and English loans (ドア, "doa") would not meet their English spelling anyway.
pub fn romaji_of(text: &str) -> String {
    let chars: Vec<char> = text.chars().map(to_hiragana).collect();
    let mut out = String::new();
    let mut geminate = false;
    let mut last_vowel: Option<char> = None;
    fn emit(out: &mut String, roma: &str, geminate: &mut bool, last: &mut Option<char>) {
        let mut roma = roma.to_owned();
        if std::mem::take(geminate) {
            roma = match () {
                _ if roma.starts_with("ch") => format!("t{roma}"),
                _ if roma.starts_with("sh") => format!("s{roma}"),
                _ if roma.starts_with("ts") => format!("t{roma}"),
                _ => format!("{}{roma}", &roma[..1]),
            };
        }
        out.push_str(&roma);
        *last = roma.chars().rev().find(|c| "aeiou".contains(*c));
    }
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            'っ' => {
                geminate = true;
                i += 1;
            }
            'ー' => {
                if let Some(vowel) = last_vowel {
                    out.push(vowel);
                }
                i += 1;
            }
            'ん' => {
                let next = chars
                    .get(i + 1)
                    .and_then(|next| kana_romaji(*next))
                    .and_then(|roma| roma.chars().next());
                let n = match next {
                    Some('b' | 'm' | 'p') => "m",
                    _ => "n",
                };
                emit(&mut out, n, &mut geminate, &mut last_vowel);
                i += 1;
            }
            _ => match kana_romaji(c) {
                None => {
                    out.push(c);
                    last_vowel = None;
                    geminate = false;
                    i += 1;
                }
                Some(base) => {
                    let small = chars.get(i + 1).and_then(|next| small_glide(*next));
                    match small {
                        Some(small) => {
                            let consonant = CONSONANT_OVERRIDES
                                .iter()
                                .find(|(syllable, _)| base.starts_with(syllable))
                                .map(|(_, consonant)| (*consonant).to_owned())
                                .unwrap_or_else(|| base[..base.len() - 1].to_owned());
                            let glide = match consonant.as_str() {
                                "sh" | "ch" | "j" => small.strip_prefix('y').unwrap_or(small),
                                _ => small,
                            };
                            emit(
                                &mut out,
                                &format!("{consonant}{glide}"),
                                &mut geminate,
                                &mut last_vowel,
                            );
                            i += 2;
                        }
                        None => {
                            emit(&mut out, base, &mut geminate, &mut last_vowel);
                            i += 1;
                        }
                    }
                }
            },
        }
    }
    out
}

fn to_hiragana(c: char) -> char {
    match c {
        'ァ'..='ヶ' => char::from_u32(c as u32 - 0x60).unwrap_or(c),
        _ => c,
    }
}

fn small_glide(c: char) -> Option<&'static str> {
    Some(match c {
        'ゃ' => "ya",
        'ゅ' => "yu",
        'ょ' => "yo",
        'ぁ' => "a",
        'ぃ' => "i",
        'ぅ' => "u",
        'ぇ' => "e",
        'ぉ' => "o",
        _ => return None,
    })
}

fn kana_romaji(c: char) -> Option<&'static str> {
    const ROWS: &[(&str, &[&str])] = &[
        ("あいうえお", &["a", "i", "u", "e", "o"]),
        ("かきくけこ", &["ka", "ki", "ku", "ke", "ko"]),
        ("がぎぐげご", &["ga", "gi", "gu", "ge", "go"]),
        ("さしすせそ", &["sa", "shi", "su", "se", "so"]),
        ("ざじずぜぞ", &["za", "ji", "zu", "ze", "zo"]),
        ("たちつてと", &["ta", "chi", "tsu", "te", "to"]),
        ("だぢづでど", &["da", "ji", "zu", "de", "do"]),
        ("なにぬねの", &["na", "ni", "nu", "ne", "no"]),
        ("はひふへほ", &["ha", "hi", "fu", "he", "ho"]),
        ("ばびぶべぼ", &["ba", "bi", "bu", "be", "bo"]),
        ("ぱぴぷぺぽ", &["pa", "pi", "pu", "pe", "po"]),
        ("まみむめも", &["ma", "mi", "mu", "me", "mo"]),
        ("やゆよ", &["ya", "yu", "yo"]),
        ("らりるれろ", &["ra", "ri", "ru", "re", "ro"]),
        ("わをんゔ", &["wa", "wo", "n", "vu"]),
        ("ぁぃぅぇぉ", &["a", "i", "u", "e", "o"]),
        ("ゃゅょゎゕゖ", &["ya", "yu", "yo", "wa", "ka", "ke"]),
    ];
    ROWS.iter()
        .find_map(|(kana, roma)| kana.chars().position(|k| k == c).map(|at| roma[at]))
}

const CONSONANT_OVERRIDES: &[(&str, &str)] = &[
    ("shi", "sh"),
    ("chi", "ch"),
    ("tsu", "ts"),
    ("fu", "f"),
    ("ji", "j"),
    ("zu", "z"),
];

// ── Artist ──────────────────────────────────────────────────────────────────────────────────

/// Points for the credits agreeing, `None` when they name different people. A side with no
/// credit scores zero: there is nothing to disagree with.
fn artist_score(wanted: &str, got: &str) -> Option<i32> {
    let want = artist_names(wanted);
    let have = artist_names(got);
    if want.is_empty() || have.is_empty() {
        return Some(0);
    }
    if !shares_artist(wanted, got) {
        return None;
    }
    Some(match want == have {
        true => ARTIST_EXACT,
        false => ARTIST_SHARED,
    })
}

/// Each credited artist as its own list of words, so "Queen" is not one of "Queensrÿche" and
/// "A. R. Rahman" is "AR Rahman".
fn artist_names(value: &str) -> HashSet<Vec<String>> {
    let normalized = normalize(value);
    ARTIST_SEPARATORS
        .split(&normalized)
        .map(|name| {
            split_words(name)
                .into_iter()
                .filter(|word| len(word) > 1)
                .collect::<Vec<_>>()
        })
        .filter(|name| !name.is_empty())
        .collect()
}

fn same_artist(a: &[String], b: &[String]) -> bool {
    run_of(a, b) || run_of(b, a)
}

/// Whether `outer` holds `inner` as a run of whole words.
fn run_of(outer: &[String], inner: &[String]) -> bool {
    !inner.is_empty()
        && inner.len() <= outer.len()
        && outer.windows(inner.len()).any(|window| window == inner)
}

// ── Duration, album, edition, context ───────────────────────────────────────────────────────

fn duration_score(wanted: Option<u32>, got: Option<u32>, allow_video_drift: bool) -> Option<i32> {
    let (Some(wanted), Some(got)) = (wanted, got) else {
        return Some(0);
    };
    let drift = wanted.abs_diff(got);
    match () {
        _ if drift > DURATION_LIMIT_SEC
            && allow_video_drift
            && drift <= VIDEO_DURATION_LIMIT_SEC =>
        {
            Some(0)
        }
        _ if drift > DURATION_LIMIT_SEC => None,
        _ if drift <= DURATION_TIGHT_SEC => Some(DURATION_TIGHT),
        _ => Some(DURATION_LOOSE),
    }
}

fn album_score(wanted: Option<&str>, got: Option<&str>) -> i32 {
    match (album_key(wanted), album_key(got)) {
        (Some(want), Some(have)) if want == have => ALBUM_EXACT,
        _ => 0,
    }
}

fn explicit_score(wanted: Option<bool>, got: Option<bool>) -> Option<i32> {
    match (wanted, got) {
        (Some(want), Some(have)) if want != have => None,
        (Some(_), Some(_)) => Some(EXPLICIT_EXACT),
        _ => Some(0),
    }
}

fn album_version_markers(album: Option<&str>) -> BTreeSet<String> {
    match album {
        Some(album) if !album.trim().is_empty() => parse_title(album, "").versions,
        _ => BTreeSet::new(),
    }
}

fn album_key(value: Option<&str>) -> Option<String> {
    let mut text = normalize(value?).trim().to_owned();
    if text.is_empty() {
        return None;
    }
    for _ in 0..BRACKET_PASSES {
        text = BRACKETED.replace_all(&text, " ").into_owned();
    }
    let key: String = split_words(&text)
        .into_iter()
        .filter(|word| !ALBUM_NOISE_WORDS.contains(&word.as_str()))
        .collect();
    (!key.is_empty()).then_some(key)
}

fn context_score(wanted: &TitleParts, got: &TitleParts) -> i32 {
    match wanted.context.iter().any(|word| got.context.contains(word)) {
        true => CONTEXT_SHARED,
        false => 0,
    }
}

fn isrc_key(isrc: &str) -> Option<String> {
    let key: String = isrc
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (key.len() == 12).then_some(key)
}

// ── Text helpers ────────────────────────────────────────────────────────────────────────────

fn split_words(text: &str) -> Vec<String> {
    WORD_SPLIT
        .split(text)
        .map(alnum)
        .filter(|word| !word.is_empty())
        .collect()
}

fn alnum(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).collect()
}

fn len(text: &str) -> usize {
    text.chars().count()
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x309F // Hiragana
        | 0x30A0..=0x30FF // Katakana
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xAC00..=0xD7AF // Hangul syllables
    )
}

fn dedup(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .collect()
}

// ── Weights and vocabulary ──────────────────────────────────────────────────────────────────

const BASE: i32 = 100;
const ISRC_EXACT: i32 = 200;
const ARTIST_EXACT: i32 = 25;
const ARTIST_SHARED: i32 = 10;
/// Carried by a match the runtime vouched for rather than the credit. Any genuinely credited
/// candidate beats it.
const CREDITS_DISAGREE: i32 = -30;
const CREDIT_OVERRIDE_SEC: u32 = 2;
const DURATION_TIGHT: i32 = 40;
const DURATION_LOOSE: i32 = 15;
const ALBUM_EXACT: i32 = 35;
const EXPLICIT_EXACT: i32 = 20;
const CONTEXT_SHARED: i32 = 20;
const DURATION_TIGHT_SEC: u32 = 3;
/// Past this, two tracks sharing a title are not sharing a recording.
pub const DURATION_LIMIT_SEC: u32 = 30;
const VIDEO_DURATION_LIMIT_SEC: u32 = 90;
const BRACKET_PASSES: usize = 3;
const DASH_PASSES: usize = 3;
/// Latin Extended-B ends here.
const LAST_LATIN_LETTER: u32 = 0x024F;

static BRACKETED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[(\[]([^()\[\]]*)[)\]]").unwrap());
static DASH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+[-–—|]+\s+").unwrap());
static FEATURING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(feat|ft|featuring|with)\b.*").unwrap());
static PT_PART: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bpart(?:\.\s+|\s+(?:esp\.?|especial)\b)").unwrap());
/// `~` and the wave dash join words in Japanese titles.
static WORD_SPLIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s.·~〜]+").unwrap());
/// Not the katakana middle dot: it sits inside a transliterated name.
static ARTIST_SEPARATORS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\s*(?:[,&/;·|、，×]|\band\b|\bx\b|\bvs\.?\b|\bfeat\.?\b|\bft\.?\b|\bfeaturing\b|\bwith\b)\s*",
    )
    .unwrap()
});

const NUMBER_WORDS: &[&str] = &[
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
    "twenty",
];

/// What makes a listing a different recording rather than a different listing of one.
const VERSION_WORDS: &[&str] = &[
    "remix",
    "remixes",
    "rmx",
    "refix",
    "flip",
    "bootleg",
    "mashup",
    "medley",
    "live",
    "concert",
    "unplugged",
    "acoustic",
    "instrumental",
    "karaoke",
    "vocals",
    "vocal",
    "acapella",
    "acappella",
    "backing",
    "stems",
    "stem",
    "cover",
    "demo",
    "reprise",
    "remake",
    "rework",
    "extended",
    "edit",
    "version",
    "mix",
    "dub",
    "vip",
    "session",
    "sessions",
    "sped",
    "slowed",
    "reverb",
    "nightcore",
    "lofi",
    "orchestral",
    "symphonic",
    "part",
    "pt",
    "chapter",
    "カバー",
    "カラオケ",
    "リミックス",
    "ライブ",
    "アコースティック",
    "インスト",
    "バージョン",
    "歌ってみた",
    "踊ってみた",
    "弾いてみた",
    "翻唱",
    "现场",
    "混音",
    "커버",
    "라이브",
    "리믹스",
];

/// The take markers that mean a take even printed bare at the end of a title.
const TRAILING_TAKES: &[&str] = &[
    "instrumental",
    "karaoke",
    "acapella",
    "acappella",
    "remix",
    "rmx",
    "nightcore",
];

/// Takes whose missing vocals are the point, read from the album in both directions.
const NOVOCAL_TAKES: &[&str] = &[
    "instrumental",
    "karaoke",
    "acapella",
    "acappella",
    "backing",
    "stems",
    "stem",
];

/// Asides that read like a version and describe the ordinary release.
const NEUTRAL_SEGMENTS: &[&str] = &[
    "albumversion",
    "originalversion",
    "originalmix",
    "singleversion",
    "radioversion",
    "radioedit",
    "stereoversion",
    "monoversion",
    "studioversion",
    "fullversion",
    "standardversion",
    "explicitversion",
    "deluxeversion",
    "originaltrack",
];

/// Where YouTube Music prints a type instead of an artist.
const YOUTUBE_TYPE_LABELS: &[&str] = &[
    "música", "musica", "vídeo", "video", "song", "album", "álbum", "artista", "artist",
];

const NOISE_WORDS: &[&str] = &[
    "official",
    "video",
    "audio",
    "lyrics",
    "lyric",
    "lyrical",
    "visualizer",
    "song",
    "songs",
    "full",
    "music",
    "the",
    "and",
    "from",
    "feat",
    "ft",
    "featuring",
    "with",
    "new",
    "latest",
    "free",
    "download",
    "remaster",
    "remastered",
    "explicit",
    "clean",
    "bonus",
    "track",
    "deluxe",
    "original",
    "album",
    "single",
    "hd",
    "hq",
    "4k",
    "mp3",
];

const ALBUM_NOISE_WORDS: &[&str] = &[
    "album",
    "deluxe",
    "edition",
    "expanded",
    "remaster",
    "remastered",
    "version",
    "explicit",
    "clean",
    "bonus",
    "anniversary",
];

const TRAILING_NOISE: &[&str] = &[
    "song",
    "songs",
    "video",
    "audio",
    "lyrics",
    "lyric",
    "lyrical",
    "official",
    "full",
    "hd",
    "hq",
    "4k",
    "mp3",
    "ost",
    "soundtrack",
];

/// So "Jack and Jill" and "Jack & Jill" are one title.
const JOINING_WORDS: &[&str] = &["and"];

#[cfg(test)]
mod tests {
    use super::*;

    fn song(title: &str, artist: &str) -> Target {
        Target {
            title: title.to_owned(),
            artist: artist.to_owned(),
            ..Target::default()
        }
    }

    fn timed(title: &str, artist: &str, seconds: u32) -> Target {
        Target {
            duration: Some(seconds),
            ..song(title, artist)
        }
    }

    fn matches(candidate: &Target, target: &Target) -> bool {
        score(candidate, target).is_some()
    }

    const TERA: &str = "Tera Mera Rishta -  New Version (From \"Awarapan 2\")";
    const TERA_BY: &str = "Mithoon, Saaj Bhatt, Sayeed Quadri & Mustafa Zahid";

    #[test]
    fn a_catalogue_is_asked_for_the_title_without_its_packaging() {
        assert_eq!(
            queries(&song(TERA, TERA_BY)),
            [
                "tera mera rishta version mithoon",
                "tera mera rishta version"
            ]
        );
    }

    #[test]
    fn the_catalogue_listing_of_the_same_take_matches_a_decorated_title() {
        let row = timed("Tera Mera Rishta - New Version", "Mithoon", 365);
        assert!(matches(&row, &song(TERA, TERA_BY)));
    }

    #[test]
    fn a_different_take_of_the_same_song_is_refused() {
        assert!(!matches(
            &song("Tera Mera Rishta", "Mithoon"),
            &song(TERA, TERA_BY)
        ));
        let target = song("Song Title", "An Artist");
        let live = song("Song Title (Live)", "An Artist");
        assert!(!matches(&live, &target));
        assert!(!matches(&target, &live));
        assert!(matches(&song("Song Title", "An Artist"), &target));
    }

    #[test]
    fn packaging_that_only_looks_like_a_take_is_ignored() {
        let target = song("Song Title (Album Version)", "An Artist");
        assert!(matches(&song("Song Title", "An Artist"), &target));
    }

    #[test]
    fn upload_conventions_are_understood() {
        assert_eq!(
            searchable_title("Mithoon - Tera Mera Rishta (Official Video)", "Mithoon"),
            "tera mera rishta"
        );
        assert_eq!(searchable_title("Paniyon Sa Full Song", ""), "paniyon sa");
        assert_eq!(searchable_title("Song", ""), "song");
    }

    #[test]
    fn only_the_first_credited_artist_goes_into_the_query() {
        assert_eq!(
            primary_artist("Mithoon, Saaj Bhatt & Sayeed Quadri"),
            "mithoon"
        );
        assert_eq!(primary_artist("Arijit Singh feat. Someone"), "arijit singh");
        assert_eq!(primary_artist("Música"), "");
    }

    #[test]
    fn portuguese_guest_credit_is_not_a_version_marker() {
        let wanted = song("O Mundo E Mal (part. Clara Lima)", "Artist");
        assert!(matches(&song("O Mundo E Mal", "Artist"), &wanted));
        assert!(queries(&wanted).iter().all(|query| !query.contains("part")));
        assert_eq!(searchable_title("Part of Me", ""), "part of me");
        assert!(searchable_title("Part. 2", "").contains("part"));
    }

    #[test]
    fn spelled_out_part_numbers_remain_different_recordings() {
        let one = song("Interlude Part. One", "Artist");
        assert!(!matches(&song("Interlude Part. Two", "Artist"), &one));
        assert!(searchable_title("Interlude Part. One", "").contains("one"));
    }

    #[test]
    fn whole_bracketed_translations_match_but_one_word_does_not() {
        let artist = "Artist";
        assert!(!matches(&song("You", artist), &song("君 (To You)", artist)));
        assert!(matches(
            &song("Let It Go", artist),
            &song("夜 (Let It Go) (Official Audio)", artist)
        ));
        assert!(matches(&song("Night", artist), &song("夜 (Night)", artist)));
        assert!(!matches(
            &song("Night", artist),
            &song("夜に駆ける (Racing Into The Night)", artist)
        ));
        assert!(!matches(
            &song("Different", artist),
            &song("Song (Different)", artist)
        ));
    }

    #[test]
    fn the_native_half_of_a_twice_written_title_is_the_same_track() {
        let youtube = Target {
            album: Some("Hades (The Nine Stages Of Change At The Deceased Remains)".into()),
            ..timed(
                "彼女が冷たく笑ったら（prologue to the nine stages of change at the deceased remains） - \
                 kanojo ga tsumetaku warattara (prologue to the nine stages of change at the deceased remains)",
                "My Dead Girlfriend",
                274,
            )
        };
        let library = timed(
            "彼女が冷たく笑ったら (Prologue To The Nine Stages Of Change At The Deceased Remains)",
            "My Dead Girlfriend",
            274,
        );
        assert!(matches(&library, &youtube));
        assert!(!matches(
            &timed("手を振って", "My Dead Girlfriend", 228),
            &youtube
        ));
        assert_eq!(
            fallback_queries(&youtube),
            ["hades my dead girlfriend", "my dead girlfriend"]
        );
    }

    #[test]
    fn a_song_and_its_film_are_not_two_spellings_of_one_title() {
        let row = timed("Paniyon Sa - Satyamev Jayate", "Atif Aslam", 250);
        assert!(!matches(&timed("Satyamev Jayate", "Atif Aslam", 250), &row));
    }

    #[test]
    fn kana_meets_its_romaji() {
        assert_eq!(romaji_of("コイコガレ"), "koikogare");
        assert_eq!(romaji_of("しゃしん"), "shashin");
        assert_eq!(romaji_of("がっこう"), "gakkou");
        assert!(matches(
            &song("Koi Kogare", "milet"),
            &song("コイコガレ", "milet")
        ));
    }

    #[test]
    fn runtimes_too_far_apart_are_different_recordings() {
        let target = timed("Song", "Artist", 200);
        assert!(!matches(&timed("Song", "Artist", 600), &target));
        assert!(matches(&timed("Song", "Artist", 210), &target));
    }

    #[test]
    fn a_cover_by_someone_else_is_refused_unless_the_runtime_vouches() {
        let target = timed("Jhak Maar Ke", "Pritam", 233);
        assert!(matches(
            &timed("Jhak Maar Ke", "Neeraj Shridhar", 233),
            &target
        ));
        assert!(!matches(
            &timed("Jhak Maar Ke", "Neeraj Shridhar", 241),
            &target
        ));
    }

    #[test]
    fn a_shared_recording_code_settles_it() {
        let target = Target {
            isrc: isrc_key("US-UM7-12-34567"),
            ..song("Something (2019 Mix)", "The Beatles")
        };
        let candidate = Target {
            isrc: isrc_key("USUM71234567"),
            ..song("Something", "Beatles")
        };
        assert!(matches(&candidate, &target));
    }
}
