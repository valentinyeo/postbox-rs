//! Milestone 4 GPUI + `gpui-kit` desktop views:
//! - Persistent top voice playback bar (`voice-playback-bar`, rendered ONLY while active -> 0% idle)
//! - Voice-note pill inside the message bubble: one row of play/pause, clickable waveform scrubber,
//!   `m:ss` clock, `Played` check and `1x`/`1.5x`/`2x` speed, then the inline `Ctrl+T` transcript.
//!   A summarized voice note (over 30 seconds) leads with a bold headline and bullets, and keeps
//!   the verbatim transcript behind `Show full transcript` (`Ctrl+T`) under the player
//! - `Ctrl+Shift+M` inline 16-bar recording pill (`voice-recording-strip`, `PostboxVoiceRecording` key context)

use crate::desktop::{PostboxShell, RADIUS_CHIP_PX};
use crate::geometry::{LINE_HEIGHT_FACTOR, TYPE_LABEL_PX, TYPE_TRANSCRIPT_PX};
use crate::theme::{ShadcnPalette, blend_rgb};
use crate::{FONT_MONO, scaled_px};
use gpui_kit::assets::IconName;
use gpui_kit::base::SelectableText;
use gpui_kit::component::Icon;
use gpui_kit::{
    AnyElement, Context, Entity, InteractiveElement, IntoElement, MouseButton, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, TestSupportExt, div, px, rgb,
};
use postbox_core::voice::{
    TranscriptStatus, VoicePlaybackStatus, VoiceRecordState, VoiceSummary, format_voice_clock,
};
use postbox_core::{Message, ReadStatus};

const PILL_WAVE_BUCKETS: usize = 32;
/// Clickable seek segments in the persistent top voice playback bar.
const VOICE_BAR_SCRUB_SEGMENTS: usize = 32;
/// Voice notes up to 4:00 always show their whole transcript.
pub(crate) const TRANSCRIPT_COLLAPSE_AFTER_DURATION_MS: u64 = 240_000;
/// Collapse threshold when the duration is unknown (about 4+ minutes of speech).
pub(crate) const TRANSCRIPT_FALLBACK_COLLAPSE_CHARS: usize = 4_000;
/// Preview length of a collapsed transcript (only notes longer than 4:00 collapse).
const TRANSCRIPT_LONG_PREVIEW_CHARS: usize = 400;
/// Bars the compact inline voice-recording pill shows of the live waveform.
const VOICE_PILL_BARS: usize = 16;
/// Bubble width of a voice note, and the wider one that fits a summary's headline and bullets.
const VOICE_PILL_WIDTH_PX: f32 = 320.0;
const VOICE_SUMMARY_PILL_WIDTH_PX: f32 = 460.0;
const SUMMARY_HEADLINE_PX: f32 = 14.0;
const SUMMARY_BULLET_PX: f32 = 13.0;
const SUMMARY_DOT_PX: f32 = 4.0;

