//! 系统查询：窗口服务器里的窗口（F1「窗口出现」）、锁屏状态、内存。
use std::ffi::c_void;

type CFTypeRef = *const c_void;

#[repr(C)]
#[derive(Default)]
struct CGRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFArrayGetCount(a: CFTypeRef) -> isize;
    fn CFArrayGetValueAtIndex(a: CFTypeRef, i: isize) -> CFTypeRef;
    fn CFDictionaryGetValue(d: CFTypeRef, k: CFTypeRef) -> CFTypeRef;
    fn CFNumberGetValue(n: CFTypeRef, kind: isize, out: *mut c_void) -> bool;
    fn CFBooleanGetValue(b: CFTypeRef) -> bool;
    fn CFStringCreateWithCString(alloc: CFTypeRef, s: *const std::ffi::c_char, enc: u32) -> CFTypeRef;
    fn CFRelease(p: CFTypeRef);
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> CFTypeRef;
    fn CGRectMakeWithDictionaryRepresentation(d: CFTypeRef, r: *mut CGRect) -> bool;
    fn CGSessionCopyCurrentDictionary() -> CFTypeRef;
    static kCGWindowOwnerPID: CFTypeRef;
    static kCGWindowBounds: CFTypeRef;
    static kCGWindowAlpha: CFTypeRef;
    static kCGWindowLayer: CFTypeRef;
}

const ON_SCREEN_ONLY: u32 = 1;
const SINT64: isize = 4;
const DOUBLE: isize = 13;

/// 窗口在屏幕上的位置（点）。
#[derive(Clone, Copy, Debug)]
pub struct Win {
    pub pid: i32,
    /// 窗口层。普通窗口是 0
    pub layer: i64,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// 在屏幕上、宽高不为 0、不透明度大于 0 的窗口，从最前到最后。
/// 查询本身失败返回错误（不当成「没有」）。
pub fn windows() -> Result<Vec<Win>, String> {
    // SAFETY: 按 CoreGraphics / CoreFoundation 的接口用；拿到的数组用完释放，其中的值不单独释放（不归我们）。
    unsafe {
        let list = CGWindowListCopyWindowInfo(ON_SCREEN_ONLY, 0);
        if list.is_null() {
            return Err("CGWindowListCopyWindowInfo 返回空".into());
        }
        let mut out = vec![];
        for i in 0..CFArrayGetCount(list) {
            let d = CFArrayGetValueAtIndex(list, i);
            let o = CFDictionaryGetValue(d, kCGWindowOwnerPID);
            let mut owner: i64 = 0;
            if o.is_null() || !CFNumberGetValue(o, SINT64, &mut owner as *mut _ as *mut c_void) {
                continue;
            }
            let mut r = CGRect::default();
            let b = CFDictionaryGetValue(d, kCGWindowBounds);
            if b.is_null() || !CGRectMakeWithDictionaryRepresentation(b, &mut r) || r.w <= 0.0 || r.h <= 0.0 {
                continue;
            }
            let mut alpha: f64 = 0.0;
            let a = CFDictionaryGetValue(d, kCGWindowAlpha);
            if a.is_null() || !CFNumberGetValue(a, DOUBLE, &mut alpha as *mut _ as *mut c_void) || alpha <= 0.0 {
                continue;
            }
            let mut layer: i64 = 0;
            let l = CFDictionaryGetValue(d, kCGWindowLayer);
            if !l.is_null() {
                CFNumberGetValue(l, SINT64, &mut layer as *mut _ as *mut c_void);
            }
            out.push(Win {
                pid: owner as i32,
                layer,
                x: r.x,
                y: r.y,
                w: r.w,
                h: r.h,
            });
        }
        CFRelease(list);
        Ok(out)
    }
}

/// 窗口服务器里是否有这个进程的窗口（F1「窗口出现」）。
pub fn has_window(pid: i32) -> Result<bool, String> {
    Ok(windows()?.iter().any(|w| w.pid == pid))
}

/// 屏幕是否锁着。查不到当成锁着（测量作废总比把锁屏时的数当真好）。
pub fn screen_locked() -> bool {
    // SAFETY: 同上；字典和键字符串用完释放。
    unsafe {
        let d = CGSessionCopyCurrentDictionary();
        if d.is_null() {
            return true;
        }
        let key = CFStringCreateWithCString(std::ptr::null(), c"CGSSessionScreenIsLocked".as_ptr(), 0x0800_0100);
        let v = CFDictionaryGetValue(d, key);
        let locked = !v.is_null() && CFBooleanGetValue(v);
        CFRelease(key);
        CFRelease(d);
        locked
    }
}

/// `ri_phys_footprint`，字节。
pub fn footprint(pid: i32) -> Option<u64> {
    let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    // SAFETY: 按 RUSAGE_INFO_V4 的大小给缓冲。
    let r = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, &mut info as *mut _ as *mut libc::rusage_info_t) };
    (r == 0).then_some(info.ri_phys_footprint)
}

