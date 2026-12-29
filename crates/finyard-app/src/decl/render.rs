//! 声明式界面全部 25 个 `Kind`（23 种非画布 + 内部 `Side` + 第 24 种 `Canvas` 共享内存像素画布）渲染器。
//!
//! 所有组件均读取 `ThemePalette` 55 项主题令牌与 `gpui-kit` 同步主题，保证浅/深色切换实时生效、
//! 布局紧凑克制、长文与大消息流不撑爆分区；对话流使用 `MessageScroller` 虚拟化 + `MarkdownPool` 懒解析缓存，
//! 500 条富文本消息首帧只解析视口附近行。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use finyard_plugin::decl::{Action as DeclAction, Kind, Node as DeclNode, Shade, Status, Style as TextStyle, Tone};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::Sizable;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, Textarea};
use gpui_kit::component::message_scroller::MessageScroller;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::text::TextView;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, App, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, Window, div, px,
};

use crate::app::CanvasSummary;
use crate::theme::ThemePalette;

use super::canvas::{CanvasSurface, render_canvas_node};
use super::state::{InputControl, MarkdownPool};
use super::{DeclEventHandler, DeclRenderCtx, DeclUiEvent};

/// 为声明式节点构造稳定、可测试定位的 GPUI `ElementId`。
pub fn decl_element_id(pane_id: u64, kind: &str, key: &str) -> SharedString {
    let mut out = String::with_capacity(16 + kind.len() + key.len());
    out.push_str("decl-p");
    out.push_str(&pane_id.to_string());
    out.push('-');
    out.push_str(kind);
    out.push('-');
    for ch in key.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    SharedString::from(out)
}

/// 渲染单个分区的声明式主体；若插件尚未提交首帧 `page`，给出克制的等待态。
pub fn render_pane_decl(ctx: &DeclRenderCtx<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = ctx.palette;
    let Some(page) = ctx.open.decl.page.as_ref() else {
        return div()
            .id(SharedString::from(format!("decl-p{}-waiting", ctx.pane_id)))
            .size_full()
            .p(px(16.0))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(p.radius_card)
                    .bg(p.well)
                    .border(p.line_width)
                    .border_color(p.border)
                    .text_size(p.font_small)
                    .text_color(p.text_2)
                    .child("插件已连接，正在等待首帧界面…"),
            )
            .into_any_element();
    };
    render_node(page, ctx, false, window, cx)
}

/// 判断容器节点内部是否包含需要撑满剩余高度的弹性子节点。
fn has_flex_fill_child(kids: &[DeclNode]) -> bool {
    kids.iter()
        .any(|k| matches!(k.kind, Kind::Split | Kind::Feed | Kind::Canvas) || (k.kind == Kind::List && k.lines == 0))
}

fn dispatch_action(pane_id: u64, view: u64, action: DeclAction, on_event: &DeclEventHandler, window: &mut Window, cx: &mut App) {
    on_event(
        DeclUiEvent::Action {
            pane_id,
            view,
            action,
            extra_text: None,
            sync_input: None,
        },
        window,
        cx,
    );
}

fn tone_accent(tone: Tone, p: &ThemePalette) -> Hsla {
    match tone {
        Tone::Alert => p.alert,
        Tone::Call | Tone::Primary => p.call,
        Tone::Plain => p.border_strong,
    }
}

fn status_dot_color(status: Status, p: &ThemePalette) -> Hsla {
    match status {
        Status::Run | Status::Done | Status::Ask => p.call,
        Status::Start => p.border_strong,
        Status::Stopped | Status::Unusable => p.text_3,
        Status::Hang | Status::Error => p.alert,
    }
}

fn render_node(node: &DeclNode, ctx: &DeclRenderCtx<'_>, in_toolbar: bool, window: &mut Window, cx: &mut App) -> AnyElement {
    match node.kind {
        Kind::Page => render_page(node, ctx, window, cx),
        Kind::Split => render_split(node, ctx, window, cx),
        Kind::Side => render_side(node, ctx, window, cx),
        Kind::Header => render_header(node, ctx, window, cx),
        Kind::Toolbar => render_toolbar(node, ctx, window, cx),
        Kind::Divider => render_divider(node, ctx),
        Kind::Banner => render_banner(node, ctx.pane_id, ctx.palette),
        Kind::Text => render_text(node, ctx, in_toolbar),
        Kind::Kv => render_kv(node, ctx.pane_id, ctx.palette),
        Kind::List => render_list(node, ctx, window, cx),
        Kind::Group => render_group(node, ctx.pane_id, ctx.palette),
        Kind::Row => render_row(node, ctx.pane_id, ctx.open.view, ctx.palette, &ctx.on_event),
        Kind::Choice => render_choice(node, ctx.pane_id, ctx.open.view, ctx.palette, &ctx.on_event),
        Kind::Card => render_card(node, ctx, window, cx),
        Kind::Section => render_section(node, ctx, window, cx),
        Kind::Input => render_input_control(node, ctx.pane_id, ctx.palette, ctx.cache.input_slot(&node.key).map(|s| s.control()), in_toolbar),
        Kind::Button => render_button(node, ctx.pane_id, ctx.open.view, &ctx.on_event),
        Kind::Spacer => div().flex_1().min_w(px(4.0)).into_any_element(),
        Kind::Canvas => render_canvas_node(
            ctx.pane_id,
            &node.key,
            ctx.cache.canvas_surface(&node.key),
            ctx.open.size,
            ctx.palette,
            ctx.canvas_meta.get(&(ctx.open.view, node.key.clone())),
            cx,
        ),
        Kind::Log => render_log(node, ctx),
        Kind::Bars => render_bars(node, ctx.pane_id, ctx.palette),
        Kind::Feed => render_feed(node, ctx),
        Kind::User => render_user_block(node, ctx.pane_id, ctx.palette, &ctx.cache.markdown, "page", cx),
        Kind::Reply => render_reply_block(node, ctx.pane_id, ctx.palette, &ctx.cache.markdown, "page", cx),
        Kind::Fold => render_fold_block(
            node,
            ctx.pane_id,
            ctx.open.view,
            ctx.cache.is_fold_open(node),
            ctx.palette,
            &ctx.cache.markdown,
            "page",
            &ctx.on_event,
            cx,
        ),
    }
}

