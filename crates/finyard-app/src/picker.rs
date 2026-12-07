//! 系统的文件夹选择框（R2）：`NSOpenPanel`，只能选文件夹，不能新建。
//! 挂在主窗口上当一张表单（sheet）弹出，不等它：主窗口照常画、插件照常收消息。选好或取消时回调 `done`。
//! 测试里不弹真的框（`FINYARD_TEST_PICK`、离屏测试），见 `wire.rs` 的 `open_pick`。
use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSModalResponseOK, NSOpenPanel};
use objc2_foundation::{NSString, NSURL};

/// 弹框。不在主线程上（不该发生）就当场回「取消」。返回撤框用的：调它就像点了「取消」，框关掉、`done(None)` 照常调一次。
pub fn open(title: &str, start: Option<&str>, done: impl FnOnce(Option<String>) + 'static) -> Box<dyn FnOnce()> {
    let Some(mtm) = MainThreadMarker::new() else {
        done(None);
        return Box::new(|| {});
    };
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseDirectories(true);
    panel.setCanChooseFiles(false);
    panel.setCanCreateDirectories(false);
    panel.setAllowsMultipleSelection(false);
    if !title.is_empty() {
        panel.setMessage(Some(&NSString::from_str(title)));
    }
    if let Some(s) = start.filter(|s| !s.is_empty()) {
        let url = NSURL::fileURLWithPath(&NSString::from_str(s));
        panel.setDirectoryURL(Some(&url));
    }
    // 回调只会调一次；块的类型要 Fn，所以拿 Cell 装着
    let done = std::cell::Cell::new(Some(done));
    let p2 = panel.clone();
    let block = RcBlock::new(move |r| {
        let path = (r == NSModalResponseOK)
            .then(|| p2.URL())
            .flatten()
            .and_then(|u| u.path())
            .map(|p| p.to_string());
        if let Some(f) = done.take() {
            f(path);
        }
    });
    match NSApplication::sharedApplication(mtm).mainWindow() {
        Some(w) => panel.beginSheetModalForWindow_completionHandler(&w, &block),
        None => panel.beginWithCompletionHandler(&block),
    }
    // 没核实（规矩不许弹真的框）：`cancel:` 和点「取消」一样，表单收起、完成回调收到取消
    Box::new(move || {
        // SAFETY: 在主线程上调（撤框挪到界面线程的下一轮），sender 可以是空的。
        unsafe { panel.cancel(None) };
    })
}
