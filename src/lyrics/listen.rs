//! Finds where the singing is in a song from its sound, and times plain
//! lyrics by it.
//!
//! While a song with estimated timing plays here, the app hands the sound it
//! already has for the visualisers to a `Listener`, which keeps a few numbers
//! for every fifth of a second and no audio. `times` turns those into how
//! likely it is that someone sings at each moment, then lays the lines over
//! the sung parts: a line starts where singing starts after a breath, a verse
//! after a longer pause, and a long line gets more singing than a short one.
//! Parts not heard yet count as average, so the timing improves as the song
//! plays and is there from the start the next time.

use std::f32::consts::PI;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use sha1::{Digest, Sha1};

use super::Line;

/// The tap's sample rate.
const RATE: usize = 44_100;
/// One moment of the song.
pub const BLOCK_MS: u32 = 200;
const BLOCK: usize = RATE / 5;
/// Spectra per block, and samples in each.
const SPECTRA: usize = 4;
const FFT: usize = 2048;
/// Highest spectrum bin looked at: 15 kHz.
const BINS: usize = 700;
/// Numbers kept per block: loudness of the middle of the stereo picture in
/// seven bands, how far it stands out from the sides in each, and four about
/// the voice's range as a whole.
const FEATURES: usize = 18;
const BANDS: usize = 7;
/// Band edges as spectrum bins, two to a band: 80 Hz to 15 kHz.
const EDGES: [usize; 15] = [
    4, 7, 10, 15, 21, 30, 42, 58, 81, 111, 153, 209, 302, 464, 697,
];
/// The voice's range as spectrum bins: 220 Hz to 3.3 kHz.
const VOICE: std::ops::Range<usize> = 10..153;
/// Quieter than this is silence, which says nothing about singing: a muted
/// player looks the same.
const SILENT: f32 = 1e-4;

/// What was heard of one block, in eighths; all zeros when it was not heard.
type Block = [u8; FEATURES];
const UNHEARD: Block = [0; FEATURES];
const MAGIC: &[u8; 4] = b"SFH1";

/// What has been heard of a song so far.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Heard {
    blocks: Vec<Block>,
}

impl Heard {
    pub fn new(duration_ms: u32) -> Self {
        Self {
            blocks: vec![UNHEARD; duration_ms.div_ceil(BLOCK_MS) as usize],
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        bytes.extend(self.blocks.iter().flatten());
        bytes
    }

    /// Reads `to_bytes` back; `None` when it is not for a song this long.
    pub fn from_bytes(bytes: &[u8], duration_ms: u32) -> Option<Self> {
        let (blocks, rest) = bytes.strip_prefix(MAGIC)?.as_chunks::<FEATURES>();
        let same = blocks.len() == duration_ms.div_ceil(BLOCK_MS) as usize && rest.is_empty();
        same.then(|| Self {
            blocks: blocks.to_vec(),
        })
    }

    fn count(&self) -> usize {
        self.blocks.iter().filter(|b| **b != UNHEARD).count()
    }
}

/// Where what was heard of a song is kept, beside its cached lyrics.
fn file(cache_dir: &Path, uri: &str) -> PathBuf {
    let mut hash = Sha1::new();
    hash.update(uri.as_bytes());
    cache_dir.join(format!("heard-{:x}.bin", hash.finalize()))
}

pub async fn load(cache_dir: &Path, uri: &str, duration_ms: u32) -> Option<Heard> {
    let bytes = tokio::fs::read(file(cache_dir, uri)).await.ok()?;
    Heard::from_bytes(&bytes, duration_ms)
}

/// Blocks until written.
pub fn save(cache_dir: &Path, uri: &str, heard: &Heard) {
    if let Err(error) = fastframe_file::write(&file(cache_dir, uri), heard.to_bytes()) {
        log::debug!("could not keep what was heard of a song: {error}");
    }
}

/// Files the sound of a playing song under the right moments of it.
#[derive(Debug, Default)]
pub struct Listener {
    pub heard: Heard,
    /// The song's position, in samples, of the next sample to come.
    cursor: Option<usize>,
    /// Sound since the last whole block.
    pending: Vec<[f32; 2]>,
    /// Blocks learnt since the last `take_fresh`.
    fresh: usize,
}

/// How far the player's clock may be from the sound counted here before it
/// means a seek.
const CLOCK_SLACK: usize = RATE * 2 / 5;

impl Listener {
    pub fn new(heard: Heard) -> Self {
        Self {
            heard,
            ..Self::default()
        }
    }