fn render_page(node: &DeclNode, ctx: &DeclRenderCtx<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = ctx.palette;
    let flush = node.on;
    let flex_fill = has_flex_fill_child(&node.kids);

    let mut page = div()
        .id(decl_element_id(ctx.pane_id, "page", &node.key))
        .test_support()
        .size_full()
        .min_h_0()
        .bg(p.sheet)
        .text_color(p.text)
        .flex()
        .flex_col()
        .gap(if flush { px(0.0) } else { px(8.0) });

    if !flush {
        page = page.p(px(12.0));
    }
    if !flex_fill {
        page = page.overflow_y_scroll();
    } else {
        page = page.overflow_hidden();
    }

    for kid in &node.kids {
        page = page.child(render_node(kid, ctx, false, window, cx));
    }
    page.into_any_element()
}

fn is_compact_sidebar(ctx: &DeclRenderCtx<'_>) -> bool {
    ctx.pane_id == finyard_shell::workbench::SLOT_SIDEBAR && ctx.open.size.0 < 460
}

fn render_split(node: &DeclNode, ctx: &DeclRenderCtx<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = ctx.palette;
    let compact = is_compact_sidebar(ctx);
    let mut split = div()
        .id(decl_element_id(ctx.pane_id, "split", &node.key))
        .test_support()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .overflow_hidden();

    split = if compact { split.flex_col() } else { split.flex_row() };

    for (idx, side) in node.kids.iter().enumerate() {
        if idx == 1 {
            if compact {
                split = split.child(div().h(p.line_width).w_full().bg(p.border).flex_shrink_0());
            } else {
                split = split.child(div().w(p.line_width).h_full().bg(p.border).flex_shrink_0());
            }
        }
        split = split.child(render_side_column(side, idx == 0, compact, ctx, window, cx));
    }
    split.into_any_element()
}

fn render_side(node: &DeclNode, ctx: &DeclRenderCtx<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    render_side_column(node, false, is_compact_sidebar(ctx), ctx, window, cx)
}

fn render_side_column(node: &DeclNode, is_left: bool, compact: bool, ctx: &DeclRenderCtx<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let flex_fill = has_flex_fill_child(&node.kids);
    let mut col = div()
        .id(decl_element_id(ctx.pane_id, "side", &node.key))
        .test_support()
        .min_h_0()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(if compact { 6.0 } else { 8.0 }));

    if compact {
        col = col.w_full();
        if is_left {
            col = col.flex_1();
        } else {
            col = col.max_h(px(220.0)).flex_shrink_0();
        }
    } else if is_left {
        col = col.h_full().w(px(280.0)).max_w(px(340.0)).flex_shrink_0();
    } else {
        col = col.h_full().flex_1();
    }
    if !flex_fill {
        col = col.overflow_y_scroll();
    } else {
        col = col.overflow_hidden();
    }

    for kid in &node.kids {
        col = col.child(render_node(kid, ctx, false, window, cx));
    }
    col.into_any_element()
}

fn render_header(node: &DeclNode, ctx: &DeclRenderCtx<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = ctx.palette;
    let mut left = div().flex().flex_row().items_center().gap(px(8.0)).min_w_0().child(
        div()
            .text_size(p.font_title)
            .line_height(p.line_title)
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(p.text)
            .truncate()
            .child(node.text.clone()),
    );

    if !node.note.is_empty() {
        left = left.child(
            div()
                .px(px(7.0))
                .py(px(2.0))
                .rounded(p.radius_ctl)
                .bg(p.well)
                .border(p.line_width)
                .border_color(p.border)
                .text_size(p.font_small)
                .text_color(p.call)
                .flex_shrink_0()
                .child(node.note.clone()),
        );
    }

    let mut right = div().flex().flex_row().items_center().gap(px(6.0)).flex_shrink_0();
    for kid in &node.kids {
        right = right.child(render_node(kid, ctx, true, window, cx));
    }

    div()
        .id(decl_element_id(ctx.pane_id, "header", &node.key))
        .test_support()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(left)
        .child(right)
        .into_any_element()
}

fn render_toolbar(node: &DeclNode, ctx: &DeclRenderCtx<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let compact = is_compact_sidebar(ctx);
    let mut bar = div()
        .id(decl_element_id(ctx.pane_id, "toolbar", &node.key))
        .test_support()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0));
    if compact {
        bar = bar.flex_wrap();
    }

    for kid in &node.kids {
        if compact && kid.kind == Kind::Spacer {
            continue;
        }
        bar = bar.child(render_node(kid, ctx, true, window, cx));
    }
    bar.into_any_element()
}

fn render_divider(node: &DeclNode, ctx: &DeclRenderCtx<'_>) -> AnyElement {
    let p = ctx.palette;
    div()
        .id(decl_element_id(ctx.pane_id, "divider", &node.key))
        .test_support()
        .w_full()
        .h(p.line_width)
        .bg(p.border)
        .my(px(2.0))
        .flex_shrink_0()
        .into_any_element()
}

fn render_banner(node: &DeclNode, pane_id: u64, p: &ThemePalette) -> AnyElement {
    let accent = tone_accent(node.tone, p);
    let bg = match node.tone {
        Tone::Alert => p.alert.opacity(if p.dark { 0.16 } else { 0.10 }),
        Tone::Call | Tone::Primary => p.call.opacity(if p.dark { 0.16 } else { 0.10 }),
        Tone::Plain => p.well,
    };
    let text_col = match node.tone {
        Tone::Alert => p.alert,
        _ => p.text,
    };

    div()
        .id(decl_element_id(pane_id, "banner", &node.key))
        .test_support()
        .w_full()
        .px(px(10.0))
        .py(px(7.0))
        .rounded(p.radius_ctl)
        .bg(bg)
        .border(p.line_width)
        .border_color(accent.opacity(0.65))
        .border_l(px(3.0))
        .text_size(p.font_size)
        .line_height(p.line_size)
        .text_color(text_col)
        .whitespace_normal()
        .child(node.text.clone())
        .into_any_element()
}

