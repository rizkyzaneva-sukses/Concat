// SPDX-License-Identifier: AGPL-3.0-or-later

//! ElevenLabs REST API client for generating studio voiceovers with synchronized
//! word-level timestamps.
//!
//! Supports both the official ElevenLabs endpoint ([`DEFAULT_BASE_URL`]) and custom
//! base URLs such as a team proxy server. Generated audio is written atomically and
//! character-level alignment timestamps are grouped into [`crate::captions::Heard`]
//! stretches ready for the caption pipeline.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::captions::{Heard, HeardWord};

/// Default ElevenLabs API base URL.
pub const DEFAULT_BASE_URL: &str = "https://api.elevenlabs.io";

/// Default ElevenLabs multilingual speech synthesis model.
pub const DEFAULT_MODEL_ID: &str = "eleven_multilingual_v2";

/// Pause duration in seconds that forces a new [`Heard`] caption stretch.
const PAUSE_SPLIT_SECS: f64 = 0.6;

/// Maximum number of words placed into a single [`Heard`] caption stretch.
const MAX_SEGMENT_WORDS: usize = 12;

/// Maximum response payload accepted from ElevenLabs (64 MiB).
const MAX_RESPONSE_BYTES: u64 = 64 * 1024 * 1024;

/// Monotonic counter used to avoid collisions between concurrent temp files.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// One voice entry returned by the ElevenLabs `/v1/voices` catalog.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElevenLabsVoice {
    /// Unique ElevenLabs voice identifier.
    pub voice_id: String,
    /// Display name of the voice.
    pub name: String,
    /// Voice category (for example `"premade"`, `"cloned"`, or `"professional"`).
    pub category: String,
    /// Optional URL to a short preview audio sample.
    pub preview_url: Option<String>,
    /// Key-value descriptive labels (accent, gender, age, use case, etc.).
    pub labels: Vec<(String, String)>,
}

/// Synthesis tuning parameters sent in `voice_settings`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct VoiceSettings {
    /// Voice stability in `0.0..=1.0` (higher is steadier; lower is more expressive).
    pub stability: f64,
    /// Similarity boost in `0.0..=1.0` controlling likeness to the source voice.
    pub similarity_boost: f64,
    /// Style exaggeration in `0.0..=1.0`.
    pub style: f64,
    /// Speaking speed multiplier (typically `0.7..=1.2`; default `1.0`).
    pub speed: f64,
    /// Whether to boost speaker clarity and similarity.
    pub use_speaker_boost: bool,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            stability: 0.5,
            similarity_boost: 0.75,
            style: 0.0,
            speed: 1.0,
            use_speaker_boost: true,
        }
    }
}

/// Request parameters for synthesizing a voiceover with timestamps.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeechRequest {
    /// ElevenLabs API key sent in the `xi-api-key` header.
    pub api_key: String,
    /// Optional base URL override (for example a team proxy); defaults to [`DEFAULT_BASE_URL`].
    pub base_url: Option<String>,
    /// Target voice identifier from [`list_voices`].
    pub voice_id: String,
    /// Script text to synthesize.
    pub text: String,
    /// Model identifier; falls back to [`DEFAULT_MODEL_ID`] if blank.
    pub model_id: String,
    /// Voice tuning parameters.
    pub settings: VoiceSettings,
}

/// Result of a synthesized ElevenLabs voiceover.
#[derive(Clone, Debug, PartialEq)]
pub struct GeneratedVo {
    /// Path where the decoded audio file was written.
    pub audio_path: PathBuf,
    /// Total spoken duration in seconds derived from alignment timestamps.
    pub duration_secs: f64,
    /// Synchronized word-timed stretches ready for [`crate::captions::heard_cues`].
    pub heard: Vec<Heard>,
    /// Number of Unicode scalar characters in the synthesized script.
    pub character_count: usize,
}

