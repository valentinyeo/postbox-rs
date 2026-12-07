//! Right-click menu on a message bubble (PORU-62): Reply, React, Copy and Delete in a small dark
//! popover with muted shortcut hints, a destructive Delete group and a muted timestamp footer.

use crate::desktop::{PostboxShell, RADIUS_ROW_PX};
use crate::geometry::TYPE_LABEL_PX;
use crate::theme::ShadcnPalette;
use crate::timeline::{format_time_hm, message_day};
use gpui_kit::base::ElementExt as _;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::base::TextSelection;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, ClipboardItem, Context, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, Pixels, Point, SharedString, Size, StatefulInteractiveElement as _,
    Styled as _, Window, div, px, rgb,
};
use postbox_core::ChatKey;
use postbox_media::age::parse_civil_date;
use postbox_media::date_label::MONTH_LABELS;

/// Popover geometry, shared by the clamp estimate and the card itself.
const MESSAGE_MENU_WIDTH_PX: f32 = 236.0;
const MESSAGE_MENU_PADDING_PX: f32 = 6.0;
const MESSAGE_MENU_ITEM_HEIGHT_PX: f32 = 30.0;
/// A 1px hairline plus its 4px margin above and below.
const MESSAGE_MENU_DIVIDER_PX: f32 = 9.0;
const MESSAGE_MENU_FOOTER_HEIGHT_PX: f32 = 24.0;
/// The `gap_0p5` between two children of the card.
const MESSAGE_MENU_GAP_PX: f32 = 2.0;
const MESSAGE_MENU_VIEWPORT_MARGIN_PX: f32 = 8.0;

/// An open message menu: the message it acts on, what that message allows, and where the
/// pointer opened it.
#[derive(Debug, Clone)]
pub(crate) struct MessageContextMenu {
    pub(crate) chat: ChatKey,
    pub(crate) msg_id: String,
    /// Reply sits in the main timeline only, matching the hover bar; a thread row has none.
    pub(crate) allow_reply: bool,
    /// Downloaded viewer images (`Image | Gif | Sticker`) offer `Copy image`.
    pub(crate) allow_copy_image: bool,
    /// Any message carrying an extractable URL offers a direct `Copy link` action.
    pub(crate) allow_copy_link: bool,
    /// Only confirmed Slack messages offer an official Slack permalink.
    pub(crate) allow_copy_slack_link: bool,
    /// Only your own confirmed message can be deleted for everyone.
    pub(crate) allow_delete: bool,
    /// `Sent Jan 15, 2025, 12:00` under the last group, when the timestamp parses.
    pub(crate) timestamp_label: Option<String>,
    /// Window-local pointer position, clamped at render time so the card stays on screen.
    pub(crate) position: Point<Pixels>,
}

impl MessageContextMenu {
    /// Card height for this menu's rows, dividers and footer, used to keep it inside the window.
    pub(crate) fn estimated_height(&self) -> f32 {
        let items = 2
            + usize::from(self.allow_reply)
            + usize::from(self.allow_copy_image)
            + usize::from(self.allow_copy_link)
            + usize::from(self.allow_copy_slack_link)
            + usize::from(self.allow_delete);
        let footer = usize::from(self.timestamp_label.is_some());
        let dividers = 1 + usize::from(self.allow_delete) + footer;
        let children = items + dividers + footer;
        2.0 * (MESSAGE_MENU_PADDING_PX + 1.0)
            + items as f32 * MESSAGE_MENU_ITEM_HEIGHT_PX
            + dividers as f32 * MESSAGE_MENU_DIVIDER_PX
            + footer as f32 * MESSAGE_MENU_FOOTER_HEIGHT_PX
            + (children - 1) as f32 * MESSAGE_MENU_GAP_PX
    }
}

/// Slides the card inside the window so a right-click near the bottom or right edge never clips.
pub(crate) fn clamp_message_menu_position(
    anchor: Point<Pixels>,
    menu_height: f32,
    viewport: Size<Pixels>,
) -> Point<Pixels> {
    let margin = MESSAGE_MENU_VIEWPORT_MARGIN_PX;
    let max_x = f32::from(viewport.width) - MESSAGE_MENU_WIDTH_PX - margin;
    let max_y = f32::from(viewport.height) - menu_height - margin;
    Point::new(
        px(f32::from(anchor.x).clamp(margin, max_x.max(margin))),
        px(f32::from(anchor.y).clamp(margin, max_y.max(margin))),
    )
}

