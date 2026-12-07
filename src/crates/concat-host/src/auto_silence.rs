// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Concat contributors

//! Auto Cut Silence: detects dead air, pauses, and long breaths in spoken audio
//! and plans timeline commands to strip them in one click.

use std::path::Path;

use concat_doc::commands::{Command, Edge, MIN_LEN};
use concat_doc::model::{Content, Item, ItemId, Model, SequenceId, TimeMap};
use concat_doc::{TICKS_PER_SECOND, Tick, TickDur};
use serde::{Deserialize, Serialize};

/// Sample rate used when decoding clip audio for silence analysis.
const ANALYSIS_SAMPLE_RATE: u32 = 16_000;

/// Analysis window duration in seconds (20 ms).
const WINDOW_SECS: f64 = 0.02;

/// Minimum dBFS floor returned for silent or near-silent windows.
const DB_FLOOR: f32 = -120.0;

/// Linear RMS value corresponding to [`DB_FLOOR`] (`10^(-120 / 20)`).
const RMS_FLOOR: f32 = 1e-6;

/// Pacing presets for [`SilenceOptions`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SilencePreset {
    /// Aggressive pause removal for fast-paced talking-head edits.
    Tight,
    /// Balanced pacing that preserves natural breath cadence.
    #[default]
    Natural,
    /// Conservative trimming that removes only long silences.
    Loose,
}

/// Configuration for silence detection and timeline cut planning.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SilenceOptions {
    /// Energy threshold in dBFS above which a 20 ms window counts as speech.
    pub threshold_db: f32,
    /// Shortest silent gap (in seconds) that will be cut; shorter pauses stay merged.
    pub min_silence_secs: f64,
    /// Leading padding (in seconds) added before each speech span to keep consonant onsets.
    pub pad_before_secs: f64,
    /// Trailing padding (in seconds) added after each speech span to keep word tails.
    pub pad_after_secs: f64,
    /// Shortest active burst (in seconds) kept as speech; shorter spikes are ignored as clicks.
    pub min_speech_secs: f64,
    /// Whether removing silence closes gaps on the lane (and linked lanes when enabled).
    pub ripple: bool,
}

impl SilenceOptions {
    /// Builds silence-cutting options for a named pacing preset.
    pub fn from_preset(preset: SilencePreset) -> Self {
        let (threshold_db, min_silence_secs) = match preset {
            SilencePreset::Tight => (-30.0, 0.20),
            SilencePreset::Natural => (-34.0, 0.35),
            SilencePreset::Loose => (-40.0, 0.60),
        };
        Self {
            threshold_db,
            min_silence_secs,
            pad_before_secs: 0.06,
            pad_after_secs: 0.08,
            min_speech_secs: 0.12,
            ripple: true,
        }
    }
}

impl Default for SilenceOptions {
    fn default() -> Self {
        Self::from_preset(SilencePreset::Natural)
    }
}

/// A contiguous span of detected speech, in seconds relative to the analyzed audio window.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeechSpan {
    /// Start offset in seconds from the start of the analyzed window.
    pub start: f64,
    /// End offset in seconds from the start of the analyzed window.
    pub end: f64,
}

impl SpeechSpan {
    /// Duration of this speech span in seconds, floored at zero.
    pub fn duration(self) -> f64 {
        (self.end - self.start).max(0.0)
    }
}

/// Planned timeline edits for removing silence from a single clip.
#[derive(Clone, Debug, PartialEq)]
pub struct SilencePlan {
    /// Kept speech spans in timeline seconds relative to the clip's original start.
    pub kept_spans: Vec<SpeechSpan>,
    /// Total duration of timeline silence removed, in seconds.
    pub removed_seconds: f64,
    /// Ordered `concat-doc` commands that perform the silence cut when applied sequentially
    /// or inside a [`Command::Batch`].
    pub commands: Vec<Command>,
}

