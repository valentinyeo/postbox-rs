//! Beeper-style floating composer parts for the GPUI desktop shell (PORU-24):
//! - the circular `+` button that opens the composer action menu,
//! - the `+` menu with colored icon badges, mirroring the approved wireframe,
//! - the right-hand action cluster with the inline dictation / voice pills and the send button.

use crate::desktop::{COMPOSER_ACTION_BUTTON_PX, COMPOSER_MENU_WIDTH_PX, PostboxShell};
use crate::theme::ShadcnPalette;
use crate::viewmodel::FocusTarget;
use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, ExternalPaths, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window,
    div, px, rgb,
};

/// Blue circle behind the `Add GIF` menu badge.
const GIF_BADGE_COLOR: u32 = 0x2563EB;
/// Neutral light circle behind the `Add Attachment` menu badge.
const ATTACH_BADGE_COLOR: u32 = 0xD4D4D8;
/// Warm yellow circle behind the `Add Emoji` menu badge.
const EMOJI_BADGE_COLOR: u32 = 0xEAB308;
/// Purple circle behind the chat view toggle menu badge.
const VIEW_BADGE_COLOR: u32 = 0x9333EA;
/// Dark glyph color on the light badge circles.
const BADGE_DARK_GLYPH_COLOR: u32 = 0x27272A;
/// White glyph color on the colored badge circles.
const BADGE_LIGHT_GLYPH_COLOR: u32 = 0xFFFFFF;
/// Diameter of one colored menu icon badge.
const MENU_BADGE_PX: f32 = 24.0;
/// Glyph size inside one menu icon badge.
const MENU_BADGE_GLYPH_PX: f32 = 12.0;
/// Glyph size inside one circular composer action button.
const ACTION_GLYPH_PX: f32 = 16.0;
/// Height of one `+` menu row, matching the wireframe's 38px touch target.
const MENU_ITEM_HEIGHT_PX: f32 = 38.0;
/// Text size of one `+` menu label.
const MENU_LABEL_PX: f32 = 13.0;
/// Text size of one `+` menu shortcut hint.
const MENU_SHORTCUT_PX: f32 = 11.0;