/// Fetches all voices available to `api_key` from `GET {base}/v1/voices`.
pub fn list_voices(api_key: &str, base_url: Option<&str>) -> Result<Vec<ElevenLabsVoice>, String> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err("ElevenLabs API key is empty".to_owned());
    }
    let url = format!("{}/v1/voices", normalize_base_url(base_url));
    let response = crate::net::get(
        &url,
        Duration::from_secs(20),
        Duration::from_secs(30),
        crate::net::Trust::System,
        &|request| {
            request
                .set("xi-api-key", api_key)
                .set("Accept", "application/json")
        },
    )
    .map_err(|failure| format_failure(&url, *failure, api_key))?;
    let body = read_body_string(response, &url)?;
    parse_voices_json(&body)
}

/// Parses the JSON payload returned by `GET /v1/voices`.
pub fn parse_voices_json(json: &str) -> Result<Vec<ElevenLabsVoice>, String> {
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|error| format!("ElevenLabs voice list is not valid JSON: {error}"))?;
    let Some(entries) = value.get("voices").and_then(serde_json::Value::as_array) else {
        return Err(format!(
            "ElevenLabs voice list did not contain a `voices` array: {}",
            extract_api_error(&value)
        ));
    };
    let mut voices = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(voice_id) = entry
            .get("voice_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let name = entry
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(voice_id)
            .trim()
            .to_owned();
        let category = entry
            .get("category")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let preview_url = entry
            .get("preview_url")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mut labels: Vec<(String, String)> = entry
            .get("labels")
            .and_then(serde_json::Value::as_object)
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| v.as_str().map(|val| (k.clone(), val.to_owned())))
                    .collect()
            })
            .unwrap_or_default();
        labels.sort_by(|a, b| a.0.cmp(&b.0));
        voices.push(ElevenLabsVoice {
            voice_id: voice_id.to_owned(),
            name,
            category,
            preview_url,
            labels,
        });
    }
    Ok(voices)
}

/// Synthesizes speech with character-level timestamps, writes the audio atomically to
/// `output_path`, and converts the alignment into [`Heard`] caption stretches.
pub fn generate_vo(req: &SpeechRequest, output_path: &Path) -> Result<GeneratedVo, String> {
    let api_key = req.api_key.trim();
    if api_key.is_empty() {
        return Err("ElevenLabs API key is empty".to_owned());
    }
    let voice_id = req.voice_id.trim();
    if voice_id.is_empty() {
        return Err("ElevenLabs voice_id is empty".to_owned());
    }
    if req.text.trim().is_empty() {
        return Err("voiceover script text is empty".to_owned());
    }
    let model_id = if req.model_id.trim().is_empty() {
        DEFAULT_MODEL_ID
    } else {
        req.model_id.trim()
    };
    let url = format!(
        "{}/v1/text-to-speech/{voice_id}/with-timestamps",
        normalize_base_url(req.base_url.as_deref())
    );
    let body = serde_json::json!({
        "text": req.text,
        "model_id": model_id,
        "voice_settings": {
            "stability": sanitize_unit(req.settings.stability, 0.5),
            "similarity_boost": sanitize_unit(req.settings.similarity_boost, 0.75),
            "style": sanitize_unit(req.settings.style, 0.0),
            "speed": sanitize_speed(req.settings.speed),
            "use_speaker_boost": req.settings.use_speaker_boost,
        }
    });
    let raw = post_json(
        &url,
        Duration::from_secs(20),
        Duration::from_secs(120),
        &body,
        api_key,
        &|request| request.set("xi-api-key", api_key),
    )?;
    let parsed = parse_tts_response(&raw)?;
    let audio_bytes = decode_base64(&parsed.audio_base64)?;
    if audio_bytes.is_empty() {
        return Err("ElevenLabs returned empty audio data".to_owned());
    }
    write_atomic(output_path, &audio_bytes)?;

    let (heard, duration_secs) = match parsed.alignment {
        Some(alignment) => {
            let heard = alignment_to_heard(
                &alignment.characters,
                &alignment.character_start_times_seconds,
                &alignment.character_end_times_seconds,
            );
            let last_end = alignment
                .character_end_times_seconds
                .iter()
                .rev()
                .copied()
                .find(|t| t.is_finite() && *t >= 0.0)
                .or_else(|| heard.last().map(|stretch| stretch.end))
                .unwrap_or(0.0);
            (heard, last_end)
        }
        None => (Vec::new(), 0.0),
    };

    Ok(GeneratedVo {
        audio_path: output_path.to_path_buf(),
        duration_secs,
        heard,
        character_count: req.text.chars().count(),
    })
}

