// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Concat contributors

//! Auto Ducking BGM: automatically lowers background music smoothly whenever
//! dialogue or voiceover is speaking, and restores it during pauses.

use concat_doc::TickDur;
use concat_doc::commands::{Command, KeyProperty};
use concat_doc::model::{Ease, ItemId, Model, SequenceId};
use serde::{Deserialize, Serialize};

use crate::auto_silence::{SilenceOptions, detect_speech_spans};

/// Minimum time spacing (in seconds) between adjacent ducking keyframes.
///
/// Kept strictly above `concat_doc::commands::HAIR` (1 ms) so consecutive
/// `SetClipKey` commands never overwrite one another.
const MIN_KEY_SPACING_SECS: f64 = 0.002;

/// Minimum click-free ramp duration (in seconds) used if attack or release is zero.
const MIN_RAMP_SECS: f64 = 0.003;

/// Minimum allowed duck level in dB.
const MIN_DUCK_DB: f64 = -40.0;

/// Maximum allowed duck level in dB.
const MAX_DUCK_DB: f64 = -1.0;

/// Minimum speech burst duration (in seconds) used when detecting dialogue for ducking.
const DUCK_MIN_SPEECH_SECS: f64 = 0.10;

/// Smooth cubic Bézier ease-in-out used for ducking attack and release ramps.
const SMOOTH_EASE: Ease = Ease::Bezier {
    x1: 0.42,
    y1: 0.0,
    x2: 0.58,
    y2: 1.0,
};

/// Configuration for automatic BGM ducking.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DuckOptions {
    /// Target ducked volume in dB during speech (clamped to `[-40.0, -1.0]`).
    pub duck_db: f64,
    /// Unducked baseline volume in dB when no speech is active.
    pub base_db: f64,
    /// Speech detector RMS threshold in dBFS used by [`detect_timeline_speech_intervals`].
    pub threshold_db: f32,
    /// Fade-down duration (in seconds) leading into each speech onset.
    pub attack_secs: f64,
    /// Fade-up duration (in seconds) trailing after each speech end.
    pub release_secs: f64,
    /// Maximum pause duration (in seconds) kept ducked between words to prevent pumping.
    pub hold_secs: f64,
}

impl Default for DuckOptions {
    fn default() -> Self {
        Self {
            duck_db: -14.0,
            base_db: 0.0,
            threshold_db: -34.0,
            attack_secs: 0.15,
            release_secs: 0.35,
            hold_secs: 0.45,
        }
    }
}

/// One volume keyframe in a ducking envelope, relative to the BGM clip's start.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DuckPoint {
    /// Time offset in seconds relative to the BGM clip's start.
    pub time_secs: f64,
    /// Target volume in decibels at `time_secs`.
    pub db: f64,
}

/// Planned ducking envelope and `concat-doc` commands for a BGM clip.
#[derive(Clone, Debug, PartialEq)]
pub struct DuckPlan {
    /// Number of merged speech regions overlapping the BGM clip.
    pub speech_regions: usize,
    /// Strictly monotonic ducking keyframes relative to the BGM clip's start.
    pub points: Vec<DuckPoint>,
    /// Ordered `concat-doc` commands that write the ducking volume keyframes.
    pub commands: Vec<Command>,
}

/// Converts a decibel value into linear gain (`10^(db / 20)`).
pub fn db_to_linear(db: f64) -> f64 {
    if !db.is_finite() {
        return 1.0;
    }
    10.0_f64.powf(db / 20.0)
}

/// Converts a linear gain into decibels (`20 * log10(gain)`), floored at `-120.0` dB.
pub fn linear_to_db(gain: f64) -> f64 {
    if !gain.is_finite() || gain <= 1e-6 {
        return -120.0;
    }
    (20.0 * gain.log10()).max(-120.0)
}

/// Computes a strictly monotonic ducking envelope relative to a BGM clip's start.
///
/// Merges speech intervals separated by at most `options.hold_secs`, intersects them with
/// `[clip_start, clip_start + clip_duration]`, merges regions whose release and next attack
/// ramps would overlap, and emits deduplicated `(time_secs, db)` keyframes clamped to
/// `[0.0, clip_duration]`.
pub fn compute_duck_envelope(
    clip_start: f64,
    clip_duration: f64,
    speech_intervals: &[(f64, f64)],
    options: DuckOptions,
) -> Vec<DuckPoint> {
    let (_, points) =
        compute_envelope_with_regions(clip_start, clip_duration, speech_intervals, options);
    points
}

