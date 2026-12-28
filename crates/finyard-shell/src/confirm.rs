//! 确认框规格（C8、E5）、分区启用确认（E10）与文件/目录选择框设置（R2）。

use crate::notice;

/// 确认框最多几个按钮（C8）。
pub const MAX_BUTTONS: usize = 4;

/// GUI 无关的确认框展示数据。插件确认框、分区启用确认框、关闭事务确认框共用。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfirmSpec {
    pub open: bool,
    pub key: i32,
    pub from: String,
    pub title: String,
    pub text: String,
    pub buttons: Vec<String>,
    /// 危险按钮序号；`-1` 或 `None` 表示没有。
    pub danger: Option<usize>,
    /// 取消按钮序号（Esc 对应）；`None` 表示 Esc 不起作用。
    pub cancel: Option<usize>,
    /// 默认圈中按钮序号（回车对应）；`None` 表示回车不答，需用 Tab 或鼠标选。
    pub default: Option<usize>,
    /// 底部快捷键提示。
    pub hint: String,
}

impl ConfirmSpec {
    /// 按 C8 / E5 规则构造确认框数据：截断标题/正文/按钮文本、过滤越界或冲突的 `danger`/`cancel`、推导默认按钮与提示语。
    pub fn build(key: i32, from: &str, title: &str, text: &str, buttons: &[String], danger: Option<u32>, cancel: Option<u32>) -> ConfirmSpec {
        let n = buttons.len();
        let danger = danger.map(|d| d as usize).filter(|d| *d < n);
        // 没给、越界、或者和 danger 是同一个：Esc 不起作用（C8）
        let cancel = cancel.map(|x| x as usize).filter(|x| *x < n && Some(*x) != danger);
        // 默认圈第一个不危险的；一个不危险的都没有就什么都不圈，回车不答，要人用 Tab 或鼠标选
        let default = (0..n).find(|i| Some(*i) != danger);
        let buttons: Vec<String> = buttons.iter().map(|b| notice::clip(b, 20)).collect();
        // 回车点的是圈着的那个：带危险按钮时圈着的是取消，所以不写「确认」这个词（E5）
        let enter = if default.is_none() {
            "Tab：选一个按钮"
        } else {
            "回车：圈着的那个"
        };
        let hint = match cancel {
            Some(x) => format!("{enter} · Esc：{}", buttons[x]),
            None => enter.into(),
        };
        ConfirmSpec {
            open: true,
            key,
            from: from.to_string(),
            title: notice::clip(title, 200),
            text: notice::clip(text, 2000),
            buttons,
            danger,
            cancel,
            default,
            hint,
        }
    }

    pub fn danger_i32(&self) -> i32 {
        self.danger.map_or(-1, |d| d as i32)
    }

    pub fn cancel_i32(&self) -> i32 {
        self.cancel.map_or(-1, |x| x as i32)
    }

    pub fn default_i32(&self) -> i32 {
        self.default.map_or(-1, |d| d as i32)
    }
}

/// 一个开着的插件确认框（C8）：和「插件、代次、视图、req」绑在一起。
#[derive(Clone, Debug)]
pub struct ConfirmPending {
    pub id: String,
    pub generation: u64,
    pub req: u64,
    pub spec: ConfirmSpec,
}

/// 分区上点「启用」、要先问一声的（E10）：主程序自己弹的确认框。答「启用」时带着 `copy` 交给核心核对。
#[derive(Clone, Debug)]
pub struct EnableAsk {
    pub id: String,
    pub copy: String,
    pub spec: ConfirmSpec,
}

/// 系统文件/文件夹选择框的设置（R2）。只能选一个，都不能新建文件夹。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PickPanel {
    pub dirs: bool,
    pub files: bool,
    /// 应用包这类目录当成文件夹（选文件时就选不了它）
    pub packages_as_dirs: bool,
}

/// `kind` 认得的才有：`folder` 只能选文件夹；`file` 只能选文件，应用包当成文件夹、不能选。
pub fn panel_for(kind: &str) -> Option<PickPanel> {
    match kind {
        "folder" => Some(PickPanel {
            dirs: true,
            files: false,
            packages_as_dirs: false,
        }),
        "file" => Some(PickPanel {
            dirs: false,
            files: true,
            packages_as_dirs: true,
        }),
        _ => None,
    }
}

/// 一个开着的选择框（R2）：和「插件、代次、视图、req」绑在一起。
pub struct PickPending {
    pub id: String,
    pub generation: u64,
    pub req: u64,
    /// 撤框回调：关掉平台原生选择框（如 macOS `NSOpenPanel::cancel:`）或记一条测试日志。
    pub withdraw: Box<dyn FnOnce()>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirm_spec_rules() {
        let btns = vec!["删除".into(), "取消".into()];
        let s = ConfirmSpec::build(7, "示例", "标题", "正文", &btns, Some(0), Some(1));
        assert!(s.open);
        assert_eq!(s.danger, Some(0));
        assert_eq!(s.cancel, Some(1));
        assert_eq!(s.default, Some(1));
        assert_eq!(s.hint, "回车：圈着的那个 · Esc：取消");

        // 只有危险按钮时 default 为 None，且 cancel 不能和 danger 重合
        let only_danger = vec!["销毁".into()];
        let s2 = ConfirmSpec::build(8, "示例", "标题", "正文", &only_danger, Some(0), Some(0));
        assert_eq!(s2.danger, Some(0));
        assert_eq!(s2.cancel, None);
        assert_eq!(s2.default, None);
        assert_eq!(s2.hint, "Tab：选一个按钮");
    }

    #[test]
    fn panel_for_folder_and_file() {
        assert_eq!(
            panel_for("folder"),
            Some(PickPanel {
                dirs: true,
                files: false,
                packages_as_dirs: false
            })
        );
        assert_eq!(
            panel_for("file"),
            Some(PickPanel {
                dirs: false,
                files: true,
                packages_as_dirs: true
            })
        );
        assert_eq!(panel_for("other"), None);
    }
}
