// SPDX-License-Identifier: AGPL-3.0-or-later

//! AI assistant backend for caption cleanup, automatic keyword highlighting, and
//! short-form video hook and B-roll suggestions.
//!
//! Supports both the Google Gemini REST API (default: `gemini-2.5-flash-lite`) and
//! OpenAI-compatible Chat Completions APIs (OpenAI, DeepSeek, OpenRouter, or a
//! self-hosted team proxy server).

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::captions::Heard;

/// Default Google Gemini API base URL.
pub const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com";

/// Default OpenAI-compatible API base URL.
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com";

/// Maximum response payload accepted from an LLM provider (8 MiB).
const MAX_RESPONSE_BYTES: u64 = 8 * 1024 * 1024;

/// System prompt instructing the LLM how to clean words and mark attention keywords.
const CLEANUP_SYSTEM_PROMPT: &str = concat!(
    "You are a precision short-form video caption editor (TikTok, Instagram Reels, ",
    "YouTube Shorts). Fix transcription typos, capitalization, punctuation, and natural ",
    "Indonesian/slang spelling while keeping a strict 1-to-1 match with every input word ",
    "index `i`. Never merge, split, drop, or reorder indices. Mark 15-25% of the most ",
    "attention-grabbing words (numbers, bold promises, strong verbs, pain points, hooks, ",
    "key benefits) with `\"keyword\": true`, and all other words with `\"keyword\": false`. ",
    "Return ONLY valid JSON with shape: ",
    "{\"words\": [{\"i\": 0, \"text\": \"...\", \"keyword\": false}]}",
);

/// System prompt instructing the LLM how to suggest short-form hooks and B-roll cues.
const CREATIVE_SYSTEM_PROMPT: &str = concat!(
    "You are a short-form video creative director optimizing retention for TikTok, ",
    "Instagram Reels, and YouTube Shorts. Respond in the requested language. ",
    "Return ONLY valid JSON with exact keys: ",
    "{\"hooks\":[{\"hook_text\":\"...\",\"angle\":\"...\",\"reason\":\"...\"}],",
    "\"broll_cues\":[{\"start_secs\":0.0,\"end_secs\":2.5,\"visual_idea\":\"...\",",
    "\"overlay_text\":\"...\",\"sfx_hint\":\"...\"}],\"pacing_tip\":\"...\"}. ",
    "Provide 3 punchy opening hooks (first 1-3s), 3-6 timestamped B-roll cues covering ",
    "key moments within the video duration, and 1 actionable pacing_tip.",
);

/// Supported LLM provider protocol.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AiProvider {
    /// Google Gemini REST API (`generateContent`).
    #[default]
    Gemini,
    /// OpenAI-compatible Chat Completions API (OpenAI, DeepSeek, OpenRouter, or team proxy).
    OpenAiCompatible,
}

/// Configuration for calling an AI assistant provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiConfig {
    /// Protocol used to communicate with the model endpoint.
    pub provider: AiProvider,
    /// Provider API key supplied by the user at runtime.
    pub api_key: String,
    /// Model identifier; falls back to [`default_model`] if blank.
    pub model: String,
    /// Optional base URL override (for example OpenRouter, DeepSeek, or a team proxy).
    pub base_url: Option<String>,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            provider: AiProvider::Gemini,
            api_key: String::new(),
            model: default_model(AiProvider::Gemini).to_owned(),
            base_url: None,
        }
    }
}

/// Output of AI caption cleanup and keyword highlighting.
#[derive(Clone, Debug, PartialEq)]
pub struct CleanupResult {
    /// Cleaned stretches with every original word timestamp preserved.
    pub heard: Vec<Heard>,
    /// Total number of words flagged as high-impact keywords.
    pub keywords_marked: usize,
    /// Number of words whose text was corrected from the input transcript.
    pub words_fixed: usize,
}

/// An opening hook suggestion for the first seconds of a short-form edit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookIdea {
    /// Spoken or on-screen hook text.
    pub hook_text: String,
    /// Creative angle (for example `"curiosity"`, `"pain-point"`, or `"bold-claim"`).
    pub angle: String,
    /// Why this hook helps hold viewer retention.
    pub reason: String,
}