/// Plans `concat-doc` commands to apply an auto-ducking volume envelope to `bgm_item_id`.
///
/// Clears any existing volume keyframes on `bgm_item_id` and writes new linear-gain
/// `KeyProperty::Volume` keyframes on the clip's content time axis (`item.offset + t`).
/// When no speech overlaps the clip, returns an empty command list so the clip is untouched.
pub fn plan_auto_duck(
    model: &Model,
    sequence_id: SequenceId,
    bgm_item_id: ItemId,
    speech_intervals_timeline_secs: &[(f64, f64)],
    options: DuckOptions,
) -> Result<DuckPlan, String> {
    if !model.sequences.contains(sequence_id) {
        return Err(format!("sequence {sequence_id} not found"));
    }
    let item = model
        .items
        .get(bgm_item_id)
        .ok_or_else(|| format!("clip {bgm_item_id} not found"))?;
    let lane = model
        .lanes
        .get(item.lane)
        .ok_or_else(|| format!("lane {} not found", item.lane))?;
    if lane.sequence != sequence_id {
        return Err(format!(
            "clip {bgm_item_id} does not belong to sequence {sequence_id}"
        ));
    }

    let clip_start = item.start.display_seconds();
    let clip_duration = item.len.dur().display_seconds();
    let (speech_regions, points) = compute_envelope_with_regions(
        clip_start,
        clip_duration,
        speech_intervals_timeline_secs,
        options,
    );

    if points.is_empty() {
        return Ok(DuckPlan {
            speech_regions: 0,
            points,
            commands: Vec::new(),
        });
    }

    let mut commands = Vec::with_capacity(points.len() + 1);
    commands.push(Command::ClearClipKeys {
        item: bgm_item_id,
        property: KeyProperty::Volume,
    });

    for (idx, point) in points.iter().enumerate() {
        let delta = TickDur::from_display_seconds(point.time_secs)
            .ok_or_else(|| "ducking keyframe time out of tick range".to_owned())?;
        let at = item
            .offset
            .checked_add(delta)
            .ok_or_else(|| "ducking keyframe tick overflow".to_owned())?;
        let is_ramp = idx > 0 && (point.db - points[idx - 1].db).abs() > 1e-6;
        let ease = if is_ramp { SMOOTH_EASE } else { Ease::LINEAR };
        commands.push(Command::SetClipKey {
            item: bgm_item_id,
            property: KeyProperty::Volume,
            at,
            value: db_to_linear(point.db),
            ease,
        });
    }

    Ok(DuckPlan {
        speech_regions,
        points,
        commands,
    })
}

/// Detects speech intervals across one or more decoded vocal/VO clips and merges them
/// into timeline-absolute `(start_secs, end_secs)` spans.
///
/// Each element of `samples_per_clip` is `(timeline_start_secs, mono_f32_samples, sample_rate)`.
pub fn detect_timeline_speech_intervals(
    samples_per_clip: &[(f64, &[f32], u32)],
    options: DuckOptions,
) -> Vec<(f64, f64)> {
    let hold_secs = if options.hold_secs.is_finite() {
        options.hold_secs.max(0.0)
    } else {
        DuckOptions::default().hold_secs
    };
    let silence_opts = SilenceOptions {
        threshold_db: options.threshold_db,
        min_silence_secs: hold_secs,
        pad_before_secs: 0.0,
        pad_after_secs: 0.0,
        min_speech_secs: DUCK_MIN_SPEECH_SECS,
        ripple: true,
    };

    let mut raw: Vec<(f64, f64)> = Vec::new();
    for &(timeline_start, samples, sample_rate) in samples_per_clip {
        if !timeline_start.is_finite() || samples.is_empty() || sample_rate == 0 {
            continue;
        }
        for span in detect_speech_spans(samples, sample_rate, silence_opts) {
            raw.push((timeline_start + span.start, timeline_start + span.end));
        }
    }

    merge_intervals(&raw, hold_secs)
}