    /// The sound stopped or was missed: what comes next needs its position
    /// looked up again.
    pub fn interrupt(&mut self) {
        self.cursor = None;
        self.pending.clear();
    }

    /// Adds left and right samples, of which the last is at `end_ms` in the
    /// song.
    pub fn hear(&mut self, sound: &[[f32; 2]], end_ms: u32) {
        if sound.is_empty() {
            return;
        }
        let clock = (u64::from(end_ms) * RATE as u64 / 1000) as usize;
        let Some(start) = self
            .cursor
            .filter(|start| (start + sound.len()).abs_diff(clock) <= CLOCK_SLACK)
        else {
            // A seek, or the start: which of these samples came after it is
            // unknown, so listening begins with the next ones.
            self.interrupt();
            self.cursor = Some(clock);
            return;
        };
        let end = start + sound.len();
        self.cursor = Some(end);
        let mut sound = sound;
        if self.pending.is_empty() {
            let skip = start.next_multiple_of(BLOCK) - start;
            sound = sound.get(skip..).unwrap_or_default();
        }
        self.pending.extend_from_slice(sound);
        while self.pending.len() >= BLOCK {
            let at = (end - self.pending.len()) / BLOCK;
            let block = describe(&self.pending[..BLOCK]);
            self.pending.drain(..BLOCK);
            if let (Some(slot), Some(block)) = (self.heard.blocks.get_mut(at), block) {
                *slot = block;
                self.fresh += 1;
            }
        }
    }

    pub fn fresh(&self) -> usize {
        self.fresh
    }

    pub fn take_fresh(&mut self) -> usize {
        std::mem::take(&mut self.fresh)
    }
}

/// The numbers kept for one block, or `None` for silence.
fn describe(sound: &[[f32; 2]]) -> Option<Block> {
    if sound.iter().flatten().all(|v| v.abs() < SILENT) {
        return None;
    }
    let mut out = [0.0f32; FEATURES];
    let mut before: Option<[f32; VOICE.end - VOICE.start]> = None;
    let mut before_peaks = [0.0f32; VOICE.end - VOICE.start];
    for start in (0..SPECTRA).map(|n| n * BLOCK / SPECTRA) {
        let (mid, side) = spectra(&sound[start..start + FFT]);
        let share = 1.0 / SPECTRA as f32;
        let power = |spectrum: &[f32; BINS], half: usize| {
            let sum: f32 = spectrum[EDGES[half]..EDGES[half + 1]]
                .iter()
                .map(|v| v * v)
                .sum();
            (sum + 1e-3).ln()
        };
        for band in 0..BANDS {
            for half in [2 * band, 2 * band + 1] {
                let (m, s) = (power(&mid, half), power(&side, half));
                out[band] += m * share / 2.0;
                out[BANDS + band] += (m - s) * share / 2.0;
            }
        }
        let level: [f32; VOICE.end - VOICE.start] =
            std::array::from_fn(|n| (mid[VOICE.start + n] * 3.0).ln_1p());
        let excess: f32 = VOICE.map(|n| (mid[n] - side[n]).max(0.0).powi(2)).sum();
        out[15] += (excess + 1e-3).ln() * share;
        // How far each bin stands out from its neighbours: a voice's
        // harmonics are narrow, and slide where an instrument's hold still.
        let peaks: [f32; VOICE.end - VOICE.start] = std::array::from_fn(|n| {
            let near = &level[n.saturating_sub(4)..(n + 5).min(level.len())];
            level[n] - near.iter().sum::<f32>() / near.len() as f32
        });
        let count = level.len() as f32;
        out[16] += 10.0 * share * peaks.iter().map(|v| v.max(0.0)).sum::<f32>() / count;
        if let Some(before) = &before {
            let step = 10.0 / (SPECTRA - 1) as f32;
            let change: f32 = level.iter().zip(before).map(|(a, b)| (a - b).abs()).sum();
            out[14] += step * change / count;
            let dot = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(a, b)| a * b).sum::<f32>();
            let size = (dot(&peaks, &peaks) * dot(&before_peaks, &before_peaks)).sqrt();
            out[17] += step * dot(&peaks, &before_peaks) / (size + 1e-3);
        }
        before = Some(level);
        before_peaks = peaks;
    }
    Some(out.map(|v| ((v + 8.0) * 8.0).round().clamp(1.0, 255.0) as u8))
}

