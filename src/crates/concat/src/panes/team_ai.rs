// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Concat contributors

//! Team distribution (startup auto-update prompt with changelog + Team Brand
//! Kit Sync), Preview Safe Zone overlay, Audio Speed Tools (Auto Cut Silence
//! and Auto Ducking BGM), ElevenLabs Pro VO with synced Stabilo captions, and
//! the AI Caption/Hook Assistant.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use concat_core::Halt;
use concat_doc::commands::{CaptionEdit, Command};
use concat_doc::model::{ItemId, MediaId, MediaOrigin};
use concat_host::ai_assistant::{
    self, AiConfig, AiProvider, CleanupResult, CreativeSuggestions,
};
use concat_host::auto_duck::{self, DuckOptions, DuckPlan};
use concat_host::auto_silence::{self, SilenceOptions, SilencePlan, SilencePreset};
use concat_host::brand_kit::{self, BrandKitSyncReport};
use concat_host::caption_styles;
use concat_host::captions::{
    CAPTION_OFFSETS, CAPTION_SIZES, Heard, HeardWord, caption_rows, heard_cues, place_captions,
};
use concat_host::elevenlabs::{self, ElevenLabsVoice, GeneratedVo, SpeechRequest, VoiceSettings};
use concat_host::media::{self, MediaSummary};
use concat_host::updates::{self, Installed, Release, Version};
use slint::{ModelRc, SharedString, VecModel};

use crate::doc_view;
use crate::host::{on_ui, spawn_long, spawn_long_in_project};
use crate::panes::Msg;
use crate::panes::captions::fitted_caption_look;
use crate::panes::settings::{fixed_note, quit_for_switch};
use crate::safe_zone::{self, SafeZoneGuide};
use crate::studio::Studio;
use crate::ui::{App, TeamAi};

/// Everything that can happen to [`TeamAiPane`].
#[derive(Debug)]
pub enum TeamAiMsg {
    /// Restores persisted Team & AI settings on startup; checks for updates
    /// when `check_updates` is true (skipped during CI smoke runs).
    Restore {
        /// Whether to perform the silent startup release & brand kit check.
        check_updates: bool,
    },
    /// Opens the Team & AI Studio modal.
    Open,
    /// Closes the Team & AI Studio modal.
    Close,
    /// Switches the active tab in the Team & AI Studio modal.
    TabChanged(i32),

    // ── Auto-Update Prompt ──
    /// Triggers an update check (silent on startup, verbose when requested).
    CheckUpdates {
        /// Whether the user explicitly pressed "Cek Update".
        manual: bool,
    },
    /// Result of checking GitHub Releases or the custom update server.
    UpdatesChecked {
        /// Whether the check was initiated manually.
        manual: bool,
        /// The fetched releases or failure message.
        result: Result<Vec<Release>, String>,
    },
    /// Starts downloading and installing the offered update in 1 click.
    InstallUpdate,
    /// Cancels an in-flight update download.
    CancelUpdate,
    /// Updates the download progress bar in megabytes.
    UpdateProgress {
        /// Megabytes downloaded so far.
        fetched: f32,
        /// Total megabytes to download, or 0 if unknown.
        total: f32,
    },
    /// Update download and installation finished.
    UpdateFinished {
        /// Version that was targeted.
        version: Version,
        /// Outcome of installation.
        result: Result<Installed, Halt>,
    },
    /// Dismisses the startup update prompt until the next launch.
    DismissUpdate,

    // ── Safe Zone Guide Overlay ──
    /// Changes the active Safe Zone overlay mode (Off / TikTok / Reels / Shorts).
    SafeZoneChanged(i32),

    // ── Team Brand Kit Sync & Server Settings ──
    /// Edits the optional custom update server URL.
    UpdateServerEdited(String),
    /// Edits the Team Brand Kit `brand-kit.json` URL.
    BrandKitUrlEdited(String),
    /// Starts syncing the Team Brand Kit from the configured URL.
    SyncBrandKit,
    /// Result of syncing the Team Brand Kit.
    BrandKitSynced(Result<BrandKitSyncReport, String>),

    // ── ElevenLabs Pro VO ──
    /// Edits the local ElevenLabs API key.
    ElevenLabsKeyEdited(String),
    /// Edits the optional ElevenLabs proxy base URL.
    ElevenLabsBaseEdited(String),
    /// Edits the ElevenLabs model id.
    ElevenLabsModelEdited(String),
    /// Edits the VO script text.
    VoScriptEdited(String),
    /// Fetches available ElevenLabs voices.
    VoLoadVoices,
    /// Result of fetching ElevenLabs voices.
    VoVoicesLoaded(Result<Vec<ElevenLabsVoice>, String>),
    /// Selects a voice row from the ElevenLabs list.
    VoVoiceChanged(i32),
    /// Toggles automatic synced Stabilo subtitles after VO generation.
    VoAutoStabiloToggled(bool),
    /// Generates VO audio with word timestamps via ElevenLabs.
    VoGenerate,
    /// Result of ElevenLabs VO generation and media probing.
    VoGenerated {
        /// Timeline landing position in seconds.
        at: f64,
        /// Whether to also place synced Stabilo captions.
        auto_stabilo: bool,
        /// Generated audio, timestamps, and probed media summary.
        result: Result<(GeneratedVo, MediaSummary), String>,
    },

    // ── AI Caption Cleanup & Hook / B-Roll Assistant ──
    /// Changes the AI provider (0 Gemini, 1 OpenAI-Compatible).
    AiProviderChanged(i32),
    /// Edits the local AI API key.
    AiKeyEdited(String),
    /// Edits the AI model override.
    AiModelEdited(String),
    /// Edits the optional AI base URL override.
    AiBaseEdited(String),
    /// Runs AI typo cleanup + auto-keyword marking on timeline captions.
    AiCleanupCaptions,
    /// Result of AI caption cleanup.
    AiCleanupDone {
        /// Ordered caption clip IDs corresponding to the input stretches.
        item_ids: Vec<ItemId>,
        /// Cleanup outcome.
        result: Result<CleanupResult, String>,
    },
    /// Runs AI Hook (3s) & B-Roll suggestions on timeline captions.
    AiSuggestHooks,
    /// Result of AI Hook & B-Roll analysis.
    AiHooksDone(Result<CreativeSuggestions, String>),