fn render_text(node: &DeclNode, ctx: &DeclRenderCtx<'_>, in_toolbar: bool) -> AnyElement {
    let p = ctx.palette;

    // 若此 Text 节点支持原地编辑（`act2.is_some()`）且当前正处于编辑态，渲染行内输入框与保存/取消按钮。
    if let Some(act2) = &node.act2 {
        let edit_state = ctx
            .cache
            .inline_edit
            .borrow()
            .as_ref()
            .filter(|ed| ed.key == node.key)
            .map(|ed| ed.state.clone());
        if let Some(st) = edit_state {
            let on_save_ev = ctx.on_event.clone();
            let pane_id = ctx.pane_id;
            let view = ctx.open.view;
            let act_save = act2.clone();
            let st_save = st.clone();
            let on_cancel_ev = ctx.on_event.clone();
            return div()
                .id(decl_element_id(ctx.pane_id, "text-editing", &node.key))
                .test_support()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .flex_1()
                .min_w(px(160.0))
                .child(div().flex_1().min_w(px(120.0)).child(Input::new(&st).xsmall()))
                .child(
                    Button::new(decl_element_id(ctx.pane_id, "text-edit-save", &node.key))
                        .label("保存")
                        .xsmall()
                        .primary()
                        .on_click(move |_, window, cx| {
                            let text = st_save.read(cx).value().to_string();
                            on_save_ev(
                                DeclUiEvent::Action {
                                    pane_id,
                                    view,
                                    action: act_save.clone(),
                                    extra_text: Some(text),
                                    sync_input: None,
                                },
                                window,
                                cx,
                            );
                        }),
                )
                .child(
                    Button::new(decl_element_id(ctx.pane_id, "text-edit-cancel", &node.key))
                        .label("取消")
                        .xsmall()
                        .ghost()
                        .on_click(move |_, window, cx| {
                            on_cancel_ev(DeclUiEvent::CancelInlineEdit { view }, window, cx);
                        }),
                )
                .into_any_element();
        }
    }

    let label = render_text_label(node, ctx.pane_id, ctx.open.view, p, in_toolbar, &ctx.on_event);

    if let Some(act2) = &node.act2 {
        let on_ev = ctx.on_event.clone();
        let pane_id = ctx.pane_id;
        let view = ctx.open.view;
        let key = node.key.clone();
        let initial = node.text.clone();
        let act_owned = act2.clone();
        let edit_tip = if node.button.is_empty() { "改名".to_string() } else { node.button.clone() };
        return div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .child(label)
            .child(
                Button::new(decl_element_id(ctx.pane_id, "text-edit", &node.key))
                    .label(edit_tip)
                    .xsmall()
                    .ghost()
                    .on_click(move |_, window, cx| {
                        on_ev(
                            DeclUiEvent::BeginInlineEdit {
                                pane_id,
                                view,
                                key: key.clone(),
                                initial: initial.clone(),
                                action: act_owned.clone(),
                            },
                            window,
                            cx,
                        );
                    }),
            )
            .into_any_element();
    }

    label
}

fn render_text_label(node: &DeclNode, pane_id: u64, view: u64, p: &ThemePalette, in_toolbar: bool, on_event: &DeclEventHandler) -> AnyElement {
    let (font_size, line_height, default_weight, is_code) = match node.style {
        TextStyle::Small => (p.font_small, p.line_small, FontWeight::NORMAL, false),
        TextStyle::Read => (p.font_read, p.line_read, FontWeight::NORMAL, false),
        TextStyle::Strong => (p.font_strong, p.line_strong, FontWeight::SEMIBOLD, false),
        TextStyle::Title => (p.font_title, p.line_title, FontWeight::BOLD, false),
        TextStyle::Code => (p.font_small, p.line_small, FontWeight::NORMAL, true),
        TextStyle::Body => (p.font_size, p.line_size, FontWeight::NORMAL, false),
    };
    let weight = if node.bold { FontWeight::SEMIBOLD } else { default_weight };
    let color = match node.shade {
        Shade::Dim => p.text_2,
        Shade::Faint => p.text_3,
        Shade::Normal => p.text,
    };

    let mut label = div()
        .id(decl_element_id(pane_id, "text", &node.key))
        .test_support()
        .text_size(font_size)
        .line_height(line_height)
        .font_weight(weight)
        .text_color(if node.act.is_some() { p.call } else { color })
        .min_w_0();

    if is_code {
        label = label.font_family(p.font_mono.clone()).px(px(5.0)).py(px(2.0)).rounded(p.radius_ctl).bg(p.well);
    }

    let abs_lines = node.lines.unsigned_abs();
    if abs_lines == 1 {
        label = label.truncate();
    } else if abs_lines > 1 {
        let max_px = f32::from(line_height) * abs_lines as f32 + 2.0;
        label = label.max_h(px(max_px)).overflow_hidden().whitespace_normal();
    } else if !in_toolbar {
        label = label.whitespace_normal();
    }

    if let Some(act) = &node.act {
        let on_ev = on_event.clone();
        let act_owned = act.clone();
        label = label
            .cursor_pointer()
            .hover(|s| s.underline())
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                cx.stop_propagation();
                dispatch_action(pane_id, view, act_owned.clone(), &on_ev, window, cx);
            });
    }

    label.child(node.text.clone()).into_any_element()
}