/// Magnitudes of the middle (left plus right) and the sides (left minus
/// right). Both are real signals, so one transform does for the two.
fn spectra(sound: &[[f32; 2]]) -> ([f32; BINS], [f32; BINS]) {
    static TABLES: OnceLock<(Vec<f32>, Vec<[f32; 2]>)> = OnceLock::new();
    let (window, turns) = TABLES.get_or_init(|| {
        let window = (0..FFT)
            .map(|n| 0.5 - 0.5 * (2.0 * PI * n as f32 / (FFT - 1) as f32).cos())
            .collect();
        let turns = (0..FFT / 2)
            .map(|n| {
                let (sin, cos) = (-2.0 * PI * n as f32 / FFT as f32).sin_cos();
                [cos, sin]
            })
            .collect();
        (window, turns)
    });
    let mut data = vec![[0.0f32; 2]; FFT];
    for (n, ([left, right], weight)) in sound.iter().zip(window).enumerate() {
        let to = n.reverse_bits() >> (usize::BITS - FFT.trailing_zeros());
        data[to] = [(left + right) / 2.0 * weight, (left - right) / 2.0 * weight];
    }
    let mut half = 1;
    while half < FFT {
        for group in data.chunks_exact_mut(half * 2) {
            let (low, high) = group.split_at_mut(half);
            for (n, (a, b)) in low.iter_mut().zip(high).enumerate() {
                let turn = turns[n * (FFT / 2 / half)];
                let turned = [
                    b[0] * turn[0] - b[1] * turn[1],
                    b[0] * turn[1] + b[1] * turn[0],
                ];
                *b = [a[0] - turned[0], a[1] - turned[1]];
                *a = [a[0] + turned[0], a[1] + turned[1]];
            }
        }
        half *= 2;
    }
    let split = |sign: f32| {
        std::array::from_fn(|n| {
            let (a, b) = (data[n], data[(FFT - n) % FFT]);
            (a[0] + sign * b[0]).hypot(a[1] - sign * b[1]) / 2.0
        })
    };
    (split(1.0), split(-1.0))
}

/// How the numbers of a block usually lie, how much they usually vary, and
/// how much each says about singing. Fitted on 79 songs of the JamendoLyrics
/// set, whose lines were timed by hand; tested on songs left out of the fit,
/// they tell sung from unsung moments four times out of five.
const MEAN: [f32; FEATURES] = [
    6.88, 6.59, 5.99, 5.29, 4.88, 4.12, 2.97, 3.56, 2.08, 1.87, 1.76, 1.80, 2.01, 2.36, 6.49, 7.93,
    2.32, 4.13,
];
const SPREAD: [f32; FEATURES] = [
    2.15, 1.86, 1.94, 2.01, 2.15, 2.25, 2.43, 1.23, 0.86, 0.80, 0.79, 0.87, 0.98, 1.24, 1.53, 2.01,
    0.48, 1.44,
];
const WEIGHT: [f32; FEATURES] = [
    -0.42, 0.04, 0.54, -0.71, -1.26, -0.74, 1.40, -0.04, -0.05, -0.12, -0.05, 0.31, -0.20, 0.70,
    0.03, 1.95, 1.15, -0.99,
];
const BIAS: f32 = 0.14;
/// How many blocks of the song itself count as much as what is usual.
const USUAL_BLOCKS: f32 = 150.0;
/// Blocks either side that a block is judged with.
const AROUND: usize = 2;
/// Less than this much heard says too little: 5 seconds.
const LEAST_BLOCKS: usize = 25;
/// The share of a song that is sung, before any of it was heard.
const USUALLY_SUNG: f32 = 0.6;