fn safe_voice_bar_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('@') {
        "Voice message".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn truncate_preview_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// Whether a transcript collapses behind "Show more": only notes longer than 4:00 (or, with an
/// unknown duration `0`, transcripts over the fallback length) that exceed the preview length.
pub(crate) fn transcript_needs_collapse(dur_ms: u64, text: &str) -> bool {
    let chars = text.chars().count();
    if dur_ms > 0 {
        dur_ms > TRANSCRIPT_COLLAPSE_AFTER_DURATION_MS && chars > TRANSCRIPT_LONG_PREVIEW_CHARS
    } else {
        chars > TRANSCRIPT_FALLBACK_COLLAPSE_CHARS
    }
}

/// Colours of a voice note's controls, picked against the bubble the transparent pill sits on
/// (the light theme's sent bubble is the same colour as `primary`).
struct VoiceTones {
    /// Play button fill, played bars, speed text and transcript text.
    ink: u32,
    /// Play button icon.
    on_ink: u32,
    /// Unplayed bars.
    unplayed: u32,
    /// Clock, `Played` check and transcript status.
    meta: u32,
    /// Speed chip fill and the hairline above the transcript.
    chip: u32,
    /// Summary bullet text, a step softer than the headline.
    summary_bullet: u32,
}

/// Tones for a voice note in a sent bubble (`from_me` outside flat Slack rows), a received bubble,
/// or a flat Slack row on the card surface.
fn voice_tones(p: &ShadcnPalette, from_me: bool, flat: bool) -> VoiceTones {
    let (surface, ink, on_ink, meta) = if flat {
        (p.card, p.primary, p.primary_foreground, p.muted_foreground)
    } else if from_me {
        (
            p.bubble_outgoing,
            p.bubble_outgoing_foreground,
            p.bubble_outgoing,
            p.bubble_outgoing_muted,
        )
    } else {
        (
            p.bubble_incoming,
            p.primary,
            p.primary_foreground,
            p.muted_foreground,
        )
    };
    VoiceTones {
        ink,
        on_ink,
        unplayed: blend_rgb(ink, surface, 100),
        meta,
        chip: blend_rgb(ink, surface, 36),
        summary_bullet: blend_rgb(ink, surface, 200),
    }
}

/// A voice note summary: bold headline, then one row per bullet behind a small drawn dot.
fn render_voice_summary(
    summary: VoiceSummary,
    tones: &VoiceTones,
    scale: u16,
    id_prefix: &str,
    ix: usize,
) -> impl IntoElement {
    let headline_px = scaled_px(SUMMARY_HEADLINE_PX, scale);
    let bullet_px = scaled_px(SUMMARY_BULLET_PX, scale);
    let bullet_line_px = bullet_px * 1.42;
    let bullets = summary
        .bullets
        .into_iter()
        .enumerate()
        .map(|(bullet_ix, bullet)| {
            let sel_id = SharedString::from(format!("{id_prefix}-vbullet-sel-{ix}-{bullet_ix}"));
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap_1p5()
                .child(
                    div()
                        .mt(px((bullet_line_px - SUMMARY_DOT_PX) / 2.0))
                        .w(px(SUMMARY_DOT_PX))
                        .h(px(SUMMARY_DOT_PX))
                        .rounded_full()
                        .flex_shrink_0()
                        .bg(rgb(tones.meta)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(bullet_px))
                        .line_height(px(bullet_line_px))
                        .text_color(rgb(tones.summary_bullet))
                        .child(SelectableText::new(sel_id, bullet)),
                )
        });
    let headline_sel_id = SharedString::from(format!("{id_prefix}-voice-summary-sel-{ix}"));
    div()
        .id(SharedString::from(format!(
            "{id_prefix}-voice-summary-{ix}"
        )))
        .test_support()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .id(SharedString::from(format!(
                    "{id_prefix}-voice-summary-headline-{ix}"
                )))
                .test_support()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_size(px(headline_px))
                .line_height(px(headline_px * 1.38))
                .text_color(rgb(tones.ink))
                .child(SelectableText::new(headline_sel_id, summary.headline)),
        )
        .child(div().flex().flex_col().gap_1().children(bullets))
}

/// Clock beside the waveform: the note length while idle, `pos / length` once playing or scrubbed.
fn voice_clock_label(pos_ms: u64, dur_ms: u64, is_active: bool) -> String {
    if is_active || pos_ms > 0 {
        format!(
            "{} / {}",
            format_voice_clock(pos_ms.min(dur_ms)),
            format_voice_clock(dur_ms)
        )
    } else {
        format_voice_clock(dur_ms)
    }
}

