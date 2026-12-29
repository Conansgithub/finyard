//! 无铬槽位宿主渲染：运行态全幅直出声明式视图，异常/加载态居中渲染克制的状态恢复卡，
//! 并保留槽位级确认弹窗与焦点切换通知。

use std::collections::HashMap;
use std::rc::Rc;

use finyard_core::plugins::Action;
use finyard_shell::confirm::ConfirmSpec;
use finyard_shell::sink::DeclOpenView;
use finyard_shell::wire::{PaneStatus, PaneVisual};
use gpui_kit::component::Sizable;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton, ParentElement, SharedString, Styled, Window, div, px};

use crate::app::CanvasSummary;
use crate::decl::{self, DeclEventHandler, DeclRenderCtx, ViewDeclCache};
use crate::theme::ThemePalette;
use crate::widgets::{ConfirmHandler, render_confirm_modal};

/// 槽位交互事件统一回流到 `FinyardApp`。
#[derive(Clone, Debug)]
pub enum SlotAction {
    Focus(u64),
    EnableFromSlot { slot: u64, plugin_id: String },
    PluginAction { action: Action, plugin_id: String },
}

pub type SlotActionHandler = Rc<dyn Fn(SlotAction, &mut Window, &mut App)>;

/// 渲染单个无铬逻辑槽位所需的只读上下文。
pub struct SlotRenderCtx<'a> {
    pub slot_id: u64,
    pub plugin_id: Option<&'a str>,
    pub visual: Option<&'a PaneVisual>,
    pub open_view: Option<&'a DeclOpenView>,
    pub decl_cache: Option<&'a ViewDeclCache>,
    pub confirm: Option<&'a ConfirmSpec>,
    pub canvas_meta: &'a HashMap<(u64, String), CanvasSummary>,
    pub palette: &'a ThemePalette,
    pub bg: Hsla,
    pub on_action: SlotActionHandler,
    pub on_decl_event: DeclEventHandler,
    pub on_confirm: ConfirmHandler,
}

fn status_color(mark: PaneStatus, palette: &ThemePalette) -> Hsla {
    match mark {
        PaneStatus::Run => palette.call,
        PaneStatus::Start => palette.border_strong,
        PaneStatus::Stopped | PaneStatus::Ask => palette.text_3,
        PaneStatus::Hang => palette.border_strong,
        PaneStatus::Error | PaneStatus::Unusable => palette.alert,
    }
}

fn status_label(mark: PaneStatus) -> &'static str {
    match mark {
        PaneStatus::Run => "运行中",
        PaneStatus::Start => "启动中",
        PaneStatus::Stopped => "已停用",
        PaneStatus::Ask => "待启用",
        PaneStatus::Hang => "无响应",
        PaneStatus::Error => "异常",
        PaneStatus::Unusable => "不可用",
    }
}

/// 无铬槽位宿主渲染：
/// - 运行态（`ui_code == 1`）彻底不渲染旧版 32px 窗格标题栏与「重启/停用/左右/上下/×/插件切换器」；
/// - 非运行态（加载中 / 未就绪 / 无响应 / 崩溃 / 已停用 / 太窄）在槽位居中展示克制的 [`render_status_card`]；
/// - 存在确认框时叠加槽位级 [`render_confirm_modal`]。
pub fn render_slot_body(ctx: SlotRenderCtx<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let id = ctx.slot_id;
    let p = ctx.palette;
    let on_focus = ctx.on_action.clone();

    let body = if let Some(visual) = ctx.visual {
        if visual.ui_code == 1 {
            render_running_decl(&ctx, visual, window, cx)
        } else {
            render_status_card(&ctx, visual)
        }
    } else {
        render_loading_card(&ctx)
    };

    let mut container = div()
        .id(SharedString::from(format!("slot-{id}")))
        .relative()
        .size_full()
        .min_h_0()
        .min_w_0()
        .bg(ctx.bg)
        .flex()
        .flex_col()
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            on_focus(SlotAction::Focus(id), window, cx);
        })
        .child(body);

    if let Some(cf) = ctx.confirm {
        container = container.child(render_confirm_modal(cf, &format!("slot-{id}-confirm"), p, ctx.on_confirm.clone()));
    }

    container.into_any_element()
}