/// A timestamped B-roll, overlay text, and SFX cue for a beat in the video.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrollCue {
    /// Start timestamp in seconds.
    pub start_secs: f64,
    /// End timestamp in seconds.
    pub end_secs: f64,
    /// Visual shot or B-roll idea to cut in during this window.
    pub visual_idea: String,
    /// Short punchy text overlay to display on screen.
    pub overlay_text: String,
    /// Suggested sound effect (for example `"whoosh"`, `"pop"`, or `"riser"`).
    pub sfx_hint: String,
}

/// Retention-focused creative suggestions for a short-form video.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CreativeSuggestions {
    /// Opening hook variations for the first 1-3 seconds.
    pub hooks: Vec<HookIdea>,
    /// Timestamped B-roll, text overlay, and SFX cues.
    pub broll_cues: Vec<BrollCue>,
    /// Overall pacing and cut-rhythm recommendation.
    pub pacing_tip: String,
}

/// Returns the default fast model identifier for `provider`.
pub fn default_model(provider: AiProvider) -> &'static str {
    match provider {
        AiProvider::Gemini => "gemini-2.5-flash-lite",
        AiProvider::OpenAiCompatible => "gpt-4o-mini",
    }
}

/// Strips optional Markdown code fences and surrounding prose to isolate a JSON value.
pub fn extract_json_block(raw: &str) -> &str {
    let trimmed = raw.trim();
    let candidate = if let Some(fence_start) = trimmed.find("```") {
        let after_open = &trimmed[fence_start + 3..];
        let body = if let Some(newline_pos) = after_open.find('\n') {
            &after_open[newline_pos + 1..]
        } else {
            after_open
        };
        if let Some(fence_end) = body.find("```") {
            body[..fence_end].trim()
        } else {
            body.trim()
        }
    } else {
        trimmed
    };

    if (candidate.starts_with('{') && candidate.ends_with('}'))
        || (candidate.starts_with('[') && candidate.ends_with(']'))
    {
        return candidate;
    }

    let (open, close) = match (candidate.find('{'), candidate.find('[')) {
        (Some(obj), Some(arr)) if arr < obj => (arr, ']'),
        (Some(obj), _) => (obj, '}'),
        (None, Some(arr)) => (arr, ']'),
        (None, None) => return candidate,
    };
    if let Some(end) = candidate.rfind(close)
        && end > open
    {
        return &candidate[open..=end];
    }

    candidate
}

/// Sends a structured JSON completion request to the configured AI provider and returns
/// the extracted JSON payload string.
pub fn complete_json(
    config: &AiConfig,
    system_prompt: &str,
    user_prompt: &str,
) -> Result<String, String> {
    let api_key = config.api_key.trim();
    if api_key.is_empty() {
        return Err("AI API key is empty".to_owned());
    }
    let model = if config.model.trim().is_empty() {
        default_model(config.provider)
    } else {
        config.model.trim()
    };

    match config.provider {
        AiProvider::Gemini => {
            let base = normalize_base_url(config.base_url.as_deref(), DEFAULT_GEMINI_BASE_URL);
            let display_url = if base.ends_with("/v1beta") {
                format!("{base}/models/{model}:generateContent")
            } else {
                format!("{base}/v1beta/models/{model}:generateContent")
            };
            let url = format!("{display_url}?key={api_key}");
            let body = serde_json::json!({
                "systemInstruction": {
                    "parts": [{ "text": system_prompt }]
                },
                "contents": [
                    {
                        "role": "user",
                        "parts": [{ "text": user_prompt }]
                    }
                ],
                "generationConfig": {
                    "responseMimeType": "application/json",
                    "temperature": 0.3
                }
            });
            let response_text = post_json(
                &url,
                &display_url,
                Duration::from_secs(20),
                Duration::from_secs(60),
                &body,
                api_key,
                &|request| request,
            )?;
            let content = extract_gemini_text(&response_text)?;
            Ok(extract_json_block(&content).to_owned())
        }
        AiProvider::OpenAiCompatible => {
            let base = normalize_base_url(config.base_url.as_deref(), DEFAULT_OPENAI_BASE_URL);
            let url = if base.ends_with("/v1") {
                format!("{base}/chat/completions")
            } else {
                format!("{base}/v1/chat/completions")
            };
            let auth = format!("Bearer {api_key}");
            let body = serde_json::json!({
                "model": model,
                "messages": [
                    { "role": "system", "content": system_prompt },
                    { "role": "user", "content": user_prompt }
                ],
                "temperature": 0.3,
                "response_format": { "type": "json_object" }
            });
            let response_text = post_json(
                &url,
                &url,
                Duration::from_secs(20),
                Duration::from_secs(60),
                &body,
                api_key,
                &|request| request.set("Authorization", &auth),
            )?;
            let content = extract_openai_text(&response_text)?;
            Ok(extract_json_block(&content).to_owned())
        }
    }
}