fn render_kv(node: &DeclNode, pane_id: u64, p: &ThemePalette) -> AnyElement {
    div()
        .id(decl_element_id(pane_id, "kv", &node.key))
        .test_support()
        .w_full()
        .py(px(3.0))
        .flex()
        .flex_row()
        .items_baseline()
        .gap(px(10.0))
        .child(
            div()
                .w(px(96.0))
                .flex_shrink_0()
                .text_size(p.font_small)
                .text_color(p.text_2)
                .truncate()
                .child(node.text.clone()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(p.font_size)
                .text_color(p.text)
                .whitespace_normal()
                .child(node.value.clone()),
        )
        .into_any_element()
}

fn render_list(node: &DeclNode, ctx: &DeclRenderCtx<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = ctx.palette;
    let mut container = div()
        .id(decl_element_id(ctx.pane_id, "list", &node.key))
        .test_support()
        .w_full()
        .min_h_0()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .overflow_y_scroll();

    if let Some(slot) = ctx.cache.lists.get(&node.key) {
        container = container.track_scroll(&slot.handle);
    }

    if node.lines == 0 {
        container = container.flex_1();
    } else if node.lines > 0 {
        let max_h = (node.lines as f32) * f32::from(p.row_height).max(34.0);
        container = container.max_h(px(max_h));
    }

    if node.kids.is_empty() {
        if !node.text.is_empty() {
            container = container.child(
                div()
                    .w_full()
                    .p(px(14.0))
                    .rounded(p.radius_ctl)
                    .bg(p.well)
                    .text_size(p.font_size)
                    .text_color(p.text_2)
                    .child(node.text.clone()),
            );
        }
        return container.into_any_element();
    }

    for kid in &node.kids {
        container = container.child(render_node(kid, ctx, false, window, cx));
    }

    if let Some(more_act) = &node.act {
        let on_ev = ctx.on_event.clone();
        let pane_id = ctx.pane_id;
        let view = ctx.open.view;
        let act_owned = more_act.clone();
        container = container.child(
            div().w_full().pt(px(4.0)).flex().justify_center().child(
                Button::new(decl_element_id(ctx.pane_id, "list-more", &node.key))
                    .label("加载更多")
                    .xsmall()
                    .ghost()
                    .on_click(move |_, window, cx| {
                        dispatch_action(pane_id, view, act_owned.clone(), &on_ev, window, cx);
                    }),
            ),
        );
    }

    container.into_any_element()
}

fn render_group(node: &DeclNode, pane_id: u64, p: &ThemePalette) -> AnyElement {
    let label_col = match node.tone {
        Tone::Alert => p.alert,
        Tone::Call | Tone::Primary => p.call,
        Tone::Plain => p.text_2,
    };

    let mut row = div()
        .id(decl_element_id(pane_id, "group", &node.key))
        .test_support()
        .w_full()
        .pt(px(6.0))
        .pb(px(2.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .child(
            div()
                .text_size(p.font_small)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(label_col)
                .child(node.text.clone()),
        );

    if !node.note.is_empty() {
        row = row.child(
            div()
                .px(px(6.0))
                .py(px(1.0))
                .rounded(p.radius_ctl)
                .bg(p.well)
                .text_size(p.font_small)
                .font_family(p.font_mono.clone())
                .text_color(p.text_3)
                .child(node.note.clone()),
        );
    }

    row.into_any_element()
}

fn render_row(node: &DeclNode, pane_id: u64, view: u64, p: &ThemePalette, on_event: &DeclEventHandler) -> AnyElement {
    let selected = node.on;

    let mut top_line = div().w_full().flex().flex_row().items_center().justify_between().gap(px(6.0)).child(
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .when_some(node.status, |d, st| {
                d.child(div().w(px(7.0)).h(px(7.0)).rounded_full().flex_shrink_0().bg(status_dot_color(st, p)))
            })
            .child(
                div()
                    .text_size(p.font_size)
                    .font_weight(if selected { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                    .text_color(p.text)
                    .truncate()
                    .child(node.text.clone()),
            )
            .when(!node.note.is_empty(), |d| {
                d.child(
                    div()
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(p.radius_ctl)
                        .bg(p.well)
                        .text_size(p.font_small)
                        .font_family(p.font_mono.clone())
                        .text_color(p.text_3)
                        .flex_shrink_0()
                        .child(node.note.clone()),
                )
            }),
    );

    if !node.since.is_empty() {
        top_line = top_line.child(div().text_size(p.font_small).text_color(p.text_3).flex_shrink_0().child(node.since.clone()));
    }

    let mut content = div().flex_1().min_w_0().flex().flex_col().gap(px(3.0)).child(top_line);

    if !node.sub.is_empty() || !node.hl.is_empty() {
        let mut sub_line = div().w_full().flex().flex_row().items_center().gap(px(6.0)).min_w_0();
        let make_hl = |hl: &str| {
            div()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(p.radius_ctl)
                .bg(p.call.opacity(if p.dark { 0.22 } else { 0.14 }))
                .text_size(p.font_small)
                .text_color(p.call)
                .flex_shrink_0()
                .child(hl.to_string())
        };
        let make_sub = |sub: &str| {
            div()
                .flex_1()
                .min_w_0()
                .text_size(p.font_small)
                .text_color(p.text_2)
                .truncate()
                .child(sub.to_string())
        };

        if node.hl_end {
            if !node.sub.is_empty() {
                sub_line = sub_line.child(make_sub(&node.sub));
            }
            if !node.hl.is_empty() {
                sub_line = sub_line.child(make_hl(&node.hl));
            }
        } else {
            if !node.hl.is_empty() {
                sub_line = sub_line.child(make_hl(&node.hl));
            }
            if !node.sub.is_empty() {
                sub_line = sub_line.child(make_sub(&node.sub));
            }
        }
        content = content.child(sub_line);
    }

    if !node.bars.is_empty() {
        content = content.child(render_bars_strip(&node.bars, p));
    }

    let mut row = div()
        .id(decl_element_id(pane_id, "row", &node.key))
        .test_support()
        .w_full()
        .px(px(10.0))
        .py(px(7.0))
        .rounded(p.radius_ctl)
        .bg(if selected { p.well } else { p.card })
        .border(p.line_width)
        .border_color(if selected { p.call } else { p.border })
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(content);

    // 规约：row 右侧有开关就不画按钮。
    if let Some(sw) = node.switch {
        let mut switch_el = Switch::new(decl_element_id(pane_id, "row-switch", &node.key)).checked(sw.on).small();
        if !sw.enabled {
            switch_el = gpui_kit::component::Disableable::disabled(switch_el, true);
        }
        if let Some(act2) = &node.act2 {
            let on_ev = on_event.clone();
            let act_owned = act2.clone();
            switch_el = switch_el.on_click(move |_, window, cx| {
                dispatch_action(pane_id, view, act_owned.clone(), &on_ev, window, cx);
            });
        }
        row = row.child(
            div()
                .flex_shrink_0()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(switch_el),
        );
    } else if !node.button.is_empty() {
        let mut btn = Button::new(decl_element_id(pane_id, "row-btn", &node.key))
            .label(node.button.clone())
            .xsmall()
            .outline();
        if let Some(act2) = &node.act2 {
            let on_ev = on_event.clone();
            let act_owned = act2.clone();
            btn = btn.on_click(move |_, window, cx| {
                dispatch_action(pane_id, view, act_owned.clone(), &on_ev, window, cx);
            });
        }
        row = row.child(
            div()
                .flex_shrink_0()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(btn),
        );
    }

    if let Some(act) = &node.act {
        let on_ev = on_event.clone();
        let act_owned = act.clone();
        row = row
            .cursor_pointer()
            .hover(|s| s.bg(p.well))
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                cx.stop_propagation();
                dispatch_action(pane_id, view, act_owned.clone(), &on_ev, window, cx);
            });
    }

    row.into_any_element()
}

fn render_choice(node: &DeclNode, pane_id: u64, view: u64, p: &ThemePalette, on_event: &DeclEventHandler) -> AnyElement {
    let selected = node.on;

    let mut item = div()
        .id(decl_element_id(pane_id, "choice", &node.key))
        .test_support()
        .w_full()
        .px(px(10.0))
        .py(px(7.0))
        .rounded(p.radius_ctl)
        .bg(if selected { p.well } else { p.card })
        .border(p.line_width)
        .border_color(if selected { p.call } else { p.border })
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .w(px(8.0))
                        .h(px(8.0))
                        .rounded_full()
                        .flex_shrink_0()
                        .border(p.line_width)
                        .border_color(if selected { p.call } else { p.border_strong })
                        .bg(if selected { p.call } else { p.sheet }),
                )
                .child(
                    div()
                        .text_size(p.font_size)
                        .font_weight(if selected { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                        .text_color(p.text)
                        .truncate()
                        .child(node.text.clone()),
                ),
        );

    if !node.note.is_empty() {
        item = item.child(div().text_size(p.font_small).text_color(p.text_2).flex_shrink_0().child(node.note.clone()));
    }

    if let Some(act) = &node.act {
        let on_ev = on_event.clone();
        let act_owned = act.clone();
        item = item
            .cursor_pointer()
            .hover(|s| s.bg(p.well))
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                cx.stop_propagation();
                dispatch_action(pane_id, view, act_owned.clone(), &on_ev, window, cx);
            });
    }

    item.into_any_element()
}

fn render_card(node: &DeclNode, ctx: &DeclRenderCtx<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = ctx.palette;
    let accent = tone_accent(node.tone, p);

    let mut card = div()
        .id(decl_element_id(ctx.pane_id, "card", &node.key))
        .test_support()
        .w_full()
        .p(px(10.0))
        .rounded(p.radius_card)
        .bg(p.card)
        .border(p.line_width)
        .border_color(if node.tone != Tone::Plain { accent.opacity(0.65) } else { p.border })
        .border_l(px(3.0))
        .flex()
        .flex_col()
        .gap(px(6.0));

    if !node.text.is_empty() || !node.value.is_empty() || !node.since.is_empty() {
        card = card.child(render_card_header(node, p));
    }

    for kid in &node.kids {
        card = card.child(render_node(kid, ctx, false, window, cx));
    }
    card.into_any_element()
}

fn render_card_header(node: &DeclNode, p: &ThemePalette) -> AnyElement {
    let mut head = div().w_full().flex().flex_row().items_center().justify_between().gap(px(8.0)).child(
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .when(!node.text.is_empty(), |d| {
                d.child(
                    div()
                        .text_size(p.font_strong)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .truncate()
                        .child(node.text.clone()),
                )
            })
            .when(!node.value.is_empty(), |d| {
                d.child(
                    div()
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(p.radius_ctl)
                        .bg(p.well)
                        .text_size(p.font_small)
                        .text_color(p.text_2)
                        .child(node.value.clone()),
                )
            }),
    );
    if !node.since.is_empty() {
        head = head.child(div().text_size(p.font_small).text_color(p.text_3).flex_shrink_0().child(node.since.clone()));
    }
    head.into_any_element()
}

fn render_section(node: &DeclNode, ctx: &DeclRenderCtx<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let p = ctx.palette;
    let mut sec = div()
        .id(decl_element_id(ctx.pane_id, "section", &node.key))
        .test_support()
        .w_full()
        .ml(px(10.0))
        .pl(px(10.0))
        .pr(px(8.0))
        .py(px(6.0))
        .border_l(px(2.0))
        .border_color(p.border_strong)
        .bg(p.well.opacity(0.45))
        .rounded_r(p.radius_ctl)
        .flex()
        .flex_col()
        .gap(px(6.0));

    for kid in &node.kids {
        sec = sec.child(render_node(kid, ctx, false, window, cx));
    }
    sec.into_any_element()
}

fn render_input_control(node: &DeclNode, pane_id: u64, p: &ThemePalette, control: Option<&InputControl>, in_toolbar: bool) -> AnyElement {
    let id = decl_element_id(pane_id, "input", &node.key);
    let mut wrapper = div().id(id).test_support().min_w(px(120.0));
    if in_toolbar {
        wrapper = wrapper.flex_1();
    } else {
        wrapper = wrapper.w_full();
    }

    let Some(ctrl) = control else {
        return wrapper
            .px(px(8.0))
            .py(px(6.0))
            .rounded(p.radius_ctl)
            .bg(p.well)
            .border(p.line_width)
            .border_color(p.border)
            .text_size(p.font_size)
            .text_color(p.text_3)
            .child(node.text.clone())
            .into_any_element();
    };

    let disabled = !node.enabled;
    match ctrl {
        InputControl::Single(state) => {
            let mut input = Input::new(state).small();
            if disabled {
                input = input.disabled(true);
            }
            wrapper.child(input).into_any_element()
        }
        InputControl::Multi(state) => {
            let mut area = Textarea::new(state).small();
            if disabled {
                area = area.disabled(true);
            }
            wrapper.child(area).into_any_element()
        }
    }
}

fn render_button(node: &DeclNode, pane_id: u64, view: u64, on_event: &DeclEventHandler) -> AnyElement {
    let mut btn = Button::new(decl_element_id(pane_id, "button", &node.key)).label(node.text.clone()).small();

    btn = match node.tone {
        Tone::Primary | Tone::Call => btn.primary(),
        Tone::Alert => btn.danger(),
        Tone::Plain => btn.outline(),
    };

    if !node.enabled {
        btn = gpui_kit::component::Disableable::disabled(btn, true);
    }

    if let Some(act) = &node.act {
        let on_ev = on_event.clone();
        let act_owned = act.clone();
        btn = btn.on_click(move |_, window, cx| {
            dispatch_action(pane_id, view, act_owned.clone(), &on_ev, window, cx);
        });
    }

    btn.into_any_element()
}

fn render_log(node: &DeclNode, ctx: &DeclRenderCtx<'_>) -> AnyElement {
    let p = ctx.palette;
    let mut box_el = div()
        .id(decl_element_id(ctx.pane_id, "log", &node.key))
        .test_support()
        .w_full()
        .max_h(px(260.0))
        .p(px(8.0))
        .rounded(p.radius_ctl)
        .bg(p.well)
        .border(p.line_width)
        .border_color(p.border)
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(2.0));

    if let Some((handle, _, _)) = ctx.cache.logs.get(&node.key) {
        box_el = box_el.track_scroll(handle);
    }

    if node.log.is_empty() {
        box_el = box_el.child(
            div()
                .text_size(p.font_small)
                .font_family(p.font_mono.clone())
                .text_color(p.text_3)
                .child("暂无日志"),
        );
    } else {
        for (idx, line) in node.log.iter().enumerate() {
            let line_no = node.seq.saturating_add(idx as i32);
            box_el = box_el.child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_baseline()
                    .gap(px(8.0))
                    .font_family(p.font_mono.clone())
                    .text_size(p.font_small)
                    .line_height(p.line_small)
                    .child(div().w(px(36.0)).flex_shrink_0().text_color(p.text_3).child(format!("{line_no}")))
                    .when(!line.time.is_empty(), |d| {
                        d.child(div().flex_shrink_0().text_color(p.text_2).child(line.time.clone()))
                    })
                    .child(div().flex_1().min_w_0().text_color(p.text).whitespace_normal().child(line.text.clone())),
            );
        }
    }

    box_el.into_any_element()
}