fn render_loading_card(ctx: &SlotRenderCtx<'_>) -> AnyElement {
    let p = ctx.palette;
    let id = ctx.slot_id;
    let pid = ctx.plugin_id.unwrap_or("");
    div()
        .id(SharedString::from(format!("slot-{id}-loading")))
        .size_full()
        .p(px(16.0))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .w(px(320.0))
                .max_w_full()
                .p(px(14.0))
                .rounded(p.radius_card)
                .bg(p.card)
                .border(p.line_width)
                .border_color(p.border)
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(p.font_size)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text)
                        .child("正在加载视图…"),
                )
                .when(!pid.is_empty(), |d| {
                    d.child(
                        div()
                            .text_size(p.font_small)
                            .font_family(p.font_mono.clone())
                            .text_color(p.text_3)
                            .child(pid.to_string()),
                    )
                }),
        )
        .into_any_element()
}

/// 克制的状态恢复卡（涵盖加载中 / 未就绪 / 无响应 / 崩溃 / 已停用 / 太窄）。
pub fn render_status_card(ctx: &SlotRenderCtx<'_>, visual: &PaneVisual) -> AnyElement {
    let p = ctx.palette;
    let id = ctx.slot_id;
    let pid = ctx.plugin_id.unwrap_or("");
    let accent = if visual.bad { p.alert } else { status_color(visual.mark, p) };
    let head = if visual.head.is_empty() {
        match visual.ui_code {
            3 => "当前区域过窄".to_string(),
            _ => status_label(visual.mark).to_string(),
        }
    } else {
        visual.head.clone()
    };

    let mut actions = div().flex().flex_row().items_center().gap(px(8.0));
    if !visual.primary.is_empty() && !pid.is_empty() {
        let cb = ctx.on_action.clone();
        let pid_owned = pid.to_string();
        let primary_label = visual.primary.clone();
        let is_enable = primary_label == "启用";
        let mut btn = Button::new(SharedString::from(format!("slot-{id}-primary-action")))
            .label(primary_label)
            .small();
        btn = if visual.bad { btn.danger() } else { btn.primary() };
        btn = btn.on_click(move |_, window, cx| {
            let act = if is_enable {
                SlotAction::EnableFromSlot {
                    slot: id,
                    plugin_id: pid_owned.clone(),
                }
            } else {
                SlotAction::PluginAction {
                    action: Action::Restart,
                    plugin_id: pid_owned.clone(),
                }
            };
            cb(act, window, cx);
        });
        actions = actions.child(btn);
    }

    if matches!(visual.ui_code, 5 | 7) && !pid.is_empty() {
        let cb = ctx.on_action.clone();
        let pid_owned = pid.to_string();
        actions = actions.child(
            Button::new(SharedString::from(format!("slot-{id}-disable-action")))
                .label("停用")
                .small()
                .outline()
                .on_click(move |_, window, cx| {
                    cb(
                        SlotAction::PluginAction {
                            action: Action::Disable,
                            plugin_id: pid_owned.clone(),
                        },
                        window,
                        cx,
                    );
                }),
        );
    }

    div()
        .size_full()
        .p(px(16.0))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id(SharedString::from(format!("slot-{id}-state-card")))
                .w(px(360.0))
                .max_w_full()
                .p(px(16.0))
                .rounded(p.radius_card)
                .bg(p.card)
                .border(p.line_width)
                .border_color(if visual.bad { p.alert } else { p.border })
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(div().w(px(8.0)).h(px(8.0)).rounded_full().bg(accent))
                                .child(div().text_size(p.font_strong).font_weight(FontWeight::SEMIBOLD).text_color(p.text).child(head)),
                        )
                        .child(
                            div()
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(p.radius_ctl)
                                .bg(p.well)
                                .text_size(p.font_small)
                                .text_color(status_color(visual.mark, p))
                                .child(status_label(visual.mark)),
                        ),
                )
                .when(!visual.note.is_empty(), |d| {
                    d.child(
                        div()
                            .text_size(p.font_size)
                            .line_height(p.line_size)
                            .text_color(p.text_2)
                            .child(visual.note.clone()),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .text_size(p.font_small)
                        .text_color(p.text_3)
                        .child(pid.to_string())
                        .when(!visual.since.is_empty(), |d| d.child(visual.since.clone())),
                )
                .child(div().pt(px(4.0)).child(actions)),
        )
        .into_any_element()
}

/// 运行态声明式视图无铬直出渲染。
fn render_running_decl(ctx: &SlotRenderCtx<'_>, visual: &PaneVisual, window: &mut Window, cx: &mut App) -> AnyElement {
    let (Some(open), Some(cache)) = (ctx.open_view, ctx.decl_cache) else {
        return render_status_card(ctx, visual);
    };
    let dctx = DeclRenderCtx {
        pane_id: ctx.slot_id,
        open,
        cache,
        palette: ctx.palette,
        canvas_meta: ctx.canvas_meta,
        on_event: ctx.on_decl_event.clone(),
    };
    decl::render_decl_pane(&dctx, window, cx)
}
