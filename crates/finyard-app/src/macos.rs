//! 测试条件要的两件 macOS 小事：找名字含某个字的屏幕、关掉 App Nap。
//! 直接调 Objective-C 运行时，不为这两处引入绑定库。
use std::ffi::{CStr, CString, c_char, c_void};

type Id = *mut c_void;
type Sel = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct NSRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

fn sel(name: &str) -> Sel {
    let c = CString::new(name).unwrap_or_default();
    // SAFETY: c 是以 0 结尾的字符串。
    unsafe { sel_registerName(c.as_ptr()) }
}

fn class(name: &str) -> Id {
    let c = CString::new(name).unwrap_or_default();
    // SAFETY: 同上。
    unsafe { objc_getClass(c.as_ptr()) }
}

// arm64 上 objc_msgSend 要先转成真正的函数类型再调（结构体返回值也走寄存器）。
unsafe fn send0(obj: Id, s: &str) -> Id {
    let f: unsafe extern "C" fn(Id, Sel) -> Id = unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, sel(s)) }
}

/// 名字里含 `name` 的屏幕的左上角，换成窗口坐标（原点在主屏左上、y 向下）。没有就是 `None`。
/// 必须在主线程上调（winit 的窗口事件里）。
pub fn screen_top_left(name: &str) -> Option<(f64, f64)> {
    // SAFETY: 只调 NSScreen / NSArray / NSString 的公开方法，参数和返回类型按头文件。
    unsafe {
        let screens = send0(class("NSScreen"), "screens");
        if screens.is_null() {
            return None;
        }
        let count: unsafe extern "C" fn(Id, Sel) -> usize = std::mem::transmute(objc_msgSend as *const ());
        let at: unsafe extern "C" fn(Id, Sel, usize) -> Id = std::mem::transmute(objc_msgSend as *const ());
        let frame: unsafe extern "C" fn(Id, Sel) -> NSRect = std::mem::transmute(objc_msgSend as *const ());
        let utf8: unsafe extern "C" fn(Id, Sel) -> *const c_char = std::mem::transmute(objc_msgSend as *const ());
        let n = count(screens, sel("count"));
        if n == 0 {
            return None;
        }
        let main_h = frame(at(screens, sel("objectAtIndex:"), 0), sel("frame")).h;
        for i in 0..n {
            let s = at(screens, sel("objectAtIndex:"), i);
            let label = send0(s, "localizedName");
            if label.is_null() {
                continue;
            }
            let p = utf8(label, sel("UTF8String"));
            if !p.is_null() && CStr::from_ptr(p).to_string_lossy().contains(name) {
                let f = frame(s, sel("frame"));
                return Some((f.x, main_h - f.y - f.h));
            }
        }
        None
    }
}

/// 窗口不在前台时 macOS 会在约 30 秒后把程序降速（原型 4 报告第 3 节），测出来的数就不是前台的情况。
/// 测试模式下声明一项「用户发起、延迟敏感」的活动，进程活着就一直拿着。
pub fn disable_app_nap() {
    // NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical
    const OPTIONS: u64 = 0x00EF_FFFF | 0xFF_0000_0000;
    // SAFETY: NSProcessInfo / NSString 的公开方法；返回的令牌 retain 一次，故意不放。
    unsafe {
        let info = send0(class("NSProcessInfo"), "processInfo");
        let mk: unsafe extern "C" fn(Id, Sel, *const c_char) -> Id = std::mem::transmute(objc_msgSend as *const ());
        let reason = mk(class("NSString"), sel("stringWithUTF8String:"), c"finyard 测试".as_ptr());
        let begin: unsafe extern "C" fn(Id, Sel, u64, Id) -> Id = std::mem::transmute(objc_msgSend as *const ());
        let token = begin(info, sel("beginActivityWithOptions:reason:"), OPTIONS, reason);
        if !token.is_null() {
            send0(token, "retain");
        }
    }
}

/// 把窗口排到同一层所有窗口的最前面，不把程序变成当前程序（`orderFrontRegardless`）。
/// 只给测试入口用：测试窗口不抢焦点，又不能被别人的窗口整个挡住（挡住了系统就不让画）。
/// 必须在主线程上调。
pub fn order_front_regardless(window: &slint::winit_030::winit::window::Window) {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(h) = window.window_handle() else { return };
    let RawWindowHandle::AppKit(h) = h.as_raw() else { return };
    // SAFETY: ns_view 是 winit 给的、还活着的 NSView；只调 NSView.window 和 NSWindow 的公开方法。
    unsafe {
        let w = send0(h.ns_view.as_ptr(), "window");
        if !w.is_null() {
            send0(w, "orderFrontRegardless");
        }
    }
}