/// Uses the configured LLM to fix ASR typos/slang and flag 15-25% high-impact words as
/// keywords while preserving every word's exact original timestamps.
pub fn cleanup_and_mark_keywords(
    config: &AiConfig,
    heard: &[Heard],
    language: &str,
) -> Result<CleanupResult, String> {
    let mut numbered_lines = Vec::new();
    let mut index = 0usize;
    for stretch in heard {
        for word in &stretch.words {
            numbered_lines.push(format!("{index}: {}", word.text));
            index += 1;
        }
    }
    if numbered_lines.is_empty() {
        return Ok(CleanupResult {
            heard: heard.to_vec(),
            keywords_marked: 0,
            words_fixed: 0,
        });
    }

    let lang = if language.trim().is_empty() {
        "auto"
    } else {
        language.trim()
    };
    let user_prompt = format!(
        "Language: {lang}\nIndexed words:\n{}",
        numbered_lines.join("\n")
    );
    let raw_json = complete_json(config, CLEANUP_SYSTEM_PROMPT, &user_prompt)?;
    apply_cleanup_json(heard, &raw_json)
}

/// Applies a cleanup JSON payload (`{"words":[{"i":0,"text":"...","keyword":true}]}`) onto
/// `heard`, keeping exact word and stretch timestamps intact.
///
/// Missing or out-of-range indices are handled gracefully without drifting timing.
pub fn apply_cleanup_json(heard: &[Heard], json: &str) -> Result<CleanupResult, String> {
    #[derive(Deserialize)]
    struct WireWord {
        i: usize,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        keyword: Option<bool>,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum WirePayload {
        Wrapped { words: Vec<WireWord> },
        Bare(Vec<WireWord>),
    }

    let slice = extract_json_block(json);
    let payload: WirePayload = serde_json::from_str(slice)
        .map_err(|error| format!("cleanup response is not valid JSON: {error}"))?;
    let entries = match payload {
        WirePayload::Wrapped { words } => words,
        WirePayload::Bare(words) => words,
    };

    let mut updates: HashMap<usize, WireWord> = HashMap::with_capacity(entries.len());
    for entry in entries {
        updates.insert(entry.i, entry);
    }

    let mut updated = heard.to_vec();
    let mut global_idx = 0usize;
    let mut words_fixed = 0usize;
    let mut keywords_marked = 0usize;

    for stretch in &mut updated {
        for word in &mut stretch.words {
            if let Some(entry) = updates.get(&global_idx) {
                if let Some(text) = &entry.text {
                    let cleaned = text.trim();
                    if !cleaned.is_empty() && cleaned != word.text.trim() {
                        word.text = cleaned.to_owned();
                        words_fixed += 1;
                    }
                }
                if let Some(keyword) = entry.keyword {
                    word.keyword = keyword;
                }
            }
            if word.keyword {
                keywords_marked += 1;
            }
            global_idx += 1;
        }
        if !stretch.words.is_empty() {
            stretch.text = stretch
                .words
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
        }
    }

    Ok(CleanupResult {
        heard: updated,
        keywords_marked,
        words_fixed,
    })
}

/// Generates retention-oriented opening hooks, timestamped B-roll/overlay/SFX cues, and a
/// pacing tip for a short-form video based on its timestamped transcript.
pub fn suggest_hooks_and_broll(
    config: &AiConfig,
    heard: &[Heard],
    duration_secs: f64,
    language: &str,
) -> Result<CreativeSuggestions, String> {
    let lines: Vec<String> = heard
        .iter()
        .filter(|s| !s.text.trim().is_empty())
        .map(|s| format!("[{:.1}s - {:.1}s] {}", s.start, s.end, s.text.trim()))
        .collect();
    if lines.is_empty() {
        return Err(
            "transcript is empty; add speech or captions before requesting suggestions".to_owned(),
        );
    }

    let total_secs = if duration_secs.is_finite() && duration_secs > 0.0 {
        duration_secs
    } else {
        heard.last().map_or(18.0, |s| s.end.max(1.0))
    };
    let lang = if language.trim().is_empty() {
        "auto"
    } else {
        language.trim()
    };

    let user_prompt = format!(
        "Language: {lang}\nVideo duration: {total_secs:.1}s\nTimestamped transcript:\n{}",
        lines.join("\n")
    );
    let raw_json = complete_json(config, CREATIVE_SYSTEM_PROMPT, &user_prompt)?;
    parse_creative_suggestions(&raw_json)
}

/// Parses a creative-suggestions JSON payload with resilient defaults for optional fields.
pub fn parse_creative_suggestions(json: &str) -> Result<CreativeSuggestions, String> {
    #[derive(Deserialize, Default)]
    struct WireHook {
        #[serde(default)]
        hook_text: String,
        #[serde(default)]
        angle: String,
        #[serde(default)]
        reason: String,
    }

    #[derive(Deserialize, Default)]
    struct WireBrollCue {
        #[serde(default)]
        start_secs: f64,
        #[serde(default)]
        end_secs: f64,
        #[serde(default)]
        visual_idea: String,
        #[serde(default)]
        overlay_text: String,
        #[serde(default)]
        sfx_hint: String,
    }

    #[derive(Deserialize)]
    struct WireSuggestions {
        #[serde(default)]
        hooks: Vec<WireHook>,
        #[serde(default)]
        broll_cues: Vec<WireBrollCue>,
        #[serde(default)]
        pacing_tip: String,
    }

    let slice = extract_json_block(json);
    let wire: WireSuggestions = serde_json::from_str(slice)
        .map_err(|error| format!("creative suggestions response is not valid JSON: {error}"))?;

    let hooks = wire
        .hooks
        .into_iter()
        .filter_map(|h| {
            let hook_text = h.hook_text.trim().to_owned();
            if hook_text.is_empty() {
                return None;
            }
            Some(HookIdea {
                hook_text,
                angle: h.angle.trim().to_owned(),
                reason: h.reason.trim().to_owned(),
            })
        })
        .collect();

    let broll_cues = wire
        .broll_cues
        .into_iter()
        .filter_map(|c| {
            let visual_idea = c.visual_idea.trim().to_owned();
            let overlay_text = c.overlay_text.trim().to_owned();
            if visual_idea.is_empty() && overlay_text.is_empty() {
                return None;
            }
            let start_secs = if c.start_secs.is_finite() {
                c.start_secs.max(0.0)
            } else {
                0.0
            };
            let end_secs = if c.end_secs.is_finite() {
                c.end_secs.max(start_secs)
            } else {
                start_secs
            };
            Some(BrollCue {
                start_secs,
                end_secs,
                visual_idea,
                overlay_text,
                sfx_hint: c.sfx_hint.trim().to_owned(),
            })
        })
        .collect();

    Ok(CreativeSuggestions {
        hooks,
        broll_cues,
        pacing_tip: wire.pacing_tip.trim().to_owned(),
    })
}

/// Extracts generated text from a Gemini `generateContent` JSON response.
fn extract_gemini_text(json: &str) -> Result<String, String> {
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|error| format!("Gemini response is not valid JSON: {error}"))?;
    let parts = value
        .get("candidates")
        .and_then(serde_json::Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            format!(
                "Gemini response had no content parts: {}",
                extract_api_error(&value)
            )
        })?;
    let joined: String = parts
        .iter()
        .filter_map(|part| part.get("text").and_then(serde_json::Value::as_str))
        .collect();
    if joined.trim().is_empty() {
        return Err("Gemini returned an empty text candidate".to_owned());
    }
    Ok(joined)
}