    // ── Audio Speed Tools ──
    /// Changes the Auto Cut Silence preset (0 Tight, 1 Natural, 2 Loose).
    SilencePresetChanged(i32),
    /// Changes the Auto Ducking depth (0 = -10 dB, 1 = -14 dB, 2 = -18 dB).
    DuckDepthChanged(i32),
    /// Runs 1-click Auto Cut Silence on `clip_id` (or the selected clip).
    RunAutoSilence {
        /// Specific clip id from context menu, or `None` for selection.
        clip_id: Option<String>,
        /// Optional preset override.
        preset: Option<SilencePreset>,
    },
    /// Result of Auto Cut Silence analysis.
    AutoSilenceDone(Result<SilencePlan, String>),
    /// Runs 1-click Auto Ducking BGM on `clip_id` (or the selected clip).
    RunAutoDuck {
        /// Specific BGM clip id from context menu, or `None` for selection.
        clip_id: Option<String>,
    },
    /// Result of Auto Ducking BGM analysis.
    AutoDuckDone(Result<DuckPlan, String>),
}

/// Controller state for [`TeamAi`].
pub struct TeamAiPane {
    /// Whether the Team & AI Studio modal is open.
    pub open: bool,
    /// Active tab index in Team & AI Studio.
    pub tab: i32,

    // ── Startup Update Prompt ──
    /// Whether the startup update modal is open.
    pub update_open: bool,
    /// Latest available newer release offered to the user.
    pub pending_update: Option<Release>,
    /// In-flight update download `(fetched_mb, total_mb)`.
    update_install: Option<(f32, f32)>,
    /// Stop flag for an in-flight update download.
    update_cancel: Arc<AtomicBool>,

    // ── Safe Zone ──
    /// Active safe zone guide overlay.
    pub safe_zone: SafeZoneGuide,

    // ── Brand Kit ──
    /// Whether a Brand Kit sync is currently running.
    pub brand_syncing: bool,
    /// Human-readable status of the last Brand Kit sync.
    pub brand_status: String,

    // ── ElevenLabs VO ──
    /// Script typed for ElevenLabs VO generation.
    pub vo_script: String,
    /// Loaded ElevenLabs voices.
    pub vo_voices: Vec<ElevenLabsVoice>,
    /// Selected row index in [`Self::vo_voices`].
    pub vo_voice_index: usize,
    /// Whether to automatically place synced Stabilo captions with the VO.
    pub vo_auto_stabilo: bool,
    /// Whether voices are currently being fetched.
    pub vo_loading_voices: bool,
    /// Whether VO audio is currently being generated.
    pub vo_generating: bool,
    /// Status or error line for ElevenLabs VO.
    pub vo_status: String,

    // ── AI Assistant ──
    /// Whether an AI cleanup or hook request is in flight.
    pub ai_busy: bool,
    /// Status or error line for the AI assistant.
    pub ai_status: String,
    /// Formatted Hook & B-Roll suggestions for display.
    pub ai_output: String,

    // ── Audio Speed Tools ──
    /// Whether Auto Cut Silence or Auto Ducking is currently analyzing audio.
    pub audio_busy: bool,
    /// Status line for Audio Speed Tools.
    pub audio_status: String,
    /// Preset index for Auto Cut Silence (0 Tight, 1 Natural, 2 Loose).
    pub silence_preset: i32,
    /// Depth index for Auto Ducking (0 = -10 dB, 1 = -14 dB, 2 = -18 dB).
    pub duck_depth: i32,
}

impl Default for TeamAiPane {
    fn default() -> Self {
        Self {
            open: false,
            tab: 0,
            update_open: false,
            pending_update: None,
            update_install: None,
            update_cancel: Arc::new(AtomicBool::new(false)),
            safe_zone: SafeZoneGuide::Off,
            brand_syncing: false,
            brand_status: String::new(),
            vo_script: String::new(),
            vo_voices: Vec::new(),
            vo_voice_index: 0,
            vo_auto_stabilo: true,
            vo_loading_voices: false,
            vo_generating: false,
            vo_status: String::new(),
            ai_busy: false,
            ai_status: String::new(),
            ai_output: String::new(),
            audio_busy: false,
            audio_status: String::new(),
            silence_preset: 0,
            duck_depth: 1,
        }
    }
}

