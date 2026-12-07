// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! Social-platform safe-zone guide geometry for the programme monitor.
//!
//! Vertical short-form platforms (TikTok, Instagram Reels, YouTube Shorts) place
//! status bars, right-hand engagement buttons, and bottom caption/audio overlays
//! directly over the video frame. This module defines the preset enum and
//! normalized safe-zone margins used to draw a non-interactive overlay guide so
//! editors keep subtitles and key subjects unobstructed.

/// Social-platform UI safe-zone overlay preset for the programme monitor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SafeZoneGuide {
    /// No safe-zone guide shown.
    #[default]
    Off,
    /// TikTok 9:16 vertical feed overlay (top tabs, right action column, bottom caption bar).
    TikTok,
    /// Instagram Reels 9:16 vertical overlay (top header, right actions, bottom handle/audio bar).
    Reels,
    /// YouTube Shorts 9:16 vertical overlay (top chrome, right engagement rail, bottom title bar).
    Shorts,
}

impl SafeZoneGuide {
    /// Converts a UI picker index (`0 = Off, 1 = TikTok, 2 = IG Reels, 3 = YT Shorts`)
    /// into a [`SafeZoneGuide`]. Out-of-range values fall back to [`SafeZoneGuide::Off`].
    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Self::TikTok,
            2 => Self::Reels,
            3 => Self::Shorts,
            _ => Self::Off,
        }
    }

    /// Converts this [`SafeZoneGuide`] back into its UI picker index (`0..=3`).
    pub fn to_index(self) -> i32 {
        match self {
            Self::Off => 0,
            Self::TikTok => 1,
            Self::Reels => 2,
            Self::Shorts => 3,
        }
    }

    /// Short human-readable label for the preset badge and monitor picker.
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::TikTok => "TikTok",
            Self::Reels => "IG Reels",
            Self::Shorts => "YT Shorts",
        }
    }
}

/// Normalized inset margins (`0.0..=1.0` fractions of the video frame) reserved
/// for platform UI overlays. Anything inside the remaining centre rectangle is
/// guaranteed clear of platform controls.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SafeZoneMargins {
    /// Fraction of frame height reserved at the top edge.
    pub top: f32,
    /// Fraction of frame height reserved at the bottom edge.
    pub bottom: f32,
    /// Fraction of frame width reserved at the left edge.
    pub left: f32,
    /// Fraction of frame width reserved at the right edge.
    pub right: f32,
}

/// Returns the normalized UI danger-zone margins for `guide` at the given video
/// frame dimensions, or `None` when `guide` is [`SafeZoneGuide::Off`].
///
/// Vertical frames (`frame_height > frame_width`) use real-world 2025/2026
/// platform 9:16 overlay measurements. Square (`1:1`) and landscape (`16:9`)
/// frames fall back to proportional title-safe margins suitable for horizontal
/// players.
pub fn margins(
    guide: SafeZoneGuide,
    frame_width: u32,
    frame_height: u32,
) -> Option<SafeZoneMargins> {
    if guide == SafeZoneGuide::Off {
        return None;
    }

    let is_portrait = frame_width > 0 && frame_height > frame_width;
    let is_square = frame_width > 0 && frame_width == frame_height;

    let result = if is_portrait {
        match guide {
            SafeZoneGuide::Off => unreachable!(),
            SafeZoneGuide::TikTok => SafeZoneMargins {
                top: 0.11,
                bottom: 0.24,
                left: 0.05,
                right: 0.16,
            },
            SafeZoneGuide::Reels => SafeZoneMargins {
                top: 0.12,
                bottom: 0.22,
                left: 0.05,
                right: 0.15,
            },
            SafeZoneGuide::Shorts => SafeZoneMargins {
                top: 0.10,
                bottom: 0.23,
                left: 0.05,
                right: 0.15,
            },
        }
    } else if is_square {
        match guide {
            SafeZoneGuide::Off => unreachable!(),
            SafeZoneGuide::TikTok => SafeZoneMargins {
                top: 0.08,
                bottom: 0.16,
                left: 0.05,
                right: 0.12,
            },
            SafeZoneGuide::Reels => SafeZoneMargins {
                top: 0.08,
                bottom: 0.15,
                left: 0.05,
                right: 0.11,
            },
            SafeZoneGuide::Shorts => SafeZoneMargins {
                top: 0.08,
                bottom: 0.15,
                left: 0.05,
                right: 0.11,
            },
        }
    } else {
        match guide {
            SafeZoneGuide::Off => unreachable!(),
            SafeZoneGuide::TikTok => SafeZoneMargins {
                top: 0.06,
                bottom: 0.12,
                left: 0.05,
                right: 0.08,
            },
            SafeZoneGuide::Reels => SafeZoneMargins {
                top: 0.06,
                bottom: 0.12,
                left: 0.05,
                right: 0.08,
            },
            SafeZoneGuide::Shorts => SafeZoneMargins {
                top: 0.06,
                bottom: 0.14,
                left: 0.05,
                right: 0.08,
            },
        }
    };

    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guide_index_round_trips_and_handles_out_of_range() {
        let all = [
            SafeZoneGuide::Off,
            SafeZoneGuide::TikTok,
            SafeZoneGuide::Reels,
            SafeZoneGuide::Shorts,
        ];
        for (expected_idx, guide) in all.into_iter().enumerate() {
            assert_eq!(guide.to_index(), expected_idx as i32);
            assert_eq!(SafeZoneGuide::from_index(expected_idx as i32), guide);
            assert!(!guide.label().is_empty());
        }
        assert_eq!(SafeZoneGuide::from_index(-1), SafeZoneGuide::Off);
        assert_eq!(SafeZoneGuide::from_index(99), SafeZoneGuide::Off);
        assert_eq!(SafeZoneGuide::default(), SafeZoneGuide::Off);
    }

    #[test]
    fn portrait_margins_match_platform_overlays() {
        assert_eq!(margins(SafeZoneGuide::Off, 1080, 1920), None);

        let tiktok = margins(SafeZoneGuide::TikTok, 1080, 1920).expect("TikTok margins");
        assert_eq!(
            tiktok,
            SafeZoneMargins {
                top: 0.11,
                bottom: 0.24,
                left: 0.05,
                right: 0.16,
            }
        );

        let reels = margins(SafeZoneGuide::Reels, 1080, 1920).expect("Reels margins");
        assert_eq!(
            reels,
            SafeZoneMargins {
                top: 0.12,
                bottom: 0.22,
                left: 0.05,
                right: 0.15,
            }
        );

        let shorts = margins(SafeZoneGuide::Shorts, 1080, 1920).expect("Shorts margins");
        assert_eq!(
            shorts,
            SafeZoneMargins {
                top: 0.10,
                bottom: 0.23,
                left: 0.05,
                right: 0.15,
            }
        );
    }

    #[test]
    fn landscape_square_and_zero_dimensions_stay_valid() {
        for (w, h) in [(1920, 1080), (1080, 1080), (0, 0), (0, 1920), (1920, 0)] {
            for guide in [
                SafeZoneGuide::TikTok,
                SafeZoneGuide::Reels,
                SafeZoneGuide::Shorts,
            ] {
                let m = margins(guide, w, h).expect("active guide has margins");
                assert!(m.top > 0.0 && m.bottom > 0.0 && m.left > 0.0 && m.right > 0.0);
                assert!(m.top + m.bottom < 0.6, "{guide:?} {w}x{h} vertical: {m:?}");
                assert!(m.left + m.right < 0.6, "{guide:?} {w}x{h} horiz: {m:?}");
            }
        }
    }
}