/// Decodes standard RFC 4648 base64 (padded or unpadded, ignoring ASCII whitespace).
pub fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }

    let data = if let Some(pad_pos) = cleaned.iter().position(|&b| b == b'=') {
        if !cleaned[pad_pos..].iter().all(|&b| b == b'=') {
            return Err("invalid base64: non-padding character after '='".to_owned());
        }
        let pad_len = cleaned.len() - pad_pos;
        if pad_len > 2 || !cleaned.len().is_multiple_of(4) {
            return Err("invalid base64: malformed padding".to_owned());
        }
        &cleaned[..pad_pos]
    } else {
        &cleaned[..]
    };

    if data.len() % 4 == 1 {
        return Err("invalid base64: length mod 4 cannot be 1".to_owned());
    }

    let mut out = Vec::with_capacity((data.len() * 3) / 4);
    let mut chunks = data.chunks_exact(4);
    for chunk in &mut chunks {
        let a = decode_sextet(chunk[0])?;
        let b = decode_sextet(chunk[1])?;
        let c = decode_sextet(chunk[2])?;
        let d = decode_sextet(chunk[3])?;
        out.push((a << 2) | (b >> 4));
        out.push(((b & 0x0f) << 4) | (c >> 2));
        out.push(((c & 0x03) << 6) | d);
    }

    match chunks.remainder() {
        [] => {}
        [c0, c1] => {
            let a = decode_sextet(*c0)?;
            let b = decode_sextet(*c1)?;
            out.push((a << 2) | (b >> 4));
        }
        [c0, c1, c2] => {
            let a = decode_sextet(*c0)?;
            let b = decode_sextet(*c1)?;
            let c = decode_sextet(*c2)?;
            out.push((a << 2) | (b >> 4));
            out.push(((b & 0x0f) << 4) | (c >> 2));
        }
        _ => unreachable!("remainder length is guaranteed to be 0, 2, or 3"),
    }

    Ok(out)
}

/// Converts character-level timestamps into word-level [`Heard`] caption stretches.
///
/// Contiguous non-whitespace characters are grouped into [`HeardWord`] items. Words are
/// then grouped into natural [`Heard`] stretches, splitting on sentence-ending punctuation
/// (`.`, `!`, `?`, `\n`), pauses longer than 0.6 seconds, or when a stretch reaches 12 words.
pub fn alignment_to_heard(characters: &[String], starts: &[f64], ends: &[f64]) -> Vec<Heard> {
    if characters.is_empty() || starts.is_empty() || ends.is_empty() {
        return Vec::new();
    }

    let mut words: Vec<(HeardWord, bool)> = Vec::new();
    let mut current_text = String::new();
    let mut current_start: Option<f64> = None;
    let mut current_end: f64 = 0.0;
    let mut pending_newline = false;
    let mut word_newline_before = false;

    for ((ch, &start), &end) in characters.iter().zip(starts).zip(ends) {
        if ch.is_empty() || ch.chars().all(char::is_whitespace) {
            flush_word(
                &mut words,
                &mut current_text,
                &mut current_start,
                &mut current_end,
                &mut word_newline_before,
            );
            if ch.contains('\n') {
                pending_newline = true;
            }
            continue;
        }

        if !start.is_finite() || !end.is_finite() {
            continue;
        }
        let s = start.max(0.0);
        let e = end.max(s);

        if current_text.is_empty() {
            word_newline_before = pending_newline;
            pending_newline = false;
            current_start = Some(s);
            current_end = e;
        } else {
            current_end = current_end.max(e);
        }
        current_text.push_str(ch);
    }

    flush_word(
        &mut words,
        &mut current_text,
        &mut current_start,
        &mut current_end,
        &mut word_newline_before,
    );

    if words.is_empty() {
        return Vec::new();
    }

    let mut segments: Vec<Heard> = Vec::new();
    let mut seg_words: Vec<HeardWord> = Vec::new();

    for (word, newline_before) in words {
        if !seg_words.is_empty() {
            let prev_end = seg_words.last().map_or(0.0, |w| w.end);
            let has_pause = (word.start - prev_end) > PAUSE_SPLIT_SECS;
            if newline_before || has_pause || seg_words.len() >= MAX_SEGMENT_WORDS {
                flush_segment(&mut segments, &mut seg_words);
            }
        }
        let is_sentence_end = ends_sentence(&word.text);
        seg_words.push(word);
        if is_sentence_end {
            flush_segment(&mut segments, &mut seg_words);
        }
    }
    flush_segment(&mut segments, &mut seg_words);

    segments
}