/// Extracts assistant message content from an OpenAI-compatible Chat Completions JSON response.
fn extract_openai_text(json: &str) -> Result<String, String> {
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|error| format!("OpenAI-compatible response is not valid JSON: {error}"))?;
    let content = value
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            format!(
                "OpenAI-compatible response had no message content: {}",
                extract_api_error(&value)
            )
        })?;
    if content.trim().is_empty() {
        return Err("OpenAI-compatible provider returned empty message content".to_owned());
    }
    Ok(content.to_owned())
}

/// Normalizes an optional base URL without a trailing slash.
fn normalize_base_url<'a>(base_url: Option<&'a str>, default_url: &'a str) -> &'a str {
    base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_url)
        .trim_end_matches('/')
}

/// Shared TLS configuration trusting both Mozilla's shipped roots and the OS trust store.
fn tls_config() -> &'static Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let mut roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let system = rustls_native_certs::load_native_certs();
        if let Some(error) = system.errors.first() {
            log::debug!("ai_assistant: system root certificates were not all read: {error}");
        }
        let _ = roots.add_parsable_certificates(system.certs);
        let config = rustls::ClientConfig::builder_with_provider(
            rustls::crypto::ring::default_provider().into(),
        )
        .with_protocol_versions(&[&rustls::version::TLS12, &rustls::version::TLS13])
        .expect("ring offers cipher suites for TLS 1.2 and 1.3")
        .with_root_certificates(roots)
        .with_no_client_auth();
        Arc::new(config)
    })
}

