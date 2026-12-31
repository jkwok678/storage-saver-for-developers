//! One recommended item: what it is, and the ways to look at it or move it to the Trash.

use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _};
use gpui_kit::{
    AnyElement, App, ClickEvent, Div, ElementId, Entity, FontWeight, Role, SharedString,
    TestSupportExt as _, div, prelude::*, px, rgb,
};
use storage_saver_core::ai::AiRecommendation;
use storage_saver_core::scan::TrashOutcome;

use super::style::{RED, filled};
use super::trash::{CardId, Trash};
use crate::disclaimer;
use crate::format::format_bytes;
use crate::icons::AppIcon;
use crate::paths::Os;
use crate::theme::{GREY, palette};

/// `message` scopes the prompt to one reply when the same path is recommended twice.
pub fn card(
    rec: &AiRecommendation,
    message: usize,
    index: usize,
    trash: &Entity<Trash>,
    cx: &App,
) -> impl IntoElement + use<> {
    let id = CardId {
        message,
        path: rec.path.clone(),
    };
    let flow = trash.read(cx);
    let moved = flow.is_moved(&rec.path);
    let prompting = !moved && rec.exists && flow.is_prompting(&id);
    let (background, border) = if moved {
        palette(cx).moved_card
    } else {
        palette(cx).card
    };
    let error = flow.error(&rec.path).map(|error| {
        LiveRegion::new("error", error.to_string())
            .assertive()
            .text_size(px(11.0))
            .text_color(rgb(RED))
    });
    let actions = if moved {
        moved_info(flow.outcome(&rec.path), cx).into_any_element()
    } else if !rec.exists {
        div()
            .text_size(px(11.0))
            .text_color(cx.theme().muted_foreground)
            .child("Not found on disk")
            .into_any_element()
    } else if prompting {
        prompt(id, trash, cx).into_any_element()
    } else {
        buttons(id, trash, cx).into_any_element()
    };

    div()
        .id(("card", index))
        .test_support()
        .role(Role::Group)
        .aria_label(description(rec))
        .flex()
        .flex_col()
        .gap(px(6.0))
        .px(px(10.0))
        .py(px(9.0))
        .rounded(px(9.0))
        .border_1()
        .border_color(rgb(border))
        .bg(rgb(background))
        .when(moved, |this| this.opacity(0.85))
        .child(header(rec, prompting, cx))
        .when(!rec.reason.is_empty(), |this| {
            this.child(
                div()
                    .text_size(px(11.5))
                    .text_color(rgb(palette(cx).reason))
                    .child(rec.reason.clone()),
            )
        })
        .children(error)
        .child(actions)
}

fn safety_label(rec: &AiRecommendation) -> &'static str {
    if rec.safety == "safe" {
        "Safe"
    } else {
        "Review"
    }
}

/// Everything the card shows about the item, for screen readers.
fn description(rec: &AiRecommendation) -> String {
    [
        rec.path.clone(),
        rec.bytes.map(format_bytes).unwrap_or_default(),
        safety_label(rec).into(),
        rec.reason.clone(),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(", ")
}

/// `whole_path` wraps the path instead of cutting it short, so it can be read before confirming.
fn header(rec: &AiRecommendation, whole_path: bool, cx: &App) -> impl IntoElement + use<> {
    let icon = if rec.is_dir {
        AppIcon::Folder
    } else {
        AppIcon::File
    };
    let (background, color) = if rec.safety == "safe" {
        palette(cx).safe
    } else {
        palette(cx).review
    };
    let tooltip = SharedString::from(rec.path.clone());
    div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .child(Icon::from(icon).size(px(16.0)).flex_none())
        .child(
            div()
                .id("item")
                .flex_1()
                .min_w_0()
                .tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(tooltip.clone()).build(window, cx)
                })
                .child(
                    div()
                        .truncate()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(rec.name.clone()),
                )
                .child(
                    div()
                        .when(!whole_path, |this| this.truncate())
                        .text_size(px(10.5))
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_color(rgb(GREY))
                        .child(rec.path.clone()),
                ),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(6.0))
                .children(rec.bytes.map(|bytes| {
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format_bytes(bytes))
                }))
                .child(
                    div()
                        .px(px(6.0))
                        .rounded_full()
                        .bg(rgb(background))
                        .text_color(rgb(color))
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(safety_label(rec)),
                ),
        )
}

fn small(id: impl Into<ElementId>) -> Button {
    Button::new(id).xsmall().h(px(24.0)).px(px(8.0))
}