/// Pushes the in-progress word into `words` and resets the accumulator state.
fn flush_word(
    words: &mut Vec<(HeardWord, bool)>,
    text: &mut String,
    start: &mut Option<f64>,
    end: &mut f64,
    newline_before: &mut bool,
) {
    if !text.is_empty()
        && let Some(s) = *start
    {
        let word = HeardWord {
            start: s,
            end: (*end).max(s),
            text: std::mem::take(text),
            keyword: false,
        };
        words.push((word, *newline_before));
    } else {
        text.clear();
    }
    *start = None;
    *end = 0.0;
    *newline_before = false;
}

/// Finalizes accumulated words into one [`Heard`] stretch.
fn flush_segment(segments: &mut Vec<Heard>, seg_words: &mut Vec<HeardWord>) {
    if seg_words.is_empty() {
        return;
    }
    let words_taken = std::mem::take(seg_words);
    let start = words_taken.first().map_or(0.0, |w| w.start);
    let end = words_taken.last().map_or(start, |w| w.end).max(start);
    let text = words_taken
        .iter()
        .map(|w| w.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    segments.push(Heard {
        start,
        end,
        text,
        words: words_taken,
    });
}

/// Raw alignment payload from ElevenLabs `/with-timestamps`.
#[derive(Deserialize)]
struct RawAlignment {
    #[serde(default)]
    characters: Vec<String>,
    #[serde(default)]
    character_start_times_seconds: Vec<f64>,
    #[serde(default)]
    character_end_times_seconds: Vec<f64>,
}

/// Parsed `/with-timestamps` response payload.
struct ParsedTtsResponse {
    audio_base64: String,
    alignment: Option<RawAlignment>,
}

/// Extracts `audio_base64` and `alignment` (falling back to `normalized_alignment`).
fn parse_tts_response(json: &str) -> Result<ParsedTtsResponse, String> {
    #[derive(Deserialize)]
    struct WireResponse {
        audio_base64: Option<String>,
        alignment: Option<RawAlignment>,
        normalized_alignment: Option<RawAlignment>,
    }

    let wire: WireResponse = serde_json::from_str(json)
        .map_err(|error| format!("ElevenLabs synthesis response is not valid JSON: {error}"))?;
    let Some(audio_base64) = wire.audio_base64.filter(|s| !s.trim().is_empty()) else {
        let value = serde_json::from_str::<serde_json::Value>(json).ok();
        let detail = value
            .as_ref()
            .map(extract_api_error)
            .unwrap_or_else(|| "missing `audio_base64`".to_owned());
        return Err(format!("ElevenLabs response missing audio: {detail}"));
    };
    let alignment = wire
        .alignment
        .filter(|a| !a.characters.is_empty())
        .or_else(|| {
            wire.normalized_alignment
                .filter(|a| !a.characters.is_empty())
        });
    Ok(ParsedTtsResponse {
        audio_base64,
        alignment,
    })
}

/// Returns whether a word token terminates a sentence.
fn ends_sentence(word: &str) -> bool {
    let trimmed = word.trim_end_matches(['"', '\'', ')', ']', '\u{201d}', '\u{2019}']);
    trimmed.ends_with(['.', '!', '?'])
}

/// Maps one standard base64 ASCII byte to its 6-bit value.
fn decode_sextet(byte: u8) -> Result<u8, String> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        other => Err(format!(
            "invalid base64 character: 0x{other:02x} ({:?})",
            other as char
        )),
    }
}