impl PostboxShell {
    /// Persistent top voice playback bar rendered ONLY when playback is active (0% idle).
    pub(crate) fn render_voice_playback_bar(
        &self,
        p: &ShadcnPalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let pb = self.vm.voice_playback()?.clone();
        let chat_title = self
            .vm
            .sidebar_rows()
            .into_iter()
            .find(|r| r.chat.key == pb.chat)
            .map(|r| safe_voice_bar_label(&r.chat.title))
            .unwrap_or_else(|| "Voice message".to_owned());

        let is_playing = pb.status == VoicePlaybackStatus::Playing;
        let toggle_icon = if is_playing {
            IconName::Pause
        } else {
            IconName::Play
        };
        let clock = if pb.dur_ms > 0 {
            format!(
                "{} / {}",
                format_voice_clock(pb.pos_ms.min(pb.dur_ms)),
                format_voice_clock(pb.dur_ms)
            )
        } else {
            format_voice_clock(pb.pos_ms)
        };
        let speed_label = pb.speed.label();
        let scale = self.vm.font_scale().percent();
        let label_px = scaled_px(TYPE_LABEL_PX, scale);
        let played_segments = if pb.dur_ms > 0 {
            let pos = pb.pos_ms.min(pb.dur_ms);
            (pos * VOICE_BAR_SCRUB_SEGMENTS as u64 / pb.dur_ms) as usize
        } else {
            0
        };

        let scrubber = div()
            .id("voice-bar-scrubber")
            .test_support()
            .flex_1()
            .min_w(px(80.0))
            .max_w(px(360.0))
            .h(px(24.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .cursor_pointer()
            .children((0..VOICE_BAR_SCRUB_SEGMENTS).map(|seg| {
                let color = if seg < played_segments {
                    p.primary
                } else {
                    p.border
                };
                // The whole bar height is the hit area; the 4px line is only the visual.
                div()
                    .id(SharedString::from(format!("voice-bar-scrub-{seg}")))
                    .test_support()
                    .flex_1()
                    .h_full()
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .hover(|s| s.opacity(0.6))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let Some(dur_ms) = this.vm.voice_playback().map(|pb| pb.dur_ms) else {
                            return;
                        };
                        if dur_ms == 0 {
                            return;
                        }
                        let target_ms = dur_ms * seg as u64 / VOICE_BAR_SCRUB_SEGMENTS as u64;
                        this.vm.seek_voice_playback(target_ms);
                        this.sync_after_vm_change(window, cx);
                    }))
                    .child(div().w_full().h(px(4.0)).rounded_full().bg(rgb(color)))
            }));

