//! Genius, the last place to look for words.
//!
//! Spotifast asks Genius only when Spotify and LRCLIB have nothing. Genius
//! has no timing, so its lyrics are always plain. Its public API does not
//! return lyrics text, so the song is found with the site's own search
//! (no account or key needed) and the words are read from the song page's
//! `data-lyrics-container` blocks.
//!
//! A failure here is never shown: Genius is a bonus, and an error from it
//! must not replace LRCLIB's answer.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use super::{Line, Lyrics, Query, clean_artist, clean_title, loose_match};

pub(super) const SITE: &str = "https://genius.com";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(15);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(5);
/// A song page is a few hundred kilobytes.
const PAGE_TIMEOUT: Duration = Duration::from_secs(10);
/// Hits to read before giving up on a match.
const HITS: &str = "10";

/// Lyrics from Genius for `query`, cached beside LRCLIB's answers. `None`
/// when Genius has nothing, cannot be reached, or changed its pages.
pub(super) async fn fetch(
    http: &reqwest::Client,
    site: &str,
    cache_dir: &Path,
    query: &Query,
) -> Option<Lyrics> {
    let cache_path = cache_dir.join(format!("genius-{}.json", super::cache_key(query)));
    if let Some(cached) = super::cached(&cache_path) {
        return cached;
    }
    let result = tokio::time::timeout(LOOKUP_TIMEOUT, lookup(http, site, query))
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

async fn lookup(http: &reqwest::Client, site: &str, query: &Query) -> Result<Option<Lyrics>> {
    let title = clean_title(&query.title);
    let artist = clean_artist(&query.artist);
    if title.is_empty() || artist.is_empty() {
        return Ok(None);
    }
    let response = http
        .get(format!("{site}/api/search/song"))
        .query(&[
            ("q", format!("{artist} {title}").as_str()),
            ("per_page", HITS),
        ])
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
        bail!("Genius search answered {}", response.status());
    }
    let answer: SearchAnswer = response
        .json()
        .await
        .context("unexpected answer from Genius search")?;
    let Some(song) = pick(answer, &title, &artist) else {
        return Ok(None);
    };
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

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Song {
    title: String,
    artist_names: String,
    primary_artist: Artist,
    url: String,
    instrumental: bool,
}

#[derive(Debug, Default, Deserialize)]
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
        let (site, server) = genius(|_| {
            vec![ok(
                "application/json",
                r#"{"response":{"sections":[{"hits":[{"result":{"title":"Song","primary_artist":{"name":"Artist"},"url":"https://example.com/elsewhere"}}]}]}}"#,
            )]
        })
        .await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        assert_eq!(lookup(&http, &site, &query()).await.unwrap(), None);
        assert_eq!(server.await.unwrap().len(), 1);
    }
}