fn render_bars_strip(bars: &[i32], p: &ThemePalette) -> AnyElement {
    let mut strip = div().flex().flex_row().items_end().gap(px(2.0)).h(px(16.0));
    for &level in bars.iter().take(20) {
        let clamped = level.clamp(0, 3);
        let (h, col) = match clamped {
            // 0 值空闲态改用柔和底槽线色，避免浅色主题下出现过深横线
            0 => (3.0, p.border),
            1 => (7.0, p.text_3),
            2 => (11.0, p.call),
            _ => (15.0, p.alert),
        };
        strip = strip.child(div().w(px(5.0)).h(px(h)).rounded(px(1.5)).bg(col));
    }
    strip.into_any_element()
}

fn render_bars(node: &DeclNode, pane_id: u64, p: &ThemePalette) -> AnyElement {
    div()
        .id(decl_element_id(pane_id, "bars", &node.key))
        .test_support()
        .flex()
        .flex_row()
        .items_center()
        .child(render_bars_strip(&node.bars, p))
        .into_any_element()
}

fn render_feed(node: &DeclNode, ctx: &DeclRenderCtx<'_>) -> AnyElement {
    let p = ctx.palette;
    let Some(feed) = ctx.open.decl.feed.as_ref() else {
        return render_feed_empty(node, ctx);
    };
    if feed.rows.is_empty() {
        return render_feed_empty(node, ctx);
    }

    let Some(slot) = ctx.cache.feed_scroller.as_ref() else {
        return render_feed_empty(node, ctx);
    };

    // 仅捕获轻量 Rc/Arc 句柄：真正渲染时由 MessageScroller 按可视视口懒调 `MarkdownPool::get_or_parse`，
    // 500 条消息首帧仅解析当前可见窗口内的少量消息并缓存复用。
    let rows: Arc<Vec<DeclNode>> = Arc::new(feed.rows.clone());
    let pane_id = ctx.pane_id;
    let view = ctx.open.view;
    let palette = p.clone();
    let on_event = ctx.on_event.clone();
    let md_pool = ctx.cache.markdown.clone();
    let local_folds = ctx.cache.local_folds.clone();
    let inputs = ctx.cache.input_controls_snapshot();
    let canvases = ctx.cache.canvas_surfaces_snapshot();
    let canvas_meta = ctx.canvas_meta.clone();
    let open_size = ctx.open.size;

    let scroller = MessageScroller::new(
        ElementId::Name(decl_element_id(pane_id, "feed-scroller", &node.key)),
        slot.state.clone(),
        move |idx, _window, cx| {
            let Some(row) = rows.get(idx) else {
                return div().into_any_element();
            };
            let row_el = render_feed_item(
                row,
                pane_id,
                view,
                open_size,
                &palette,
                &md_pool,
                &local_folds,
                &inputs,
                &canvases,
                &canvas_meta,
                &on_event,
                false,
                cx,
            );
            div().w_full().pb(px(8.0)).child(row_el).into_any_element()
        },
    )
    .scrollbar(true)
    .jump_button(true)
    .with_jump_button_label("回到底部")
    .size_full();

    div()
        .id(decl_element_id(pane_id, "feed", &node.key))
        .test_support()
        .flex_1()
        .min_h(px(160.0))
        .w_full()
        .overflow_hidden()
        .child(scroller)
        .into_any_element()
}