/// Sends a JSON POST request with proxy routing, system+shipped TLS trust roots, and
/// secret redaction on error paths.
fn post_json(
    url: &str,
    display_url: &str,
    connect: Duration,
    read: Duration,
    body: &serde_json::Value,
    secret_to_redact: &str,
    prepare: &dyn Fn(ureq::Request) -> ureq::Request,
) -> Result<String, String> {
    let payload = serde_json::to_string(body)
        .map_err(|error| format!("could not serialize request JSON: {error}"))?;
    let send = |route: Option<&crate::route::Route>| {
        let mut builder = ureq::AgentBuilder::new()
            .timeout_connect(connect)
            .timeout_read(read)
            .tls_config(Arc::clone(tls_config()));
        if let Some(route) = route {
            builder = builder.proxy(route.proxy.clone());
        }
        let request = prepare(
            builder
                .build()
                .post(url)
                .set("Content-Type", "application/json")
                .set("Accept", "application/json"),
        );
        request.send_string(&payload).map_err(|error| {
            let cause = crate::net::classify(&error, route.is_some());
            Box::new(crate::net::Failure {
                error,
                cause,
                proxy: route.map(|r| r.shown.clone()),
            })
        })
    };

    let response = match crate::route::for_url(url) {
        None => send(None),
        Some(route) => {
            log::debug!(
                "ai_assistant: POST {display_url} through proxy {}",
                route.shown
            );
            match send(Some(&route)) {
                Ok(resp) => Ok(resp),
                Err(failure) if matches!(failure.error, ureq::Error::Status(..)) => Err(failure),
                Err(_) => {
                    log::info!(
                        "ai_assistant: POST {display_url} failed through proxy, retrying directly"
                    );
                    send(None)
                }
            }
        }
    }
    .map_err(|failure| format_failure(display_url, *failure, secret_to_redact))?;

    let mut buf = Vec::new();
    response
        .into_reader()
        .take(MAX_RESPONSE_BYTES)
        .read_to_end(&mut buf)
        .map_err(|error| format!("{display_url} response was cut short: {error}"))?;
    String::from_utf8(buf)
        .map_err(|error| format!("{display_url} response was not valid UTF-8: {error}"))
}

