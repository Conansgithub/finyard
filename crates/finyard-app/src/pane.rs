//! 分区渲染：标题栏、插件选择器、12 态插件状态卡片与完整声明式视图宿主。

use std::collections::HashMap;
use std::rc::Rc;

use finyard_core::plugins::Action;
use finyard_shell::confirm::ConfirmSpec;
use finyard_shell::layout::Rect;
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

/// 分区交互事件统一回流到 `FinyardApp`。
#[derive(Clone, Debug)]
pub enum PaneAction {
    Focus(u64),
    TogglePicker(u64),
    PickPlugin { pane: u64, plugin_id: String },
    ClearPane(u64),
    Split { pane: u64, lr: bool },
    Close(u64),
    EnableFromPane { pane: u64, plugin_id: String },
    PluginAction { action: Action, plugin_id: String },
}

pub type PaneActionHandler = Rc<dyn Fn(PaneAction, &mut Window, &mut App)>;

/// 渲染单个分区所需的只读快照视图参数。
pub struct PaneRenderCtx<'a> {
    pub pane_id: u64,
    pub rect: Rect,
    pub focused: bool,
    pub picking: bool,
    pub plugin_id: Option<&'a str>,
    pub visual: Option<&'a PaneVisual>,
    pub open_view: Option<&'a DeclOpenView>,
    pub decl_cache: Option<&'a ViewDeclCache>,
    pub confirm: Option<&'a ConfirmSpec>,
    pub choices: &'a [(String, String)],
    pub canvas_meta: &'a HashMap<(u64, String), CanvasSummary>,
    pub palette: &'a ThemePalette,
    pub on_action: PaneActionHandler,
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

