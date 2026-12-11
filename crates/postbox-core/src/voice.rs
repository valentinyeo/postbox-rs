use crate::ChatKey;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const VOICE_MIN_DURATION_MS: u64 = 250;
pub const VOICE_MAX_DURATION_SECS: u32 = 300;
pub const PLAYED_VOICE_CAP: usize = 2048;
pub const VOICE_POS_CAP: usize = 64;
pub const VOICE_POS_END_CLEAR_MS: u64 = 500;
pub const VOICE_SENT_FIFO_CAP: usize = 32;
/// Voice notes longer than this get a headline-and-bullets summary above the player.
pub const VOICE_SUMMARY_MIN_DURATION_MS: u64 = 30_000;
/// Transcript length that stands in for 30 seconds of speech when the duration is unknown.
pub const VOICE_SUMMARY_MIN_CHARS: usize = 350;
/// Most bullets a stored summary may carry; more means the model wrote an essay.
const VOICE_SUMMARY_MAX_BULLETS: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PlaybackSpeed {
    #[default]
    X1 = 100,
    X1_5 = 150,
    X2 = 200,
}

impl PlaybackSpeed {
    pub const fn percent(self) -> u16 {
        self as u16
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::X1 => "1x",
            Self::X1_5 => "1.5x",
            Self::X2 => "2x",
        }
    }

    pub const fn cycle_next(self) -> Self {
        match self {
            Self::X1 => Self::X1_5,
            Self::X1_5 => Self::X2,
            Self::X2 => Self::X1,
        }
    }

    pub const fn from_percent(percent: u16) -> Self {
        match percent {
            150 => Self::X1_5,
            200 => Self::X2,
            _ => Self::X1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum VoicePlaybackStatus {
    #[default]
    Empty,
    Playing,
    Paused,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoicePlaybackState {
    pub chat: ChatKey,
    pub msg_id: String,
    pub status: VoicePlaybackStatus,
    pub pos_ms: u64,
    pub dur_ms: u64,
    pub speed: PlaybackSpeed,
    pub waveform: Vec<u8>,
}

impl VoicePlaybackState {
    pub fn is_playing(&self) -> bool {
        self.status == VoicePlaybackStatus::Playing
    }

    pub fn is_active(&self) -> bool {
        self.status != VoicePlaybackStatus::Empty
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum VoiceRecordState {
    #[default]
    Idle,
    Recording {
        origin_chat: ChatKey,
        started_at_ms: u64,
        elapsed_ms: u64,
        live_bars: Vec<u8>,
    },
    Retained {
        origin_chat: ChatKey,
        staged_path: PathBuf,
        sha256: [u8; 32],
        file_bytes: u64,
        duration_secs: u32,
        waveform: Vec<u8>,
    },
}

impl VoiceRecordState {
    pub fn is_recording(&self) -> bool {
        matches!(self, Self::Recording { .. })
    }

    pub fn is_retained(&self) -> bool {
        matches!(self, Self::Retained { .. })
    }

    pub fn is_active(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    pub fn origin_chat(&self) -> Option<&ChatKey> {
        match self {
            Self::Idle => None,
            Self::Recording { origin_chat, .. } | Self::Retained { origin_chat, .. } => {
                Some(origin_chat)
            }
        }
    }
}

/// Who is in the conversation behind one voice note, so the summary can name the owner or
/// address them as "you" instead of talking about "the reader".
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct VoiceSpeakerContext {
    pub from_me: bool,
    /// Direct DM contact name, or in group chats the actual speaker name when incoming.
    pub contact_name: String,
    /// True when the voice note belongs to a group chat or channel.
    pub is_group: bool,
    /// Group chat or channel title when `is_group` is true.
    pub group_name: String,
    /// Display name of the app owner (recipient on incoming DMs, sender on outgoing notes).
    /// Empty when unknown.
    pub owner_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptRecord {
    pub media_sha256: String,
    pub language: String,
    pub raw_text: String,
    pub formatted_text: Option<String>,
    pub updated_at: i64,
}

impl TranscriptRecord {
    /// Text shown and copied in the UI: always the raw Deepgram transcript, verbatim. The
    /// summary in `formatted_text` only ever renders above the player, never in its place.
    pub fn display_text(&self) -> &str {
        &self.raw_text
    }

    /// The cached headline-and-bullets summary. Numbered essays cached by older builds are not
    /// summaries, and summaries that call the owner "the reader" / "der Leser" are stale, so
    /// both read as `None` and get regenerated once.
    pub fn summary(&self) -> Option<VoiceSummary> {
        let formatted = self.formatted_text.as_deref()?;
        if has_impersonal_reader_phrase(formatted) {
            return None;
        }
        parse_voice_summary(formatted)
    }
}

/// Abstract third-person stand-ins that older prompts leaked into summaries instead of naming
/// the app owner or addressing them directly.
const IMPERSONAL_READER_PHRASES: &[&str] = &[
    "the reader",
    "der leser",
    "des lesers",
    "dem leser",
    "den leser",
    "the speaker",
    "der sprecher",
    "die sprecherin",
];

/// Whether `text` still speaks about "the reader" / "der Leser" / "die Sprecherin" instead of
/// naming or addressing the person the voice note was meant for. Matches case-insensitively on
/// word boundaries, so "readerboard" and "loudspeaker" do not count.
pub fn has_impersonal_reader_phrase(text: &str) -> bool {
    let lower = text.to_lowercase();
    for phrase in IMPERSONAL_READER_PHRASES {
        for (idx, _) in lower.match_indices(*phrase) {
            let before = lower[..idx].chars().next_back();
            let after = lower[idx + phrase.len()..].chars().next();
            let starts_word = before.is_none_or(|c| !c.is_alphanumeric());
            let ends_word = after.is_none_or(|c| !c.is_alphanumeric());
            if starts_word && ends_word {
                return true;
            }
        }
    }
    false
}

/// Whether a voice note is long enough to summarize: over 30 seconds, or, with an unknown
/// duration `0`, at least [`VOICE_SUMMARY_MIN_CHARS`] of transcript.
pub fn should_summarize_voice(dur_ms: u64, raw_text: &str) -> bool {
    if raw_text.trim().is_empty() {
        return false;
    }
    if dur_ms > 0 {
        dur_ms > VOICE_SUMMARY_MIN_DURATION_MS
    } else {
        raw_text.chars().count() >= VOICE_SUMMARY_MIN_CHARS
    }
}

/// A scannable voice note summary: one headline naming the point, then 1-6 short bullets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceSummary {
    pub headline: String,
    pub bullets: Vec<String>,
}

impl VoiceSummary {
    /// Canonical stored form, `headline\n- bullet\n- bullet`, which [`parse_voice_summary`]
    /// reads back unchanged.
    pub fn to_storage_string(&self) -> String {
        let bullets: Vec<String> = self.bullets.iter().map(|b| format!("- {b}")).collect();
        format!("{}\n{}", self.headline, bullets.join("\n"))
    }
}

/// Parses `headline` + `- bullet` lines. Markdown bold and heading marks are stripped. Returns
/// `None` for anything else, including the numbered `1. ...` essays older builds cached.
pub fn parse_voice_summary(raw: &str) -> Option<VoiceSummary> {
    let mut lines = raw.lines().map(str::trim).filter(|line| !line.is_empty());
    let first = lines.next()?;
    if is_numbered_item(first) || strip_bullet_marker(first).is_some() {
        return None;
    }
    let headline = plain_text(first.trim_start_matches('#'));
    if headline.is_empty() {
        return None;
    }
    let mut bullets = Vec::new();
    for line in lines {
        let bullet = plain_text(strip_bullet_marker(line)?);
        if bullet.is_empty() || bullets.len() == VOICE_SUMMARY_MAX_BULLETS {
            return None;
        }
        bullets.push(bullet);
    }
    if bullets.is_empty() {
        return None;
    }
    Some(VoiceSummary { headline, bullets })
}

/// `1. ` / `12) ` style list items.
fn is_numbered_item(line: &str) -> bool {
    let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
    rest.len() < line.len()
        && (rest.starts_with(". ") || rest.starts_with(") ") || rest == "." || rest == ")")
}

fn strip_bullet_marker(line: &str) -> Option<&str> {
    ["- ", "* ", "\u{2022} "]
        .into_iter()
        .find_map(|marker| line.strip_prefix(marker))
}

fn plain_text(text: &str) -> String {
    text.replace("**", "").trim().to_owned()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TranscriptError {
    NoSpeech,
    LocalFileUnavailable,
    BadAudio,
    Unauthorized,
    PaymentRequired,
    RateLimited,
    NetworkFailed,
    TranscriptionUnavailable,
    MissingKey,
    ApiFailed,
}

impl TranscriptError {
    pub const fn user_message(self) -> &'static str {
        match self {
            Self::NoSpeech => "No speech recognized",
            Self::LocalFileUnavailable => "Voice file could not be read",
            Self::BadAudio => "Voice audio was rejected",
            Self::Unauthorized => "Transcription key rejected",
            Self::PaymentRequired => "Transcription credits exhausted",
            Self::RateLimited => "Transcription limit reached",
            Self::NetworkFailed => "Transcription connection failed",
            Self::TranscriptionUnavailable => "Transcription service unavailable",
            Self::MissingKey => "Transcription needs a Deepgram key",
            Self::ApiFailed => "Transcription failed",
        }
    }
}

impl std::fmt::Display for TranscriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.user_message())
    }
}

impl std::error::Error for TranscriptError {}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TranscriptStatus {
    #[default]
    None,
    Transcribing,
    Ready(TranscriptRecord),
    Failed(TranscriptError),
}

impl TranscriptStatus {
    pub fn display_text(&self) -> Option<&str> {
        match self {
            Self::Ready(rec) => Some(rec.display_text()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub friendly_name: String,
    pub is_default: bool,
}

/// Formats milliseconds as `m:ss` (e.g., `0:07`, `2:05`).
pub fn format_voice_clock(ms: u64) -> String {
    let total_secs = ms / 1000;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins}:{secs:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_speed_cycles_and_parses() {
        assert_eq!(PlaybackSpeed::X1.percent(), 100);
        assert_eq!(PlaybackSpeed::X1.label(), "1x");
        assert_eq!(PlaybackSpeed::X1.cycle_next(), PlaybackSpeed::X1_5);
        assert_eq!(PlaybackSpeed::X1_5.cycle_next(), PlaybackSpeed::X2);
        assert_eq!(PlaybackSpeed::X2.cycle_next(), PlaybackSpeed::X1);
        assert_eq!(PlaybackSpeed::from_percent(150), PlaybackSpeed::X1_5);
        assert_eq!(PlaybackSpeed::from_percent(200), PlaybackSpeed::X2);
        assert_eq!(PlaybackSpeed::from_percent(999), PlaybackSpeed::X1);
    }

    #[test]
    fn transcript_error_messages_match_spec_verbatim() {
        assert_eq!(
            TranscriptError::NoSpeech.user_message(),
            "No speech recognized"
        );
        assert_eq!(
            TranscriptError::LocalFileUnavailable.user_message(),
            "Voice file could not be read"
        );
        assert_eq!(
            TranscriptError::BadAudio.user_message(),
            "Voice audio was rejected"
        );
        assert_eq!(
            TranscriptError::Unauthorized.user_message(),
            "Transcription key rejected"
        );
        assert_eq!(
            TranscriptError::PaymentRequired.user_message(),
            "Transcription credits exhausted"
        );
        assert_eq!(
            TranscriptError::RateLimited.user_message(),
            "Transcription limit reached"
        );
        assert_eq!(
            TranscriptError::NetworkFailed.user_message(),
            "Transcription connection failed"
        );
        assert_eq!(
            TranscriptError::TranscriptionUnavailable.user_message(),
            "Transcription service unavailable"
        );
        assert_eq!(
            TranscriptError::MissingKey.user_message(),
            "Transcription needs a Deepgram key"
        );
        assert_eq!(
            TranscriptError::ApiFailed.user_message(),
            "Transcription failed"
        );
    }

    #[test]
    fn display_text_is_raw_even_with_cached_formatted_text() {
        let rec = TranscriptRecord {
            media_sha256: "sha".into(),
            language: "de".into(),
            raw_text: "hallo also ich wollte nur kurz sagen".into(),
            formatted_text: Some("1. Begrüßung".into()),
            updated_at: 1,
        };
        assert_eq!(rec.display_text(), "hallo also ich wollte nur kurz sagen");
        assert_eq!(
            TranscriptStatus::Ready(rec).display_text(),
            Some("hallo also ich wollte nur kurz sagen")
        );
    }

    fn record_with(formatted_text: Option<&str>) -> TranscriptRecord {
        TranscriptRecord {
            media_sha256: "sha".into(),
            language: "de".into(),
            raw_text: "also ich wollte nur kurz sagen".into(),
            formatted_text: formatted_text.map(str::to_owned),
            updated_at: 1,
        }
    }

    #[test]
    fn summary_parses_headline_and_bullets_and_strips_markdown() {
        let raw = [
            "",
            "**Angebot für Berlin bis Freitag bestätigen**",
            "- Preis: 4.200 EUR netto",
            "* Lieferung am **12. März**",
            "\u{2022} Offen: wer zahlt die Anfahrt?",
            "",
        ]
        .join("\n");
        let parsed = parse_voice_summary(&raw).unwrap();
        assert_eq!(parsed.headline, "Angebot für Berlin bis Freitag bestätigen");
        assert_eq!(
            parsed.bullets,
            [
                "Preis: 4.200 EUR netto",
                "Lieferung am 12. März",
                "Offen: wer zahlt die Anfahrt?",
            ]
        );
        assert_eq!(
            parse_voice_summary("# Call Ada back\n- About the venue").unwrap(),
            VoiceSummary {
                headline: "Call Ada back".into(),
                bullets: vec!["About the venue".into()],
            }
        );
    }

    #[test]
    fn summary_round_trips_through_storage_string() {
        let summary = VoiceSummary {
            headline: "Meet Thursday at 14:00".into(),
            bullets: vec!["Bring the prototype".into(), "Ada books the room".into()],
        };
        let stored = summary.to_storage_string();
        assert_eq!(
            stored,
            "Meet Thursday at 14:00\n- Bring the prototype\n- Ada books the room"
        );
        assert_eq!(parse_voice_summary(&stored), Some(summary));
    }

    #[test]
    fn legacy_numbered_essays_and_malformed_text_are_not_summaries() {
        for text in [
            "1. Begrüßung\n2. Termin am Freitag",
            "1) Call Alice\n- tomorrow",
            "12. Point\n- detail",
            "Headline without bullets",
            "- Bullet without a headline\n- another",
            "Headline\nplain sentence instead of a bullet",
            "Headline\n- ",
            "**\n- bullet",
            "Headline\n- 1\n- 2\n- 3\n- 4\n- 5\n- 6\n- 7",
            "",
        ] {
            assert_eq!(parse_voice_summary(text), None, "{text:?}");
        }
        assert!(parse_voice_summary("3.5 hours left on the quote\n- send it today").is_some());
    }

    #[test]
    fn only_notes_over_thirty_seconds_or_long_unknown_ones_are_summarized() {
        let long_text = "a".repeat(VOICE_SUMMARY_MIN_CHARS);
        assert!(!should_summarize_voice(30_000, &long_text));
        assert!(should_summarize_voice(30_001, "short words"));
        assert!(!should_summarize_voice(15_000, &long_text));
        assert!(!should_summarize_voice(120_000, "   "));
        assert!(should_summarize_voice(0, &long_text));
        assert!(!should_summarize_voice(
            0,
            &"a".repeat(VOICE_SUMMARY_MIN_CHARS - 1)
        ));
    }

    #[test]
    fn record_summary_reads_only_valid_summaries() {
        assert_eq!(record_with(None).summary(), None);
        assert_eq!(record_with(Some("1. Begrüßung")).summary(), None);
        let rec = record_with(Some("Kurz gesagt: Termin steht\n- Freitag 10 Uhr"));
        assert_eq!(rec.summary().unwrap().bullets, ["Freitag 10 Uhr"]);
        assert_eq!(rec.display_text(), "also ich wollte nur kurz sagen");
    }

    #[test]
    fn impersonal_reader_phrases_are_detected_case_insensitively_on_word_boundaries() {
        for text in [
            "The note the reader needs",
            "Say this to the reader first",
            "Der Leser soll bis Freitag zusagen",
            "Die Sprecherin meint den Termin am Freitag",
            "Hinweis für den Leser: Freitag",
            "Das ist der Sprecher des Teams",
            "THE READER",
            "fuer dem Leser.",
        ] {
            assert!(has_impersonal_reader_phrase(text), "{text:?}");
        }

        for text in [
            "Valentin soll bis Freitag zusagen",
            "You should reply to Alice",
            "the readerboard at the venue",
            "the loudspeaker broke",
            "Ein Leserbrief an die Zeitung",
            "speakerphone mode",
            "",
        ] {
            assert!(!has_impersonal_reader_phrase(text), "{text:?}");
        }
    }

    #[test]
    fn legacy_impersonal_summaries_regenerate_while_natural_ones_stay() {
        for legacy in [
            "Termin steht am Freitag\n- der Leser muss noch zusagen",
            "Angebot anpassen\n- Die Sprecherin will 4.200 EUR",
            "Quote due Friday\n- the reader sends it today",
        ] {
            assert_eq!(record_with(Some(legacy)).summary(), None, "{legacy:?}");
        }

        let natural = record_with(Some("Freitag steht\n- Valentin sagt zu"));
        assert_eq!(natural.summary().unwrap().headline, "Freitag steht");
        let second_person = record_with(Some("Angebot anpassen\n- Du schickst es"));
        assert_eq!(second_person.summary().unwrap().bullets, ["Du schickst es"]);
    }

    #[test]
    fn voice_clock_formats_minutes_and_padded_seconds() {
        assert_eq!(format_voice_clock(0), "0:00");
        assert_eq!(format_voice_clock(7_400), "0:07");
        assert_eq!(format_voice_clock(125_000), "2:05");
    }
}