/// How likely each block has singing in it; `None` where it was not heard.
fn singing(heard: &Heard) -> Vec<Option<f32>> {
    let blocks: Vec<Option<[f32; FEATURES]>> = heard
        .blocks
        .iter()
        .map(|block| (*block != UNHEARD).then(|| block.map(|v| f32::from(v) / 8.0 - 8.0)))
        .collect();
    let smooth: Vec<Option<[f32; FEATURES]>> = (0..blocks.len())
        .map(|at| {
            blocks[at]?;
            let near = &blocks[at.saturating_sub(AROUND)..(at + AROUND + 1).min(blocks.len())];
            let count = near.iter().flatten().count() as f32;
            Some(std::array::from_fn(|n| {
                near.iter().flatten().map(|block| block[n]).sum::<f32>() / count
            }))
        })
        .collect();
    // A song is judged against itself, so a loud or a dull recording is no
    // different from another, once enough of it is known.
    let total = smooth.iter().flatten().count() as f32 + USUAL_BLOCKS;
    let mean: [f32; FEATURES] = std::array::from_fn(|n| {
        let sum: f32 = smooth.iter().flatten().map(|block| block[n]).sum();
        (sum + USUAL_BLOCKS * MEAN[n]) / total
    });
    let spread: [f32; FEATURES] = std::array::from_fn(|n| {
        let sum: f32 = smooth
            .iter()
            .flatten()
            .map(|block| (block[n] - mean[n]).powi(2))
            .sum();
        ((sum + USUAL_BLOCKS * SPREAD[n].powi(2)) / total).sqrt()
    });
    smooth
        .iter()
        .map(|block| {
            let block = block.as_ref()?;
            let sum: f32 = (0..FEATURES)
                .map(|n| WEIGHT[n] * (block[n] - mean[n]) / spread[n])
                .sum();
            Some(1.0 / (1.0 + (-(sum + BIAS)).exp()))
        })
        .collect()
}

/// Seconds in a block.
const STEP: f32 = BLOCK_MS as f32 / 1000.0;
/// What a line costs for getting more or less singing than its length asks
/// for, by the square of the ratio's logarithm.
const LENGTH_COST: f32 = 4.0;
/// What a line costs for starting where no singing starts.
const START_COST: f32 = 3.0;
/// The same again for the first line of a verse.
const VERSE_COST: f32 = 3.0;
/// What each second without singing costs inside a verse.
const PAUSE_COST: f32 = 0.45;
/// What each second of singing costs before the first line or after the last.
const OUTSIDE_COST: f32 = 0.3;
/// How sure a start is taken to be where the song was not heard.
const UNHEARD_START: f32 = 0.4;
/// The share of a song, and the most blocks (15 seconds), at either end that
/// are taken for an intro and an outro without words until they are heard.
const EDGE_SHARE: f32 = 0.06;
const MAX_EDGE_BLOCKS: usize = 75;
const EDGE_SUNG: f32 = 0.05;
/// A short line still takes a moment to sing.
const MIN_LINE_CHARS: usize = 12;