/// Normalizes an optional base URL to a trimmed prefix without a trailing slash.
fn normalize_base_url(base_url: Option<&str>) -> &str {
    base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_BASE_URL)
        .trim_end_matches('/')
}

/// Clamps a unit voice parameter (`0.0..=1.0`), falling back on non-finite input.
fn sanitize_unit(value: f64, fallback: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        fallback
    }
}

/// Clamps speaking speed to a safe positive range, falling back to `1.0`.
fn sanitize_speed(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.5, 2.0)
    } else {
        1.0
    }
}

/// Atomically writes `bytes` to `output_path` via a sibling temporary file.
fn write_atomic(output_path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = output_path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("vo");
    let temp_name = format!(".{file_name}.{}.{seq}.tmp", std::process::id());
    let temp_path = output_path.with_file_name(temp_name);

    if let Err(error) = std::fs::write(&temp_path, bytes) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(format!("could not write {}: {error}", temp_path.display()));
    }
    if let Err(error) = std::fs::rename(&temp_path, output_path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(format!(
            "could not move audio into {}: {error}",
            output_path.display()
        ));
    }
    Ok(())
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
            log::debug!("elevenlabs: system root certificates were not all read: {error}");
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

/// Sends a JSON POST request using the same proxy routing and TLS trust roots as `crate::net`.
fn post_json(
    url: &str,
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
            log::debug!("elevenlabs: POST {url} through proxy {}", route.shown);
            match send(Some(&route)) {
                Ok(resp) => Ok(resp),
                Err(failure) if matches!(failure.error, ureq::Error::Status(..)) => Err(failure),
                Err(proxied) => {
                    log::info!(
                        "elevenlabs: POST {url} failed through proxy, retrying directly: {proxied}"
                    );
                    send(None)
                }
            }
        }
    }
    .map_err(|failure| format_failure(url, *failure, secret_to_redact))?;

    read_body_string(response, url)
}

/// Reads an HTTP response body into a UTF-8 string up to [`MAX_RESPONSE_BYTES`].
fn read_body_string(response: ureq::Response, url: &str) -> Result<String, String> {
    let mut buf = Vec::new();
    response
        .into_reader()
        .take(MAX_RESPONSE_BYTES)
        .read_to_end(&mut buf)
        .map_err(|error| format!("{url} response was cut short: {error}"))?;
    String::from_utf8(buf).map_err(|error| format!("{url} response was not valid UTF-8: {error}"))
}