fn render_feed_empty(node: &DeclNode, ctx: &DeclRenderCtx<'_>) -> AnyElement {
    let p = ctx.palette;
    div()
        .id(decl_element_id(ctx.pane_id, "feed", &node.key))
        .test_support()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .items_center()
        .justify_center()
        .p(px(20.0))
        .child(div().text_size(p.font_size).text_color(p.text_3).child(if node.text.is_empty() {
            "暂无消息".to_string()
        } else {
            node.text.clone()
        }))
        .into_any_element()
}

fn format_reply_kid_markdown(kid: &DeclNode) -> String {
    if kid.style == TextStyle::Code && !kid.text.trim_start().starts_with("```") {
        format!("```\n{}\n```", kid.text)
    } else {
        kid.text.clone()
    }
}

#[allow(clippy::too_many_arguments)]
fn render_feed_item(
    node: &DeclNode,
    pane_id: u64,
    view: u64,
    open_size: (u32, u32),
    p: &ThemePalette,
    md_pool: &MarkdownPool,
    local_folds: &Rc<RefCell<HashMap<String, bool>>>,
    inputs: &HashMap<String, InputControl>,
    canvases: &HashMap<String, gpui_kit::Entity<CanvasSurface>>,
    canvas_meta: &HashMap<(u64, String), CanvasSummary>,
    on_event: &DeclEventHandler,
    in_toolbar: bool,
    cx: &mut App,
) -> AnyElement {
    match node.kind {
        Kind::User => render_user_block(node, pane_id, p, md_pool, "feed", cx),
        Kind::Reply => render_reply_block(node, pane_id, p, md_pool, "feed", cx),
        Kind::Fold => {
            let is_open = if node.act.is_some() {
                node.on
            } else {
                local_folds.borrow().get(&node.key).copied().unwrap_or(node.on)
            };
            render_fold_block(node, pane_id, view, is_open, p, md_pool, "feed", on_event, cx)
        }
        Kind::Banner => render_banner(node, pane_id, p),
        Kind::Button => render_button(node, pane_id, view, on_event),
        Kind::Spacer => div().flex_1().min_w(px(4.0)).into_any_element(),
        Kind::Text => render_text_label(node, pane_id, view, p, in_toolbar, on_event),
        Kind::Divider => div()
            .id(decl_element_id(pane_id, "divider", &node.key))
            .test_support()
            .w_full()
            .h(p.line_width)
            .bg(p.border)
            .into_any_element(),
        Kind::Kv => render_kv(node, pane_id, p),
        Kind::Group => render_group(node, pane_id, p),
        Kind::Row => render_row(node, pane_id, view, p, on_event),
        Kind::Choice => render_choice(node, pane_id, view, p, on_event),
        Kind::Input => render_input_control(node, pane_id, p, inputs.get(&node.key), in_toolbar),
        Kind::Bars => render_bars(node, pane_id, p),
        Kind::Canvas => render_canvas_node(
            pane_id,
            &node.key,
            canvases.get(&node.key),
            open_size,
            p,
            canvas_meta.get(&(view, node.key.clone())),
            cx,
        ),
        Kind::Toolbar => {
            let mut bar = div()
                .id(decl_element_id(pane_id, "toolbar", &node.key))
                .test_support()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0));
            for kid in &node.kids {
                bar = bar.child(render_feed_item(
                    kid,
                    pane_id,
                    view,
                    open_size,
                    p,
                    md_pool,
                    local_folds,
                    inputs,
                    canvases,
                    canvas_meta,
                    on_event,
                    true,
                    cx,
                ));
            }
            bar.into_any_element()
        }
        Kind::Card => {
            let accent = tone_accent(node.tone, p);
            let mut card = div()
                .id(decl_element_id(pane_id, "card", &node.key))
                .test_support()
                .w_full()
                .p(px(10.0))
                .rounded(p.radius_card)
                .bg(p.card)
                .border(p.line_width)
                .border_color(if node.tone != Tone::Plain { accent.opacity(0.65) } else { p.border })
                .border_l(px(3.0))
                .flex()
                .flex_col()
                .gap(px(6.0));
            if !node.text.is_empty() || !node.value.is_empty() || !node.since.is_empty() {
                card = card.child(render_card_header(node, p));
            }
            for kid in &node.kids {
                card = card.child(render_feed_item(
                    kid,
                    pane_id,
                    view,
                    open_size,
                    p,
                    md_pool,
                    local_folds,
                    inputs,
                    canvases,
                    canvas_meta,
                    on_event,
                    false,
                    cx,
                ));
            }
            card.into_any_element()
        }
        Kind::Section => {
            let mut sec = div()
                .id(decl_element_id(pane_id, "section", &node.key))
                .test_support()
                .w_full()
                .ml(px(10.0))
                .pl(px(10.0))
                .pr(px(8.0))
                .py(px(6.0))
                .border_l(px(2.0))
                .border_color(p.border_strong)
                .bg(p.well.opacity(0.45))
                .rounded_r(p.radius_ctl)
                .flex()
                .flex_col()
                .gap(px(6.0));
            for kid in &node.kids {
                sec = sec.child(render_feed_item(
                    kid,
                    pane_id,
                    view,
                    open_size,
                    p,
                    md_pool,
                    local_folds,
                    inputs,
                    canvases,
                    canvas_meta,
                    on_event,
                    false,
                    cx,
                ));
            }
            sec.into_any_element()
        }
        _ => div().text_size(p.font_small).text_color(p.text_2).child(node.text.clone()).into_any_element(),
    }
}