/// When each of `lines` starts, blank ones included, judging by what was
/// heard. `None` when that is too little to say.
pub fn times(lines: &[Line], heard: &Heard) -> Option<Vec<u32>> {
    let sung: Vec<usize> = (0..lines.len())
        .filter(|at| !lines[*at].text.trim().is_empty())
        .collect();
    let count = heard.blocks.len();
    if sung.is_empty() || heard.count() < LEAST_BLOCKS || count <= sung.len() {
        return None;
    }
    let voice = singing(heard);
    let known = voice.iter().flatten().count() as f32;
    let share = |v: f32| 1.0 / (1.0 + (-12.0 * (v - 0.5)).exp());
    let sum: f32 = voice.iter().flatten().map(|v| share(*v)).sum();
    let usual = (sum + USUAL_BLOCKS * USUALLY_SUNG) / (known + USUAL_BLOCKS);
    // Seconds of singing, and of silence known to be silence, before each
    // block and after the last.
    let edge = ((count as f32 * EDGE_SHARE) as usize).min(MAX_EDGE_BLOCKS);
    let mut singing = vec![0.0f32; count + 1];
    let mut pauses = vec![0.0f32; count + 1];
    for (at, voice) in voice.iter().enumerate() {
        let part = voice.map_or_else(
            || {
                if at < edge || at + edge >= count {
                    EDGE_SUNG
                } else {
                    usual
                }
            },
            share,
        );
        singing[at + 1] = singing[at] + part * STEP;
        pauses[at + 1] = pauses[at] + voice.map_or(0.0, |_| (1.0 - part) * STEP);
    }
    let starts: Vec<f32> = (0..count).map(|at| start_at(&voice, at)).collect();

    let sizes = sung
        .iter()
        .map(|at| lines[*at].text.trim().chars().count().max(MIN_LINE_CHARS) as f32);
    let per_char = singing[count] / sizes.clone().sum::<f32>();
    let wanted: Vec<f32> = sizes.map(|size| size * per_char).collect();
    let mismatch = |got: f32, wanted: f32| ((got + 0.3) / (wanted + 0.3)).ln().powi(2);

    // `best[at]`: the least cost of the lines so far with the newest one
    // starting at block `at`; `from` says where the one before it started.
    let mut best: Vec<f32> = (0..count)
        .map(|at| OUTSIDE_COST * singing[at] + (START_COST + VERSE_COST) * (1.0 - starts[at]))
        .collect();
    let mut from: Vec<Vec<u32>> = Vec::with_capacity(sung.len());
    for (nth, pair) in sung.windows(2).enumerate() {
        let wanted = wanted[nth];
        let longest = 4.0 * wanted + 4.0;
        // The logarithms once per line, by hundredths of a second.
        let costs: Vec<f32> = (0..=(longest * 100.0) as usize + 1)
            .map(|n| LENGTH_COST * mismatch(n as f32 / 100.0, wanted))
            .collect();
        let verse = pair[1] - pair[0] > 1;
        let (start_cost, pause_cost) = if verse {
            (START_COST + VERSE_COST, 0.0)
        } else {
            (START_COST, PAUSE_COST)
        };
        let mut next = vec![f32::INFINITY; count];
        let mut back = vec![0u32; count];
        for at in nth + 1..count {
            for before in (0..at).rev() {
                let got = singing[at] - singing[before];
                if got > longest {
                    break;
                }
                let cost = best[before]
                    + costs[(got * 100.0) as usize]
                    + pause_cost * (pauses[at] - pauses[before]);
                if cost < next[at] {
                    next[at] = cost;
                    back[at] = before as u32;
                }
            }
            next[at] += start_cost * (1.0 - starts[at]);
        }
        best = next;
        from.push(back);
    }
    let last = *wanted.last()?;
    let end_cost = |at: usize| {
        let left = singing[count] - singing[at];
        best[at]
            + if left < last {
                LENGTH_COST * mismatch(left, last)
            } else {
                OUTSIDE_COST * (left - last)
            }
    };
    let mut at = (0..count).min_by(|a, b| end_cost(*a).total_cmp(&end_cost(*b)))?;
    if !end_cost(at).is_finite() {
        return None;
    }
    let mut blocks = vec![at; sung.len()];
    for (nth, back) in from.iter().enumerate().rev() {
        at = back[at] as usize;
        blocks[nth] = at;
    }

    let mut times = vec![0; lines.len()];
    let mut next = blocks[blocks.len() - 1];
    for (nth, at) in sung.iter().enumerate().rev() {
        let start = blocks[nth];
        times[*at] = start as u32 * BLOCK_MS;
        // The break after a verse begins where its singing ends.
        let until = sung.get(nth + 1).copied().unwrap_or(lines.len());
        if until - at > 1 {
            let end = if nth + 1 < sung.len() { next } else { count };
            let quiet = (start + 1..end)
                .rev()
                .find(|at| voice[*at].is_none_or(|v| v > 0.5))
                .map_or(end, |at| at + 1);
            times[at + 1..until].fill(quiet as u32 * BLOCK_MS);
        }
        next = start;
    }
    let first = times[sung[0]];
    times[..sung[0]].fill(first);
    Some(times)
}

/// How much singing starts at a block: 0 for none, 1 for a clear start.
fn start_at(voice: &[Option<f32>], at: usize) -> f32 {
    const SIDE: usize = 4;
    if voice[at].is_none() {
        return UNHEARD_START;
    }
    let mean = |side: &[Option<f32>]| {
        side.iter().map(|v| v.unwrap_or_default()).sum::<f32>() / SIDE as f32
    };
    let after = mean(&voice[at..(at + SIDE).min(voice.len())]);
    let before = mean(&voice[at.saturating_sub(SIDE)..at]);
    ((after - before) * 1.5).clamp(0.0, 1.0)
}

