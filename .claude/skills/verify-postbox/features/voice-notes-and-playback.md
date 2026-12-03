# Voice notes and playback

A voice note arrives as an inline pill in the timeline with a play control, a duration and a `1x`/`1.5x`/`2x` speed cycler. Playing one moves it to the top voice playback bar, which keeps playing while the user switches chats and offers play or pause, a seek track, a speed cycler, stop, and a jump back to the chat that is playing. Recording a voice note opens a strip with an elapsed timer, `Enter` to send and `Esc` to cancel. Cached transcripts render as raw text inline inside the pill at 12 px, and `Ctrl+D` starts live Deepgram dictation at the composer caret.

## Sub-features

- **VN-1 In-chat voice pill** shows one playable pill per voice note with duration, a `1x`/`1.5x`/`2x` speed cycler, and an inline raw transcript.
- **VN-2 Top voice playback bar** appears above the timeline, keeps playing across chat switches, and offers play or pause, seek, a speed cycler, stop and jump to the playing chat.
- **VN-3 Voice recording strip** opens on `Ctrl+Shift+M` or the mic button, shows elapsed time, sends on `Enter` and cancels on `Esc`.
- **VN-4 Inline raw transcripts (PORU-48)** render verbatim Deepgram text, never an LLM rewrite, and collapse behind `Show more` only for long notes.
- **VN-5 Live dictation** starts at the composer caret with `Ctrl+D`, streams eight-bar meter updates, finishes into the draft, and sends on `Ctrl+Enter` pressed while dictating when the draft is untouched.

## How to get to it (user POV)

- Open a chat that has a voice note and click the pill in the timeline.
- Click the `1x` chip on the pill or in the top bar to cycle playback speed.
- Press `Ctrl+P` to play or pause the selected voice message, and `Ctrl+T` to expand or collapse its transcript inline.
- Use the top bar's play or pause, seek track, speed, stop and jump controls while the bar is visible; clicking the bar's title area jumps to the chat that is playing.
- Press `Ctrl+Shift+M` in the composer, or click the mic button, then `Enter` or `Esc`.
- Press `Ctrl+D` in the composer, or click the dictate button, for dictation; press it again to stop, `Esc` to cancel, and `Ctrl+Enter` while dictating to finish and send.
- Open the thread panel on Slack and click `thread-dictate-btn` to dictate a reply into the thread composer.
- Press `Ctrl+K` and pick `Copy transcript` or `Copy all transcripts` to copy transcript text.

## Driving it with postboxctl and GPUI desktop tests

Preconditions: a Windows host, `DEEPGRAM_API_KEY` set in the user environment for the dictation paths only, a disposable data directory as in [README.md](./README.md), a chat with at least one voice note (including one over 4:00 if the transcript paths matter), and `postboxctl.exe status` answering.

