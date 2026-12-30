//! Genius: words when nobody else has them, and annotations for every song.
//!
//! Spotifast asks Genius for words only when Spotify, LRCLIB and NetEase
//! have nothing. Genius has no timing, so its lyrics are plain. Its public
//! API does not return lyrics text, so the song is found with the site's own
//! search (no account or key needed) and the words are read from the song
//! page's `data-lyrics-container` blocks.
//!
//! Annotations, the explanations Genius readers write for a line, come from
//! the song's referents and are shown on hover, whoever provided the words.
//!
//! A failure here is never shown: Genius is a bonus, and an error from it
//! must not replace another source's answer.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::{Line, Lyrics, Query, clean_artist, clean_title, loose_match};

pub(super) const SITE: &str = "https://genius.com";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(15);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(5);
/// A song page is a few hundred kilobytes.
const PAGE_TIMEOUT: Duration = Duration::from_secs(10);
/// Hits to read before giving up on a match.
const HITS: &str = "10";
/// Words that mark a second account of an artist, such as "fakemink
/// archive". Genius files the songs under the plain name, and its search
/// finds nothing while the query holds the extra word.
const ACCOUNT_WORDS: &[&str] = &[
    "archive",
    "archives",
    "leaks",
    "official",
    "unreleased",
    "vault",
];
/// Referents per page, Genius's maximum, and how many pages to read. A
/// heavily annotated song has around a hundred.
const REFERENTS_PER_PAGE: &str = "50";
const MAX_REFERENT_PAGES: u32 = 4;

/// An annotation and the words it explains.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Note {
    pub fragment: String,
    pub text: String,
}

/// Lyrics from Genius for `query`, cached beside LRCLIB's answers. `None`
/// when Genius has nothing, cannot be reached, or changed its pages.
pub(super) async fn fetch(
    http: &reqwest::Client,
    site: &str,
    cache_dir: &Path,
    query: &Query,
) -> Option<Lyrics> {
    let cache_path = cache_dir.join(format!("genius-{}.json", cache_key(query)));
    if let Some(cached) = super::cached(&cache_path) {
        return cached;
    }
    let result = tokio::time::timeout(LOOKUP_TIMEOUT, async {
        let Some(song) = song(http, site, cache_dir, query).await? else {
            return Ok(None);
        };
        words(http, site, &song).await
    })
    .await
    .context("Genius did not respond in time")
    .and_then(|result| result);
    match result {
        Ok(found) => {
            super::store(&cache_path, &found);
            found
        }
        Err(error) => {
            log::debug!("genius lyrics unavailable: {error:#}");
            super::previously_found(&cache_path)
        }
    }
}

/// Genius's annotations for `query`, cached. Empty when Genius has none or
/// cannot be reached.
pub(super) async fn notes(
    http: &reqwest::Client,
    site: &str,
    cache_dir: &Path,
    query: &Query,
) -> Vec<Note> {
    let cache_path = cache_dir.join(format!("genius-notes-{}.json", cache_key(query)));
    if let Some(cached) = read::<Vec<Note>>(&cache_path, super::CACHE_LIFETIME) {
        return cached;
    }
    let result = tokio::time::timeout(LOOKUP_TIMEOUT, async {
        match song(http, site, cache_dir, query).await? {
            Some(song) if song.id > 0 && !song.instrumental => referents(http, site, song.id).await,
            _ => Ok(Vec::new()),
        }
    })
    .await
    .context("Genius did not respond in time")
    .and_then(|result| result);
    match result {
        Ok(found) => {
            write(&cache_path, &found);
            found
        }
        Err(error) => {
            log::debug!("genius annotations unavailable: {error:#}");
            Vec::new()
        }
    }
}