impl TeamAiPane {
    /// Applies one [`TeamAiMsg`] against `studio`.
    pub fn update(&mut self, msg: TeamAiMsg, studio: &mut Studio) {
        match msg {
            TeamAiMsg::Restore { check_updates } => {
                self.safe_zone = SafeZoneGuide::from_index(studio.prefs.team.safe_zone);
                apply_update_server(&studio.prefs.team.update_server_url);
                if let Some(state) = brand_kit::read_local_state(&studio.host.dirs) {
                    self.brand_status = format!(
                        "Brand Kit {} ({}) tersimpan lokal",
                        state.team_name, state.version
                    );
                }
                if check_updates {
                    self.check_updates(false);
                }
            }
            TeamAiMsg::Open => self.open = true,
            TeamAiMsg::Close => self.open = false,
            TeamAiMsg::TabChanged(index) => self.tab = index.clamp(0, 3),

            TeamAiMsg::CheckUpdates { manual } => {
                apply_update_server(&studio.prefs.team.update_server_url);
                self.check_updates(manual);
            }
            TeamAiMsg::UpdatesChecked { manual, result } => match result {
                Ok(releases) => {
                    let current = Version::current();
                    if let Some(newer) = updates::latest_available(current, &releases).cloned() {
                        self.pending_update = Some(newer);
                        self.update_open = true;
                    } else if manual {
                        studio.notify(
                            &format!("Concat v{current} sudah versi terbaru."),
                            false,
                        );
                    }
                }
                Err(error) => {
                    if manual {
                        studio.notify(&format!("Gagal cek update: {error}"), true);
                    } else {
                        log::debug!("team_ai: startup update check skipped/failed: {error}");
                    }
                }
            },
            TeamAiMsg::InstallUpdate => self.install_update(studio),
            TeamAiMsg::CancelUpdate => self.update_cancel.store(true, Ordering::Relaxed),
            TeamAiMsg::UpdateProgress { fetched, total } => {
                if self.update_install.is_some() {
                    self.update_install = Some((fetched, total));
                }
            }
            TeamAiMsg::UpdateFinished { version, result } => {
                self.update_install = None;
                match result {
                    Ok(Installed::InstallerRunning) => {
                        self.update_open = false;
                        studio.notify(
                            &format!("Installer v{version} dijalankan · Concat menutup untuk update."),
                            false,
                        );
                        quit_for_switch("for a team update", || {});
                    }
                    Ok(Installed::Replaced) => {
                        self.update_open = false;
                        studio.notify(
                            &format!("Versi v{version} terpasang · memulai ulang Concat."),
                            false,
                        );
                        quit_for_switch("for a team update", move || {
                            if let Err(error) = updates::relaunch() {
                                log::warn!("team_ai: relaunch after {version} failed: {error}");
                            }
                        });
                    }
                    Ok(Installed::Opened) => {
                        self.update_open = false;
                        studio.notify(&format!("Paket v{version} dibuka."), false);
                    }
                    Err(Halt::Cancelled) => {}
                    Err(Halt::Failed(error)) => {
                        studio.notify(&format!("Update v{version} gagal: {error}"), true);
                    }
                }
            }
            TeamAiMsg::DismissUpdate => {
                if self.update_install.is_none() {
                    self.update_open = false;
                }
            }

            TeamAiMsg::SafeZoneChanged(index) => {
                self.safe_zone = SafeZoneGuide::from_index(index);
                studio.prefs.team.safe_zone = self.safe_zone.to_index();
                studio.prefs.save(&studio.host.dirs);
            }

            TeamAiMsg::UpdateServerEdited(text) => {
                studio.prefs.team.update_server_url = text;
                apply_update_server(&studio.prefs.team.update_server_url);
                studio.prefs.save(&studio.host.dirs);
            }
            TeamAiMsg::BrandKitUrlEdited(text) => {
                studio.prefs.team.brand_kit_url = text;
                studio.prefs.save(&studio.host.dirs);
            }
            TeamAiMsg::SyncBrandKit => {
                if self.brand_syncing {
                    return;
                }
                self.brand_syncing = true;
                self.brand_status = "Menyinkronkan Brand Kit tim...".to_owned();
                let dirs = studio.host.dirs.clone();
                let url = {
                    let configured = studio.prefs.team.brand_kit_url.trim();
                    if configured.is_empty() {
                        brand_kit::default_brand_kit_url().to_owned()
                    } else {
                        configured.to_owned()
                    }
                };
                spawn_long(
                    move || brand_kit::sync_brand_kit(&dirs, &url),
                    |studio, _, _, result| {
                        studio.handle(Msg::TeamAi(TeamAiMsg::BrandKitSynced(result)));
                    },
                );
            }
            TeamAiMsg::BrandKitSynced(result) => {
                self.brand_syncing = false;
                match result {
                    Ok(report) => {
                        let summary = format!(
                            "Brand Kit {} ({}) sinkron · {} baru, {} cache ({} caption, {} font, {} logo, {} sound)",
                            report.team_name,
                            report.version,
                            report.downloaded,
                            report.skipped,
                            report.caption_styles,
                            report.fonts,
                            report.logos,
                            report.sounds,
                        );
                        self.brand_status = summary.clone();
                        if let Some(default_style) = report.default_caption_style {
                            studio.prefs.caption_look = Some(default_style);
                            studio.prefs.save(&studio.host.dirs);
                        }
                        studio.notify(&summary, false);
                    }
                    Err(error) => {
                        self.brand_status = format!("Gagal sync Brand Kit: {error}");
                        studio.notify(&self.brand_status.clone(), true);
                    }
                }
            }

            TeamAiMsg::ElevenLabsKeyEdited(text) => {
                studio.prefs.team.elevenlabs_api_key = text;
                studio.prefs.save(&studio.host.dirs);
            }
            TeamAiMsg::ElevenLabsBaseEdited(text) => {
                studio.prefs.team.elevenlabs_base_url = text;
                studio.prefs.save(&studio.host.dirs);
            }
            TeamAiMsg::ElevenLabsModelEdited(text) => {
                studio.prefs.team.elevenlabs_model = text;
                studio.prefs.save(&studio.host.dirs);
            }
            TeamAiMsg::VoScriptEdited(text) => self.vo_script = text,
            TeamAiMsg::VoLoadVoices => self.load_elevenlabs_voices(studio),
            TeamAiMsg::VoVoicesLoaded(result) => {
                self.vo_loading_voices = false;
                match result {
                    Ok(voices) => {
                        let saved_id = studio.prefs.team.elevenlabs_voice_id.as_str();
                        self.vo_voice_index = voices
                            .iter()
                            .position(|voice| voice.voice_id == saved_id)
                            .unwrap_or(0);
                        let count = voices.len();
                        self.vo_voices = voices;
                        self.vo_status = format!("{count} voice ElevenLabs siap digunakan.");
                    }
                    Err(error) => {
                        self.vo_status = format!("Gagal memuat voices: {error}");
                        studio.notify(&self.vo_status.clone(), true);
                    }
                }
            }
            TeamAiMsg::VoVoiceChanged(index) => {
                let idx = index.max(0) as usize;
                if let Some(voice) = self.vo_voices.get(idx) {
                    self.vo_voice_index = idx;
                    studio.prefs.team.elevenlabs_voice_id = voice.voice_id.clone();
                    studio.prefs.save(&studio.host.dirs);
                }
            }
            TeamAiMsg::VoAutoStabiloToggled(on) => self.vo_auto_stabilo = on,
            TeamAiMsg::VoGenerate => self.generate_elevenlabs_vo(studio),
            TeamAiMsg::VoGenerated {
                at,
                auto_stabilo,
                result,
            } => {
                self.vo_generating = false;
                match result {
                    Ok((generated, summary)) => {
                        let mut new_media = summary.to_new_media();
                        new_media.origin = Some(MediaOrigin::Speech);
                        let created = studio.apply(Command::AddMedia { media: new_media });
                        let media_id = created.and_then(|id| id.typed::<MediaId>()).or_else(|| {
                            doc_view::media_at_path(studio.committed(), &summary.path)
                                .map(|(id, _)| id)
                        });
                        if let Some(media) = media_id {
                            let clip = studio.apply(Command::AddClipAtFirstFree {
                                media,
                                start: doc_view::tick(at),
                            });
                            let clip_id = clip.and_then(|id| id.typed::<ItemId>());
                            let mut caption_count = 0usize;
                            if auto_stabilo && !generated.heard.is_empty() {
                                caption_count = place_stabilo_captions(
                                    studio,
                                    &generated.heard,
                                    clip_id,
                                    at,
                                );
                            }
                            let msg = if caption_count > 0 {
                                format!(
                                    "VO ElevenLabs ({:.1} dtk, {} karakter) + {} subtitle Stabilo ditambahkan!",
                                    generated.duration_secs,
                                    generated.character_count,
                                    caption_count
                                )
                            } else {
                                format!(
                                    "VO ElevenLabs ({:.1} dtk, {} karakter) masuk timeline!",
                                    generated.duration_secs, generated.character_count
                                )
                            };
                            self.vo_status = msg.clone();
                            studio.notify(&msg, false);
                        }
                    }
                    Err(error) => {
                        self.vo_status = format!("Gagal generate VO: {error}");
                        studio.notify(&self.vo_status.clone(), true);
                    }
                }
            }

            TeamAiMsg::AiProviderChanged(index) => {
                studio.prefs.team.ai_provider = if index == 1 {
                    "openai".to_owned()
                } else {
                    "gemini".to_owned()
                };
                studio.prefs.save(&studio.host.dirs);
            }
            TeamAiMsg::AiKeyEdited(text) => {
                studio.prefs.team.ai_api_key = text;
                studio.prefs.save(&studio.host.dirs);
            }
            TeamAiMsg::AiModelEdited(text) => {
                studio.prefs.team.ai_model = text;
                studio.prefs.save(&studio.host.dirs);
            }
            TeamAiMsg::AiBaseEdited(text) => {
                studio.prefs.team.ai_base_url = text;
                studio.prefs.save(&studio.host.dirs);
            }
            TeamAiMsg::AiCleanupCaptions => self.run_ai_cleanup(studio),
            TeamAiMsg::AiCleanupDone { item_ids, result } => {
                self.ai_busy = false;
                match result {
                    Ok(cleaned) => {
                        let mut edits = Vec::new();
                        for (item, stretch) in item_ids.into_iter().zip(cleaned.heard.iter()) {
                            edits.push(CaptionEdit::SetText {
                                item,
                                text: stretch.text.clone(),
                            });
                            for (word_idx, word) in stretch.words.iter().enumerate() {
                                edits.push(CaptionEdit::SetKeyword {
                                    item,
                                    word: word_idx,
                                    on: word.keyword,
                                });
                            }
                        }
                        if !edits.is_empty() {
                            studio.apply(Command::EditCaptions { edits });
                        }
                        let msg = format!(
                            "AI selesai: {} kata dirapikan, {} kata kunci Stabilo ditandai!",
                            cleaned.words_fixed, cleaned.keywords_marked
                        );
                        self.ai_status = msg.clone();
                        studio.notify(&msg, false);
                    }
                    Err(error) => {
                        self.ai_status = format!("AI Cleanup gagal: {error}");
                        studio.notify(&self.ai_status.clone(), true);
                    }
                }
            }
            TeamAiMsg::AiSuggestHooks => self.run_ai_hooks(studio),
            TeamAiMsg::AiHooksDone(result) => {
                self.ai_busy = false;
                match result {
                    Ok(suggestions) => {
                        self.ai_output = format_creative_suggestions(&suggestions);
                        self.ai_status = format!(
                            "{} ide Hook & {} saran B-Roll siap!",
                            suggestions.hooks.len(),
                            suggestions.broll_cues.len()
                        );
                        studio.notify(&self.ai_status.clone(), false);
                    }
                    Err(error) => {
                        self.ai_status = format!("AI Hook & B-Roll gagal: {error}");
                        studio.notify(&self.ai_status.clone(), true);
                    }
                }
            }

            TeamAiMsg::SilencePresetChanged(index) => self.silence_preset = index.clamp(0, 2),
            TeamAiMsg::DuckDepthChanged(index) => self.duck_depth = index.clamp(0, 2),
            TeamAiMsg::RunAutoSilence { clip_id, preset } => {
                self.run_auto_silence(studio, clip_id, preset);
            }
            TeamAiMsg::AutoSilenceDone(result) => {
                self.audio_busy = false;
                match result {
                    Ok(plan) => {
                        if plan.commands.is_empty() {
                            self.audio_status =
                                "Tidak ada jeda hening yang perlu dipotong.".to_owned();
                            studio.notify(&self.audio_status.clone(), false);
                        } else {
                            let removed = plan.removed_seconds;
                            let kept = plan.kept_spans.len();
                            studio.apply(Command::Batch {
                                commands: plan.commands,
                            });
                            let msg = format!(
                                "Auto Cut Silence selesai: {removed:.2} dtk hening dihapus ({kept} segmen bicara)."
                            );
                            self.audio_status = msg.clone();
                            studio.notify(&msg, false);
                        }
                    }
                    Err(error) => {
                        self.audio_status = format!("Auto Cut Silence gagal: {error}");
                        studio.notify(&self.audio_status.clone(), true);
                    }
                }
            }
            TeamAiMsg::RunAutoDuck { clip_id } => self.run_auto_duck(studio, clip_id),
            TeamAiMsg::AutoDuckDone(result) => {
                self.audio_busy = false;
                match result {
                    Ok(plan) => {
                        if plan.commands.is_empty() {
                            self.audio_status =
                                "Tidak ditemukan segmen suara pembicara/VO di track lain."
                                    .to_owned();
                            studio.notify(&self.audio_status.clone(), false);
                        } else {
                            let regions = plan.speech_regions;
                            let points = plan.points.len();
                            studio.apply(Command::Batch {
                                commands: plan.commands,
                            });
                            let msg = format!(
                                "Auto Ducking BGM selesai: {regions} segmen suara ({points} keyframe volume)."
                            );
                            self.audio_status = msg.clone();
                            studio.notify(&msg, false);
                        }
                    }
                    Err(error) => {
                        self.audio_status = format!("Auto Ducking BGM gagal: {error}");
                        studio.notify(&self.audio_status.clone(), true);
                    }
                }
            }
        }
    }