fn render_user_block(node: &DeclNode, pane_id: u64, p: &ThemePalette, md_pool: &MarkdownPool, scope: &str, cx: &mut App) -> AnyElement {
    let badge = if node.note.is_empty() { "你" } else { node.note.as_str() };
    let body: AnyElement = if !node.text.is_empty() {
        let ck = format!("{scope}:user:{}", node.key);
        let state = md_pool.get_or_parse(&ck, &node.text, cx);
        TextView::new(&state).selectable(true).into_any_element()
    } else {
        div().into_any_element()
    };

    div()
        .id(decl_element_id(pane_id, "user", &node.key))
        .test_support()
        .w_full()
        .p(px(10.0))
        .rounded(p.radius_card)
        .bg(p.well)
        .border(p.line_width)
        .border_color(p.border)
        .flex()
        .flex_col()
        .gap(px(5.0))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(p.radius_ctl)
                        .bg(p.call.opacity(if p.dark { 0.24 } else { 0.14 }))
                        .text_size(p.font_small)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.call)
                        .child(badge.to_string()),
                )
                .when(!node.since.is_empty(), |d| {
                    d.child(div().text_size(p.font_small).text_color(p.text_3).child(node.since.clone()))
                }),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .text_size(p.font_read)
                .line_height(p.line_read)
                .text_color(p.text)
                .child(body),
        )
        .into_any_element()
}