/// `Sent Jan 15, 2025, 12:00` or `Received ...` for a message timestamp, reading the same UTC
/// clock the timeline shows. A Slack epoch resolves to its day; an unparseable `ts` gives `None`.
pub(crate) fn format_message_menu_timestamp(ts: &str, from_me: bool) -> Option<String> {
    let (year, month, day) = parse_civil_date(&message_day(ts))?;
    let month_label = MONTH_LABELS.get(usize::try_from(month - 1).ok()?)?;
    let verb = if from_me { "Sent" } else { "Received" };
    let clock = format_time_hm(ts);
    let has_clock = clock.len() == 5
        && clock.as_bytes()[2] == b':'
        && clock.bytes().filter(u8::is_ascii_digit).count() == 4;
    let date = format!("{verb} {month_label} {day}, {year}");
    if !has_clock {
        return Some(date);
    }
    Some(format!("{date}, {clock}"))
}

/// One row of the message menu and the shell call it makes on the menu's message.
struct MessageMenuItem {
    id: &'static str,
    label: &'static str,
    shortcut: Option<&'static str>,
    label_color: u32,
    enabled: bool,
    action: fn(&mut PostboxShell, &ChatKey, &str, &mut Window, &mut Context<PostboxShell>),
}

/// A 1px hairline between two groups of the menu.
fn menu_divider(p: &ShadcnPalette) -> AnyElement {
    div()
        .h(px(1.0))
        .my_1()
        .mx_1()
        .bg(rgb(p.border))
        .into_any_element()
}

impl PostboxShell {
    /// Opens the message menu, closing the chat menu and the `+` composer menu first so only one
    /// popover is ever on screen. The message stays unselected.
    pub(crate) fn open_message_menu(&mut self, menu: MessageContextMenu) {
        self.chat_menu = None;
        self.close_composer_menu();
        self.message_menu = Some(menu);
    }

    pub(crate) fn close_message_menu(&mut self, cx: &mut Context<Self>) {
        if self.message_menu.take().is_some() {
            cx.notify();
        }
    }