    /// Publishes this pane's state into the [`TeamAi`] Slint global.
    pub fn publish(&self, app: &App, studio: &Studio) {
        let ui = app.global::<TeamAi>();
        ui.set_open(self.open);
        ui.set_tab(self.tab);

        // ── Startup Update Prompt ──
        ui.set_update_open(self.update_open);
        if let Some(release) = &self.pending_update {
            ui.set_update_version(release.tag.as_str().into());
            ui.set_update_published(release.published.as_str().into());
            ui.set_update_notes(release.notes.as_str().into());
        } else {
            ui.set_update_version(SharedString::default());
            ui.set_update_published(SharedString::default());
            ui.set_update_notes(SharedString::default());
        }
        let installing = self.update_install.is_some();
        ui.set_update_installing(installing);
        let (progress, transferred) = match self.update_install {
            Some((fetched, total)) if total > 0.0 => (
                (fetched / total).clamp(0.0, 1.0),
                format!("{fetched:.1} MB / {total:.1} MB"),
            ),
            Some((fetched, _)) => (0.0, format!("{fetched:.1} MB...")),
            None => (0.0, String::new()),
        };
        ui.set_update_progress(progress);
        ui.set_update_transferred(transferred.into());
        ui.set_update_can_install(!installing && updates::installed_as().is_ok());
        ui.set_update_note(
            updates::installed_as()
                .err()
                .map(fixed_note)
                .unwrap_or_default()
                .into(),
        );

        // ── Safe Zone Overlay ──
        let (frame_w, frame_h) = doc_view::sequence(studio.committed()).map_or((1080, 1920), |s| {
            (s.frame.width.get(), s.frame.height.get())
        });
        ui.set_safe_zone(self.safe_zone.to_index());
        if let Some(m) = safe_zone::margins(self.safe_zone, frame_w, frame_h) {
            ui.set_safe_top(m.top);
            ui.set_safe_bottom(m.bottom);
            ui.set_safe_left(m.left);
            ui.set_safe_right(m.right);
            ui.set_safe_label(self.safe_zone.label().into());
        } else {
            ui.set_safe_label(SharedString::default());
        }

        // ── ElevenLabs VO ──
        let names: Vec<SharedString> = self
            .vo_voices
            .iter()
            .map(|voice| {
                if voice.category.is_empty() {
                    SharedString::from(voice.name.as_str())
                } else {
                    SharedString::from(format!("{} ({})", voice.name, voice.category))
                }
            })
            .collect();
        ui.set_vo_voice_names(ModelRc::new(VecModel::from(names)));
        ui.set_vo_voice_index(self.vo_voice_index as i32);
        ui.set_vo_auto_stabilo(self.vo_auto_stabilo);
        ui.set_vo_loading_voices(self.vo_loading_voices);
        ui.set_vo_generating(self.vo_generating);
        ui.set_vo_status(self.vo_status.as_str().into());
        if ui.get_vo_script().as_str() != self.vo_script.as_str() {
            ui.set_vo_script(self.vo_script.as_str().into());
        }

        // ── AI Assistant ──
        ui.set_ai_busy(self.ai_busy);
        ui.set_ai_status(self.ai_status.as_str().into());
        ui.set_ai_output(self.ai_output.as_str().into());

        // ── Audio Speed Tools ──
        ui.set_audio_busy(self.audio_busy);
        ui.set_audio_status(self.audio_status.as_str().into());
        ui.set_silence_preset(self.silence_preset);
        ui.set_duck_depth(self.duck_depth);

        // ── Team & API Configuration ──
        let team = &studio.prefs.team;
        sync_field(ui.get_update_server_url(), &team.update_server_url, |v| {
            ui.set_update_server_url(v);
        });
        sync_field(ui.get_brand_kit_url(), &team.brand_kit_url, |v| {
            ui.set_brand_kit_url(v);
        });
        ui.set_brand_syncing(self.brand_syncing);
        ui.set_brand_status(self.brand_status.as_str().into());
        sync_field(ui.get_elevenlabs_api_key(), &team.elevenlabs_api_key, |v| {
            ui.set_elevenlabs_api_key(v);
        });
        sync_field(
            ui.get_elevenlabs_base_url(),
            &team.elevenlabs_base_url,
            |v| ui.set_elevenlabs_base_url(v),
        );
        sync_field(ui.get_elevenlabs_model(), &team.elevenlabs_model, |v| {
            ui.set_elevenlabs_model(v);
        });
        ui.set_ai_provider(if team.ai_provider == "openai" { 1 } else { 0 });
        sync_field(ui.get_ai_api_key(), &team.ai_api_key, |v| {
            ui.set_ai_api_key(v);
        });
        sync_field(ui.get_ai_model(), &team.ai_model, |v| ui.set_ai_model(v));
        sync_field(ui.get_ai_base_url(), &team.ai_base_url, |v| {
            ui.set_ai_base_url(v);
        });
    }