/// Formats an HTTP or transport failure while redacting `secret_to_redact`.
fn format_failure(
    display_url: &str,
    failure: crate::net::Failure,
    secret_to_redact: &str,
) -> String {
    let message = match failure.error {
        ureq::Error::Status(code, response) => {
            let body = response.into_string().unwrap_or_default();
            let detail = serde_json::from_str::<serde_json::Value>(&body)
                .map(|value| extract_api_error(&value))
                .unwrap_or_else(|_| body.chars().take(240).collect());
            format!("{display_url} answered HTTP {code}: {detail}")
        }
        other => {
            let through = failure
                .proxy
                .map(|proxy| format!(" (through proxy {proxy})"))
                .unwrap_or_default();
            format!(
                "{display_url} failed: {}{through}: {other}",
                failure.cause.describe()
            )
        }
    };
    if !secret_to_redact.is_empty() {
        message.replace(secret_to_redact, "[REDACTED]")
    } else {
        message
    }
}

/// Extracts a concise error message from Gemini or OpenAI-compatible JSON error objects.
fn extract_api_error(value: &serde_json::Value) -> String {
    if let Some(msg) = value
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(serde_json::Value::as_str)
    {
        return msg.to_owned();
    }
    if let Some(msg) = value.get("message").and_then(serde_json::Value::as_str) {
        return msg.to_owned();
    }
    value.to_string().chars().take(240).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::captions::HeardWord;

    #[test]
    fn default_config_and_models_match_expected_defaults() {
        let cfg = AiConfig::default();
        assert_eq!(cfg.provider, AiProvider::Gemini);
        assert_eq!(cfg.model, "gemini-2.5-flash-lite");
        assert_eq!(default_model(AiProvider::Gemini), "gemini-2.5-flash-lite");
        assert_eq!(default_model(AiProvider::OpenAiCompatible), "gpt-4o-mini");
    }

    #[test]
    fn extract_json_block_handles_plain_fenced_and_wrapped_prose() {
        assert_eq!(extract_json_block(r#"{"ok": true}"#), r#"{"ok": true}"#);
        assert_eq!(
            extract_json_block("```json\n{\"words\": []}\n```"),
            r#"{"words": []}"#
        );
        assert_eq!(
            extract_json_block("Here is your JSON:\n```JSON\n{\"a\": 1}\n```\nDone!"),
            r#"{"a": 1}"#
        );
        assert_eq!(
            extract_json_block("Sure! {\"pacing_tip\": \"Cut every 2s\"} Hope that helps."),
            r#"{"pacing_tip": "Cut every 2s"}"#
        );
        assert_eq!(extract_json_block("Output: [1, 2, 3] end"), "[1, 2, 3]");
    }

    #[test]
    fn apply_cleanup_json_fixes_typos_marks_keywords_and_preserves_timestamps() {
        let input = vec![
            Heard {
                start: 0.10,
                end: 1.50,
                text: "jangan scrol dulu".to_owned(),
                words: vec![
                    HeardWord {
                        start: 0.10,
                        end: 0.55,
                        text: "jangan".to_owned(),
                        keyword: false,
                    },
                    HeardWord {
                        start: 0.56,
                        end: 1.05,
                        text: "scrol".to_owned(),
                        keyword: false,
                    },
                    HeardWord {
                        start: 1.06,
                        end: 1.50,
                        text: "dulu".to_owned(),
                        keyword: false,
                    },
                ],
            },
            Heard {
                start: 1.60,
                end: 2.80,
                text: "diskon 50persen".to_owned(),
                words: vec![
                    HeardWord {
                        start: 1.60,
                        end: 2.10,
                        text: "diskon".to_owned(),
                        keyword: false,
                    },
                    HeardWord {
                        start: 2.11,
                        end: 2.80,
                        text: "50persen".to_owned(),
                        keyword: false,
                    },
                ],
            },
        ];

        // Index 2 is intentionally omitted and index 99 is out-of-range to test resilience.
        let llm_json = r#"```json
        {
            "words": [
                {"i": 0, "text": "Jangan", "keyword": false},
                {"i": 1, "text": "scroll", "keyword": true},
                {"i": 3, "text": "diskon", "keyword": false},
                {"i": 4, "text": "50%", "keyword": true},
                {"i": 99, "text": "ignored", "keyword": true}
            ]
        }
        ```"#;

        let res = apply_cleanup_json(&input, llm_json).expect("cleanup applied");
        assert_eq!(res.words_fixed, 3, "Jangan, scroll, 50%");
        assert_eq!(res.keywords_marked, 2, "scroll and 50%");

        assert_eq!(res.heard[0].text, "Jangan scroll dulu");
        assert_eq!(res.heard[0].words[1].text, "scroll");
        assert!(res.heard[0].words[1].keyword);
        assert_eq!(res.heard[0].words[2].text, "dulu", "omitted index kept");

        assert_eq!(res.heard[1].text, "diskon 50%");
        assert!(res.heard[1].words[1].keyword);

        // Exact timestamps must be completely unchanged.
        for (orig_seg, new_seg) in input.iter().zip(res.heard.iter()) {
            assert_eq!(orig_seg.start, new_seg.start);
            assert_eq!(orig_seg.end, new_seg.end);
            for (orig_w, new_w) in orig_seg.words.iter().zip(new_seg.words.iter()) {
                assert_eq!(orig_w.start, new_w.start);
                assert_eq!(orig_w.end, new_w.end);
            }
        }
    }

    #[test]
    fn parse_creative_suggestions_handles_complete_and_partial_payloads() {
        let full = r#"```json
        {
            "hooks": [
                {
                    "hook_text": "Masih bayar mahal buat sepatu lari?",
                    "angle": "pain-point",
                    "reason": "Langsung menyentuh masalah audiens di 2 detik pertama."
                }
            ],
            "broll_cues": [
                {
                    "start_secs": 0.0,
                    "end_secs": 2.4,
                    "visual_idea": "Close-up outsole sepatu diaspal basah",
                    "overlay_text": "STOP BAYAR MAHAL",
                    "sfx_hint": "whoosh"
                },
                {
                    "start_secs": 5.0,
                    "end_secs": 3.0,
                    "visual_idea": "Unboxing cepat di meja"
                }
            ],
            "pacing_tip": "Potong jeda napas dan ganti angle setiap 2-3 detik."
        }
        ```"#;

        let parsed = parse_creative_suggestions(full).expect("valid suggestions");
        assert_eq!(parsed.hooks.len(), 1);
        assert_eq!(parsed.hooks[0].angle, "pain-point");
        assert_eq!(parsed.broll_cues.len(), 2);
        assert_eq!(parsed.broll_cues[0].sfx_hint, "whoosh");
        assert_eq!(parsed.broll_cues[0].overlay_text, "STOP BAYAR MAHAL");
        // Missing optional fields default cleanly and end_secs is clamped >= start_secs.
        assert_eq!(parsed.broll_cues[1].start_secs, 5.0);
        assert_eq!(parsed.broll_cues[1].end_secs, 5.0);
        assert_eq!(parsed.broll_cues[1].overlay_text, "");
        assert_eq!(parsed.broll_cues[1].sfx_hint, "");
        assert!(parsed.pacing_tip.contains("2-3 detik"));

        // Minimal payload with missing optional top-level keys.
        let minimal = parse_creative_suggestions("{}").expect("empty object defaults");
        assert!(minimal.hooks.is_empty());
        assert!(minimal.broll_cues.is_empty());
        assert!(minimal.pacing_tip.is_empty());

        assert!(parse_creative_suggestions("not json").is_err());
    }

    #[test]
    fn provider_response_extractors_read_gemini_and_openai_payloads() {
        let gemini = r#"{"candidates":[{"content":{"parts":[{"text":"{\"ok\":true}"}]}}]}"#;
        let gemini_out = extract_gemini_text(gemini).expect("gemini");
        assert_eq!(gemini_out, r#"{"ok":true}"#);

        let openai = r#"{"choices":[{"message":{"content":"{\"ok\":true}"}}]}"#;
        let openai_out = extract_openai_text(openai).expect("openai");
        assert_eq!(openai_out, r#"{"ok":true}"#);

        let err = extract_openai_text(r#"{"error":{"message":"quota exceeded"}}"#)
            .expect_err("error object");
        assert!(err.contains("quota exceeded"), "{err}");
    }
}