/// Detects active speech spans in mono PCM `samples` at `sample_rate` Hz.
///
/// Computes RMS energy over 20 ms windows, converts to dBFS (floored at -120 dBFS),
/// rejects bursts shorter than `options.min_speech_secs`, expands each surviving span by
/// `options.pad_before_secs` and `options.pad_after_secs` clamped to `[0.0, total_duration]`,
/// and merges spans separated by less than `options.min_silence_secs`.
pub fn detect_speech_spans(
    samples: &[f32],
    sample_rate: u32,
    options: SilenceOptions,
) -> Vec<SpeechSpan> {
    if samples.is_empty() || sample_rate == 0 {
        return Vec::new();
    }

    let sr = f64::from(sample_rate);
    let total_duration = samples.len() as f64 / sr;
    let window_samples = ((sr * WINDOW_SECS).round() as usize).max(1);
    let threshold_db = if options.threshold_db.is_finite() {
        options.threshold_db
    } else {
        SilenceOptions::default().threshold_db
    };
    let min_speech_secs = if options.min_speech_secs.is_finite() {
        options.min_speech_secs.max(0.0)
    } else {
        0.0
    };
    let pad_before = if options.pad_before_secs.is_finite() {
        options.pad_before_secs.max(0.0)
    } else {
        0.0
    };
    let pad_after = if options.pad_after_secs.is_finite() {
        options.pad_after_secs.max(0.0)
    } else {
        0.0
    };
    let min_silence_secs = if options.min_silence_secs.is_finite() {
        options.min_silence_secs.max(0.0)
    } else {
        0.0
    };

    let mut raw_spans: Vec<SpeechSpan> = Vec::new();
    let mut active_start: Option<usize> = None;

    for (idx, chunk) in samples.chunks(window_samples).enumerate() {
        let sum_sq: f64 = chunk
            .iter()
            .map(|&s| {
                let v = f64::from(s);
                v * v
            })
            .sum();
        let rms = (sum_sq / chunk.len() as f64).sqrt() as f32;
        let db = if rms > RMS_FLOOR {
            (20.0 * rms.log10()).max(DB_FLOOR)
        } else {
            DB_FLOOR
        };

        let sample_start = idx * window_samples;
        if db >= threshold_db {
            active_start.get_or_insert(sample_start);
        } else if let Some(start_sample) = active_start.take() {
            raw_spans.push(SpeechSpan {
                start: start_sample as f64 / sr,
                end: sample_start as f64 / sr,
            });
        }
    }

    if let Some(start_sample) = active_start {
        raw_spans.push(SpeechSpan {
            start: start_sample as f64 / sr,
            end: total_duration,
        });
    }

    let padded: Vec<SpeechSpan> = raw_spans
        .into_iter()
        .filter(|span| span.duration() >= min_speech_secs)
        .map(|span| SpeechSpan {
            start: (span.start - pad_before).max(0.0),
            end: (span.end + pad_after).min(total_duration),
        })
        .collect();

    let mut merged: Vec<SpeechSpan> = Vec::new();
    for span in padded {
        if let Some(last) = merged.last_mut()
            && (span.start <= last.end || span.start - last.end < min_silence_secs)
        {
            last.end = last.end.max(span.end);
        } else {
            merged.push(span);
        }
    }

    merged
}

/// Decodes a mono 32-bit float audio window at 16 kHz from `path`.
///
/// `start` is the source offset in seconds and `duration` is the window length in seconds.
pub fn decode_clip_mono(path: &Path, start: f64, duration: f64) -> Result<(Vec<f32>, u32), String> {
    if !duration.is_finite() || duration <= 0.0 {
        return Err("audio decode duration must be positive".to_owned());
    }
    let options = concat_media::AudioOptions {
        start: (start.is_finite() && start > 0.0).then_some(start),
        duration: Some(duration),
        rate: ANALYSIS_SAMPLE_RATE,
        channels: 1,
        format: concat_media::SampleFormat::F32,
        ..Default::default()
    };
    let samples = concat_media::AudioDecoder::open(path, &options)
        .and_then(|mut decoder| decoder.collect_f32())
        .map_err(|error| format!("could not decode audio from {}: {error}", path.display()))?;
    Ok((samples, ANALYSIS_SAMPLE_RATE))
}