        Some(
            div()
                .id("voice-playback-bar")
                .test_support()
                .w_full()
                .h(px(40.0))
                .px_3()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .bg(rgb(p.card))
                .border_b_1()
                .border_color(rgb(p.border))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .min_w(px(0.0))
                        .child(
                            div()
                                .id("voice-bar-toggle")
                                .test_support()
                                .w(px(26.0))
                                .h(px(26.0))
                                .rounded_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .bg(rgb(p.primary))
                                .text_color(rgb(p.primary_foreground))
                                .cursor_pointer()
                                .hover(|s| s.opacity(0.88))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.vm.toggle_voice_playback();
                                    this.sync_after_vm_change(window, cx);
                                }))
                                .child(Icon::new(toggle_icon).w(px(13.0)).h(px(13.0))),
                        )
                        .child(
                            div()
                                .id("voice-bar-jump")
                                .test_support()
                                .min_w(px(0.0))
                                .max_w(px(200.0))
                                .px_1()
                                .rounded(px(RADIUS_CHIP_PX))
                                .truncate()
                                .text_size(px(label_px))
                                .text_color(rgb(p.foreground))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(p.accent)))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.vm.jump_to_playing_chat();
                                    this.sync_after_vm_change(window, cx);
                                }))
                                .child(chat_title),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(label_px))
                                .text_color(rgb(p.muted_foreground))
                                .child(clock),
                        ),
                )
                .child(scrubber)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .flex_shrink_0()
                        .child(
                            div()
                                .id("voice-bar-speed")
                                .test_support()
                                .px_2()
                                .py_0p5()
                                .rounded(px(RADIUS_CHIP_PX))
                                .bg(rgb(p.secondary))
                                .border_1()
                                .border_color(rgb(p.border))
                                .text_size(px(label_px))
                                .text_color(rgb(p.foreground))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(p.accent)))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.vm.cycle_playback_speed();
                                    this.sync_after_vm_change(window, cx);
                                }))
                                .child(speed_label),
                        )
                        .child(
                            div()
                                .id("voice-bar-stop")
                                .test_support()
                                .w(px(24.0))
                                .h(px(24.0))
                                .rounded_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .text_color(rgb(p.muted_foreground))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(p.accent)).text_color(rgb(p.foreground)))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.vm.stop_voice_playback();
                                    this.sync_after_vm_change(window, cx);
                                }))
                                .child(Icon::new(IconName::X).w(px(13.0)).h(px(13.0))),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Voice-note pill: one row of play/pause, clickable waveform scrubber, clock, `Played` check
    /// (incoming) or `Listened` badge (own note the recipient played) and speed, then the
    /// collapsible inline transcript (`Ctrl+T`) under a hairline. With a summary, the headline and
    /// bullets lead and the full transcript waits behind a toggle.
    pub(crate) fn render_voice_note_pill(
        &self,
        msg: &Message,
        p: &ShadcnPalette,
        ix: usize,
        id_prefix: &str,
        shell: &Entity<Self>,
    ) -> AnyElement {
        let scale = self.vm.font_scale().percent();
        let label_px = scaled_px(TYPE_LABEL_PX, scale);
        let transcript_px = scaled_px(TYPE_TRANSCRIPT_PX, scale);
        let flat = crate::desktop::uses_flat_slack_rows(
            id_prefix,
            self.vm.chat_replies_fold(),
            msg.chat.provider,
        );
        let tones = voice_tones(p, msg.from_me, flat);
        let active_pb = self
            .vm
            .voice_playback()
            .filter(|pb| pb.chat == msg.chat && pb.msg_id == msg.msg_id);
        let is_active = active_pb.is_some();
        let is_playing = active_pb.is_some_and(|pb| pb.status == VoicePlaybackStatus::Playing);
        let has_local = self.vm.media_path_for(&msg.chat, &msg.msg_id).is_some();
        let played = self.vm.is_voice_played(&msg.chat, &msg.msg_id);
        let recipient_listened = msg.from_me && msg.read_status == ReadStatus::Played;
        let saved_pos = self.vm.voice_resume_position(&msg.chat, &msg.msg_id);

        let probed_dur_ms = self.vm.voice_duration_ms(&msg.chat, &msg.msg_id);
        let (pos_ms, dur_ms) = if let Some(pb) = active_pb {
            let dur = Some(pb.dur_ms).filter(|&d| d > 0).or(probed_dur_ms);
            (pb.pos_ms, dur.unwrap_or(0))
        } else if let Some((pos, dur)) = saved_pos.filter(|&(_, d)| d > 0) {
            (pos, dur)
        } else {
            (
                saved_pos.map_or(0, |(pos, _)| pos),
                probed_dur_ms.unwrap_or(0),
            )
        };
        let progress = if dur_ms > 0 {
            (pos_ms as f32 / dur_ms as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let speed_label = self.vm.playback_speed().label();
        let (play_icon, play_label) = if !has_local {
            (IconName::Download, "Download voice note")
        } else if is_playing {
            (IconName::Pause, "Pause voice note")
        } else {
            (IconName::Play, "Play voice note")
        };

        let clock_text = if dur_ms > 0 {
            voice_clock_label(pos_ms, dur_ms, is_active)
        } else if !has_local {
            self.vm.attachment_display_label(msg)
        } else {
            "0:00".to_owned()
        };

        let raw_wave: Vec<u8> = active_pb
            .map(|pb| pb.waveform.clone())
            .or_else(|| {
                self.vm
                    .voice_waveform(&msg.chat, &msg.msg_id)
                    .map(|s| s.to_vec())
            })
            .unwrap_or_else(|| vec![35u8; PILL_WAVE_BUCKETS]);

        let mut bar_elements = Vec::with_capacity(PILL_WAVE_BUCKETS);
        for bucket in 0..PILL_WAVE_BUCKETS {
            let src_idx = if raw_wave.is_empty() {
                0
            } else {
                (bucket * raw_wave.len()) / PILL_WAVE_BUCKETS
            };
            let level = raw_wave.get(src_idx).copied().unwrap_or(35);
            let bar_h = (4.0 + (f32::from(level) / 100.0) * 18.0).clamp(4.0, 22.0);
            let frac = (bucket as f32 + 0.5) / PILL_WAVE_BUCKETS as f32;
            let bar_color = if frac <= progress {
                tones.ink
            } else {
                tones.unplayed
            };

            let shell_scrub = shell.clone();
            let chat_scrub = msg.chat.clone();
            let msg_scrub = msg.msg_id.clone();
            bar_elements.push(
                div()
                    .id(SharedString::from(format!(
                        "{id_prefix}-voice-bar-{ix}-{bucket}"
                    )))
                    .test_support()
                    .w(px(3.0))
                    .h(px(bar_h))
                    .rounded_sm()
                    .bg(rgb(bar_color))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        shell_scrub.update(cx, |this, cx| {
                            this.vm
                                .click_voice_bubble_scrub(&chat_scrub, &msg_scrub, frac);
                            this.sync_after_vm_change(window, cx);
                        });
                    }),
            );
        }

        let shell_play = shell.clone();
        let chat_play = msg.chat.clone();
        let msg_play = msg.msg_id.clone();

        let shell_speed = shell.clone();

        let mut controls = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-voice-play-{ix}")))
                    .test_support()
                    .aria_label(play_label)
                    .w(px(30.0))
                    .h(px(30.0))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(rgb(tones.ink))
                    .text_color(rgb(tones.on_ink))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        shell_play.update(cx, |this, cx| {
                            this.vm.click_voice_bubble_play(&chat_play, &msg_play);
                            this.sync_after_vm_change(window, cx);
                        });
                    })
                    .child(Icon::new(play_icon).w(px(14.0)).h(px(14.0))),
            )
            .child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-voice-wave-{ix}")))
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .h(px(22.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .overflow_hidden()
                    // Tighter bars make room for the `Listened` badge beside the clock.
                    .gap(px(if recipient_listened { 1.0 } else { 2.0 }))
                    .children(bar_elements),
            )
            .child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-voice-clock-{ix}")))
                    .test_support()
                    .aria_label(clock_text.clone())
                    .flex_shrink_0()
                    .max_w(px(120.0))
                    .truncate()
                    .font_family(FONT_MONO)
                    .text_size(px(label_px))
                    .text_color(rgb(tones.meta))
                    .child(clock_text),
            );

        if recipient_listened {
            controls = controls.child(
                div()
                    .id(SharedString::from(format!(
                        "{id_prefix}-voice-listened-{ix}"
                    )))
                    .test_support()
                    .aria_label("Listened")
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_0p5()
                    .text_size(px(label_px))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(rgb(p.link_color(p.bubble_outgoing)))
                    .child(Icon::new(IconName::CheckCheck).w(px(12.0)).h(px(12.0)))
                    .child("Listened"),
            );
        } else if !msg.from_me && !is_active && played {
            // Local playback only: on an own note it would read as "they listened".
            controls = controls.child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-voice-played-{ix}")))
                    .test_support()
                    .aria_label("Played")
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_0p5()
                    .text_size(px(label_px))
                    .text_color(rgb(tones.meta))
                    .child(Icon::new(IconName::Check).w(px(11.0)).h(px(11.0)))
                    .child("Played"),
            );
        }

        controls = controls.child(
            div()
                .id(SharedString::from(format!("{id_prefix}-voice-speed-{ix}")))
                .test_support()
                .aria_label(speed_label)
                .flex_shrink_0()
                .px_1p5()
                .rounded_full()
                .bg(rgb(tones.chip))
                .text_size(px(label_px))
                .text_color(rgb(tones.ink))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    shell_speed.update(cx, |this, cx| {
                        this.vm.cycle_playback_speed();
                        this.sync_after_vm_change(window, cx);
                    });
                })
                .child(speed_label),
        );

        let transcript = self.vm.transcript_status(&msg.chat, &msg.msg_id);
        let summary = match transcript {
            TranscriptStatus::Ready(rec) if !rec.raw_text.trim().is_empty() => rec.summary(),
            _ => None,
        };
        let width = if summary.is_some() {
            VOICE_SUMMARY_PILL_WIDTH_PX
        } else {
            VOICE_PILL_WIDTH_PX
        };

        // The message bubble already draws the background, border and padding, so the pill
        // stays transparent: one control row plus the transcript under a hairline.
        let mut container = div()
            .id(SharedString::from(format!("{id_prefix}-voice-{ix}")))
            .test_support()
            .w(px(crate::desktop::media_width_cap(id_prefix, width)))
            .max_w_full()
            .min_w_0()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_1p5();

        if let Some(summary) = summary {
            let full_text = transcript.display_text().unwrap_or_default();
            let expanded = self.vm.is_transcript_expanded(&msg.chat, &msg.msg_id);
            let toggle_label = if expanded {
                "Hide full transcript".to_owned()
            } else if dur_ms > 0 {
                format!("Show full transcript ({})", format_voice_clock(dur_ms))
            } else {
                "Show full transcript".to_owned()
            };
            let shell_t = shell.clone();
            let chat_t = msg.chat.clone();
            let msg_t = msg.msg_id.clone();
            let toggle_row = div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .id(SharedString::from(format!(
                            "{id_prefix}-transcript-toggle-{ix}"
                        )))
                        .test_support()
                        .aria_label(toggle_label.clone())
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .text_size(px(label_px))
                        .text_color(rgb(tones.meta))
                        .hover(|s| s.text_color(rgb(tones.ink)))
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            shell_t.update(cx, |this, cx| {
                                this.vm.toggle_transcript_for_message(&chat_t, &msg_t);
                                this.sync_after_vm_change(window, cx);
                            });
                        })
                        .child(Icon::new(IconName::FileText).w(px(12.0)).h(px(12.0)))
                        .child(toggle_label),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(FONT_MONO)
                        .text_size(px(label_px))
                        .text_color(rgb(tones.meta))
                        .child("Ctrl+T"),
                );
            let mut full_transcript = div()
                .pt_1p5()
                .border_t_1()
                .border_color(rgb(tones.chip))
                .flex()
                .flex_col()
                .gap_1p5()
                .child(toggle_row);
            if expanded {
                let sel_id =
                    SharedString::from(format!("{id_prefix}-tr-full-sel-{ix}-{}", msg.msg_id));
                full_transcript = full_transcript.child(
                    div()
                        .id(SharedString::from(format!(
                            "{id_prefix}-transcript-body-{ix}"
                        )))
                        .test_support()
                        .w_full()
                        .min_w_0()
                        .text_size(px(transcript_px))
                        .line_height(px(transcript_px * LINE_HEIGHT_FACTOR))
                        .text_color(rgb(tones.ink))
                        .child(SelectableText::new(sel_id, full_text.to_owned())),
                );
            }
            return container
                .child(render_voice_summary(summary, &tones, scale, id_prefix, ix))
                .child(
                    div()
                        .pt_2()
                        .border_t_1()
                        .border_color(rgb(tones.chip))
                        .child(controls),
                )
                .child(full_transcript)
                .into_any_element();
        }

        container = container.child(controls);

        // Inline transcript display (`Ctrl+T` expand/collapse, status, or error).
        match transcript {
            TranscriptStatus::None => {}
            TranscriptStatus::Transcribing => {
                container = container.child(
                    div()
                        .id(SharedString::from(format!(
                            "{id_prefix}-transcript-body-{ix}"
                        )))
                        .test_support()
                        .pt_1p5()
                        .border_t_1()
                        .border_color(rgb(tones.chip))
                        .text_size(px(label_px))
                        .text_color(rgb(tones.meta))
                        .child("Transcribing\u{2026}"),
                );
            }
            TranscriptStatus::Failed(err) => {
                container = container.child(
                    div()
                        .id(SharedString::from(format!(
                            "{id_prefix}-transcript-body-{ix}"
                        )))
                        .test_support()
                        .pt_1p5()
                        .border_t_1()
                        .border_color(rgb(tones.chip))
                        .text_size(px(label_px))
                        .text_color(rgb(p.destructive))
                        .child(err.user_message()),
                );
            }
            TranscriptStatus::Ready(rec) => {
                let full_text = rec.display_text();
                if !full_text.trim().is_empty() {
                    let collapsible = transcript_needs_collapse(dur_ms, full_text);
                    let expanded = self.vm.is_transcript_expanded(&msg.chat, &msg.msg_id);
                    let shown_text = if collapsible && !expanded {
                        truncate_preview_chars(full_text, TRANSCRIPT_LONG_PREVIEW_CHARS)
                    } else {
                        full_text.to_owned()
                    };
                    let sel_id =
                        SharedString::from(format!("{id_prefix}-tr-sel-{ix}-{}", msg.msg_id));
                    let mut transcript = div()
                        .pt_1p5()
                        .border_t_1()
                        .border_color(rgb(tones.chip))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "{id_prefix}-transcript-body-{ix}"
                                )))
                                .test_support()
                                .w_full()
                                .min_w_0()
                                .text_size(px(transcript_px))
                                .line_height(px(transcript_px * LINE_HEIGHT_FACTOR))
                                .text_color(rgb(tones.ink))
                                .child(SelectableText::new(sel_id, shown_text)),
                        );
                    if collapsible {
                        let toggle_label = if expanded { "Show less" } else { "Show more" };
                        let shell_t = shell.clone();
                        let chat_t = msg.chat.clone();
                        let msg_t = msg.msg_id.clone();
                        transcript = transcript.child(
                            div()
                                .id(SharedString::from(format!(
                                    "{id_prefix}-transcript-toggle-{ix}"
                                )))
                                .test_support()
                                .aria_label(toggle_label)
                                .text_size(px(label_px))
                                .text_color(rgb(tones.ink))
                                .cursor_pointer()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    shell_t.update(cx, |this, cx| {
                                        this.vm.toggle_transcript_for_message(&chat_t, &msg_t);
                                        this.sync_after_vm_change(window, cx);
                                    });
                                })
                                .child(toggle_label),
                        );
                    }
                    container = container.child(transcript);
                }
            }
        }

        container.into_any_element()
    }

    /// Live compact voice-recording pill rendered inside the composer's action cluster only
    /// while recording or retained (0% idle). The lit circular `composer-send-btn` next to
    /// it finishes and sends the note.
    pub(crate) fn render_voice_recording_strip(
        &self,
        p: &ShadcnPalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let state = self.vm.voice_record_state();
        let (label, bars) = match state {
            VoiceRecordState::Idle => return None,
            VoiceRecordState::Recording {
                elapsed_ms,
                live_bars,
                ..
            } => (format_voice_clock(*elapsed_ms), live_bars.as_slice()),
            VoiceRecordState::Retained {
                duration_secs,
                waveform,
                ..
            } => (
                format_voice_clock(u64::from(*duration_secs) * 1000),
                waveform.as_slice(),
            ),
        };

        let scale = self.vm.font_scale().percent();
        let label_px = scaled_px(TYPE_LABEL_PX, scale);
        let mut meter_bars = Vec::with_capacity(VOICE_PILL_BARS);
        for i in 0..VOICE_PILL_BARS {
            let level = bars.get(i).copied().unwrap_or(8);
            let h = (3.0 + (f32::from(level) / 100.0) * 13.0).clamp(3.0, 16.0);
            meter_bars.push(
                div()
                    .w(px(2.0))
                    .h(px(h))
                    .rounded_sm()
                    .bg(rgb(p.destructive)),
            );
        }

        Some(
            div()
                .id("voice-recording-strip")
                .test_support()
                .track_focus(&self.voice_record_focus)
                .key_context("PostboxVoiceRecording")
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .px_2()
                .py_0p5()
                .rounded_full()
                .bg(rgb(p.secondary))
                .border_1()
                .border_color(rgb(p.destructive))
                .child(
                    div()
                        .w(px(8.0))
                        .h(px(8.0))
                        .rounded_full()
                        .bg(rgb(p.destructive)),
                )
                .child(
                    div()
                        .id("voice-recording-elapsed")
                        .test_support()
                        .font_family(FONT_MONO)
                        .text_size(px(label_px))
                        .text_color(rgb(p.foreground))
                        .child(label),
                )
                .child(
                    div()
                        .h(px(16.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(2.0))
                        .children(meter_bars),
                )
                .child(
                    div()
                        .id("composer-voice-cancel-btn")
                        .test_support()
                        .px_1p5()
                        .py_0p5()
                        .rounded(px(RADIUS_CHIP_PX))
                        .bg(rgb(p.muted))
                        .text_size(px(label_px))
                        .text_color(rgb(p.foreground))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.vm.cancel_voice_recording("Voice note cancelled");
                            this.sync_after_vm_change(window, cx);
                        }))
                        .child("Cancel"),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcripts_collapse_only_beyond_four_minutes() {
        let text = "a".repeat(2_500);
        assert!(!transcript_needs_collapse(239_000, &text));
        assert!(!transcript_needs_collapse(240_000, &text));
        assert!(transcript_needs_collapse(241_000, &text));
        assert!(!transcript_needs_collapse(600_000, &"a".repeat(400)));
    }

    #[test]
    fn unknown_duration_collapses_only_very_long_transcripts() {
        assert!(!transcript_needs_collapse(0, &"a".repeat(3_500)));
        assert!(!transcript_needs_collapse(0, &"a".repeat(4_000)));
        assert!(transcript_needs_collapse(0, &"a".repeat(4_500)));
    }

    #[test]
    fn clock_shows_length_when_idle_and_position_once_started() {
        assert_eq!(voice_clock_label(0, 83_000, false), "1:23");
        assert_eq!(voice_clock_label(0, 83_000, true), "0:00 / 1:23");
        assert_eq!(voice_clock_label(12_000, 83_000, false), "0:12 / 1:23");
        assert_eq!(voice_clock_label(99_000, 83_000, true), "1:23 / 1:23");
    }

    #[test]
    fn voice_controls_stand_out_on_every_bubble() {
        use crate::theme::contrast_ratio;
        use postbox_core::ThemeChoice;

        for choice in [
            ThemeChoice::ZincDark,
            ThemeChoice::Amoled,
            ThemeChoice::Light,
        ] {
            let p = ShadcnPalette::for_choice(choice);
            for (from_me, flat, surface) in [
                (true, false, p.bubble_outgoing),
                (false, false, p.bubble_incoming),
                (true, true, p.card),
                (false, true, p.card),
            ] {
                let t = voice_tones(&p, from_me, flat);
                let case = format!("{choice:?} from_me={from_me} flat={flat}");
                assert!(contrast_ratio(t.ink, surface) >= 4.5, "{case}: play");
                assert!(contrast_ratio(t.on_ink, t.ink) >= 4.5, "{case}: icon");
                assert!(contrast_ratio(t.ink, t.unplayed) >= 3.0, "{case}: played");
                assert!(contrast_ratio(t.unplayed, surface) >= 2.0, "{case}: dim");
                assert!(contrast_ratio(t.meta, surface) >= 4.5, "{case}: clock");
                assert!(
                    contrast_ratio(t.summary_bullet, surface) >= 7.0,
                    "{case}: bullet"
                );
                assert!(contrast_ratio(t.ink, t.chip) >= 4.5, "{case}: chip text");
                assert_ne!(t.chip, surface, "{case}: chip fill");
            }
        }
    }

    #[test]
    fn preview_truncates_on_char_boundaries() {
        assert_eq!(truncate_preview_chars("äöü", 2), "äö");
        assert_eq!(truncate_preview_chars("ab", 5), "ab");
    }
}