/// The artist's name without the words in `ACCOUNT_WORDS` at its end.
/// `None` when there are none, or nothing else would be left.
fn plain_artist(artist: &str) -> Option<String> {
    let mut words: Vec<&str> = artist.split_whitespace().collect();
    let all = words.len();
    while words.len() > 1
        && words.last().is_some_and(|last| {
            ACCOUNT_WORDS
                .iter()
                .any(|word| last.eq_ignore_ascii_case(word))
        })
    {
        words.pop();
    }
    (words.len() < all).then(|| words.join(" "))
}

/// Like the other sources' key, but an artist with a plain name gets a new
/// one, so a miss remembered before that name was tried does not hide it.
fn cache_key(query: &Query) -> String {
    let key = super::cache_key(query);
    match plain_artist(&clean_artist(&query.artist)) {
        Some(_) => format!("{key}-plain"),
        None => key,
    }
}

/// The Genius song for `query`, cached so the words and the notes share one
/// search. A miss is remembered for a week, a failure not at all.
async fn song(
    http: &reqwest::Client,
    site: &str,
    cache_dir: &Path,
    query: &Query,
) -> Result<Option<Song>> {
    let cache_path = cache_dir.join(format!("genius-song-{}.json", cache_key(query)));
    if let Some(cached) = read::<Option<Song>>(&cache_path, super::CACHE_LIFETIME)
        && (cached.is_some() || !super::older_than(&cache_path, super::NONE_LIFETIME))
    {
        return Ok(cached);
    }
    let found = search(http, site, query).await?;
    write(&cache_path, &found);
    Ok(found)
}

async fn search(http: &reqwest::Client, site: &str, query: &Query) -> Result<Option<Song>> {
    let title = clean_title(&query.title);
    let artist = clean_artist(&query.artist);
    if title.is_empty() || artist.is_empty() {
        return Ok(None);
    }
    if let Some(song) = find(http, site, &title, &artist).await? {
        return Ok(Some(song));
    }
    match plain_artist(&artist) {
        Some(plain) => find(http, site, &title, &plain).await,
        None => Ok(None),
    }
}

/// One search for `title` by `artist`, and the hit that fits both.
async fn find(
    http: &reqwest::Client,
    site: &str,
    title: &str,
    artist: &str,
) -> Result<Option<Song>> {
    let answer: Option<SearchAnswer> = get_json(
        http,
        &format!("{site}/api/search/song"),
        &[
            ("q", format!("{artist} {title}").as_str()),
            ("per_page", HITS),
        ],
        "search",
    )
    .await?;
    Ok(answer.and_then(|answer| pick(answer, title, artist)))
}

async fn words(http: &reqwest::Client, site: &str, song: &Song) -> Result<Option<Lyrics>> {
    if song.instrumental {
        return Ok(Some(Lyrics {
            instrumental: true,
            ..Lyrics::default()
        }));
    }
    // Only ever follow a link to a Genius page.
    if !song.url.starts_with(&format!("{site}/")) {
        return Ok(None);
    }
    let response = http
        .get(&song.url)
        .header("Accept", "text/html")
        .timeout(PAGE_TIMEOUT)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("cannot reach Genius")?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        bail!("Genius song page answered {}", response.status());
    }
    let page = response.text().await.context("cannot read Genius page")?;
    Ok(from_page(&page))
}

async fn referents(http: &reqwest::Client, site: &str, song_id: u64) -> Result<Vec<Note>> {
    let id = song_id.to_string();
    let mut notes = Vec::new();
    for page in 1..=MAX_REFERENT_PAGES {
        let number = page.to_string();
        let answer: Option<ReferentsAnswer> = get_json(
            http,
            &format!("{site}/api/referents"),
            &[
                ("song_id", id.as_str()),
                ("text_format", "plain"),
                ("per_page", REFERENTS_PER_PAGE),
                ("page", number.as_str()),
            ],
            "annotations",
        )
        .await?;
        let Some(answer) = answer else {
            break;
        };
        let referents = answer.response.referents;
        let full = referents.len().to_string() == REFERENTS_PER_PAGE;
        notes.extend(referents.into_iter().filter_map(Referent::note));
        if !full {
            break;
        }
    }
    Ok(notes)
}