- **Read the state.** `target\release\postboxctl.exe status` reports the view and a rising frame count, which proves the window is live and rendering while voice plays. Covered by `cargo test -p postbox-ui --features desktop-test renders_shell_with_zero_toolbar_and_window_title`.
- **Play a voice note from the timeline.** The pill switches to a playing state and the top bar appears. Covered by `cargo test -p postbox-ui --features desktop-test m4_voice_pill_top_bar_ctrl_p_and_ctrl_t_toggle`.
- **Keep playing across a chat switch.** Switch chats and the bar stays with its own progress, then the controls still drive the same note. Covered by `cargo test -p postbox-ui --features desktop-test m4_voice_bar_controls_work_from_another_chat`.
- **Jump from the top bar.** While a note plays in another chat, click the bar: the playing chat opens and the caret sits in the composer. It jumps to the chat, not to the specific message. Covered by `cargo test -p postbox-ui --features desktop-test m4_voice_bar_controls_work_from_another_chat` and `cargo test -p postbox-ui --features desktop-test voice_bar_jump_leaves_the_caret_in_the_composer`.
- **Cycle speed.** Click the speed chip on the pill or in the top bar: the label walks `1x` → `1.5x` → `2x` → `1x` and the choice persists for later notes. Covered by `cargo test -p postbox-ui --features desktop-test m4_voice_pill_top_bar_ctrl_p_and_ctrl_t_toggle`.
- **Keys do not collide.** The voice keys stay out of the GPUI action table and are ignored while the window is inactive. Covered by `cargo test -p postbox-ui --features desktop-test voice_and_dictation_keys_are_not_bound_as_gpui_actions` and `cargo test -p postbox-ui --features desktop-test voice_and_dictation_actions_respect_the_inactive_window_guard`.
- **Record, guard, cancel.** `Ctrl+Shift+M`, the mic button and `composer-voice-btn` each open one strip only, `Enter` sends and `Esc` cancels, and the thread composer refuses the shortcut. Covered by `cargo test -p postbox-ui --features desktop-test m4_recording_strip_repeat_guard_enter_esc_and_thread_composer_block` and `cargo test -p postbox-ui --features desktop-test composer_voice_button_renders_the_inline_pill_and_send_finishes_it`.
- **Short transcript, always open.** A note of 4:00 or less shows its transcript in full inside the pill with no `Show more` control, whether or not `Ctrl+T` was pressed. Covered by `cargo test -p postbox-ui --features desktop-test m4_transcripts_expand_up_to_four_minutes_and_collapse_beyond`.
- **Long transcript, collapsed.** A 4:01 note, or an unknown-duration transcript over 4,000 characters, shows a 400-character preview with `Show more`; `Show more`, `Show less` and `Ctrl+T` toggle it. Covered by `cargo test -p postbox-ui --features desktop-test m4_transcripts_expand_up_to_four_minutes_and_collapse_beyond`.
- **Raw text, never a rewrite.** The pill text is the Deepgram text verbatim; no formatting request is made even when a formatted copy sits in the cache. Covered by `cargo test -p postbox-ui --features desktop-test transcripts_never_request_llm_formatting_and_always_show_raw_text`.
- **Copy a transcript.** `Ctrl+C` copies the message text, not the transcript. `Ctrl+K` then `Copy transcript` writes the raw text for the selected voice note, and `Copy all transcripts` writes every marked one oldest-first. Covered by `cargo test -p postbox-ui --features desktop-test m4_copy_transcript_and_copy_all_marked_writes_clipboard`.
- **Dictation lifecycle.** Interim text, final text, the meter, the caret and auto-send behave, and `Ctrl+Enter` is pressed while dictating to arm finish and send. Covered by `cargo test -p postbox-ui --features desktop-test m5_real_composer_cursor_interims_final_and_meter_lifecycle` and `cargo test -p postbox-ui --features desktop-test m5_cursor_move_during_close_stream_disarms_auto_send`.
- **Dictation buttons.** `composer-dictate-btn` starts dictation in the main composer and `composer-send-btn` sends the result; `thread-dictate-btn` starts it in the thread composer and stops it there. Covered by `cargo test -p postbox-ui --features desktop-test thread_dictate_button_targets_thread_and_stops_dictation`.
- **Voice in the integration ladder.** Download, Deepgram REST use, the immutable cache and the zero-refetch reopen path are covered by `cargo test -p postbox-ui --test m4_workflow transcript_immutable_cache_retry_once_per_open_and_marked_raw_copy`, `cargo test -p postbox-e2e --test tier3_pairwise_combos`, and the 319-note workload by `cargo test -p postbox-e2e --test tier4_real_world_workloads`.
- **Full gate.** `core-linux` + `desktop-windows` + `release-windows` on the pushed `headSha`.

## Gotchas

- Playback through WASAPI is native Windows only. The bounded GPUI tests prove the clock, the state machine and the paint path with a mock audio backend. A claim about audible output needs a native Windows run.
- There is no separate transcript panel and no formatted transcript mode. The transcript renders inline inside the voice pill at 12 px, verbatim from the raw Deepgram text, so looking for a side panel is looking for a surface that does not exist.
- `Ctrl+C` copies the selected message text, never a transcript. Transcripts are copied through `Ctrl+K` → `Copy transcript` or `Copy all transcripts`.
- Without `DEEPGRAM_API_KEY` there is no disabled dictation pill. Pressing `Ctrl+D` or clicking the mic button refuses to start and shows `Set DEEPGRAM_API_KEY to enable dictation`, which is correct behavior, not a failed proof.
- `Ctrl+Enter` only arms auto-send while dictation is running, and only when the draft, the chat and the caret stayed untouched. Pressing it afterwards is an ordinary composer keypress.
- The dictation meter only updates while dictation is armed and the window is active. A backgrounded window parks the meter and the eight-bar display freezes.
- The top bar outlives the chat it was started in on purpose. A bar that disappears on chat switch is a regression, not a cleanup.
- `Ctrl+P` is play or pause for the selected voice message, not the print dialog, and it does nothing when the selected message has no audio.
- A voice note whose media has not downloaded shows the pill with a `DL` glyph. Clicking play or pressing `Ctrl+P` downloads the media and auto-plays once the bytes arrive; that is the intended path, not a stalled proof.
- A cached transcript is refetched at most once per chat open. A reopen that re-requests Deepgram more than once is the regression `transcript_immutable_cache_retry_once_per_open_and_marked_raw_copy` guards.