/// Plans `concat-doc` commands to remove silent stretches from `item_id` in `sequence_id`.
///
/// `speech_spans` are in seconds relative to the clip's decoded source audio window.
/// Spans are mapped through the clip's speed / time map into timeline ticks, merged where
/// touching or overlapping, and turned into right-to-left `TrimClip` / `SplitClips`
/// commands (or a single `RemoveClips` if no speech remains).
pub fn plan_cut_silence(
    model: &Model,
    sequence_id: SequenceId,
    item_id: ItemId,
    speech_spans: &[SpeechSpan],
    ripple: bool,
) -> Result<SilencePlan, String> {
    if !model.sequences.contains(sequence_id) {
        return Err(format!("sequence {sequence_id} not found"));
    }
    let item = model
        .items
        .get(item_id)
        .ok_or_else(|| format!("clip {item_id} not found"))?;
    let lane = model
        .lanes
        .get(item.lane)
        .ok_or_else(|| format!("lane {} not found", item.lane))?;
    if lane.sequence != sequence_id {
        return Err(format!(
            "clip {item_id} does not belong to sequence {sequence_id}"
        ));
    }

    let clip_start = item.start;
    let clip_len = item.len;
    let clip_end = item
        .end()
        .ok_or_else(|| format!("clip {item_id} end tick overflows"))?;
    let clip_duration = clip_len.dur().display_seconds();

    let mut tick_spans: Vec<(Tick, Tick)> = Vec::new();
    for span in speech_spans {
        if !span.start.is_finite() || !span.end.is_finite() || span.end <= span.start {
            continue;
        }
        let (rel_start, rel_end) = map_source_span_to_timeline(item, span.start, span.end);
        let rel_start = rel_start.clamp(0.0, clip_duration);
        let rel_end = rel_end.clamp(0.0, clip_duration);
        if rel_end <= rel_start {
            continue;
        }
        let (Some(d_start), Some(d_end)) = (
            TickDur::from_display_seconds(rel_start),
            TickDur::from_display_seconds(rel_end),
        ) else {
            continue;
        };
        let s_tick = (clip_start + d_start).clamp(clip_start, clip_end);
        let e_tick = (clip_start + d_end).clamp(clip_start, clip_end);
        if e_tick > s_tick {
            tick_spans.push((s_tick, e_tick));
        }
    }

    tick_spans.sort_unstable();
    let mut merged: Vec<(Tick, Tick)> = Vec::new();
    for (s, e) in tick_spans {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }

    // `SplitClips` requires every resulting piece to be strictly longer than `MIN_LEN`.
    let min_piece = MIN_LEN.dur();
    if merged.len() > 1 {
        merged.retain(|(s, e)| *e - *s > min_piece);
    }
    if merged.len() == 1 {
        let (s, e) = merged[0];
        let floor = min_piece.min(clip_len.dur());
        if e - s < floor {
            merged.clear();
        }
    }

    if merged.is_empty() {
        return Ok(SilencePlan {
            kept_spans: Vec::new(),
            removed_seconds: clip_duration,
            commands: vec![Command::RemoveClips {
                items: vec![item_id],
                ripple,
            }],
        });
    }

    let kept_spans: Vec<SpeechSpan> = merged
        .iter()
        .map(|&(s, e)| SpeechSpan {
            start: (s - clip_start).display_seconds(),
            end: (e - clip_start).display_seconds(),
        })
        .collect();
    let kept_ticks: i64 = merged.iter().map(|&(s, e)| (e - s).get()).sum();
    let removed_ticks = (clip_len.get() - kept_ticks).max(0);
    let removed_seconds = TickDur::new(removed_ticks).display_seconds();

    // Emit commands from right to left so `item_id` always remains the head piece and
    // newly minted tail pieces never need to be referenced by id.
    let mut commands = Vec::new();
    let last_end = merged[merged.len() - 1].1;
    if last_end < clip_end {
        commands.push(Command::TrimClip {
            item: item_id,
            edge: Edge::Tail,
            delta: last_end - clip_end,
            ripple,
        });
    }

    for pair in merged.windows(2).rev() {
        let prev_end = pair[0].1;
        let next_start = pair[1].0;
        commands.push(Command::SplitClips {
            items: vec![item_id],
            at: next_start,
        });
        commands.push(Command::TrimClip {
            item: item_id,
            edge: Edge::Tail,
            delta: prev_end - next_start,
            ripple,
        });
    }

    let first_start = merged[0].0;
    if first_start > clip_start {
        commands.push(Command::TrimClip {
            item: item_id,
            edge: Edge::Head,
            delta: first_start - clip_start,
            ripple,
        });
    }

    Ok(SilencePlan {
        kept_spans,
        removed_seconds,
        commands,
    })
}

