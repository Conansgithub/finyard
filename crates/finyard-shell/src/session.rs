//! 壳层与核心之间的会话边界（[`CoreSession`]）及同进程实现（[`LocalSession`]）。
//!
//! 本轮迁移采用同进程零开销实现；未来拆出独立守护进程 `finyardd` 或手机薄网页网关时，
//! 只需新增基于 Unix 域套接字（含 `SCM_RIGHTS` 传递共享内存文件描述符）的 `CoreSession` 实现，
//! 界面壳层与 `finyard-shell` 业务状态机无需重写。

use std::os::fd::BorrowedFd;
use std::path::Path;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use finyard_core::host::{self, CanvasHook, Host, Request};
use finyard_core::plugins::{Action, Event, Plugins};
use finyard_core::proto::{HostMsg, PluginMsg};

use crate::theme::Theme;

/// 壳层与核心之间的最小会话接口。
pub trait CoreSession {
    /// 当前生效的主题快照。
    fn theme(&self) -> &Theme;
    /// 非阻塞拉取一条核心事件。
    fn try_recv_event(&mut self) -> Option<Event>;
    /// 带超时等待下一条核心事件（用于关闭时等待 `ShutdownDone`）。
    fn recv_event_timeout(&mut self, timeout: Duration) -> Option<Event>;
    /// 非阻塞拉取一条插件发来的协议消息。
    fn pop_msg(&self) -> Option<(String, u64, PluginMsg)>;
    /// 周期心跳（每 250 ms 调用一次）。
    fn tick(&self);
    /// 提交内部宿主请求（如 `Request::Arrived`）。
    fn request(&self, req: Request);
    /// 向插件当前代发送宿主消息。
    fn send(&self, id: &str, generation: u64, msg: &HostMsg);
    /// 向插件当前代发送带共享内存文件描述符的宿主消息（`canvas_buf`）。
    fn send_fd(&self, id: &str, generation: u64, msg: &HostMsg, fd: BorrowedFd<'_>) -> std::io::Result<()>;
    /// 通知核心某次界面回调因插件无响应被丢弃。
    fn cb_dropped(&self, id: &str, generation: u64);
    /// 注册读线程画布帧拦截钩子（核心不直接碰像素）。
    fn set_canvas_hook(&self, hook: CanvasHook);
    /// 启用 / 停用 / 重启插件。
    fn act(&self, action: Action, id: &str);
    /// 分区确认启用：携带确认框时刻核对过的插件副本标识。
    fn enable_copy(&self, id: &str, copy: &str);
    /// 切换主题（由核心持久化设置并广播插件）。
    fn set_theme(&self, id: &str);
    /// 回报界面检查/编译结果。
    fn ui_result(&self, id: &str, ask: u64, result: Result<(), String>);
    /// 通知核心开视图前界面校验失败，回收该代。
    fn ui_failed(&self, id: &str, generation: u64, why: &str);
    /// 是否允许从 `dir` 加载旧式 `.slint` 界面（过渡期用，用户插件始终禁止）。
    fn slint_allowed(&self, dir: &Path) -> bool;
    /// 发起优雅停机，令核心回收全部插件进程。
    fn shutdown(&mut self);

    /// 阻塞等待核心停机完成（`ShutdownDone`），最多等待 `limit`。
    fn shutdown_blocking(&mut self, limit: Duration) -> bool {
        self.shutdown();
        let end = Instant::now() + limit;
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            match self.recv_event_timeout(left) {
                Some(Event::Host(host::Event::ShutdownDone)) => return true,
                Some(_) => {}
                None => break,
            }
        }
        false
    }
}

/// 同进程直连 `finyard-core` 的默认会话实现（零序列化、零 FD 中转）。
pub struct LocalSession {
    pub plugs: Plugins,
    pub host: Host,
    events: Receiver<Event>,
}

impl LocalSession {
    /// 接管已启动的 `Plugins` 与事件通道，并自动挂载共享内存画布读线程钩子。
    pub fn new(plugs: Plugins, events: Receiver<Event>) -> Self {
        let host = plugs.host().clone();
        host.set_canvas_hook(std::sync::Arc::new(|id: &str, g: u64, v, held| crate::canvas::on_frame(id, g, v, held)));
        Self { plugs, host, events }
    }
}

impl CoreSession for LocalSession {
    fn theme(&self) -> &Theme {
        self.plugs.theme()
    }

    fn try_recv_event(&mut self) -> Option<Event> {
        self.events.try_recv().ok()
    }

    fn recv_event_timeout(&mut self, timeout: Duration) -> Option<Event> {
        self.events.recv_timeout(timeout).ok()
    }

    fn pop_msg(&self) -> Option<(String, u64, PluginMsg)> {
        self.plugs.pop_msg()
    }

    fn tick(&self) {
        self.host.tick();
    }

    fn request(&self, req: Request) {
        self.host.request(req);
    }

    fn send(&self, id: &str, generation: u64, msg: &HostMsg) {
        self.host.send(id, generation, msg);
    }

    fn send_fd(&self, id: &str, generation: u64, msg: &HostMsg, fd: BorrowedFd<'_>) -> std::io::Result<()> {
        self.host.send_fd(id, generation, msg, fd)
    }

    fn cb_dropped(&self, id: &str, generation: u64) {
        self.host.cb_dropped(id, generation);
    }

    fn set_canvas_hook(&self, hook: CanvasHook) {
        self.host.set_canvas_hook(hook);
    }

    fn act(&self, action: Action, id: &str) {
        self.plugs.act(action, id);
    }

    fn enable_copy(&self, id: &str, copy: &str) {
        self.plugs.enable_copy(id, copy);
    }

    fn set_theme(&self, id: &str) {
        self.plugs.set_theme(id);
    }

    fn ui_result(&self, id: &str, ask: u64, result: Result<(), String>) {
        self.plugs.ui_result(id, ask, result);
    }

    fn ui_failed(&self, id: &str, generation: u64, why: &str) {
        self.plugs.ui_failed(id, generation, why);
    }

    fn slint_allowed(&self, dir: &Path) -> bool {
        self.plugs.slint_allowed(dir)
    }

    fn shutdown(&mut self) {
        self.plugs.shutdown();
    }
}