/// One JSON request to Genius. A 404 is "nothing here", not a fault.
async fn get_json<T: DeserializeOwned>(
    http: &reqwest::Client,
    url: &str,
    params: &[(&str, &str)],
    what: &str,
) -> Result<Option<T>> {
    let response = http
        .get(url)
        .query(params)
        .header("Accept", "application/json")
        .timeout(SEARCH_TIMEOUT)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("cannot reach Genius")?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        bail!("Genius {what} answered {}", response.status());
    }
    Ok(Some(response.json().await.with_context(|| {
        format!("unexpected answer from Genius {what}")
    })?))
}

fn read<T: DeserializeOwned>(path: &PathBuf, lifetime: Duration) -> Option<T> {
    if super::older_than(path, lifetime) {
        return None;
    }
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn write<T: Serialize>(path: &Path, value: &T) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string(value) {
        let _ = std::fs::write(path, text);
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ReferentsAnswer {
    response: ReferentsResponse,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ReferentsResponse {
    referents: Vec<Referent>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Referent {
    fragment: String,
    annotations: Vec<Annotation>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Annotation {
    body: Body,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Body {
    plain: String,
}

impl Referent {
    /// The first annotation with words, which is Genius's accepted one.
    fn note(self) -> Option<Note> {
        let text = self
            .annotations
            .into_iter()
            .map(|annotation| annotation.body.plain.trim().to_string())
            .find(|text| !text.is_empty())?;
        let fragment = self.fragment.trim().to_string();
        (!fragment.is_empty()).then_some(Note { fragment, text })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SearchAnswer {
    response: SearchResponse,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SearchResponse {
    sections: Vec<Section>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Section {
    hits: Vec<Hit>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Hit {
    result: Song,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Song {
    id: u64,
    title: String,
    artist_names: String,
    primary_artist: Artist,
    url: String,
    instrumental: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Artist {
    name: String,
}

/// The first hit whose title and artist both fit. Genius lists
/// translations and covers under other artists, so the artist must match.
fn pick(answer: SearchAnswer, title: &str, artist: &str) -> Option<Song> {
    answer
        .response
        .sections
        .into_iter()
        .flat_map(|section| section.hits)
        .map(|hit| hit.result)
        .find(|song| {
            loose_match(&clean_title(&song.title), title)
                && (loose_match(&song.primary_artist.name, artist)
                    || loose_match(&song.artist_names, artist))
        })
}

// ---- page -----------------------------------------------------------------

/// Elements that never have a closing tag.
const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr",
];

/// The words on a Genius song page. Section headings such as `[Chorus]`
/// become the blank line between verses; a page whose only heading says
/// the song is instrumental is instrumental.
pub(super) fn from_page(page: &str) -> Option<Lyrics> {
    let marker = "data-lyrics-container=\"true\"";
    let mut text = String::new();
    let mut from = 0;
    while let Some(found) = page[from..].find(marker) {
        let at = from + found;
        let Some(tag_start) = page[..at].rfind('<') else {
            break;
        };
        let (container, end) = read_container(page, tag_start);
        if !text.is_empty() && !container.is_empty() {
            text.push('\n');
        }
        text.push_str(&container);
        from = end.max(at + marker.len());
    }

    let mut lines: Vec<Line> = Vec::new();
    let mut instrumental = false;
    for raw in text.lines() {
        let line = raw.trim();
        let heading = line.starts_with('[') && line.ends_with(']');
        if heading {
            instrumental |= line.to_lowercase().contains("instrumental");
        }
        if heading || line.is_empty() {
            // One blank line between verses, none at the top.
            if lines.last().is_some_and(|last| !last.text.is_empty()) {
                lines.push(Line::default());
            }
            continue;
        }
        lines.push(Line {
            at_ms: None,
            text: line.to_string(),
            note: None,
        });
    }
    while lines.last().is_some_and(|last| last.text.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        return instrumental.then(|| Lyrics {
            instrumental: true,
            ..Lyrics::default()
        });
    }
    Some(Lyrics {
        lines,
        synced: false,
        instrumental: false,
        estimated: false,
    })
}

/// The text of the element opening at `start`, with `<br>` as a line break
/// and anything marked `data-exclude-from-selection` (the header Genius puts
/// inside the first container) left out. Returns the text and where the
/// element ends.
fn read_container(page: &str, start: usize) -> (String, usize) {
    let mut text = String::new();
    let mut open: Vec<String> = Vec::new();
    let mut excluded_below: Option<usize> = None;
    let mut at = start;
    while at < page.len() {
        let Some(next) = page[at..].find('<') else {
            break;
        };
        let tag_start = at + next;
        if excluded_below.is_none() && !open.is_empty() {
            text.push_str(&decode_entities(&page[at..tag_start]));
        }
        if page[tag_start..].starts_with("<!--") {
            at = page[tag_start..]
                .find("-->")
                .map_or(page.len(), |end| tag_start + end + 3);
            continue;
        }
        let Some(tag_len) = page[tag_start..].find('>') else {
            break;
        };
        let tag = &page[tag_start + 1..tag_start + tag_len];
        at = tag_start + tag_len + 1;

        if let Some(closing) = tag.strip_prefix('/') {
            let name = closing.trim().to_ascii_lowercase();
            if let Some(index) = open.iter().rposition(|held| *held == name) {
                open.truncate(index);
                if excluded_below.is_some_and(|depth| open.len() <= depth) {
                    excluded_below = None;
                }
            }
            if open.is_empty() {
                break;
            }
            continue;
        }

        let name: String = tag
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if name == "br" {
            if excluded_below.is_none() {
                text.push('\n');
            }
            continue;
        }
        if VOID.contains(&name.as_str()) || tag.ends_with('/') {
            continue;
        }
        if excluded_below.is_none() && tag.contains("data-exclude-from-selection=\"true\"") {
            excluded_below = Some(open.len());
        }
        open.push(name);
    }
    (text, at)
}

/// Decodes the HTML entities a lyrics page uses.
fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest.find(';').filter(|end| *end <= 10).and_then(|end| {
            let entity = &rest[1..end];
            let c = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ => entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .or_else(|| entity.strip_prefix('#').and_then(|dec| dec.parse().ok()))
                    .and_then(char::from_u32),
            }?;
            Some((c, end))
        });
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<html><body><div class="Header">Song Lyrics</div>
<div data-lyrics-container="true" class="Lyrics__Container-sc-1"><div data-exclude-from-selection="true" class="LyricsHeader"><div>12 Contributors</div><div>Translations<br/>Español</div><h2>Song Lyrics</h2></div>[Verse 1]<br/>First line &amp; more<br/><a href="/1" class="ReferentFragment"><span>Second &#x27;line&#39;</span></a><br/><i>Third</i> line<br/><br/>[Chorus]<br/>Hook<!-- a <br> in a comment --></div>
<div class="RightSidebar">Not lyrics</div>
<div data-lyrics-container="true" class="Lyrics__Container-sc-1">[Verse 2]<br/>Last line</div>
<div>How to Format Lyrics</div></body></html>"#;

    #[test]
    fn a_page_gives_its_words_without_headings_or_header() {
        let lyrics = from_page(PAGE).unwrap();
        let text: Vec<&str> = lyrics.lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(
            text,
            [
                "First line & more",
                "Second 'line'",
                "Third line",
                "",
                "Hook",
                "",
                "Last line"
            ]
        );
        assert!(!lyrics.synced);
        assert!(!lyrics.instrumental);
        assert!(lyrics.lines.iter().all(|line| line.at_ms.is_none()));
    }

    #[test]
    fn a_page_without_containers_has_no_lyrics() {
        assert_eq!(from_page("<html><div>Nothing here</div></html>"), None);
    }

    #[test]
    fn an_instrumental_heading_is_an_instrumental() {
        let page = r#"<div data-lyrics-container="true">[Instrumental]</div>"#;
        assert!(from_page(page).unwrap().instrumental);
    }

    #[test]
    fn entities_decode_and_a_stray_ampersand_stays() {
        assert_eq!(
            decode_entities("R&B &amp; soul &#8217;til &#x1F3B5;"),
            "R&B & soul ’til 🎵"
        );
    }

    fn search(hits: &str) -> SearchAnswer {
        serde_json::from_str(&format!(
            r#"{{"meta":{{"status":200}},"response":{{"sections":[{{"type":"song","hits":[{hits}]}}]}}}}"#
        ))
        .unwrap()
    }

    #[test]
    fn a_translation_under_another_artist_is_not_picked() {
        let answer = search(
            r#"{"result":{"title":"Song (Traducción al Español)","artist_names":"Genius Traducciones al Español","primary_artist":{"name":"Genius Traducciones al Español"},"url":"https://genius.com/translation"}},
               {"result":{"title":"Song","artist_names":"Artist (Ft. Guest)","primary_artist":{"name":"Artist"},"url":"https://genius.com/Artist-song-lyrics","lyrics_state":"complete"}}"#,
        );
        let song = pick(answer, "Song", "Artist").unwrap();
        assert_eq!(song.url, "https://genius.com/Artist-song-lyrics");
    }

    #[test]
    fn no_fitting_hit_is_no_song() {
        let answer = search(
            r#"{"result":{"title":"Other","primary_artist":{"name":"Artist"},"url":"https://genius.com/x"}}"#,
        );
        assert!(pick(answer, "Song", "Artist").is_none());
    }

    /// A local Genius that gives each request, in turn, one of the answers
    /// `answers` builds from its address.
    async fn genius(
        answers: impl FnOnce(&str) -> Vec<String>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let site = format!("http://{}", listener.local_addr().unwrap());
        let answers = answers(&site);
        let server = tokio::spawn(async move {
            let mut paths = Vec::new();
            for answer in answers {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = [0u8; 4096];
                let len = socket.read(&mut bytes).await.unwrap();
                paths.push(
                    String::from_utf8_lossy(&bytes[..len])
                        .split_whitespace()
                        .nth(1)
                        .unwrap()
                        .to_owned(),
                );
                socket.write_all(answer.as_bytes()).await.unwrap();
            }
            paths
        });
        (site, server)
    }

    fn ok(kind: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn query() -> Query {
        Query {
            artist: "Artist feat. Guest".into(),
            title: "Song - Remastered 2011".into(),
            album: "Album".into(),
            duration_ms: 200_000,
        }
    }

    #[tokio::test]
    async fn search_then_page_gives_lyrics_and_caches_them() {
        let (site, server) = genius(|site| {
            let hits = format!(
                r#"{{"response":{{"sections":[{{"hits":[{{"result":{{"title":"Song","primary_artist":{{"name":"Artist"}},"url":"{site}/Artist-song-lyrics"}}}}]}}]}}}}"#
            );
            vec![ok("application/json", &hits), ok("text/html", PAGE)]
        })
        .await;
        let cache = std::env::temp_dir().join(format!("spotifast-genius-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache);
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let lyrics = fetch(&http, &site, &cache, &query()).await.unwrap();
        assert_eq!(lyrics.lines[0].text, "First line & more");
        let paths = server.await.unwrap();
        assert_eq!(paths[0], "/api/search/song?q=Artist+Song&per_page=10");
        assert_eq!(paths[1], "/Artist-song-lyrics");

        // The second time comes from the cache, without a server.
        let again = fetch(&http, &site, &cache, &query()).await.unwrap();
        assert_eq!(again, lyrics);
        let _ = std::fs::remove_dir_all(&cache);
    }

    #[tokio::test]
    async fn an_archive_account_is_searched_again_under_the_plain_name() {
        let (site, server) = genius(|site| {
            let none = r#"{"response":{"sections":[{"hits":[]}]}}"#;
            let hits = format!(
                r#"{{"response":{{"sections":[{{"hits":[{{"result":{{"title":"Ooh","artist_names":"fakemink (Ft. Roshina)","primary_artist":{{"name":"fakemink"}},"url":"{site}/Fakemink-ooh-lyrics"}}}}]}}]}}}}"#
            );
            vec![
                ok("application/json", none),
                ok("application/json", &hits),
                ok("text/html", PAGE),
            ]
        })
        .await;
        let query = Query {
            artist: "fakemink archive".into(),
            title: "Ooh".into(),
            album: "Album".into(),
            duration_ms: 200_000,
        };
        let cache =
            std::env::temp_dir().join(format!("spotifast-genius-plain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache);
        // A miss remembered by an earlier version.
        let old = cache.join(format!("genius-{}.json", super::super::cache_key(&query)));
        super::super::store(&old, &None);
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        assert!(fetch(&http, &site, &cache, &query).await.is_some());
        let paths = server.await.unwrap();
        assert_eq!(
            paths,
            [
                "/api/search/song?q=fakemink+archive+Ooh&per_page=10",
                "/api/search/song?q=fakemink+Ooh&per_page=10",
                "/Fakemink-ooh-lyrics",
            ]
        );
        let _ = std::fs::remove_dir_all(&cache);
    }

    #[test]
    fn only_account_words_at_the_end_are_dropped() {
        assert_eq!(
            plain_artist("fakemink archive").as_deref(),
            Some("fakemink")
        );
        assert_eq!(
            plain_artist("Artist Unreleased Vault").as_deref(),
            Some("Artist")
        );
        assert_eq!(plain_artist("Archive"), None);
        assert_eq!(plain_artist("Official HIGE DANdism"), None);
    }

    #[tokio::test]
    async fn an_unreachable_genius_is_quietly_nothing_and_not_cached() {
        let (site, server) = genius(|_| {
            vec!["HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()]
        })
        .await;
        let cache =
            std::env::temp_dir().join(format!("spotifast-genius-down-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache);
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        assert_eq!(fetch(&http, &site, &cache, &query()).await, None);
        server.await.unwrap();
        let path = cache.join(format!("genius-{}.json", super::super::cache_key(&query())));
        assert!(!path.exists(), "a failure is not remembered as a miss");
        let _ = std::fs::remove_dir_all(&cache);
    }

    #[tokio::test]
    async fn a_link_off_the_site_is_not_followed() {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let song = Song {
            url: "https://example.com/elsewhere".into(),
            ..Song::default()
        };
        assert_eq!(
            words(&http, "http://127.0.0.1:9", &song).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn notes_come_from_the_matched_song_s_referents_and_are_cached() {
        let referents = r#"{"response":{"referents":[
            {"fragment":"First line & more","annotations":[{"body":{"plain":"What it means."}}]},
            {"fragment":"Unexplained","annotations":[{"body":{"plain":"  "}}]}
        ]}}"#;
        let (site, server) = genius(|_| {
            vec![
                ok(
                    "application/json",
                    r#"{"response":{"sections":[{"hits":[{"result":{"id":7,"title":"Song","primary_artist":{"name":"Artist"},"url":"https://genius.com/x"}}]}]}}"#,
                ),
                ok("application/json", referents),
            ]
        })
        .await;
        let cache =
            std::env::temp_dir().join(format!("spotifast-genius-notes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache);
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let found = notes(&http, &site, &cache, &query()).await;
        assert_eq!(
            found,
            [Note {
                fragment: "First line & more".into(),
                text: "What it means.".into()
            }]
        );
        let paths = server.await.unwrap();
        assert_eq!(
            paths[1],
            "/api/referents?song_id=7&text_format=plain&per_page=50&page=1"
        );
        // Cached: no server answers now.
        assert_eq!(notes(&http, &site, &cache, &query()).await, found);
        let _ = std::fs::remove_dir_all(&cache);
    }
}