/// 系统的「当前程序」的进程号。问 `lsappinfo`（系统自带）：在没有事件循环的命令行程序里，
/// `NSWorkspace.frontmostApplication` 不会更新，读到的是旧值。查不到算错误。
pub fn frontmost_pid() -> Result<i32, String> {
    let run = |args: &[&str]| -> Result<String, String> {
        let o = std::process::Command::new("/usr/bin/lsappinfo")
            .args(args)
            .output()
            .map_err(|e| format!("lsappinfo：{e}"))?;
        Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let asn = run(&["front"])?.trim().to_string();
    if !asn.starts_with("ASN:") {
        return Err(format!("lsappinfo front 回的不是 ASN：{asn:?}"));
    }
    let info = run(&["info", "-only", "pid", &asn])?;
    info.split("pid = ")
        .nth(1)
        .and_then(|t| t.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .ok_or(format!("lsappinfo 没给进程号：{info:?}"))
}

/// 测试窗口打开的目标屏幕：匹配名称包含 `FINYARD_ACCEPT_SCREEN` 的显示器，默认使用 `Built-in`（Mac 内建屏）。
/// 未打包的命令行二进制看到的 NSScreen 名称为英文（如「Built-in Retina Display」），
/// 与带本地化界面的系统工具不一致，因此直接通过 NSScreen 查询以与主程序保持一致。
pub fn screen_name() -> String {
    std::env::var("FINYARD_ACCEPT_SCREEN")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Built-in".into())
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const std::ffi::c_char) -> *mut c_void;
    fn sel_registerName(name: *const std::ffi::c_char) -> *mut c_void;
    fn objc_msgSend();
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

/// 全部屏幕的名字（NSScreen 的 `localizedName`，和主程序找屏幕用的同一个名字；
/// `system_profiler` 里的名字对不上，内建屏在那里叫 Color LCD）。查询失败返回错误。
pub fn screen_names() -> Result<Vec<String>, String> {
    type Id = *mut c_void;
    // SAFETY: 只调 NSScreen、NSArray、NSString 的公开方法；arm64 上 objc_msgSend 先转成真正的函数类型再调。
    unsafe {
        let send0: unsafe extern "C" fn(Id, Id) -> Id = std::mem::transmute(objc_msgSend as *const ());
        let count: unsafe extern "C" fn(Id, Id) -> usize = std::mem::transmute(objc_msgSend as *const ());
        let at: unsafe extern "C" fn(Id, Id, usize) -> Id = std::mem::transmute(objc_msgSend as *const ());
        let utf8: unsafe extern "C" fn(Id, Id) -> *const std::ffi::c_char = std::mem::transmute(objc_msgSend as *const ());
        let sel = |s: &std::ffi::CStr| sel_registerName(s.as_ptr());
        let screens = send0(objc_getClass(c"NSScreen".as_ptr()), sel(c"screens"));
        if screens.is_null() {
            return Err("NSScreen.screens 返回空".into());
        }
        let mut out = vec![];
        for i in 0..count(screens, sel(c"count")) {
            let name = send0(at(screens, sel(c"objectAtIndex:"), i), sel(c"localizedName"));
            let p = if name.is_null() { std::ptr::null() } else { utf8(name, sel(c"UTF8String")) };
            if !p.is_null() {
                out.push(std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned());
            }
        }
        Ok(out)
    }
}
