//! 系统查询：窗口服务器里的窗口、显示器枚举、锁屏状态、前台进程与物理内存占用。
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
    fn CFRelease(p: CFTypeRef);
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> CFTypeRef;
    fn CGRectMakeWithDictionaryRepresentation(d: CFTypeRef, r: *mut CGRect) -> bool;
    static kCGWindowOwnerPID: CFTypeRef;
    static kCGWindowBounds: CFTypeRef;
    static kCGWindowAlpha: CFTypeRef;
    static kCGWindowLayer: CFTypeRef;
    static kCGWindowNumber: CFTypeRef;
}

const ON_SCREEN_ONLY: u32 = 1;
const SINT64: isize = 4;
const DOUBLE: isize = 13;

/// 窗口在屏幕上的位置与尺寸（逻辑点）。
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub struct Win {
    pub pid: i32,
    pub id: i64,
    pub layer: i64,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// 枚举屏幕上宽高大于 0 且不透明的窗口。
pub fn windows() -> Result<Vec<Win>, String> {
    // SAFETY: 按 CoreGraphics / CoreFoundation 的约定调用，仅释放持有的 CFArray。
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
            let mut id: i64 = 0;
            let n = CFDictionaryGetValue(d, kCGWindowNumber);
            if !n.is_null() {
                CFNumberGetValue(n, SINT64, &mut id as *mut _ as *mut c_void);
            }
            out.push(Win {
                pid: owner as i32,
                id,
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

/// 返回指定进程的首个正常层级（layer == 0）CoreGraphics 窗口 ID。
pub fn window_id(pid: i32) -> Result<Option<i64>, String> {
    Ok(windows()?.into_iter().find(|w| w.pid == pid && w.layer == 0).map(|w| w.id))
}

/// 查询进程 `ri_phys_footprint`（字节）。
pub fn footprint(pid: i32) -> Option<u64> {
    let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    // SAFETY: 传入与 RUSAGE_INFO_V4 匹配的结构体指针。
    let r = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, &mut info as *mut _ as *mut libc::rusage_info_t) };
    (r == 0).then_some(info.ri_phys_footprint)
}

/// 查询当前前台应用的进程号与显示名称（通过系统自带 `lsappinfo`）。
pub fn frontmost_app() -> Result<(i32, String), String> {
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
    let info = run(&["info", "-only", "pid", "-only", "name", &asn])?;
    let pid = info
        .split("pid = ")
        .nth(1)
        .and_then(|t| t.split_whitespace().next())
        .and_then(|n| n.parse::<i32>().ok())
        .ok_or_else(|| format!("lsappinfo 没给进程号：{info:?}"))?;
    let name = info
        .lines()
        .find_map(|l| {
            let s = l.trim();
            s.strip_prefix("\"LSDisplayName\"=")
                .or_else(|| s.strip_prefix("\"CFBundleName\"="))
                .map(|v| v.trim().trim_matches('"').to_string())
        })
        .unwrap_or_else(|| format!("pid:{pid}"));
    Ok((pid, name))
}

/// 读取虚拟屏目标设置：优先 `FINYARD_TEST_DISPLAY`，默认 `virtual`。
pub fn test_display() -> String {
    std::env::var("FINYARD_TEST_DISPLAY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "virtual".into())
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const std::ffi::c_char) -> *mut c_void;
    fn sel_registerName(name: *const std::ffi::c_char) -> *mut c_void;
    fn objc_msgSend();
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

/// 通过 NSScreen 枚举当前全部显示器本地化名称。
pub fn screen_names() -> Result<Vec<String>, String> {
    type Id = *mut c_void;
    // SAFETY: 仅调用 NSScreen / NSArray / NSString 的标准只读方法。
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