/// Formats an HTTP or transport failure into a user-actionable message, redacting any secret.
fn format_failure(url: &str, failure: crate::net::Failure, secret_to_redact: &str) -> String {
    let message = match failure.error {
        ureq::Error::Status(code, response) => {
            let body = response.into_string().unwrap_or_default();
            let detail = serde_json::from_str::<serde_json::Value>(&body)
                .map(|value| extract_api_error(&value))
                .unwrap_or_else(|_| body.chars().take(240).collect());
            format!("{url} answered HTTP {code}: {detail}")
        }
        other => {
            let through = failure
                .proxy
                .map(|proxy| format!(" (through proxy {proxy})"))
                .unwrap_or_default();
            format!(
                "{url} failed: {}{through}: {other}",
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

/// Extracts a concise human-readable error message from common ElevenLabs JSON error payloads.
fn extract_api_error(value: &serde_json::Value) -> String {
    if let Some(detail) = value.get("detail") {
        if let Some(msg) = detail.get("message").and_then(serde_json::Value::as_str) {
            return msg.to_owned();
        }
        if let Some(msg) = detail.as_str() {
            return msg.to_owned();
        }
    }
    if let Some(msg) = value.get("message").and_then(serde_json::Value::as_str) {
        return msg.to_owned();
    }
    value.to_string().chars().take(240).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_base64_handles_standard_padded_unpadded_and_whitespace() {
        assert_eq!(decode_base64("").expect("empty"), b"");
        assert_eq!(decode_base64("Zg==").expect("1 byte"), b"f");
        assert_eq!(decode_base64("Zm8=").expect("2 bytes"), b"fo");
        assert_eq!(decode_base64("Zm9v").expect("3 bytes"), b"foo");
        assert_eq!(decode_base64("Zm9vYmFy").expect("6 bytes"), b"foobar");
        // Unpadded variants
        assert_eq!(decode_base64("Zg").expect("unpadded 1 byte"), b"f");
        assert_eq!(decode_base64("Zm8").expect("unpadded 2 bytes"), b"fo");
        // Embedded whitespace and newlines
        assert_eq!(
            decode_base64("  SGVs \n bG8s \r\n IHdvcmxkIQ== \t ").expect("whitespace"),
            b"Hello, world!"
        );
        // Binary bytes covering '+', '/', digits, upper/lower case
        assert_eq!(decode_base64("/+8A").expect("binary"), [0xff, 0xef, 0x00]);
    }

    #[test]
    fn decode_base64_rejects_invalid_inputs() {
        assert!(decode_base64("A").is_err(), "length mod 4 == 1");
        assert!(decode_base64("Zm9v!").is_err(), "illegal symbol");
        assert!(decode_base64("Zg=A").is_err(), "data after padding");
        assert!(decode_base64("Z===").is_err(), "too much padding");
        assert!(decode_base64("Zg=").is_err(), "misaligned padding");
    }

    /// Helper building synthetic character alignment from text with uniform char duration.
    fn synthetic_alignment(text: &str, step: f64) -> (Vec<String>, Vec<f64>, Vec<f64>) {
        let mut chars = Vec::new();
        let mut starts = Vec::new();
        let mut ends = Vec::new();
        for (idx, ch) in text.chars().enumerate() {
            let s = idx as f64 * step;
            chars.push(ch.to_string());
            starts.push(s);
            ends.push(s + step);
        }
        (chars, starts, ends)
    }

    #[test]
    fn alignment_to_heard_splits_indonesian_sentences_and_punctuation() {
        let script = "Stop scroll dulu! Promo sepatu cuma 99 ribu hari ini. Mau cek sekarang?";
        let (chars, starts, ends) = synthetic_alignment(script, 0.05);
        let heard = alignment_to_heard(&chars, &starts, &ends);

        assert_eq!(heard.len(), 3);
        assert_eq!(heard[0].text, "Stop scroll dulu!");
        assert_eq!(heard[0].words.len(), 3);
        assert_eq!(heard[0].words[0].text, "Stop");
        assert_eq!(heard[0].words[2].text, "dulu!");
        assert!(heard[0].words.iter().all(|w| !w.keyword));

        assert_eq!(heard[1].text, "Promo sepatu cuma 99 ribu hari ini.");
        assert_eq!(heard[1].words.len(), 7);
        assert_eq!(heard[1].words[3].text, "99");

        assert_eq!(heard[2].text, "Mau cek sekarang?");
        assert_eq!(heard[2].words.len(), 3);
        assert!(heard[0].end < heard[1].start);
        assert!(heard[1].end < heard[2].start);
    }

    #[test]
    fn alignment_to_heard_splits_on_long_pause_newline_and_word_cap() {
        // Explicit 0.8s pause between "Halo" and "semuanya"
        let chars: Vec<String> = "Halo semuanya\nlanjut".chars().map(String::from).collect();
        let starts = vec![
            0.0, 0.05, 0.10, 0.15, // Halo (0.0..0.20)
            0.20, // space
            1.00, 1.05, 1.10, 1.15, 1.20, 1.25, 1.30, 1.35, // semuanya (1.00..1.40)
            1.40, // \n
            1.45, 1.50, 1.55, 1.60, 1.65, 1.70, // lanjut (1.45..1.75)
        ];
        let ends: Vec<f64> = starts.iter().map(|s| s + 0.05).collect();
        let heard = alignment_to_heard(&chars, &starts, &ends);

        assert_eq!(heard.len(), 3);
        assert_eq!(heard[0].text, "Halo");
        assert!((heard[0].start - 0.0).abs() < 1e-9);
        assert!((heard[0].end - 0.20).abs() < 1e-9);
        assert_eq!(heard[1].text, "semuanya");
        assert!((heard[1].start - 1.00).abs() < 1e-9);
        assert_eq!(heard[2].text, "lanjut");

        // 15 words without punctuation should split into 12 + 3
        let fifteen = "w1 w2 w3 w4 w5 w6 w7 w8 w9 w10 w11 w12 w13 w14 w15";
        let (c2, s2, e2) = synthetic_alignment(fifteen, 0.02);
        let split = alignment_to_heard(&c2, &s2, &e2);
        assert_eq!(split.len(), 2);
        assert_eq!(split[0].words.len(), 12);
        assert_eq!(split[1].words.len(), 3);
    }

    #[test]
    fn parse_voices_json_extracts_voices_and_sorted_labels() {
        let payload = r#"{
            "voices": [
                {
                    "voice_id": "v_123",
                    "name": "Bima",
                    "category": "cloned",
                    "preview_url": "https://cdn.example.com/bima.mp3",
                    "labels": {
                        "use_case": "social",
                        "accent": "indonesian",
                        "gender": "male"
                    }
                },
                {
                    "voice_id": "v_456",
                    "name": "Sari",
                    "category": "premade",
                    "preview_url": "",
                    "labels": null
                }
            ]
        }"#;
        let voices = parse_voices_json(payload).expect("valid voices");
        assert_eq!(voices.len(), 2);
        assert_eq!(voices[0].voice_id, "v_123");
        assert_eq!(voices[0].name, "Bima");
        assert_eq!(voices[0].category, "cloned");
        assert_eq!(
            voices[0].preview_url.as_deref(),
            Some("https://cdn.example.com/bima.mp3")
        );
        assert_eq!(
            voices[0].labels,
            vec![
                ("accent".to_owned(), "indonesian".to_owned()),
                ("gender".to_owned(), "male".to_owned()),
                ("use_case".to_owned(), "social".to_owned()),
            ]
        );
        assert_eq!(voices[1].preview_url, None);
        assert!(voices[1].labels.is_empty());

        let err = parse_voices_json(r#"{"detail": {"message": "Invalid API key"}}"#)
            .expect_err("error payload");
        assert!(err.contains("Invalid API key"), "{err}");
    }

    #[test]
    fn parse_tts_response_falls_back_to_normalized_alignment() {
        let payload = r#"{
            "audio_base64": "SGVsbG8=",
            "alignment": null,
            "normalized_alignment": {
                "characters": ["H", "i", "!"],
                "character_start_times_seconds": [0.0, 0.1, 0.2],
                "character_end_times_seconds": [0.1, 0.2, 0.3]
            }
        }"#;
        let parsed = parse_tts_response(payload).expect("valid response");
        let audio = decode_base64(&parsed.audio_base64).expect("audio");
        assert_eq!(audio, b"Hello");
        let alignment = parsed.alignment.expect("normalized alignment fallback");
        let heard = alignment_to_heard(
            &alignment.characters,
            &alignment.character_start_times_seconds,
            &alignment.character_end_times_seconds,
        );
        assert_eq!(heard.len(), 1);
        assert_eq!(heard[0].text, "Hi!");
    }
}