/// Merges sorted finite intervals separated by at most `gap_secs`.
fn merge_intervals(raw: &[(f64, f64)], gap_secs: f64) -> Vec<(f64, f64)> {
    let mut intervals: Vec<(f64, f64)> = raw
        .iter()
        .copied()
        .filter(|(s, e)| s.is_finite() && e.is_finite() && *e > *s)
        .collect();
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));

    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (start, end) in intervals {
        if let Some(last) = merged.last_mut()
            && start - last.1 <= gap_secs
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

/// Shared implementation returning `(merged_speech_region_count, duck_points)`.
fn compute_envelope_with_regions(
    clip_start: f64,
    clip_duration: f64,
    speech_intervals: &[(f64, f64)],
    options: DuckOptions,
) -> (usize, Vec<DuckPoint>) {
    if !clip_start.is_finite() || !clip_duration.is_finite() || clip_duration <= 0.0 {
        return (0, Vec::new());
    }

    let base_db = if options.base_db.is_finite() {
        options.base_db.clamp(-60.0, 24.0)
    } else {
        0.0
    };
    let duck_db = if options.duck_db.is_finite() {
        options.duck_db.clamp(MIN_DUCK_DB, MAX_DUCK_DB)
    } else {
        DuckOptions::default().duck_db
    }
    .min(base_db);
    if (base_db - duck_db).abs() < 1e-6 {
        return (0, Vec::new());
    }

    let attack = if options.attack_secs.is_finite() {
        options.attack_secs.max(0.0)
    } else {
        DuckOptions::default().attack_secs
    };
    let release = if options.release_secs.is_finite() {
        options.release_secs.max(0.0)
    } else {
        DuckOptions::default().release_secs
    };
    let hold = if options.hold_secs.is_finite() {
        options.hold_secs.max(0.0)
    } else {
        DuckOptions::default().hold_secs
    };

    let clip_end = clip_start + clip_duration;
    let held: Vec<(f64, f64)> = merge_intervals(speech_intervals, hold)
        .into_iter()
        .filter_map(|(s, e)| {
            let rel_s = s.max(clip_start) - clip_start;
            let rel_e = e.min(clip_end) - clip_start;
            (rel_e > rel_s).then_some((rel_s, rel_e))
        })
        .collect();
    if held.is_empty() {
        return (0, Vec::new());
    }

    let eff_attack = attack.max(MIN_RAMP_SECS);
    let eff_release = release.max(MIN_RAMP_SECS);

    // Merge adjacent regions whose release and next attack ramps would overlap.
    let mut regions: Vec<(f64, f64)> = Vec::with_capacity(held.len());
    for (start, end) in held {
        if let Some(last) = regions.last_mut()
            && start - last.1 < eff_release + eff_attack
        {
            last.1 = last.1.max(end);
        } else {
            regions.push((start, end));
        }
    }

    let speech_regions = regions.len();
    let mut points: Vec<DuckPoint> = Vec::with_capacity(speech_regions * 4);

    for (t_start, t_end) in regions {
        let t_attack = (t_start - eff_attack).max(0.0);
        if t_start - t_attack > MIN_KEY_SPACING_SECS {
            let duplicate_prev = points
                .last()
                .is_some_and(|prev| t_attack - prev.time_secs <= MIN_KEY_SPACING_SECS);
            if !duplicate_prev {
                points.push(DuckPoint {
                    time_secs: t_attack,
                    db: base_db,
                });
            }
            points.push(DuckPoint {
                time_secs: t_start,
                db: duck_db,
            });
        } else {
            let snapped = if points.is_empty() { 0.0 } else { t_start };
            let can_push = points
                .last()
                .is_none_or(|prev| snapped - prev.time_secs > MIN_KEY_SPACING_SECS);
            if can_push {
                points.push(DuckPoint {
                    time_secs: snapped,
                    db: duck_db,
                });
            }
        }

        let effective_end = if clip_duration - t_end <= MIN_KEY_SPACING_SECS {
            clip_duration
        } else {
            t_end
        };
        let can_push_end = points
            .last()
            .is_none_or(|prev| effective_end - prev.time_secs > MIN_KEY_SPACING_SECS);
        if can_push_end {
            points.push(DuckPoint {
                time_secs: effective_end,
                db: duck_db,
            });
        }

        let t_release = (t_end + eff_release).min(clip_duration);
        let anchor = points.last().map_or(effective_end, |p| p.time_secs);
        if t_release - anchor > MIN_KEY_SPACING_SECS {
            points.push(DuckPoint {
                time_secs: t_release,
                db: base_db,
            });
        }
    }

    (speech_regions, points)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_doc::{Doc, at, long};
    use concat_doc::model::{LaneId, Media, MediaKind};

    const SR: u32 = 16_000;

    fn audio_media(path: &str, seconds: f64) -> Media {
        Media {
            path: path.to_owned(),
            name: path.rsplit('/').next().unwrap_or(path).to_owned(),
            kind: MediaKind::Audio,
            length: Some(long(seconds)),
            has_sound: true,
            ..Media::default()
        }
    }

    fn doc_with_bgm(duration_secs: f64, start_secs: f64) -> (Doc, SequenceId, LaneId, ItemId) {
        let mut doc = Doc::new();
        let media = doc.media(audio_media("/bgm.wav", duration_secs));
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

    fn tone(seconds: f64, amplitude: f32) -> Vec<f32> {
        let count = (seconds * f64::from(SR)).round() as usize;
        (0..count)
            .map(|n| {
                let phase = n as f32 * 300.0 * std::f32::consts::TAU / SR as f32;
                phase.sin() * amplitude
            })
            .collect()
    }

    fn silence(seconds: f64) -> Vec<f32> {
        vec![0.0; (seconds * f64::from(SR)).round() as usize]
    }

    #[test]
    fn no_speech_produces_no_ducking() {
        let points = compute_duck_envelope(0.0, 10.0, &[], DuckOptions::default());
        assert!(points.is_empty());

        let (doc, sequence, _lane, bgm) = doc_with_bgm(10.0, 0.0);
        let plan =
            plan_auto_duck(doc.model(), sequence, bgm, &[], DuckOptions::default()).expect("plan");
        assert_eq!(plan.speech_regions, 0);
        assert!(plan.points.is_empty());
        assert!(plan.commands.is_empty());
    }

    #[test]
    fn single_speech_block_produces_four_clean_ramp_points() {
        let opts = DuckOptions::default();
        let points = compute_duck_envelope(0.0, 10.0, &[(2.0, 5.0)], opts);
        assert_eq!(points.len(), 4, "{points:?}");
        assert!((points[0].time_secs - 1.85).abs() < 1e-6);
        assert!((points[0].db - 0.0).abs() < 1e-6);
        assert!((points[1].time_secs - 2.0).abs() < 1e-6);
        assert!((points[1].db - (-14.0)).abs() < 1e-6);
        assert!((points[2].time_secs - 5.0).abs() < 1e-6);
        assert!((points[2].db - (-14.0)).abs() < 1e-6);
        assert!((points[3].time_secs - 5.35).abs() < 1e-6);
        assert!((points[3].db - 0.0).abs() < 1e-6);
    }

    #[test]
    fn close_speech_blocks_merge_without_pumping() {
        let opts = DuckOptions::default();
        // Gap is 0.30 s < hold_secs (0.45 s), so music stays smoothly ducked across the pause.
        let points = compute_duck_envelope(0.0, 10.0, &[(2.0, 3.0), (3.3, 5.0)], opts);
        assert_eq!(points.len(), 4, "should merge into 4 points: {points:?}");
        assert!((points[0].time_secs - 1.85).abs() < 1e-6);
        assert!((points[1].time_secs - 2.0).abs() < 1e-6);
        assert!((points[2].time_secs - 5.0).abs() < 1e-6);
        assert!((points[3].time_secs - 5.35).abs() < 1e-6);
    }

    #[test]
    fn clamps_cleanly_at_clip_start_and_end_boundaries() {
        let opts = DuckOptions::default();
        // Speech starts right at clip start.
        let at_start = compute_duck_envelope(0.0, 10.0, &[(0.0, 2.0)], opts);
        assert_eq!(at_start.len(), 3, "{at_start:?}");
        assert!(at_start[0].time_secs.abs() < 1e-6);
        assert!((at_start[0].db - (-14.0)).abs() < 1e-6);
        assert!((at_start[1].time_secs - 2.0).abs() < 1e-6);
        assert!((at_start[2].time_secs - 2.35).abs() < 1e-6);
        assert!(at_start[2].db.abs() < 1e-6);

        // Speech runs right to clip end.
        let at_end = compute_duck_envelope(0.0, 10.0, &[(8.0, 10.0)], opts);
        assert_eq!(at_end.len(), 3, "{at_end:?}");
        assert!((at_end[0].time_secs - 7.85).abs() < 1e-6);
        assert!(at_end[0].db.abs() < 1e-6);
        assert!((at_end[1].time_secs - 8.0).abs() < 1e-6);
        assert!((at_end[1].db - (-14.0)).abs() < 1e-6);
        assert!((at_end[2].time_secs - 10.0).abs() < 1e-6);
        assert!((at_end[2].db - (-14.0)).abs() < 1e-6);

        // Speech starts within attack window and ends within release window.
        let tight_bounds = compute_duck_envelope(5.0, 10.0, &[(5.05, 14.90)], opts);
        assert_eq!(tight_bounds.len(), 4, "{tight_bounds:?}");
        assert!(tight_bounds[0].time_secs.abs() < 1e-6);
        assert!((tight_bounds[1].time_secs - 0.05).abs() < 1e-6);
        assert!((tight_bounds[2].time_secs - 9.90).abs() < 1e-6);
        assert!((tight_bounds[3].time_secs - 10.0).abs() < 1e-6);
        assert!(
            tight_bounds
                .windows(2)
                .all(|w| w[1].time_secs > w[0].time_secs)
        );
    }

    #[test]
    fn avoids_overlapping_ramps_when_gap_is_narrow() {
        let opts = DuckOptions {
            hold_secs: 0.10,
            attack_secs: 0.15,
            release_secs: 0.35,
            ..DuckOptions::default()
        };
        // Gap is 0.40 s (> hold 0.10, < release + attack 0.50).
        let points = compute_duck_envelope(0.0, 10.0, &[(1.0, 2.0), (2.4, 3.5)], opts);
        assert!(
            points
                .windows(2)
                .all(|w| w[1].time_secs - w[0].time_secs > MIN_KEY_SPACING_SECS),
            "points must stay strictly monotonic: {points:?}"
        );
        assert_eq!(points.len(), 4, "{points:?}");
    }

    #[test]
    fn applies_ducking_commands_onto_real_model_with_trim_offset() {
        let (mut doc, sequence, _lane, bgm) = doc_with_bgm(20.0, 0.0);
        // Head-trim the BGM clip by 4 s so its content offset is 4 s and timeline start is 4 s.
        doc.apply(Command::TrimClip {
            item: bgm,
            edge: concat_doc::commands::Edge::Head,
            delta: TickDur::from_whole_seconds(4).expect("4s"),
            ripple: false,
        });
        // Seed an old volume keyframe that auto-ducking must replace.
        doc.apply(Command::SetClipKey {
            item: bgm,
            property: KeyProperty::Volume,
            at: at(6.0),
            value: 0.5,
            ease: Ease::LINEAR,
        });

        let opts = DuckOptions::default();
        // BGM now sits on [4.0, 20.0]; dialogue speaks during [6.0, 9.0] on the timeline.
        let plan = plan_auto_duck(doc.model(), sequence, bgm, &[(6.0, 9.0)], opts).expect("plan");
        assert_eq!(plan.speech_regions, 1);
        assert_eq!(plan.points.len(), 4);

        doc.apply(Command::Batch {
            commands: plan.commands,
        });

        let item = doc.model().items.get(bgm).expect("bgm clip");
        let keys = &item.sound.volume.keys;
        assert_eq!(keys.len(), 4, "expected 4 volume keys: {keys:?}");
        // Content offset is 4 s, so relative [1.85, 2.0, 5.0, 5.35] lands at
        // [5.85, 6.0, 9.0, 9.35].
        assert!((keys[0].at.display_seconds() - 5.85).abs() < 1e-6);
        assert!((keys[1].at.display_seconds() - 6.0).abs() < 1e-6);
        assert!((keys[2].at.display_seconds() - 9.0).abs() < 1e-6);
        assert!((keys[3].at.display_seconds() - 9.35).abs() < 1e-6);

        let expected_duck = db_to_linear(-14.0);
        assert!((keys[0].value - 1.0).abs() < 1e-6);
        assert!((keys[1].value - expected_duck).abs() < 1e-6);
        assert!((keys[2].value - expected_duck).abs() < 1e-6);
        assert!((keys[3].value - 1.0).abs() < 1e-6);
    }

    #[test]
    fn detects_and_merges_timeline_speech_intervals_from_clips() {
        let mut clip_a = Vec::new();
        clip_a.extend(silence(0.5));
        clip_a.extend(tone(1.0, 0.5));
        clip_a.extend(silence(0.5));

        let mut clip_b = Vec::new();
        clip_b.extend(tone(0.8, 0.4));
        clip_b.extend(silence(1.0));
        clip_b.extend(tone(0.6, 0.4));

        // clip_a starts at 1.0 s -> speech [1.5, 2.5].
        // clip_b starts at 2.7 s -> speech [2.7, 3.5] (0.2 s gap < hold 0.45 s -> merges!)
        //                           and [4.5, 5.1] (1.0 s gap -> separate region).
        let intervals = detect_timeline_speech_intervals(
            &[(1.0, &clip_a, SR), (2.7, &clip_b, SR)],
            DuckOptions::default(),
        );
        assert_eq!(intervals.len(), 2, "{intervals:?}");
        assert!((intervals[0].0 - 1.5).abs() < 0.05);
        assert!((intervals[0].1 - 3.5).abs() < 0.05);
        assert!((intervals[1].0 - 4.5).abs() < 0.05);
        assert!((intervals[1].1 - 5.1).abs() < 0.05);
    }
}