/// 渲染完整分区容器（含精确布局定位、标题栏、主体内容与分区级确认框）。
pub fn render_pane(ctx: PaneRenderCtx<'_>, window: &mut Window, cx: &mut App) -> AnyElement {
    let id = ctx.pane_id;
    let p = ctx.palette;
    let sheet_bg = if ctx.focused { p.sheet_focus } else { p.sheet };
    let border_col = if ctx.focused { p.call } else { p.border };
    let border_w = if ctx.focused { p.edge_width } else { p.line_width };

    let title_text = ctx
        .visual
        .map(|v| v.title.clone())
        .or_else(|| ctx.plugin_id.map(str::to_string))
        .unwrap_or_else(|| format!("空分区 #{id}"));

    let on_focus = ctx.on_action.clone();
    let on_toggle_picker = ctx.on_action.clone();
    let on_split_lr = ctx.on_action.clone();
    let on_split_tb = ctx.on_action.clone();
    let on_close = ctx.on_action.clone();

    let running_pid = ctx.visual.filter(|v| v.ui_code == 1 && !ctx.picking).and(ctx.plugin_id).map(str::to_string);

    let mut right_controls = div().flex().flex_row().items_center().gap(px(4.0));
    if let Some(pid) = running_pid {
        let on_restart = ctx.on_action.clone();
        let on_disable = ctx.on_action.clone();
        let pid_r = pid.clone();
        let pid_d = pid;
        right_controls = right_controls
            .child(
                Button::new(SharedString::from(format!("pane-{id}-restart")))
                    .label("重启")
                    .xsmall()
                    .ghost()
                    .on_click(move |_, window, cx| {
                        on_restart(
                            PaneAction::PluginAction {
                                action: Action::Restart,
                                plugin_id: pid_r.clone(),
                            },
                            window,
                            cx,
                        );
                    }),
            )
            .child(
                Button::new(SharedString::from(format!("pane-{id}-disable")))
                    .label("停用")
                    .xsmall()
                    .ghost()
                    .on_click(move |_, window, cx| {
                        on_disable(
                            PaneAction::PluginAction {
                                action: Action::Disable,
                                plugin_id: pid_d.clone(),
                            },
                            window,
                            cx,
                        );
                    }),
            );
    }
    right_controls = right_controls
        .child(
            Button::new(SharedString::from(format!("pane-{id}-split-lr")))
                .label("左右")
                .xsmall()
                .ghost()
                .on_click(move |_, window, cx| {
                    on_split_lr(PaneAction::Split { pane: id, lr: true }, window, cx);
                }),
        )
        .child(
            Button::new(SharedString::from(format!("pane-{id}-split-tb")))
                .label("上下")
                .xsmall()
                .ghost()
                .on_click(move |_, window, cx| {
                    on_split_tb(PaneAction::Split { pane: id, lr: false }, window, cx);
                }),
        )
        .child(
            Button::new(SharedString::from(format!("pane-{id}-close")))
                .label("×")
                .xsmall()
                .ghost()
                .on_click(move |_, window, cx| {
                    on_close(PaneAction::Close(id), window, cx);
                }),
        );

    let mut header = div()
        .id(SharedString::from(format!("pane-{id}-header")))
        .h(p.title_bar_height)
        .w_full()
        .px(px(8.0))
        .bg(if ctx.focused { p.card } else { p.well })
        .border_b(p.line_width)
        .border_color(p.border)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .w(px(7.0))
                        .h(px(7.0))
                        .rounded_full()
                        .bg(ctx.visual.map(|v| status_color(v.mark, p)).unwrap_or(p.text_3)),
                )
                .child(
                    Button::new(SharedString::from(format!("pane-{id}-picker")))
                        .label(title_text)
                        .xsmall()
                        .ghost()
                        .on_click(move |_, window, cx| {
                            on_toggle_picker(PaneAction::TogglePicker(id), window, cx);
                        }),
                )
                .when_some(ctx.visual, |d, v| {
                    d.child(
                        div()
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(p.radius_ctl)
                            .bg(p.well)
                            .text_size(p.font_small)
                            .text_color(status_color(v.mark, p))
                            .child(status_label(v.mark)),
                    )
                }),
        )
        .child(right_controls);

    if ctx.focused {
        header = header.border_b(p.line_width).border_color(p.border_strong);
    }

    let body = if ctx.picking || ctx.plugin_id.is_none() {
        render_picker_panel(&ctx)
    } else if let Some(visual) = ctx.visual {
        if visual.ui_code == 1 {
            render_running_decl(&ctx, visual, window, cx)
        } else {
            render_status_card(&ctx, visual)
        }
    } else {
        render_picker_panel(&ctx)
    };

    let mut container = div()
        .id(SharedString::from(format!("pane-{id}")))
        .absolute()
        .left(px(ctx.rect.x))
        .top(px(ctx.rect.y))
        .w(px(ctx.rect.w.max(1.0)))
        .h(px(ctx.rect.h.max(1.0)))
        .bg(sheet_bg)
        .border(border_w)
        .border_color(border_col)
        .rounded(p.radius_card)
        .overflow_hidden()
        .flex()
        .flex_col()
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            on_focus(PaneAction::Focus(id), window, cx);
        })
        .child(header)
        .child(div().relative().flex_1().min_h_0().w_full().overflow_hidden().child(body));

    if let Some(cf) = ctx.confirm {
        container = container.child(render_confirm_modal(cf, &format!("pane-{id}-confirm"), p, ctx.on_confirm.clone()));
    }

    container.into_any_element()
}