fn render_reply_block(node: &DeclNode, pane_id: u64, p: &ThemePalette, md_pool: &MarkdownPool, scope: &str, cx: &mut App) -> AnyElement {
    let mut block = div()
        .id(decl_element_id(pane_id, "reply", &node.key))
        .test_support()
        .w_full()
        .p(px(10.0))
        .rounded(p.radius_card)
        .bg(p.card)
        .border(p.line_width)
        .border_color(p.border)
        .flex()
        .flex_col()
        .gap(px(6.0));

    if !node.note.is_empty() {
        block = block.child(
            div().flex().flex_row().items_center().gap(px(6.0)).child(
                div()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(p.radius_ctl)
                    .bg(p.well)
                    .text_size(p.font_small)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.text_2)
                    .child(node.note.clone()),
            ),
        );
    }

    for (i, kid) in node.kids.iter().enumerate() {
        let color = match kid.shade {
            Shade::Dim => p.text_2,
            Shade::Faint => p.text_3,
            Shade::Normal => p.text,
        };
        if !kid.text.is_empty() {
            let ck = format!("{scope}:reply:{}:{}:{i}", node.key, kid.key);
            let src = format_reply_kid_markdown(kid);
            let state = md_pool.get_or_parse(&ck, &src, cx);
            block = block.child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(p.font_read)
                    .line_height(p.line_read)
                    .text_color(color)
                    .child(TextView::new(&state).selectable(true)),
            );
        }
    }

    block.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_fold_block(
    node: &DeclNode,
    pane_id: u64,
    view: u64,
    is_open: bool,
    p: &ThemePalette,
    md_pool: &MarkdownPool,
    scope: &str,
    on_event: &DeclEventHandler,
    cx: &mut App,
) -> AnyElement {
    let arrow = if is_open { "▾" } else { "▸" };
    let mut head = div()
        .id(decl_element_id(pane_id, "fold-toggle", &node.key))
        .test_support()
        .w_full()
        .px(px(9.0))
        .py(px(6.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .cursor_pointer()
        .hover(|s| s.bg(p.card))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(div().text_size(p.font_small).text_color(p.text_2).child(arrow))
                .child(
                    div()
                        .text_size(p.font_small)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text_2)
                        .truncate()
                        .child(node.text.clone()),
                ),
        )
        .child(div().text_size(p.font_small).text_color(p.text_3).child(if is_open { "收起" } else { "展开" }));

    if let Some(act) = &node.act {
        let on_ev = on_event.clone();
        let act_owned = act.clone();
        head = head.on_mouse_down(MouseButton::Left, move |_, window, cx| {
            cx.stop_propagation();
            dispatch_action(pane_id, view, act_owned.clone(), &on_ev, window, cx);
        });
    } else {
        let on_ev = on_event.clone();
        let key = node.key.clone();
        let default_open = node.on;
        head = head.on_mouse_down(MouseButton::Left, move |_, window, cx| {
            cx.stop_propagation();
            on_ev(
                DeclUiEvent::ToggleLocalFold {
                    view,
                    key: key.clone(),
                    default_open,
                },
                window,
                cx,
            );
        });
    }

    let mut fold = div()
        .id(decl_element_id(pane_id, "fold", &node.key))
        .test_support()
        .w_full()
        .rounded(p.radius_ctl)
        .bg(p.well)
        .border(p.line_width)
        .border_color(p.border)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(head);

    if is_open {
        let mut body = div()
            .id(decl_element_id(pane_id, "fold-body", &node.key))
            .test_support()
            .w_full()
            .px(px(10.0))
            .py(px(8.0))
            .border_t(p.line_width)
            .border_color(p.border)
            .flex()
            .flex_col()
            .gap(px(4.0));

        for (i, kid) in node.kids.iter().enumerate() {
            if !kid.text.is_empty() {
                let ck = format!("{scope}:fold:{}:{}:{i}", node.key, kid.key);
                let src = format_reply_kid_markdown(kid);
                let state = md_pool.get_or_parse(&ck, &src, cx);
                body = body.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_size(p.font_small)
                        .line_height(p.line_small)
                        .text_color(p.text_2)
                        .child(TextView::new(&state).selectable(true)),
                );
            }
        }
        fold = fold.child(body);
    }

    fold.into_any_element()
}