fn buttons(id: CardId, trash: &Entity<Trash>, cx: &App) -> Div {
    let os = Os::current();
    let flow = trash.read(cx);
    let red = ButtonCustomVariant::new(cx)
        .color(rgb(RED).into())
        .foreground(rgb(palette(cx).delete).into())
        .hover(rgb(palette(cx).delete_hover).into())
        .active(rgb(palette(cx).delete_hover).into());
    let reveal = small("reveal")
        .outline()
        .border_color(rgb(palette(cx).outline))
        .icon(Icon::from(AppIcon::Reveal))
        .label(format!("Show in {}", os.file_manager()))
        .tooltip(format!("Show item in {}", os.file_manager()))
        .on_click({
            let (trash, path) = (trash.clone(), id.path.clone());
            move |_, _, cx| trash.update(cx, |trash, cx| trash.reveal(path.clone(), cx))
        });
    let ask = small("ask")
        .custom(red)
        .outline()
        .icon(Icon::from(AppIcon::Trash))
        .label(format!("Move to {}", os.trash_name()))
        .tooltip(format!("Move this file or folder to {}", os.trash_target()))
        .disabled(flow.is_busy())
        .when(flow.was_asked_last(&id), |this| {
            this.track_focus(&flow.ask_focus)
        })
        .on_click({
            let trash = trash.clone();
            move |event: &ClickEvent, window, cx| {
                trash.update(cx, |trash, cx| {
                    trash.ask(id.clone(), cx);
                    // This button is about to go away. Cancel is the harmless answer.
                    if event.is_keyboard() {
                        trash.cancel_focus.focus(window, cx);
                    }
                });
            }
        });
    div()
        .flex()
        .flex_wrap()
        .gap(px(8.0))
        .child(reveal)
        .child(ask)
}

fn prompt(id: CardId, trash: &Entity<Trash>, cx: &App) -> impl IntoElement + use<> {
    let name = Os::current().trash_name();
    let flow = trash.read(cx);
    let moving = flow.is_busy();
    let (background, border) = palette(cx).confirm;
    let confirm = filled(small("confirm"), RED, 0xd70015, cx)
        .label(if moving {
            "Moving…".into()
        } else {
            format!("Move to {name}")
        })
        .disabled(moving)
        .on_click({
            let (trash, id) = (trash.clone(), id.clone());
            move |event: &ClickEvent, _, cx| {
                // The rest of a double click on the button that opened this prompt, or on this one.
                if event.click_count() > 1 {
                    return;
                }
                trash.update(cx, |trash, cx| trash.confirm(&id, cx));
            }
        });
    let cancel = small("cancel")
        .label("Cancel")
        .disabled(moving)
        .track_focus(&flow.cancel_focus)
        .on_click({
            let trash = trash.clone();
            move |event: &ClickEvent, window, cx| {
                trash.update(cx, |trash, cx| {
                    trash.cancel(cx);
                    if event.is_keyboard() {
                        trash.ask_focus.focus(window, cx);
                    }
                });
            }
        });
    div()
        .id("prompt")
        .role(Role::Group)
        .aria_label(format!("Move {} to {name}?", id.path))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .px(px(6.0))
        .py(px(4.0))
        .rounded(px(6.0))
        .border_1()
        .border_color(rgb(border))
        .bg(rgb(background))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(palette(cx).delete))
                        .child(format!("Move to {name}?")),
                )
                .child(confirm)
                .child(cancel),
        )
        .child(
            div()
                .id("reminder")
                .test_support()
                .role(Role::Paragraph)
                .aria_label(disclaimer::REMINDER)
                .text_size(px(11.0))
                .text_color(cx.theme().muted_foreground)
                .child(disclaimer::REMINDER),
        )
}

/// What became of a moved item. `outcome` is unknown for one that went along with its folder.
fn moved_info(outcome: Option<&TrashOutcome>, cx: &App) -> AnyElement {
    let note = outcome.map(|outcome| {
        LiveRegion::new("note", moved_note(Os::current(), outcome))
            .text_size(px(11.0))
            .text_color(cx.theme().muted_foreground)
    });
    div()
        .flex()
        .flex_col()
        .gap(px(3.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(palette(cx).moved))
                .child(Icon::from(AppIcon::Check).size(px(13.0)))
                .child(LiveRegion::new(
                    "moved",
                    format!("Moved to {}", Os::current().trash_name()),
                )),
        )
        .children(note)
        .into_any_element()
}

fn moved_note(os: Os, outcome: &TrashOutcome) -> String {
    let hint = os.restore_hint(outcome.put_back);
    // Moving into the Trash keeps the bytes on disk.
    if outcome.freed_bytes == 0 {
        return hint.into();
    }
    format!(
        "Empty the {} to free {}. {hint}",
        os.trash_name(),
        format_bytes(outcome.freed_bytes)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moved_item_says_how_to_free_the_space_and_restore_it() {
        let outcome = |freed_bytes, put_back| TrashOutcome {
            original_path: "/a".into(),
            trash_path: "/.Trash/a".into(),
            freed_bytes,
            put_back,
        };
        assert_eq!(
            moved_note(Os::Mac, &outcome(4096, true)),
            "Empty the Trash to free 4.00 KB. Restore it with Put Back in Finder."
        );
        assert_eq!(
            moved_note(Os::Windows, &outcome(4096, true)),
            "Empty the Recycle Bin to free 4.00 KB. Restore it from the Recycle Bin."
        );
        assert!(moved_note(Os::Mac, &outcome(0, false)).starts_with("Put Back is unavailable"));
    }
}