    fn render_message_menu_item(
        &self,
        p: &ShadcnPalette,
        menu: &MessageContextMenu,
        item: MessageMenuItem,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let MessageMenuItem {
            id,
            label,
            shortcut,
            label_color,
            enabled,
            action,
        } = item;
        let (chat, msg_id) = (menu.chat.clone(), menu.msg_id.clone());
        div()
            .id(SharedString::from(id))
            .test_support()
            .aria_label(SharedString::from(label))
            .px_2p5()
            .h(px(MESSAGE_MENU_ITEM_HEIGHT_PX))
            .rounded(px(RADIUS_ROW_PX - 4.0))
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .when(enabled, |el| {
                el.cursor_pointer()
                    .hover(|style| style.bg(rgb(p.accent)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.message_menu = None;
                        action(this, &chat, &msg_id, window, cx);
                        this.sync_after_vm_change(window, cx);
                    }))
            })
            .child(
                div()
                    .text_size(px(TYPE_LABEL_PX + 1.0))
                    .text_color(rgb(label_color))
                    .child(SharedString::from(label)),
            )
            .when_some(shortcut, |el, hint| {
                el.child(
                    div()
                        .font_family(crate::FONT_MONO)
                        .text_size(px(TYPE_LABEL_PX))
                        .text_color(rgb(p.muted_foreground))
                        .child(hint),
                )
            })
            .into_any_element()
    }

    pub(crate) fn render_message_context_menu(
        &self,
        p: &ShadcnPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(menu) = &self.message_menu else {
            return div().into_any_element();
        };
        let position = clamp_message_menu_position(
            menu.position,
            menu.estimated_height(),
            window.viewport_size(),
        );
        let has_selection = !TextSelection::selected_text(window, cx).is_empty();
        let can_copy = has_selection
            || self
                .vm
                .copyable_text_for_message(&menu.chat, &menu.msg_id)
                .is_some();

        let mut rows = Vec::new();
        if menu.allow_reply {
            rows.push(self.render_message_menu_item(
                p,
                menu,
                MessageMenuItem {
                    id: "msg-menu-reply",
                    label: "Reply",
                    shortcut: Some("Ctrl+Shift+R"),
                    label_color: p.foreground,
                    enabled: true,
                    action: |this, _, msg_id, _, _| {
                        this.vm.start_reply_to_message(msg_id);
                    },
                },
                cx,
            ));
        }
        rows.push(self.render_message_menu_item(
            p,
            menu,
            MessageMenuItem {
                id: "msg-menu-react",
                label: "React...",
                shortcut: Some("Ctrl+R"),
                label_color: p.foreground,
                enabled: true,
                action: |this, chat, msg_id, _, _| {
                    this.vm.open_reaction_picker_for_message(chat, msg_id);
                },
            },
            cx,
        ));
        rows.push(menu_divider(p));
        rows.push(self.render_message_menu_item(
            p,
            menu,
            MessageMenuItem {
                id: "msg-menu-copy",
                label: "Copy",
                shortcut: Some("Ctrl+C"),
                label_color: if can_copy {
                    p.foreground
                } else {
                    p.muted_foreground
                },
                enabled: can_copy,
                action: |this, chat, msg_id, window, cx| {
                    let selected = TextSelection::selected_text(window, cx);
                    if !selected.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(selected));
                        this.vm.set_status_notice("Selection copied");
                    } else {
                        this.vm.copy_message_text(chat, msg_id);
                    }
                },
            },
            cx,
        ));
        if menu.allow_copy_image {
            rows.push(self.render_message_menu_item(
                p,
                menu,
                MessageMenuItem {
                    id: "msg-menu-copy-image",
                    label: "Copy image",
                    shortcut: None,
                    label_color: p.foreground,
                    enabled: true,
                    action: |this, chat, msg_id, _, _| {
                        this.vm.copy_message_image(chat, msg_id);
                    },
                },
                cx,
            ));
        }
        if menu.allow_copy_link {
            rows.push(self.render_message_menu_item(
                p,
                menu,
                MessageMenuItem {
                    id: "msg-menu-copy-url",
                    label: "Copy link",
                    shortcut: None,
                    label_color: p.foreground,
                    enabled: true,
                    action: |this, chat, msg_id, _, _| {
                        this.vm.copy_message_url(chat, msg_id);
                    },
                },
                cx,
            ));
        }
        if menu.allow_copy_slack_link {
            rows.push(self.render_message_menu_item(
                p,
                menu,
                MessageMenuItem {
                    id: "msg-menu-copy-slack-link",
                    label: "Copy Slack link",
                    shortcut: None,
                    label_color: p.foreground,
                    enabled: true,
                    action: |this, chat, msg_id, _, _| {
                        this.vm.copy_slack_link(chat, msg_id);
                    },
                },
                cx,
            ));
        }
        if menu.allow_delete {
            rows.push(menu_divider(p));
            rows.push(self.render_message_menu_item(
                p,
                menu,
                MessageMenuItem {
                    id: "msg-menu-delete",
                    label: "Delete",
                    shortcut: None,
                    label_color: p.destructive,
                    enabled: true,
                    action: |this, chat, msg_id, _, _| {
                        this.vm.delete_message_for_everyone(chat, msg_id);
                    },
                },
                cx,
            ));
        }
        if let Some(stamp) = &menu.timestamp_label {
            let stamp = SharedString::from(stamp.clone());
            rows.push(menu_divider(p));
            rows.push(
                div()
                    .id("msg-menu-timestamp")
                    .test_support()
                    .aria_label(stamp.clone())
                    .px_2p5()
                    .h(px(MESSAGE_MENU_FOOTER_HEIGHT_PX))
                    .flex()
                    .items_center()
                    .text_size(px(TYPE_LABEL_PX))
                    .text_color(rgb(p.muted_foreground))
                    .child(stamp)
                    .into_any_element(),
            );
        }

        let card = div()
            .id("message-context-menu")
            .test_support()
            .absolute()
            .left(position.x)
            .top(position.y)
            .w(px(MESSAGE_MENU_WIDTH_PX))
            .p(px(MESSAGE_MENU_PADDING_PX))
            .rounded(px(RADIUS_ROW_PX))
            .bg(rgb(p.popover))
            .border_1()
            .border_color(rgb(p.border))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap_0p5()
            .keep_text_selection("message-context-menu-keep-selection")
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .children(rows);

        div()
            .id("message-context-menu-backdrop")
            .test_support()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_message_menu(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.close_message_menu(cx);
                }),
            )
            .child(card)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu(allow_reply: bool, allow_delete: bool, stamped: bool) -> MessageContextMenu {
        MessageContextMenu {
            chat: ChatKey::new(postbox_core::Provider::Whatsapp, "main", "a@s.whatsapp.net"),
            msg_id: "m1".into(),
            allow_reply,
            allow_copy_image: false,
            allow_copy_link: false,
            allow_copy_slack_link: false,
            allow_delete,
            timestamp_label: stamped.then(|| "Sent Jan 15, 2025, 12:00".to_owned()),
            position: Point::new(px(0.0), px(0.0)),
        }
    }

    #[test]
    fn bottom_right_right_clicks_stay_inside_the_viewport() {
        let viewport = Size {
            width: px(1200.0),
            height: px(800.0),
        };
        let height = menu(true, true, true).estimated_height();
        let corner = Point::new(px(1190.0), px(790.0));
        let clamped = clamp_message_menu_position(corner, height, viewport);
        assert_eq!(
            clamped,
            Point::new(
                px(1200.0 - MESSAGE_MENU_WIDTH_PX - MESSAGE_MENU_VIEWPORT_MARGIN_PX),
                px(800.0 - height - MESSAGE_MENU_VIEWPORT_MARGIN_PX),
            )
        );

        let margin = px(MESSAGE_MENU_VIEWPORT_MARGIN_PX);
        let off_left = Point::new(px(-20.0), px(2.0));
        let top_left = clamp_message_menu_position(off_left, height, viewport);
        assert_eq!(top_left, Point::new(margin, margin));

        let inside = Point::new(px(300.0), px(200.0));
        assert_eq!(
            clamp_message_menu_position(inside, height, viewport),
            inside
        );

        // A window smaller than the card pins it to the top-left margin instead of panicking.
        let tiny = Size {
            width: px(100.0),
            height: px(80.0),
        };
        assert_eq!(
            clamp_message_menu_position(Point::new(px(50.0), px(50.0)), height, tiny),
            top_left
        );
    }

    #[test]
    fn estimated_height_grows_with_reply_delete_and_the_footer() {
        let bare = menu(false, false, false).estimated_height();
        let full = menu(true, true, true).estimated_height();
        assert!(bare > 2.0 * MESSAGE_MENU_ITEM_HEIGHT_PX);
        assert!(menu(true, false, false).estimated_height() > bare);
        assert!(menu(false, true, false).estimated_height() > bare);
        assert!(menu(false, false, true).estimated_height() > bare);
        assert!(full > menu(true, true, false).estimated_height());

        let mut with_copy_link = menu(false, false, false);
        with_copy_link.allow_copy_link = true;
        assert_eq!(
            with_copy_link.estimated_height() - bare,
            MESSAGE_MENU_ITEM_HEIGHT_PX + MESSAGE_MENU_GAP_PX
        );

        let mut with_slack_link = menu(false, false, false);
        with_slack_link.allow_copy_slack_link = true;
        assert_eq!(
            with_slack_link.estimated_height() - bare,
            MESSAGE_MENU_ITEM_HEIGHT_PX + MESSAGE_MENU_GAP_PX
        );

        let mut with_copy_image = menu(false, false, false);
        with_copy_image.allow_copy_image = true;
        assert_eq!(
            with_copy_image.estimated_height() - bare,
            MESSAGE_MENU_ITEM_HEIGHT_PX + MESSAGE_MENU_GAP_PX
        );
    }

    #[test]
    fn timestamps_read_as_a_short_date_and_clock() {
        assert_eq!(
            format_message_menu_timestamp("2026-12-04T07:05:33Z", true).as_deref(),
            Some("Sent Dec 4, 2026, 07:05")
        );
        assert_eq!(
            format_message_menu_timestamp("2025-01-15T12:00:00+00:00", false).as_deref(),
            Some("Received Jan 15, 2025, 12:00")
        );
        // A Slack epoch resolves to its UTC day and clock, never a run of digits.
        assert_eq!(
            format_message_menu_timestamp("1700000180.123456", false).as_deref(),
            Some("Received Nov 14, 2023, 22:16")
        );
        // A bare day keeps the date and drops the clock.
        assert_eq!(
            format_message_menu_timestamp("2025-01-15", true).as_deref(),
            Some("Sent Jan 15, 2025")
        );
    }

    #[test]
    fn empty_or_invalid_timestamps_give_no_footer() {
        for ts in ["", "garbage", "2025-13-01T00:00:00Z", "12:00", "1234"] {
            assert_eq!(format_message_menu_timestamp(ts, true), None, "{ts:?}");
        }
    }
}