    fn check_updates(&mut self, manual: bool) {
        spawn_long(updates::fetch_releases, move |studio, _, _, result| {
            studio.handle(Msg::TeamAi(TeamAiMsg::UpdatesChecked { manual, result }));
        });
    }

    fn install_update(&mut self, studio: &mut Studio) {
        if self.update_install.is_some() {
            return;
        }
        let Some(release) = self.pending_update.clone() else {
            return;
        };
        let kind = match updates::installed_as() {
            Ok(kind) => kind,
            Err(why) => {
                studio.notify(&fixed_note(why), true);
                return;
            }
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.update_cancel = Arc::clone(&cancel);
        self.update_install = Some((0.0, 0.0));
        let folder = updates::folder(&studio.host.dirs);
        let version = release.version;
        spawn_long(
            move || {
                let result = updates::fetch_package(&release, kind)
                    .map_err(Halt::Failed)
                    .and_then(|package| {
                        let mut report = |received: u64, total: u64| {
                            let msg = TeamAiMsg::UpdateProgress {
                                fetched: received as f32 / 1_000_000.0,
                                total: total as f32 / 1_000_000.0,
                            };
                            on_ui(move |studio, _, _| studio.handle(Msg::TeamAi(msg)));
                        };
                        updates::download_package(&package, &folder, &cancel, &mut report)
                    })
                    .and_then(|path| updates::install(&path, kind).map_err(Halt::Failed));
                (version, result)
            },
            |studio, _, _, (version, result)| {
                studio.handle(Msg::TeamAi(TeamAiMsg::UpdateFinished { version, result }));
            },
        );
    }

    fn load_elevenlabs_voices(&mut self, studio: &mut Studio) {
        if self.vo_loading_voices {
            return;
        }
        let api_key = studio.prefs.team.elevenlabs_api_key.trim().to_owned();
        if api_key.is_empty() {
            self.vo_status = "Isi ElevenLabs API Key dulu di tab Team & API.".to_owned();
            return;
        }
        let base_url = non_empty(&studio.prefs.team.elevenlabs_base_url);
        self.vo_loading_voices = true;
        self.vo_status = "Mengambil daftar voice dari ElevenLabs...".to_owned();
        spawn_long(
            move || elevenlabs::list_voices(&api_key, base_url.as_deref()),
            |studio, _, _, result| {
                studio.handle(Msg::TeamAi(TeamAiMsg::VoVoicesLoaded(result)));
            },
        );
    }

    fn generate_elevenlabs_vo(&mut self, studio: &mut Studio) {
        if self.vo_generating {
            return;
        }
        let api_key = studio.prefs.team.elevenlabs_api_key.trim().to_owned();
        if api_key.is_empty() {
            self.vo_status = "Isi ElevenLabs API Key dulu di tab Team & API.".to_owned();
            return;
        }
        let text = self.vo_script.trim().to_owned();
        if text.is_empty() {
            self.vo_status = "Tulis naskah VO terlebih dahulu.".to_owned();
            return;
        }
        let voice_id = self
            .vo_voices
            .get(self.vo_voice_index)
            .map(|voice| voice.voice_id.clone())
            .or_else(|| non_empty(&studio.prefs.team.elevenlabs_voice_id));
        let Some(voice_id) = voice_id else {
            self.vo_status = "Klik Muat Voices lalu pilih voice terlebih dahulu.".to_owned();
            return;
        };
        let Some(project_dir) = studio.session.as_ref().map(|s| s.path().to_owned()) else {
            self.vo_status = "Buka atau buat project dulu sebelum generate VO.".to_owned();
            return;
        };
        let model_id = non_empty(&studio.prefs.team.elevenlabs_model)
            .unwrap_or_else(|| elevenlabs::DEFAULT_MODEL_ID.to_owned());
        let base_url = non_empty(&studio.prefs.team.elevenlabs_base_url);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let output_path: PathBuf = project_dir
            .join("generated")
            .join("elevenlabs")
            .join(format!("vo-{stamp}.mp3"));
        let request = SpeechRequest {
            api_key,
            base_url,
            voice_id,
            text,
            model_id,
            settings: VoiceSettings::default(),
        };
        let at = f64::from(studio.playhead);
        let auto_stabilo = self.vo_auto_stabilo;
        self.vo_generating = true;
        self.vo_status = "Menghasilkan VO profesional via ElevenLabs...".to_owned();
        spawn_long_in_project(
            move || {
                let generated = elevenlabs::generate_vo(&request, &output_path)?;
                let path_str = generated.audio_path.to_string_lossy().into_owned();
                let summary = media::probe(&path_str)?;
                Ok::<_, String>((generated, summary))
            },
            move |studio, _, _, result| {
                studio.handle(Msg::TeamAi(TeamAiMsg::VoGenerated {
                    at,
                    auto_stabilo,
                    result,
                }));
            },
        );
    }

    fn run_ai_cleanup(&mut self, studio: &mut Studio) {
        if self.ai_busy {
            return;
        }
        let Some(config) = ai_config_from_prefs(studio) else {
            self.ai_status = "Isi AI API Key (Gemini / OpenAI) dulu di tab Team & API.".to_owned();
            return;
        };
        let Some(seq_id) = doc_view::showing(studio.committed()) else {
            self.ai_status = "Buka project dengan subtitle di timeline dulu.".to_owned();
            return;
        };
        let rows = caption_rows(studio.committed(), seq_id, None);
        if rows.is_empty() {
            self.ai_status =
                "Belum ada subtitle di timeline. Buat Auto-Captions atau ElevenLabs VO dulu."
                    .to_owned();
            return;
        }
        let item_ids: Vec<ItemId> = rows.iter().map(|row| row.id).collect();
        let heard = caption_rows_to_heard(&rows);
        let language = studio
            .prefs
            .caption_language
            .clone()
            .unwrap_or_else(|| "id".to_owned());
        self.ai_busy = true;
        self.ai_status = "AI sedang merapikan ejaan & menandai kata kunci Stabilo...".to_owned();
        spawn_long_in_project(
            move || ai_assistant::cleanup_and_mark_keywords(&config, &heard, &language),
            move |studio, _, _, result| {
                studio.handle(Msg::TeamAi(TeamAiMsg::AiCleanupDone { item_ids, result }));
            },
        );
    }

    fn run_ai_hooks(&mut self, studio: &mut Studio) {
        if self.ai_busy {
            return;
        }
        let Some(config) = ai_config_from_prefs(studio) else {
            self.ai_status = "Isi AI API Key (Gemini / OpenAI) dulu di tab Team & API.".to_owned();
            return;
        };
        let Some(seq_id) = doc_view::showing(studio.committed()) else {
            self.ai_status = "Buka project dengan subtitle di timeline dulu.".to_owned();
            return;
        };
        let rows = caption_rows(studio.committed(), seq_id, None);
        if rows.is_empty() {
            self.ai_status =
                "Belum ada subtitle di timeline untuk dianalisis Hook & B-Roll.".to_owned();
            return;
        }
        let heard = caption_rows_to_heard(&rows);
        let duration_secs = rows.iter().map(|row| row.end).fold(0.0_f64, f64::max);
        let language = studio
            .prefs
            .caption_language
            .clone()
            .unwrap_or_else(|| "id".to_owned());
        self.ai_busy = true;
        self.ai_status = "AI sedang membuat ide Hook 3 detik & rekomendasi B-Roll...".to_owned();
        spawn_long_in_project(
            move || {
                ai_assistant::suggest_hooks_and_broll(&config, &heard, duration_secs, &language)
            },
            |studio, _, _, result| {
                studio.handle(Msg::TeamAi(TeamAiMsg::AiHooksDone(result)));
            },
        );
    }

    fn run_auto_silence(
        &mut self,
        studio: &mut Studio,
        clip_id: Option<String>,
        preset_override: Option<SilencePreset>,
    ) {
        if self.audio_busy {
            return;
        }
        let Some(seq_id) = doc_view::showing(studio.committed()) else {
            self.audio_status = "Buka project dulu sebelum Auto Cut Silence.".to_owned();
            return;
        };
        let target_str = clip_id.or_else(|| studio.sole_selection());
        let Some(target_str) = target_str else {
            self.audio_status = "Pilih 1 klip video/audio di timeline terlebih dahulu.".to_owned();
            studio.notify(&self.audio_status.clone(), true);
            return;
        };
        let (Some(item_id), Some(clip)) = (
            doc_view::parse::<ItemId>(&target_str),
            studio.clip(&target_str).cloned(),
        ) else {
            return;
        };
        let Some(media) = doc_view::media_of(studio.committed(), &clip).cloned() else {
            self.audio_status = "Klip yang dipilih tidak memiliki file media audio.".to_owned();
            studio.notify(&self.audio_status.clone(), true);
            return;
        };
        let preset = preset_override.unwrap_or(match self.silence_preset {
            0 => SilencePreset::Tight,
            2 => SilencePreset::Loose,
            _ => SilencePreset::Natural,
        });
        let options = SilenceOptions::from_preset(preset);
        let model = studio.committed().clone();
        let media_path = PathBuf::from(media.path);
        self.audio_busy = true;
        self.audio_status = "Menganalisis jeda hening audio...".to_owned();
        spawn_long_in_project(
            move || {
                auto_silence::auto_cut_silence_for_clip(
                    &model,
                    seq_id,
                    item_id,
                    &media_path,
                    options,
                )
            },
            |studio, _, _, result| {
                studio.handle(Msg::TeamAi(TeamAiMsg::AutoSilenceDone(result)));
            },
        );
    }

    fn run_auto_duck(&mut self, studio: &mut Studio, clip_id: Option<String>) {
        if self.audio_busy {
            return;
        }
        let Some(seq_id) = doc_view::showing(studio.committed()) else {
            self.audio_status = "Buka project dulu sebelum Auto Ducking BGM.".to_owned();
            return;
        };
        let target_str = clip_id.or_else(|| studio.sole_selection());
        let Some(target_str) = target_str else {
            self.audio_status = "Pilih klip musik latar (BGM) di timeline dulu.".to_owned();
            studio.notify(&self.audio_status.clone(), true);
            return;
        };
        let (Some(bgm_id), Some(bgm_clip)) = (
            doc_view::parse::<ItemId>(&target_str),
            studio.clip(&target_str).cloned(),
        ) else {
            return;
        };
        let duck_db = match self.duck_depth {
            0 => -10.0,
            2 => -18.0,
            _ => -14.0,
        };
        let mut options = DuckOptions {
            duck_db,
            base_db: auto_duck::linear_to_db(bgm_clip.sound.volume.value.max(1e-4)),
            ..DuckOptions::default()
        };
        if !options.base_db.is_finite() {
            options.base_db = 0.0;
        }
        // Collect all other audible media clips in the active sequence as vocal/dialogue sources.
        let model = studio.committed().clone();
        let mut vocal_sources: Vec<(f64, PathBuf, f64, f64)> = Vec::new();
        for (lane_id, _) in model.lanes.index().of(seq_id) {
            for (other_id, _, _) in model.items.index().on_lane(lane_id) {
                if other_id == bgm_id {
                    continue;
                }
                let Some(other) = model.items.get(other_id) else {
                    continue;
                };
                if other.lane == bgm_clip.lane {
                    continue;
                }
                if let Some(media) = doc_view::media_of(&model, other)
                    && doc_view::has_sound(&model, other)
                {
                    let start_secs = doc_view::start_s(other);
                    let src_start = doc_view::secs(other.offset);
                    let src_dur = doc_view::len_s(other) * doc_view::speed(other).abs();
                    vocal_sources.push((
                        start_secs,
                        PathBuf::from(&media.path),
                        src_start,
                        src_dur.max(0.1),
                    ));
                }
            }
        }
        if vocal_sources.is_empty() {
            self.audio_status =
                "Tidak ada klip suara/VO di track lain untuk memicu Auto Ducking.".to_owned();
            studio.notify(&self.audio_status.clone(), true);
            return;
        }
        self.audio_busy = true;
        self.audio_status = "Mendeteksi aktivitas suara untuk Auto Ducking BGM...".to_owned();
        spawn_long_in_project(
            move || {
                let mut decoded: Vec<(f64, Vec<f32>, u32)> = Vec::new();
                for (tl_start, path, src_start, src_dur) in vocal_sources {
                    if let Ok((samples, rate)) =
                        auto_silence::decode_clip_mono(&path, src_start, src_dur)
                    {
                        decoded.push((tl_start, samples, rate));
                    }
                }
                let refs: Vec<(f64, &[f32], u32)> = decoded
                    .iter()
                    .map(|(tl_start, samples, rate)| (*tl_start, samples.as_slice(), *rate))
                    .collect();
                let intervals = auto_duck::detect_timeline_speech_intervals(&refs, options);
                auto_duck::plan_auto_duck(&model, seq_id, bgm_id, &intervals, options)
            },
            |studio, _, _, result| {
                studio.handle(Msg::TeamAi(TeamAiMsg::AutoDuckDone(result)));
            },
        );
    }
}

fn apply_update_server(raw: &str) {
    updates::set_server_url(non_empty(raw));
}

fn non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn sync_field(current: SharedString, wanted: &str, set: impl FnOnce(SharedString)) {
    if current.as_str() != wanted {
        set(SharedString::from(wanted));
    }
}

fn ai_config_from_prefs(studio: &Studio) -> Option<AiConfig> {
    let team = &studio.prefs.team;
    let api_key = non_empty(&team.ai_api_key)?;
    let provider = if team.ai_provider == "openai" {
        AiProvider::OpenAiCompatible
    } else {
        AiProvider::Gemini
    };
    let model = non_empty(&team.ai_model)
        .unwrap_or_else(|| ai_assistant::default_model(provider).to_owned());
    Some(AiConfig {
        provider,
        api_key,
        model,
        base_url: non_empty(&team.ai_base_url),
    })
}

fn caption_rows_to_heard(rows: &[concat_host::captions::CaptionRow]) -> Vec<Heard> {
    rows.iter()
        .map(|row| Heard {
            start: row.start,
            end: row.end,
            text: row.text.clone(),
            words: row
                .words
                .iter()
                .map(|word| HeardWord {
                    start: word.start.unwrap_or(row.start),
                    end: word.end.unwrap_or(row.end),
                    text: word.text.clone(),
                    keyword: word.keyword,
                })
                .collect(),
        })
        .collect()
}

fn place_stabilo_captions(
    studio: &mut Studio,
    heard: &[Heard],
    clip: Option<ItemId>,
    at: f64,
) -> usize {
    let package = caption_styles::find(&studio.host.dirs, "concat.stabilo")
        .unwrap_or_else(|| caption_styles::classic().clone());
    let base = Some(package.title(1.0));
    let (base, look) = fitted_caption_look(
        studio,
        base,
        CAPTION_OFFSETS[0],
        CAPTION_SIZES[1] * package.size,
    );
    let cues = heard_cues(heard, clip, at, 1.0);
    let count = cues.len();
    if count > 0 {
        let commands: Vec<Command> = place_captions(cues, look, base.as_ref())
            .into_iter()
            .collect();
        studio.apply(Command::Batch { commands });
    }
    count
}

fn format_creative_suggestions(suggestions: &CreativeSuggestions) -> String {
    let mut out = String::new();
    if !suggestions.hooks.is_empty() {
        out.push_str("=== IDE HOOK 3 DETIK PERTAMA ===\n");
        for (idx, hook) in suggestions.hooks.iter().enumerate() {
            out.push_str(&format!(
                "{}. [{}] \"{}\"\n   Kenapa menarik: {}\n",
                idx + 1,
                hook.angle,
                hook.hook_text,
                hook.reason
            ));
        }
    }
    if !suggestions.broll_cues.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("=== SARAN B-ROLL, TEKS & SFX ===\n");
        for cue in &suggestions.broll_cues {
            out.push_str(&format!(
                "- [{:.1}s - {:.1}s] Visual: {}\n",
                cue.start_secs, cue.end_secs, cue.visual_idea
            ));
            if !cue.overlay_text.is_empty() {
                out.push_str(&format!("  Teks pop-up: {}\n", cue.overlay_text));
            }
            if !cue.sfx_hint.is_empty() {
                out.push_str(&format!("  SFX: {}\n", cue.sfx_hint));
            }
        }
    }
    if !suggestions.pacing_tip.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("=== TIPS PACING ===\n{}\n", suggestions.pacing_tip));
    }
    out
}