fn render_picker_panel(ctx: &PaneRenderCtx<'_>) -> AnyElement {
    let p = ctx.palette;
    let id = ctx.pane_id;

    let mut list = div().flex().flex_col().gap(px(6.0)).w_full();
    if ctx.choices.is_empty() {
        list = list.child(
            div()
                .p(px(12.0))
                .rounded(p.radius_card)
                .bg(p.well)
                .text_size(p.font_size)
                .text_color(p.text_2)
                .child("暂无可放入分区的界面插件，可点击右上角切换或启用内置插件。"),
        );
    } else {
        for (pid, name) in ctx.choices {
            let active = ctx.plugin_id == Some(pid.as_str());
            let action_cb = ctx.on_action.clone();
            let pid_owned = pid.clone();
            let label = if name.is_empty() { pid.clone() } else { name.clone() };
            list = list.child(
                div()
                    .id(SharedString::from(format!("pane-{id}-choice-{pid}")))
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(p.radius_ctl)
                    .bg(if active { p.well } else { p.card })
                    .border(p.line_width)
                    .border_color(if active { p.call } else { p.border })
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        cx.stop_propagation();
                        action_cb(
                            PaneAction::PickPlugin {
                                pane: id,
                                plugin_id: pid_owned.clone(),
                            },
                            window,
                            cx,
                        );
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(div().text_size(p.font_size).font_weight(FontWeight::MEDIUM).text_color(p.text).child(label))
                            .child(
                                div()
                                    .text_size(p.font_small)
                                    .font_family(p.font_mono.clone())
                                    .text_color(p.text_3)
                                    .child(pid.clone()),
                            ),
                    )
                    .when(active, |d| d.child(div().text_size(p.font_small).text_color(p.call).child("当前"))),
            );
        }
    }

    let mut header_row = div().flex().flex_row().items_center().justify_between().child(
        div()
            .text_size(p.font_strong)
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(p.text)
            .child("选择放入此分区的插件"),
    );

    if ctx.plugin_id.is_some() {
        let cancel_cb = ctx.on_action.clone();
        let clear_cb = ctx.on_action.clone();
        header_row = header_row.child(
            div()
                .flex()
                .flex_row()
                .gap(px(6.0))
                .child(
                    Button::new(SharedString::from(format!("pane-{id}-clear")))
                        .label("清空")
                        .xsmall()
                        .outline()
                        .on_click(move |_, window, cx| {
                            clear_cb(PaneAction::ClearPane(id), window, cx);
                        }),
                )
                .child(
                    Button::new(SharedString::from(format!("pane-{id}-picker-cancel")))
                        .label("返回")
                        .xsmall()
                        .ghost()
                        .on_click(move |_, window, cx| {
                            cancel_cb(PaneAction::TogglePicker(id), window, cx);
                        }),
                ),
        );
    }

    div()
        .id(SharedString::from(format!("pane-{id}-picker-panel")))
        .size_full()
        .p(px(14.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(header_row)
        .child(list)
        .into_any_element()
}

/// 12 态插件状态卡片（涵盖 `ui_code` 2..=9：界面错误、分区过窄、启动中、无响应、已停用、异常、不可用/无界面、待启用/清单错/重名）。
fn render_status_card(ctx: &PaneRenderCtx<'_>, visual: &PaneVisual) -> AnyElement {
    let p = ctx.palette;
    let id = ctx.pane_id;
    let pid = ctx.plugin_id.unwrap_or("");
    let accent = if visual.bad { p.alert } else { status_color(visual.mark, p) };
    let head = if visual.head.is_empty() {
        match visual.ui_code {
            3 => "分区太小".to_string(),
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
        let mut btn = Button::new(SharedString::from(format!("pane-{id}-primary-action")))
            .label(primary_label)
            .small();
        btn = if visual.bad { btn.danger() } else { btn.primary() };
        btn = btn.on_click(move |_, window, cx| {
            let act = if is_enable {
                PaneAction::EnableFromPane {
                    pane: id,
                    plugin_id: pid_owned.clone(),
                }
            } else {
                PaneAction::PluginAction {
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
            Button::new(SharedString::from(format!("pane-{id}-disable-action")))
                .label("停用")
                .small()
                .outline()
                .on_click(move |_, window, cx| {
                    cb(
                        PaneAction::PluginAction {
                            action: Action::Disable,
                            plugin_id: pid_owned.clone(),
                        },
                        window,
                        cx,
                    );
                }),
        );
    }

    if matches!(visual.ui_code, 8 | 9) {
        let cb = ctx.on_action.clone();
        actions = actions.child(
            Button::new(SharedString::from(format!("pane-{id}-swap-action")))
                .label("换一个插件")
                .small()
                .outline()
                .on_click(move |_, window, cx| {
                    cb(PaneAction::TogglePicker(id), window, cx);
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
                .id(SharedString::from(format!("pane-{id}-state-card")))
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
                                .font_family(p.font_mono.clone())
                                .text_color(p.text_3)
                                .child(format!("state #{}", visual.ui_code)),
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

/// 运行态声明式视图渲染：直接委托 `crate::decl` 完整渲染全部 23 种非画布原语与第 24 种 `canvas` 占位。
fn render_running_decl(ctx: &PaneRenderCtx<'_>, visual: &PaneVisual, window: &mut Window, cx: &mut App) -> AnyElement {
    let (Some(open), Some(cache)) = (ctx.open_view, ctx.decl_cache) else {
        return render_status_card(ctx, visual);
    };
    let dctx = DeclRenderCtx {
        pane_id: ctx.pane_id,
        open,
        cache,
        palette: ctx.palette,
        canvas_meta: ctx.canvas_meta,
        on_event: ctx.on_decl_event.clone(),
    };
    decl::render_decl_pane(&dctx, window, cx)
}