/// Decodes `item_id`'s source audio window from `media_path`, detects speech spans using
/// `options`, and returns the resulting [`SilencePlan`].
pub fn auto_cut_silence_for_clip(
    model: &Model,
    sequence_id: SequenceId,
    item_id: ItemId,
    media_path: &Path,
    options: SilenceOptions,
) -> Result<SilencePlan, String> {
    if !model.sequences.contains(sequence_id) {
        return Err(format!("sequence {sequence_id} not found"));
    }
    let item = model
        .items
        .get(item_id)
        .ok_or_else(|| format!("clip {item_id} not found"))?;
    let lane = model
        .lanes
        .get(item.lane)
        .ok_or_else(|| format!("lane {} not found", item.lane))?;
    if lane.sequence != sequence_id {
        return Err(format!(
            "clip {item_id} does not belong to sequence {sequence_id}"
        ));
    }

    let (source_start, source_duration) = clip_source_window(item)?;
    let (samples, sample_rate) = decode_clip_mono(media_path, source_start, source_duration)?;
    let speech_spans = detect_speech_spans(&samples, sample_rate, options);
    plan_cut_silence(model, sequence_id, item_id, &speech_spans, options.ripple)
}

/// Returns `(source_start_secs, source_duration_secs)` for decoding a media clip's window.
fn clip_source_window(item: &Item) -> Result<(f64, f64), String> {
    let Content::Media(cut) = &item.content else {
        return Err("item is not a media clip".to_owned());
    };
    let window_end = item
        .window_end()
        .ok_or_else(|| "clip content window overflows".to_owned())?;
    let from = cut
        .time
        .source_of(item.offset)
        .ok_or_else(|| "could not resolve clip source start".to_owned())?;
    let to = cut
        .time
        .source_of(window_end)
        .ok_or_else(|| "could not resolve clip source end".to_owned())?;
    let (low, high) = if to >= from { (from, to) } else { (to, from) };
    let shift = cut
        .enhanced
        .as_ref()
        .filter(|e| e.on)
        .map_or(TickDur::ZERO, |e| e.copy_start);
    let start = (low.display_seconds() - shift.display_seconds()).max(0.0);
    let duration = (high - low).display_seconds();
    if duration <= 0.0 {
        return Err("clip has zero source audio duration".to_owned());
    }
    Ok((start, duration))
}

/// Maps a span `[src_rel_start, src_rel_end]` (seconds relative to the clip's decoded
/// source window) into clip-relative timeline seconds `[0.0, clip_duration]`.
fn map_source_span_to_timeline(item: &Item, src_rel_start: f64, src_rel_end: f64) -> (f64, f64) {
    let clip_duration = item.len.dur().display_seconds();
    let Content::Media(cut) = &item.content else {
        return (src_rel_start, src_rel_end);
    };
    match &cut.time {
        TimeMap::Linear { speed, .. } => {
            let rate = speed.display().abs();
            if rate <= 0.0 {
                return (src_rel_start, src_rel_end);
            }
            if speed.is_reverse() {
                let source_dur = clip_duration * rate;
                let a = (source_dur - src_rel_end) / rate;
                let b = (source_dur - src_rel_start) / rate;
                (a, b)
            } else {
                (src_rel_start / rate, src_rel_end / rate)
            }
        }
        TimeMap::Keyed { .. } => {
            let Some(window_end) = item.window_end() else {
                return (src_rel_start, src_rel_end);
            };
            let Some(from) = cut.time.source_of(item.offset) else {
                return (src_rel_start, src_rel_end);
            };
            let Some(to) = cut.time.source_of(window_end) else {
                return (src_rel_start, src_rel_end);
            };
            let rising = to >= from;
            let src_low = from.min(to);
            let map =
                |secs| invert_keyed_time(&cut.time, item.offset, window_end, src_low, rising, secs);
            let t_a = map(src_rel_start);
            let t_b = map(src_rel_end);
            (t_a.min(t_b), t_a.max(t_b))
        }
        TimeMap::Unknown(_) => (src_rel_start, src_rel_end),
    }
}

