# Voice notes and playback

A voice note arrives as an inline pill in the timeline with a play control and a duration. Playing one moves it to the top voice playback bar, which keeps playing while the user switches chats and offers play or pause, a seek track, stop, and jump back to the source message. Recording a voice note opens a strip with an elapsed timer, `Enter` to send and `Esc` to cancel. Cached transcripts appear in the transcript panel, and `Ctrl+D` starts live Deepgram dictation at the composer caret.

## Sub-features

- **VN-1 In-chat voice pill** shows one playable pill per voice note with duration and a cached-transcript affordance.
- **VN-2 Top voice playback bar** appears above the timeline, keeps playing across chat switches, and offers play or pause, seek, stop and jump to the source message.
- **VN-3 Voice recording strip** opens on `Ctrl+Shift+M`, shows elapsed time, sends on `Enter` and cancels on `Esc`.
- **VN-4 Transcripts** open with `Ctrl+T`, copy with `Ctrl+C` from the panel, and never refetch a cached transcript.
- **VN-5 Live dictation** starts at the composer caret with `Ctrl+D`, streams eight-bar meter updates, and finishes into the draft, sending with `Ctrl+Enter` when the draft is untouched.

## How to get to it (user POV)

- Open a chat that has a voice note and click the pill in the timeline.
- Press `Ctrl+P` to play or pause the selected voice message, and `Ctrl+T` to show or hide its transcript.
- Use the top bar's play or pause, seek track, stop and jump controls while the bar is visible.
- Press `Ctrl+Shift+M` in the composer to record a voice note, then `Enter` or `Esc`.
- Press `Ctrl+D` in the composer for dictation; press it again to stop, `Esc` to cancel, and `Ctrl+Enter` to send after the final text.

## Driving it with postboxctl and GPUI desktop tests

Preconditions: a Windows host, `DEEPGRAM_API_KEY` set in the user environment for the dictation paths only, a disposable data directory as in [README.md](./README.md), a chat with at least one voice note, and `postboxctl.exe status` answering.

- **Read the state.** `target\release\postboxctl.exe status` reports the active view and a rising frame count, which proves the window is live and rendering while voice plays. Covered by `cargo test -p postbox-ui --features desktop-test renders_shell_with_zero_toolbar_and_window_title`.
- **Play a voice note from the timeline.** The pill switches to a playing state and the top bar appears. Covered by `cargo test -p postbox-ui --features desktop-test m4_voice_pill_top_bar_ctrl_p_and_ctrl_t_toggle`.
- **Keep playing across a chat switch.** Switch chats and the bar stays with its own progress, then the controls still drive the same note. Covered by `cargo test -p postbox-ui --features desktop-test m4_voice_bar_controls_work_from_another_chat`.
- **Keys do not collide.** The voice keys stay out of the GPUI action table and are ignored while the window is inactive. Covered by `cargo test -p postbox-ui --features desktop-test voice_and_dictation_keys_are_not_bound_as_gpui_actions` and `cargo test -p postbox-ui --features desktop-test voice_and_dictation_actions_respect_the_inactive_window_guard`.
- **Record, guard, cancel.** `Ctrl+Shift+M` opens one strip only, `Enter` sends and `Esc` cancels, and the thread composer refuses the shortcut. Covered by `cargo test -p postbox-ui --features desktop-test m4_recording_strip_repeat_guard_enter_esc_and_thread_composer_block` and `cargo test -p postbox-ui --features desktop-test composer_voice_button_renders_the_inline_pill_and_send_finishes_it`.
- **Transcripts.** Copy works for one transcript and for all marked messages, and a second open does not refetch. Covered by `cargo test -p postbox-ui --features desktop-test m4_copy_transcript_and_copy_all_marked_writes_clipboard`.
- **Dictation lifecycle.** Interim text, final text, the meter, the caret and auto-send behave. Covered by `cargo test -p postbox-ui --features desktop-test m5_real_composer_cursor_interims_final_and_meter_lifecycle` and `cargo test -p postbox-ui --features desktop-test m5_cursor_move_during_close_stream_disarms_auto_send`.
- **Voice in the integration ladder.** Download, Deepgram REST use and the immutable cache are covered by `cargo test -p postbox-e2e --test tier3_pairwise_combos`, and the 319-note zero-refetch workload by `cargo test -p postbox-e2e --test tier4_real_world_workloads`.
- **Full gate.** `core-linux` + `desktop-windows` + `release-windows` on the pushed `headSha`.

## Gotchas

- Playback through WASAPI is native Windows only. The bounded GPUI tests prove the clock, the state machine and the paint path with a mock audio backend. A claim about audible output needs a native Windows run.
- Dictation needs a real `DEEPGRAM_API_KEY` and a microphone. Without the key the composer shows the dictation pill disabled, which is correct behavior, not a failed proof.
- The dictation meter only updates while dictation is armed and the window is active. A backgrounded window parks the meter and the eight-bar display freezes.
- The top bar outlives the chat it was started in on purpose. A bar that disappears on chat switch is a regression, not a cleanup.
- `Ctrl+P` is play or pause for the selected voice message, not the print dialog, and it does nothing when the selected message has no audio.
- A voice note whose media has not downloaded shows the pill with a pending state. Waiting is correct; forcing a play before the download finishes proves nothing.