/// Puts new `times` on `lines` while the song is at `position_ms`. The
/// highlight never steps back: a line lit too early stays lit until the
/// song reaches the one after it.
pub fn retime(lines: &mut [Line], times: &[u32], position_ms: u32) {
    if lines.len() != times.len() {
        return;
    }
    let started = lines.partition_point(|line| line.at_ms.is_some_and(|at| at <= position_ms));
    let shown_since = started
        .checked_sub(1)
        .and_then(|line| lines[line].at_ms)
        .unwrap_or(0);
    let fewer = times.partition_point(|at| *at <= position_ms) < started;
    for (n, (line, at)) in lines.iter_mut().zip(times).enumerate() {
        line.at_ms = Some(if fewer && n < started {
            (*at).min(shown_since)
        } else {
            *at
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: usize = 1000 / BLOCK_MS as usize;

    fn lines(texts: &[&str]) -> Vec<Line> {
        texts
            .iter()
            .map(|text| Line {
                text: (*text).to_string(),
                ..Line::default()
            })
            .collect()
    }

    /// A block that sounds clearly sung, or clearly not.
    fn block(sung: bool) -> Block {
        std::array::from_fn(|n| {
            let side = if sung { 1.0 } else { -1.0 } * WEIGHT[n].signum();
            ((MEAN[n] + side * SPREAD[n] + 8.0) * 8.0).clamp(1.0, 255.0) as u8
        })
    }

    /// A song of `seconds` with singing in `sung`, all of it heard.
    fn song(seconds: usize, sung: &[(usize, usize)]) -> Heard {
        Heard {
            blocks: (0..seconds * SECOND)
                .map(|at| {
                    block(
                        sung.iter()
                            .any(|(from, to)| (*from..*to).contains(&(at / SECOND))),
                    )
                })
                .collect(),
        }
    }

    fn near(at_ms: u32, second: u32) -> bool {
        at_ms.abs_diff(second * 1000) <= 800
    }

    #[test]
    fn lines_start_where_the_singing_does() {
        let text = lines(&[
            "The first line of the song",
            "The second line of the song",
            "",
            "Another verse after a break",
            "And its second line follows",
        ]);
        // A long intro, a long break and a long outro.
        let heard = song(120, &[(40, 44), (45, 49), (80, 84), (85, 89)]);
        let times = times(&text, &heard).unwrap();
        for (at, second) in [(0, 40), (1, 45), (2, 49), (3, 80), (4, 85)] {
            assert!(near(times[at], second), "{times:?}");
        }
    }

    #[test]
    fn a_long_intro_moves_lines_that_are_not_heard_yet() {
        let text = lines(&["One line of the song here"; 12]);
        let mut heard = song(180, &[]);
        heard.blocks[50 * SECOND..].fill(UNHEARD);
        let times = times(&text, &heard).unwrap();
        assert!(times[0] >= 48_000, "{times:?}");
        assert!(times.windows(2).all(|pair| pair[0] < pair[1]), "{times:?}");
        assert!(times[11] < 180_000);
    }

    #[test]
    fn too_little_sound_or_no_words_leave_the_estimate_alone() {
        let text = lines(&["A line"]);
        assert_eq!(times(&text, &Heard::new(100_000)), None);
        assert_eq!(times(&text, &Heard::default()), None);
        assert_eq!(times(&lines(&["", " "]), &song(60, &[(10, 20)])), None);
        // More lines than moments to put them in.
        assert_eq!(times(&lines(&["A"; 400]), &song(60, &[(10, 20)])), None);
    }

    #[test]
    fn what_was_heard_reads_back_only_for_a_song_as_long() {
        let heard = song(10, &[(3, 6)]);
        let bytes = heard.to_bytes();
        assert_eq!(Heard::from_bytes(&bytes, 10_000).as_ref(), Some(&heard));
        assert_eq!(Heard::from_bytes(&bytes, 12_000), None);
        assert_eq!(Heard::from_bytes(&bytes[..bytes.len() - 1], 10_000), None);
        assert_eq!(Heard::from_bytes(b"something else", 10_000), None);
    }

    /// Which blocks a listener has heard.
    fn known(listener: &Listener) -> Vec<usize> {
        let blocks = listener.heard.blocks.iter().enumerate();
        blocks
            .filter(|(_, block)| **block != UNHEARD)
            .map(|(at, _)| at)
            .collect()
    }

    fn tone(samples: usize) -> Vec<[f32; 2]> {
        (0..samples)
            .map(|n| [(n as f32 * 440.0 * 2.0 * PI / RATE as f32).sin() * 0.3; 2])
            .collect()
    }

    #[test]
    fn sound_is_filed_under_its_place_in_the_song() {
        let mut listener = Listener::new(Heard::new(60_000));
        listener.hear(&tone(10), 10_100);
        // The player's clock is never quite the sound's.
        listener.hear(&tone(RATE), 11_050);
        assert_eq!(known(&listener), [51, 52, 53, 54]);
        listener.hear(&tone(RATE), 12_150);
        assert_eq!(listener.take_fresh(), 9);
        // After a seek, listening starts over from the new place.
        listener.hear(&tone(RATE), 40_000);
        listener.hear(&tone(RATE), 41_000);
        assert_eq!(*known(&listener).last().unwrap(), 204);
        assert_eq!(listener.take_fresh(), 5);
        // Nothing past the end of the song, and no silence.
        listener.hear(&tone(RATE), 60_000);
        listener.hear(&tone(RATE), 61_000);
        listener.hear(&tone(RATE), 20_000);
        listener.hear(&vec![[0.0; 2]; RATE], 21_000);
        assert_eq!(listener.take_fresh(), 0);
    }

    #[test]
    fn the_middle_and_the_sides_are_told_apart() {
        let peak = |spectrum: [f32; BINS]| {
            (0..BINS)
                .max_by(|a, b| spectrum[*a].total_cmp(&spectrum[*b]))
                .unwrap()
        };
        let wave = |bin: usize, n: usize| (2.0 * PI * (bin * n) as f32 / FFT as f32).sin();
        let sound: Vec<[f32; 2]> = (0..FFT)
            .map(|n| [wave(40, n) + wave(90, n), wave(40, n) - wave(90, n)])
            .collect();
        let (mid, side) = spectra(&sound);
        assert_eq!((peak(mid), peak(side)), (40, 90));
        assert!(mid[90] < 0.1 && side[40] < 0.1);
        assert!((mid[40] - FFT as f32 / 4.0).abs() < 1.0, "{}", mid[40]);
    }

    #[test]
    fn new_times_never_step_the_highlight_back() {
        let mut text = lines(&["a", "b", "c", "d"]);
        for (n, line) in text.iter_mut().enumerate() {
            line.at_ms = Some(n as u32 * 10_000);
        }
        let shown = |text: &[Line], at: u32| {
            text.partition_point(|line| line.at_ms.unwrap() <= at)
                .checked_sub(1)
        };
        // At 25 s line 2 is lit, but the sound says it starts at 40 s.
        retime(&mut text, &[5_000, 22_000, 40_000, 50_000], 25_000);
        assert_eq!(shown(&text, 25_000), Some(2));
        assert_eq!(shown(&text, 45_000), Some(2));
        assert_eq!(shown(&text, 50_000), Some(3));
        assert!(text.windows(2).all(|pair| pair[0].at_ms <= pair[1].at_ms));
        // A step forward is taken at once.
        retime(&mut text, &[1_000, 2_000, 3_000, 24_000], 25_000);
        assert_eq!(shown(&text, 25_000), Some(3));
    }

    #[tokio::test]
    async fn what_was_heard_is_there_the_next_time() {
        let dir = std::env::temp_dir().join(format!("spotifast-heard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let heard = song(10, &[(3, 6)]);
        assert_eq!(load(&dir, "spotify:track:one", 10_000).await, None);
        save(&dir, "spotify:track:one", &heard);
        assert_eq!(load(&dir, "spotify:track:one", 10_000).await, Some(heard));
        assert_eq!(load(&dir, "spotify:track:two", 10_000).await, None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