impl PostboxShell {
    /// The circular `+` button that opens the Beeper-style composer menu. Shows an `x`
    /// while the menu is open, mirroring the approved wireframe.
    pub(crate) fn render_composer_plus_button(
        &self,
        p: &ShadcnPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let icon = if self.composer_menu_open {
            IconName::X
        } else {
            IconName::Plus
        };
        div()
            .id("composer-plus-btn")
            .test_support()
            .w(px(COMPOSER_ACTION_BUTTON_PX))
            .h(px(COMPOSER_ACTION_BUTTON_PX))
            .flex_shrink_0()
            .rounded_full()
            .bg(rgb(p.muted))
            .hover(|style| style.bg(rgb(p.accent)))
            .flex()
            .items_center()
            .justify_center()
            .text_color(rgb(p.foreground))
            .cursor_pointer()
            // The `+` button owns its own open/close toggle, so its clicks never bubble to
            // the root's outside-click handler, which would close the menu first.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_composer_menu();
                cx.notify();
            }))
            .child(div().text_size(px(ACTION_GLYPH_PX)).child(Icon::new(icon)))
            .into_any_element()
    }

    /// One clean right-hand cluster: the inline dictation / voice pills while either is
    /// active, otherwise the dictate and voice message buttons, plus the circular send
    /// button that lights up once there is something to send.
    pub(crate) fn render_composer_action_cluster(
        &self,
        p: &ShadcnPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let dictating = self
            .vm
            .live_dictation()
            .is_some_and(|d| !d.in_thread && d.phase.is_active());
        let recording = self.vm.voice_record_state().is_active();
        let send_ready = !self.vm.composer_text().is_empty()
            || !self.vm.staged_attachments().is_empty()
            || dictating
            || recording;
        let (send_bg, send_fg) = if send_ready {
            (p.primary, p.primary_foreground)
        } else {
            (p.muted, p.muted_foreground)
        };

        let dictation_pill = self.render_dictation_mic_pill(false, p, cx);
        let voice_pill = self.render_voice_recording_strip(p, cx);

        div()
            .id("composer-action-bar")
            .test_support()
            .flex()
            .flex_row()
            .items_end()
            .gap_1()
            .flex_shrink_0()
            .when_some(dictation_pill, |bar, pill| bar.child(pill))
            .when_some(voice_pill, |bar, pill| bar.child(pill))
            .when(!dictating && !recording, |bar| {
                bar.child(
                    div()
                        .id("composer-dictate-btn")
                        .test_support()
                        .w(px(COMPOSER_ACTION_BUTTON_PX))
                        .h(px(COMPOSER_ACTION_BUTTON_PX))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(rgb(p.muted_foreground))
                        .hover(|style| style.bg(rgb(p.muted)))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.refresh_deepgram_key_availability();
                            this.sync_selections_to_vm(cx);
                            this.vm.toggle_dictation(true);
                            this.sync_after_vm_change(window, cx);
                        }))
                        .child(
                            div()
                                .text_size(px(ACTION_GLYPH_PX))
                                .child(Icon::new(IconName::Mic)),
                        ),
                )
                .child(
                    div()
                        .id("composer-voice-btn")
                        .test_support()
                        .w(px(COMPOSER_ACTION_BUTTON_PX))
                        .h(px(COMPOSER_ACTION_BUTTON_PX))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(rgb(p.muted_foreground))
                        .hover(|style| style.bg(rgb(p.muted)))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.vm.toggle_voice_recording(true);
                            this.sync_after_vm_change(window, cx);
                        }))
                        .child(
                            div()
                                .text_size(px(ACTION_GLYPH_PX))
                                .child(Icon::new(IconName::AudioLines)),
                        ),
                )
            })
            .child(
                div()
                    .id("composer-send-btn")
                    .test_support()
                    .w(px(COMPOSER_ACTION_BUTTON_PX))
                    .h(px(COMPOSER_ACTION_BUTTON_PX))
                    .rounded_full()
                    .bg(rgb(send_bg))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(rgb(send_fg))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.sync_selections_to_vm(cx);
                        if this.vm.is_dictation_active() {
                            this.vm.finish_dictation_and_auto_send();
                        } else if this.vm.voice_record_state().is_active() {
                            this.vm.finish_voice_recording();
                        } else {
                            this.vm.submit_composer_message();
                        }
                        // The next message is typed right away, while this one is still in flight.
                        this.vm.set_focus(FocusTarget::Composer);
                        this.sync_after_vm_change(window, cx);
                    }))
                    .child(
                        div()
                            .text_size(px(ACTION_GLYPH_PX))
                            .child(Icon::new(IconName::ArrowUp)),
                    ),
            )
            .into_any_element()
    }

    /// The Beeper-style `+` menu, rendered directly above the floating composer card and
    /// left-aligned to its edge. One colored icon badge per row plus a muted shortcut hint.
    pub(crate) fn render_composer_plus_menu(
        &self,
        p: &ShadcnPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view_label = if self.vm.chat_replies_fold() {
            "Switch to WhatsApp view"
        } else {
            "Switch to Slack view"
        };

        let drop_accent = p.primary;
        div()
            .id("composer-plus-menu")
            .test_support()
            .mb(px(10.0))
            .w(px(COMPOSER_MENU_WIDTH_PX))
            .p_1p5()
            .rounded(px(14.0))
            .bg(rgb(p.card))
            .border_1()
            .border_color(rgb(p.border))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap_0p5()
            // The menu is opaque and floats over the timeline, so a click inside it must never
            // reach a message, a link or an image behind the popup. Scroll passes through.
            .block_mouse_except_scroll()
            .on_drop::<ExternalPaths>(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                cx.stop_propagation();
                this.close_composer_menu();
                this.vm.stage_dropped_files(paths.paths());
                this.sync_after_vm_change(window, cx);
            }))
            .drag_over::<ExternalPaths>(move |style, _, _, _| style.border_color(rgb(drop_accent)))
            // Clicks inside the menu belong to the menu, so they never reach the root's
            // outside-click handler that would close it.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .child(self.composer_menu_item(
                p,
                "composer-gif-btn",
                "Add GIF",
                None,
                GIF_BADGE_COLOR,
                BADGE_LIGHT_GLYPH_COLOR,
                IconName::Hash,
                |this, window, cx| {
                    this.close_composer_menu();
                    this.sync_selections_to_vm(cx);
                    this.refresh_giphy_key_availability();
                    this.vm.open_giphy_picker();
                    this.sync_after_vm_change(window, cx);
                },
                cx,
            ))
            .child(self.composer_menu_item(
                p,
                "composer-attach-btn",
                "Add Attachment",
                None,
                ATTACH_BADGE_COLOR,
                BADGE_DARK_GLYPH_COLOR,
                IconName::Paperclip,
                |this, window, cx| {
                    this.close_composer_menu();
                    this.vm.request_attachment_picker();
                    this.sync_after_vm_change(window, cx);
                },
                cx,
            ))
            .child(self.composer_menu_item(
                p,
                "composer-emoji-btn",
                "Add Emoji",
                Some(":"),
                EMOJI_BADGE_COLOR,
                BADGE_DARK_GLYPH_COLOR,
                IconName::FaceSlightlySmiling,
                |this, window, cx| {
                    this.close_composer_menu();
                    this.sync_selections_to_vm(cx);
                    this.vm.open_insert_emoji_picker();
                    this.sync_after_vm_change(window, cx);
                },
                cx,
            ))
            .child(div().h(px(1.0)).mx_2().my_1().bg(rgb(p.border)))
            .child(self.composer_menu_item(
                p,
                "composer-style-btn",
                view_label,
                None,
                VIEW_BADGE_COLOR,
                BADGE_LIGHT_GLYPH_COLOR,
                IconName::MessageSquare,
                |this, window, cx| {
                    this.close_composer_menu();
                    let current = this.vm.chat_replies_fold();
                    this.vm.set_chat_replies_fold(!current);
                    this.sync_after_vm_change(window, cx);
                },
                cx,
            ))
            .into_any_element()
    }

    /// One `+` menu row: colored circular icon badge, crisp label, right-aligned shortcut.
    #[allow(clippy::too_many_arguments)]
    fn composer_menu_item(
        &self,
        p: &ShadcnPalette,
        id: &'static str,
        label: &'static str,
        shortcut: Option<&'static str>,
        badge_bg: u32,
        badge_glyph: u32,
        icon: IconName,
        action: impl Fn(&mut PostboxShell, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .id(id)
            .test_support()
            .h(px(MENU_ITEM_HEIGHT_PX))
            .px(px(10.0))
            .rounded(px(9.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .hover(|style| style.bg(rgb(p.accent)))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                action(this, window, cx);
            }))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(11.0))
                    .child(
                        div()
                            .w(px(MENU_BADGE_PX))
                            .h(px(MENU_BADGE_PX))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(rgb(badge_bg))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(rgb(badge_glyph))
                            .child(
                                div()
                                    .text_size(px(MENU_BADGE_GLYPH_PX))
                                    .child(Icon::new(icon)),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(MENU_LABEL_PX))
                            .text_color(rgb(p.foreground))
                            .child(label),
                    ),
            )
            .when_some(shortcut, |item, shortcut| {
                item.child(
                    div()
                        .text_size(px(MENU_SHORTCUT_PX))
                        .text_color(rgb(p.muted_foreground))
                        .child(shortcut),
                )
            })
            .into_any_element()
    }
}
