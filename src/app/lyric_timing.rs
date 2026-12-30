//! Times lyrics that carry no timing by listening to the song as it plays
//! here: see `crate::lyrics::listen`. Nothing is recorded for songs whose
//! lyrics are timed, or while the lyrics are closed.

use super::*;
use crate::lyrics::listen::{BLOCK_MS, Heard, Listener};

/// How much more of the song is heard before its lines are timed again.
const RETIME_BLOCKS: usize = 3_000 / BLOCK_MS as usize;
/// How much more is heard before it is written down.
const SAVE_BLOCKS: usize = 30_000 / BLOCK_MS as usize;
/// How often the sound is fetched, however fast the window draws.
const LOOK_EVERY: Duration = Duration::from_millis(400);
/// Sound older than this was cut off by a pause.
const STALE: Duration = Duration::from_millis(500);

pub(super) struct LyricTiming {
    uri: String,
    duration_ms: u32,
    lines: Vec<crate::lyrics::Line>,
    listener: Listener,
    looked_at: Option<Instant>,
    /// The lines are being timed in the background.
    timing: bool,
    /// Blocks heard since the last save.
    unsaved: usize,
}

impl LyricTiming {
    /// Asks for new times from everything heard so far.
    fn request(&mut self, save: bool) -> Command {
        self.unsaved += self.listener.take_fresh();
        if save {
            self.unsaved = 0;
        }
        self.timing = true;
        Command::TimeLyrics(Box::new(crate::backend::TimingRequest {
            uri: self.uri.clone(),
            lines: self.lines.clone(),
            heard: self.listener.heard.clone(),
            save,
        }))
    }
}

impl App {
    /// Whether this computer makes the sound of `now`, so that the tap has it.
    fn sounds_here(&self, now: &NowPlaying) -> bool {
        now.local || self.targets_own_soloist()
    }

    /// Takes the sound since the last pass, when the playing song's lyrics
    /// need it.
    pub(super) fn listen_for_lyrics(&mut self) {
        let now = self.now_playing().filter(|now| {
            matches!(&self.lyrics, Loadable::Loaded(Some(lyrics)) if lyrics.estimated)
                && (self.show_lyrics_panel || self.lyrics_fullscreen.is_some())
                && self.lyrics_uri.as_deref() == Some(now.uri.as_str())
                && now.duration_ms > 0
                && !now.resuming
                && self.sounds_here(now)
        });
        let Some(now) = now else {
            self.stop_listening();
            return;
        };
        if self
            .lyric_timing
            .as_ref()
            .is_some_and(|timing| timing.uri != now.uri || timing.duration_ms != now.duration_ms)
        {
            self.stop_listening();
        }
        let tap = std::sync::Arc::clone(&self.winamp.tap);
        tap.record(true);
        if self.lyric_timing.is_none() {
            self.start_listening(now.uri.clone(), now.duration_ms, None);
        }
        let Some(timing) = &mut self.lyric_timing else {
            return;
        };
        if timing.looked_at.is_some_and(|at| at.elapsed() < LOOK_EVERY) {
            return;
        }
        timing.looked_at = Some(Instant::now());
        match tap.take_recording() {
            Some((mut sound, age)) if now.playing && !now.loading && age < STALE => {
                // The built-in player's sound passes the tap before it is
                // heard; Soloist's is taken as it is heard.
                let ahead = if now.local {
                    (crate::vis::LAG * 1000 / 44_100) as u32
                } else {
                    0
                };
                let end = (now.position_ms + ahead).saturating_sub(age.as_millis() as u32);
                timing.listener.hear(sound.make_contiguous(), end);
            }
            _ => timing.listener.interrupt(),
        }
        if timing.listener.fresh() >= RETIME_BLOCKS && !timing.timing {
            let save = timing.unsaved + timing.listener.fresh() >= SAVE_BLOCKS;
            let command = timing.request(save);
            self.backend.send(command);
        }
    }

    fn start_listening(&mut self, uri: String, duration_ms: u32, heard: Option<Heard>) {
        let Loadable::Loaded(Some(lyrics)) = &self.lyrics else {
            return;
        };
        self.lyric_timing = Some(LyricTiming {
            uri,
            duration_ms,
            lines: lyrics.lines.clone(),
            listener: Listener::new(heard.unwrap_or_else(|| Heard::new(duration_ms))),
            looked_at: None,
            timing: false,
            unsaved: 0,
        });
    }

    /// Stops recording and writes down what was heard since the last save.
    fn stop_listening(&mut self) {
        let Some(mut timing) = self.lyric_timing.take() else {
            return;
        };
        self.winamp.tap.record(false);
        if timing.unsaved + timing.listener.fresh() > 0 {
            let command = timing.request(true);
            self.backend.send(command);
        }
    }

    /// Goes on from what was heard of the song the last time it played.
    pub(super) fn remember_heard(&mut self, uri: String, heard: Heard) {
        if let Some(now) = self.now_playing().filter(|now| now.uri == uri) {
            self.start_listening(uri, now.duration_ms, Some(heard));
        }
    }

    /// The same words come again with Genius's notes on them. Times learnt
    /// since they were first shown stay.
    pub(super) fn keep_lyric_timing(
        &self,
        mut found: Option<crate::lyrics::Lyrics>,
    ) -> Option<crate::lyrics::Lyrics> {
        if let (Some(new), Loadable::Loaded(Some(shown))) = (&mut found, &self.lyrics)
            && new.estimated
            && shown.estimated
            && new.lines.len() == shown.lines.len()
        {
            for (line, shown) in new.lines.iter_mut().zip(&shown.lines) {
                line.at_ms = shown.at_ms;
            }
        }
        found
    }

    pub(super) fn lyrics_timed(&mut self, uri: &str, times: Option<Vec<u32>>) {
        // An answer to the save made as listening stopped has nobody waiting.
        let Some(timing) = self.lyric_timing.as_mut().filter(|t| t.uri == uri) else {
            return;
        };
        timing.timing = false;
        let position = self.now_playing().map_or(0, |now| now.position_ms);
        if let (Some(times), Loadable::Loaded(Some(lyrics))) = (times, &mut self.lyrics)
            && self.lyrics_uri.as_deref() == Some(uri)
            && lyrics.estimated
        {
            crate::lyrics::listen::retime(&mut lyrics.lines, &times, position);
        }
    }
}
