//! NetEase Cloud Music: timed lyrics when LRCLIB has none.
//!
//! NetEase's web API answers a song search and an LRC transcription without
//! an account or key. It is unofficial, so it may refuse or change: like
//! Genius, a failure here is never shown and never cached as a miss. Only
//! timed lyrics are taken; plain words come from LRCLIB or Genius.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::{Lyrics, Query, clean_artist, clean_title, loose_match, parse_lrc};

pub(super) const SITE: &str = "https://music.163.com";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(12);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// A hit this far from the playing track's length is another recording.
const MAX_DRIFT_MS: u32 = 5_000;
/// What NetEase writes instead of words for an instrumental.
const INSTRUMENTAL: &str = "纯音乐, 请欣赏";

/// Timed lyrics from NetEase for `query`, cached. `None` when NetEase has no
/// timed transcription, cannot be reached, or answers in a new way.
pub(super) async fn fetch(
    http: &reqwest::Client,
    site: &str,
    cache_dir: &Path,
    query: &Query,
) -> Option<Lyrics> {
    let cache_path = cache_dir.join(format!("netease-{}.json", super::cache_key(query)));
    if let Some(cached) = super::cached(&cache_path) {
        return cached;
    }
    let result = tokio::time::timeout(LOOKUP_TIMEOUT, lookup(http, site, query))
        .await
        .context("NetEase did not respond in time")
        .and_then(|result| result);
    match result {
        Ok(found) => {
            super::store(&cache_path, &found);
            found
        }
        Err(error) => {
            log::debug!("netease lyrics unavailable: {error:#}");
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
    let answer: SearchAnswer = get_json(
        http,
        &format!("{site}/api/search/get"),
        &[
            ("s", format!("{title} {artist}").as_str()),
            ("type", "1"),
            ("limit", "10"),
            ("offset", "0"),
        ],
    )
    .await?;
    let Some(song) = pick(answer, &title, &artist, query.duration_ms) else {
        return Ok(None);
    };
    let id = song.id.to_string();
    let answer: LyricAnswer = get_json(
        http,
        &format!("{site}/api/song/lyric"),
        &[("id", id.as_str()), ("lv", "1")],
    )
    .await?;
    Ok(from_lrc(&answer.lrc.lyric))
}

async fn get_json<T: DeserializeOwned + Default>(
    http: &reqwest::Client,
    url: &str,
    params: &[(&str, &str)],
) -> Result<T> {
    let response = http
        .get(url)
        .query(params)
        .header("Accept", "application/json")
        .header("Referer", "https://music.163.com/")
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("cannot reach NetEase")?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(T::default());
    }
    if !response.status().is_success() {
        bail!("NetEase answered {}", response.status());
    }
    response
        .json()
        .await
        .context("unexpected answer from NetEase")
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SearchAnswer {
    result: SearchResult,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SearchResult {
    songs: Vec<Song>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Song {
    id: u64,
    name: String,
    artists: Vec<Artist>,
    /// Milliseconds.
    duration: u32,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Artist {
    name: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct LyricAnswer {
    lrc: Lrc,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Lrc {
    lyric: String,
}

/// The first hit whose title and an artist both fit, and whose length is
/// the playing track's when both are known.
fn pick(answer: SearchAnswer, title: &str, artist: &str, duration_ms: u32) -> Option<Song> {
    answer.result.songs.into_iter().find(|song| {
        song.id > 0
            && loose_match(&clean_title(&song.name), title)
            && song
                .artists
                .iter()
                .any(|candidate| loose_match(&candidate.name, artist))
            && (duration_ms == 0
                || song.duration == 0
                || song.duration.abs_diff(duration_ms) <= MAX_DRIFT_MS)
    })
}

/// Timed lyrics from NetEase's LRC, without the credit lines it opens with
/// ("作词 : Someone", "Producer: Someone").
fn from_lrc(text: &str) -> Option<Lyrics> {
    let lines: Vec<_> = parse_lrc(text)
        .into_iter()
        .filter(|line| !is_credit(&line.text))
        .collect();
    if lines.iter().any(|line| line.text.trim() == INSTRUMENTAL) {
        return Some(Lyrics {
            instrumental: true,
            ..Lyrics::default()
        });
    }
    if !lines.iter().any(|line| !line.text.trim().is_empty()) {
        return None;
    }
    Some(Lyrics {
        lines,
        synced: true,
        ..Lyrics::default()
    })
}

/// Who wrote, played or produced it, as NetEase lists at the top.
const CREDITS: &[&str] = &[
    "作词",
    "作曲",
    "编曲",
    "监制",
    "制作",
    "混音",
    "录音",
    "和声",
    "吉他",
    "贝斯",
    "鼓",
    "母带",
    "出品",
    "发行",
    "lyrics",
    "lyricist",
    "composer",
    "composed",
    "written",
    "writer",
    "producer",
    "produced",
    "arranger",
    "arranged",
    "mixing",
    "mixed",
    "mastering",
    "mastered",
    "vocal",
    "guitar",
    "bass",
    "drums",
    "keyboard",
    "piano",
    "programming",
    "recording",
    "recorded",
    "engineer",
];

fn is_credit(text: &str) -> bool {
    let Some(colon) = text.find([':', '：']) else {
        return false;
    };
    let label = text[..colon].trim().to_lowercase();
    !label.is_empty()
        && label.chars().count() <= 24
        && CREDITS.iter().any(|credit| label.contains(credit))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search(songs: &str) -> SearchAnswer {
        serde_json::from_str(&format!(
            r#"{{"result":{{"songs":[{songs}],"songCount":2}},"code":200}}"#
        ))
        .unwrap()
    }

    #[test]
    fn the_hit_must_fit_title_artist_and_length() {
        let answer = search(
            r#"{"id":1,"name":"Song","artists":[{"name":"Someone Else"}],"duration":200000},
               {"id":2,"name":"Song","artists":[{"name":"Artist"}],"duration":260000},
               {"id":3,"name":"Song (Live)","artists":[{"name":"Guest"},{"name":"Artist"}],"duration":201500}"#,
        );
        assert_eq!(pick(answer, "Song", "Artist", 200_000).unwrap().id, 3);
    }

    #[test]
    fn credits_are_dropped_and_words_kept() {
        let lyrics = from_lrc(
            "[00:00.000] 作词 : Someone\n[00:01.000] Producer: Someone\n[00:12.50]First line\n[00:15.00]Time: it goes on\n",
        )
        .unwrap();
        let text: Vec<&str> = lyrics.lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(text, ["First line", "Time: it goes on"]);
        assert!(lyrics.synced);
        assert_eq!(lyrics.lines[0].at_ms, Some(12_500));
    }

    #[test]
    fn netease_s_instrumental_note_is_an_instrumental() {
        assert!(from_lrc("[00:00.00]纯音乐, 请欣赏").unwrap().instrumental);
    }

    #[test]
    fn untimed_text_is_not_taken() {
        assert_eq!(from_lrc("Just words\nwithout times"), None);
    }

    #[tokio::test]
    async fn search_then_lyric_gives_timed_lines() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let site = format!("http://{}", listener.local_addr().unwrap());
        let bodies = [
            r#"{"result":{"songs":[{"id":42,"name":"Song","artists":[{"name":"Artist"}],"duration":200000}]}}"#,
            r#"{"lrc":{"lyric":"[00:10.00]Hello\n[00:12.00]World"}}"#,
        ];
        let server = tokio::spawn(async move {
            let mut paths = Vec::new();
            for body in bodies {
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
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(answer.as_bytes()).await.unwrap();
            }
            paths
        });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let query = Query {
            artist: "Artist".into(),
            title: "Song".into(),
            album: String::new(),
            duration_ms: 200_000,
        };
        let lyrics = lookup(&http, &site, &query).await.unwrap().unwrap();
        assert_eq!(lyrics.lines[1].text, "World");
        assert_eq!(lyrics.lines[1].at_ms, Some(12_000));
        let paths = server.await.unwrap();
        assert!(paths[0].starts_with("/api/search/get?s=Song+Artist&type=1"));
        assert_eq!(paths[1], "/api/song/lyric?id=42&lv=1");
    }
}