/// Binary-searches content ticks in `[offset, window_end]` for the tick playing `src_low + secs`.
fn invert_keyed_time(
    map: &TimeMap,
    offset: Tick,
    window_end: Tick,
    src_low: Tick,
    rising: bool,
    secs: f64,
) -> f64 {
    let Some(delta) = TickDur::from_display_seconds(secs) else {
        return 0.0;
    };
    let target = src_low.get().saturating_add(delta.get());
    let mut lo = offset.get();
    let mut hi = window_end.get();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let at = map
            .source_of(Tick::new(mid))
            .map_or(src_low.get(), Tick::get);
        let reached = if rising { at >= target } else { at <= target };
        if reached {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    (lo - offset.get()) as f64 / TICKS_PER_SECOND as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_doc::{Doc, at, video};
    use concat_doc::model::{LaneId, Speed};

    const SR: u32 = 16_000;

    fn silence_samples(seconds: f64) -> Vec<f32> {
        vec![0.0; (seconds * f64::from(SR)).round() as usize]
    }

    fn tone_samples(seconds: f64, amplitude: f32) -> Vec<f32> {
        let count = (seconds * f64::from(SR)).round() as usize;
        (0..count)
            .map(|n| {
                let phase = n as f32 * 440.0 * std::f32::consts::TAU / SR as f32;
                phase.sin() * amplitude
            })
            .collect()
    }

    fn doc_with_clip(duration_secs: f64, start_secs: f64) -> (Doc, SequenceId, LaneId, ItemId) {
        let mut doc = Doc::new();
        let media = doc.media(video("/talk.mp4", duration_secs));
        let sequence = doc.model().view.showing.expect("a timeline");
        let lane = doc
            .model()
            .lanes
            .index()
            .of(sequence)
            .next()
            .expect("a lane")
            .0;
        let clip = doc.item(Command::AddClip {
            media,
            lane,
            start: at(start_secs),
            ripple: false,
        });
        (doc, sequence, lane, clip)
    }

    fn lane_spans(doc: &Doc, lane: LaneId) -> Vec<(f64, f64)> {
        doc.model()
            .items
            .index()
            .on_lane(lane)
            .map(|(_, start, end)| (start.display_seconds(), end.display_seconds()))
            .collect()
    }

    #[test]
    fn presets_match_expected_thresholds_and_gaps() {
        let tight = SilenceOptions::from_preset(SilencePreset::Tight);
        let natural = SilenceOptions::from_preset(SilencePreset::Natural);
        let loose = SilenceOptions::from_preset(SilencePreset::Loose);
        assert!((tight.threshold_db - (-30.0)).abs() < 1e-6);
        assert!((tight.min_silence_secs - 0.20).abs() < 1e-6);
        assert!((natural.threshold_db - (-34.0)).abs() < 1e-6);
        assert!((natural.min_silence_secs - 0.35).abs() < 1e-6);
        assert!((loose.threshold_db - (-40.0)).abs() < 1e-6);
        assert!((loose.min_silence_secs - 0.60).abs() < 1e-6);
        assert_eq!(SilenceOptions::default(), natural);
    }

    #[test]
    fn detects_nothing_in_all_silent_audio() {
        let samples = silence_samples(3.0);
        let spans = detect_speech_spans(&samples, SR, SilenceOptions::default());
        assert!(spans.is_empty(), "expected no speech spans, got {spans:?}");
    }

    #[test]
    fn detects_single_full_span_in_all_speech_audio() {
        let samples = tone_samples(2.0, 0.5);
        let spans = detect_speech_spans(&samples, SR, SilenceOptions::default());
        assert_eq!(spans.len(), 1);
        assert!(spans[0].start.abs() < 1e-6);
        assert!((spans[0].end - 2.0).abs() < 1e-3);
    }

    #[test]
    fn detects_alternating_speech_and_silence_with_padding() {
        let mut samples = Vec::new();
        samples.extend(silence_samples(1.0));
        samples.extend(tone_samples(1.0, 0.5));
        samples.extend(silence_samples(1.0));
        samples.extend(tone_samples(1.0, 0.5));
        samples.extend(silence_samples(1.0));

        let opts = SilenceOptions::default();
        let spans = detect_speech_spans(&samples, SR, opts);
        assert_eq!(spans.len(), 2, "got {spans:?}");
        assert!((spans[0].start - 0.94).abs() < 0.03, "{:?}", spans[0]);
        assert!((spans[0].end - 2.08).abs() < 0.03, "{:?}", spans[0]);
        assert!((spans[1].start - 2.94).abs() < 0.03, "{:?}", spans[1]);
        assert!((spans[1].end - 4.08).abs() < 0.03, "{:?}", spans[1]);
    }

    #[test]
    fn rejects_short_clicks_below_min_speech() {
        let mut samples = Vec::new();
        samples.extend(silence_samples(0.5));
        samples.extend(tone_samples(0.04, 0.8)); // 40 ms click < 120 ms min_speech_secs
        samples.extend(silence_samples(0.5));
        samples.extend(tone_samples(0.6, 0.5));
        samples.extend(silence_samples(0.5));

        let spans = detect_speech_spans(&samples, SR, SilenceOptions::default());
        assert_eq!(spans.len(), 1, "click should be rejected: {spans:?}");
        assert!(spans[0].start > 0.85, "{:?}", spans[0]);
    }

    #[test]
    fn merges_short_pauses_below_min_silence() {
        let mut samples = Vec::new();
        samples.extend(silence_samples(0.5));
        samples.extend(tone_samples(0.5, 0.5));
        samples.extend(silence_samples(0.20)); // shorter than Natural 0.35 s min_silence
        samples.extend(tone_samples(0.5, 0.5));
        samples.extend(silence_samples(0.5));

        let spans = detect_speech_spans(&samples, SR, SilenceOptions::default());
        assert_eq!(spans.len(), 1, "short pause should merge: {spans:?}");
        assert!((spans[0].start - 0.44).abs() < 0.03);
        assert!((spans[0].end - 1.78).abs() < 0.03);
    }

    #[test]
    fn applies_ripple_silence_cut_commands_to_real_model() {
        let (mut doc, sequence, lane, clip) = doc_with_clip(10.0, 0.0);
        // Add a trailing clip right after to verify ripple closes it up cleanly.
        let trailing_media = doc.media(video("/outro.mp4", 2.0));
        let trailing = doc.item(Command::AddClip {
            media: trailing_media,
            lane,
            start: at(10.0),
            ripple: false,
        });

        let spans = [
            SpeechSpan {
                start: 1.0,
                end: 3.0,
            },
            SpeechSpan {
                start: 5.0,
                end: 8.0,
            },
        ];
        let plan = plan_cut_silence(doc.model(), sequence, clip, &spans, true).expect("plan");
        assert_eq!(plan.kept_spans.len(), 2);
        assert!((plan.removed_seconds - 5.0).abs() < 1e-6);
        assert!(!plan.commands.is_empty());

        doc.apply(Command::Batch {
            commands: plan.commands,
        });

        let after = lane_spans(&doc, lane);
        assert_eq!(
            after.len(),
            3,
            "expected 2 speech slices + trailing clip: {after:?}"
        );
        assert!((after[0].0 - 0.0).abs() < 1e-6);
        assert!((after[0].1 - 2.0).abs() < 1e-6);
        assert!((after[1].0 - 2.0).abs() < 1e-6);
        assert!((after[1].1 - 5.0).abs() < 1e-6);
        assert!((after[2].0 - 5.0).abs() < 1e-6);
        assert!((after[2].1 - 7.0).abs() < 1e-6);
        let trailing_item = doc.model().items.get(trailing).expect("trailing kept");
        assert!((trailing_item.start.display_seconds() - 5.0).abs() < 1e-6);
    }

    #[test]
    fn applies_non_ripple_silence_cut_preserving_positions() {
        let (mut doc, sequence, lane, clip) = doc_with_clip(10.0, 2.0);
        let spans = [
            SpeechSpan {
                start: 1.0,
                end: 3.0,
            },
            SpeechSpan {
                start: 5.0,
                end: 8.0,
            },
        ];
        let plan = plan_cut_silence(doc.model(), sequence, clip, &spans, false).expect("plan");
        for command in plan.commands {
            doc.apply(command);
        }

        let after = lane_spans(&doc, lane);
        assert_eq!(after.len(), 2, "{after:?}");
        assert!((after[0].0 - 3.0).abs() < 1e-6);
        assert!((after[0].1 - 5.0).abs() < 1e-6);
        assert!((after[1].0 - 7.0).abs() < 1e-6);
        assert!((after[1].1 - 10.0).abs() < 1e-6);
    }

    #[test]
    fn removes_all_silent_clip_and_leaves_all_speech_clip_untouched() {
        let (mut doc, sequence, lane, clip) = doc_with_clip(6.0, 0.0);
        let full = plan_cut_silence(
            doc.model(),
            sequence,
            clip,
            &[SpeechSpan {
                start: 0.0,
                end: 6.0,
            }],
            true,
        )
        .expect("full speech plan");
        assert!(full.commands.is_empty());
        assert!(full.removed_seconds.abs() < 1e-6);

        let empty = plan_cut_silence(doc.model(), sequence, clip, &[], true).expect("silent plan");
        assert_eq!(empty.commands.len(), 1);
        assert!((empty.removed_seconds - 6.0).abs() < 1e-6);
        for command in empty.commands {
            doc.apply(command);
        }
        assert!(lane_spans(&doc, lane).is_empty());
    }

    #[test]
    fn maps_source_spans_through_clip_speed() {
        let (mut doc, sequence, lane, clip) = doc_with_clip(10.0, 0.0);
        // Double speed: 10 s of source plays in 5 s on the timeline.
        doc.apply(Command::SetClipSpeed {
            item: clip,
            speed: Speed::new(2, 1).expect("2x"),
            ripple: false,
        });
        let spans = [
            SpeechSpan {
                start: 2.0,
                end: 4.0,
            },
            SpeechSpan {
                start: 6.0,
                end: 10.0,
            },
        ];
        let plan = plan_cut_silence(doc.model(), sequence, clip, &spans, true).expect("speed plan");
        assert_eq!(plan.kept_spans.len(), 2);
        assert!((plan.kept_spans[0].start - 1.0).abs() < 1e-6);
        assert!((plan.kept_spans[0].end - 2.0).abs() < 1e-6);
        assert!((plan.kept_spans[1].start - 3.0).abs() < 1e-6);
        assert!((plan.kept_spans[1].end - 5.0).abs() < 1e-6);
        assert!((plan.removed_seconds - 2.0).abs() < 1e-6);

        doc.apply(Command::Batch {
            commands: plan.commands,
        });
        let after = lane_spans(&doc, lane);
        assert_eq!(after.len(), 2, "{after:?}");
        assert!((after[0].0 - 0.0).abs() < 1e-6);
        assert!((after[0].1 - 1.0).abs() < 1e-6);
        assert!((after[1].0 - 1.0).abs() < 1e-6);
        assert!((after[1].1 - 3.0).abs() < 1e-6);
    }
}
