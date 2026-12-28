//! 公共壳层浮层控件：确认弹窗（[`render_confirm_modal`]）与三槽 Toast 通知栈（[`render_notices`]）。

use std::rc::Rc;

use finyard_core::proto::Level;
use finyard_shell::confirm::ConfirmSpec;
use finyard_shell::notice::{NoticeItem, SHOWN};
use gpui_kit::component::Sizable;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{AnyElement, App, InteractiveElement, IntoElement, ParentElement, SharedString, Styled, Window, div, px};

use crate::theme::ThemePalette;

/// 确认框按钮回调：参数为 `(confirm_key, button_index)`。
pub type ConfirmHandler = Rc<dyn Fn(i32, i32, &mut Window, &mut App)>;

/// 渲染标准 finyard 确认框（窗口级退出确认与分区级确认共用一套规则）。
pub fn render_confirm_modal(spec: &ConfirmSpec, scope_id: &str, palette: &ThemePalette, on_answer: ConfirmHandler) -> AnyElement {
    let key = spec.key;
    let backdrop = gpui_kit::rgba(if palette.dark { 0x0000_0099 } else { 0x1C1B_1866 });

    let mut actions = div().flex().flex_row().justify_end().items_center().gap(px(8.0));
    for (idx, label) in spec.buttons.iter().enumerate() {
        let handler = on_answer.clone();
        let btn_id = SharedString::from(format!("{scope_id}-btn-{idx}"));
        let is_danger = spec.danger == Some(idx);
        let is_default = spec.default == Some(idx);
        let mut btn = Button::new(btn_id).label(label.clone()).small();
        btn = if is_danger {
            btn.danger()
        } else if is_default {
            btn.primary()
        } else {
            btn.outline()
        };
        let idx_i32 = idx as i32;
        btn = btn.on_click(move |_, window, cx| {
            handler(key, idx_i32, window, cx);
        });
        actions = actions.child(btn);
    }

    div()
        .id(SharedString::from(format!("{scope_id}-backdrop")))
        .absolute()
        .inset_0()
        .bg(backdrop)
        .flex()
        .items_center()
        .justify_center()
        .p(px(16.0))
        .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(
            div()
                .id(SharedString::from(scope_id.to_string()))
                .w(px(400.0))
                .max_w_full()
                .bg(palette.card)
                .border(palette.line_width)
                .border_color(palette.border_strong)
                .rounded(palette.radius_sheet)
                .shadow_lg()
                .p(px(16.0))
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(palette.font_strong)
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(palette.text)
                                .child(spec.title.clone()),
                        )
                        .when(!spec.from.is_empty(), |d| {
                            d.child(
                                div()
                                    .px(px(6.0))
                                    .py(px(2.0))
                                    .rounded(palette.radius_ctl)
                                    .bg(palette.well)
                                    .text_size(palette.font_small)
                                    .text_color(palette.text_2)
                                    .child(spec.from.clone()),
                            )
                        }),
                )
                .when(!spec.text.is_empty(), |d| {
                    d.child(
                        div()
                            .text_size(palette.font_size)
                            .line_height(palette.line_size)
                            .text_color(palette.text_2)
                            .child(spec.text.clone()),
                    )
                })
                .child(
                    div()
                        .pt(px(4.0))
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(actions)
                        .when(!spec.hint.is_empty(), |d| {
                            d.child(div().text_size(palette.font_small).text_color(palette.text_3).child(spec.hint.clone()))
                        }),
                ),
        )
        .into_any_element()
}

/// 通知关闭回调：参数为通知 `key`。
pub type NoticeCloseHandler = Rc<dyn Fn(i32, &mut Window, &mut App)>;

/// 渲染右下角 3 槽 Toast 通知栈（与 `finyard_shell::notice::SHOWN` 对齐）。
pub fn render_notices(notices: &[NoticeItem], palette: &ThemePalette, on_close: NoticeCloseHandler) -> Option<AnyElement> {
    if notices.is_empty() {
        return None;
    }

    let mut stack = div()
        .id("notice-stack")
        .absolute()
        .right(px(14.0))
        .bottom(px(14.0))
        .w(px(340.0))
        .max_w(px(360.0))
        .flex()
        .flex_col()
        .gap(px(8.0));

    for item in notices.iter().take(SHOWN) {
        let accent = match item.level {
            Level::Info => palette.call,
            Level::Warn => palette.border_strong,
            Level::Error => palette.alert,
        };
        let level_label = match item.level {
            Level::Info => "提示",
            Level::Warn => "注意",
            Level::Error => "异常",
        };
        let key = item.key;
        let close_cb = on_close.clone();

        let card = div()
            .id(SharedString::from(format!("notice-item-{key}")))
            .bg(palette.card)
            .border(palette.line_width)
            .border_color(palette.border)
            .border_l(px(3.0))
            .border_color(accent)
            .rounded(palette.radius_card)
            .shadow_md()
            .px(px(12.0))
            .py(px(10.0))
            .flex()
            .flex_row()
            .items_start()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(palette.font_small)
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(accent)
                                    .child(level_label),
                            )
                            .when(!item.from.is_empty(), |d| {
                                d.child(div().text_size(palette.font_small).text_color(palette.text_3).child(item.from.clone()))
                            }),
                    )
                    .child(
                        div()
                            .text_size(palette.font_size)
                            .line_height(palette.line_size)
                            .text_color(palette.text)
                            .child(item.text.clone()),
                    ),
            )
            .child(
                Button::new(SharedString::from(format!("notice-close-{key}")))
                    .label("关闭")
                    .xsmall()
                    .ghost()
                    .on_click(move |_, window, cx| {
                        close_cb(key, window, cx);
                    }),
            );
        stack = stack.child(card);
    }

    Some(stack.into_any_element())
}
