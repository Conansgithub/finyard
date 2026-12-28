//! macOS 平台辅助：按显示器名称检索 `CGDirectDisplayID` 与测试模式关闭 App Nap。
//! 仅使用 Objective-C 运行时公开 API，零外部绑定依赖。

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{CStr, CString, c_char, c_void};

    type Id = *mut c_void;
    type Sel = *mut c_void;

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
        // SAFETY: `c` 是合法的 NUL 结尾 C 字符串。
        unsafe { sel_registerName(c.as_ptr()) }
    }

    fn class(name: &str) -> Id {
        let c = CString::new(name).unwrap_or_default();
        // SAFETY: 同上。
        unsafe { objc_getClass(c.as_ptr()) }
    }

    unsafe fn send0(obj: Id, s: &str) -> Id {
        let f: unsafe extern "C" fn(Id, Sel) -> Id = unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, sel(s)) }
    }

    unsafe fn ns_string(text: &str) -> Id {
        let c = CString::new(text).unwrap_or_default();
        let mk: unsafe extern "C" fn(Id, Sel, *const c_char) -> Id = unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { mk(class("NSString"), sel("stringWithUTF8String:"), c.as_ptr()) }
    }

    /// 枚举当前全部 `NSScreen`，返回 `(CGDirectDisplayID, localizedName)` 列表。
    pub fn list_displays() -> Vec<(u32, String)> {
        let mut out = Vec::new();
        // SAFETY: 仅调用 AppKit `NSScreen`、`NSArray`、`NSDictionary`、`NSNumber`、`NSString` 公开方法。
        unsafe {
            let screens = send0(class("NSScreen"), "screens");
            if screens.is_null() {
                return out;
            }
            let count: unsafe extern "C" fn(Id, Sel) -> usize = std::mem::transmute(objc_msgSend as *const ());
            let at: unsafe extern "C" fn(Id, Sel, usize) -> Id = std::mem::transmute(objc_msgSend as *const ());
            let utf8: unsafe extern "C" fn(Id, Sel) -> *const c_char = std::mem::transmute(objc_msgSend as *const ());
            let obj_for_key: unsafe extern "C" fn(Id, Sel, Id) -> Id = std::mem::transmute(objc_msgSend as *const ());
            let u32_val: unsafe extern "C" fn(Id, Sel) -> u32 = std::mem::transmute(objc_msgSend as *const ());

            let key = ns_string("NSScreenNumber");
            let n = count(screens, sel("count"));
            for i in 0..n {
                let screen = at(screens, sel("objectAtIndex:"), i);
                if screen.is_null() {
                    continue;
                }
                let label = send0(screen, "localizedName");
                let name = if label.is_null() {
                    String::new()
                } else {
                    let ptr = utf8(label, sel("UTF8String"));
                    if ptr.is_null() {
                        String::new()
                    } else {
                        CStr::from_ptr(ptr).to_string_lossy().into_owned()
                    }
                };
                let desc = send0(screen, "deviceDescription");
                if desc.is_null() {
                    continue;
                }
                let num = obj_for_key(desc, sel("objectForKey:"), key);
                if num.is_null() {
                    continue;
                }
                let display_id = u32_val(num, sel("unsignedIntValue"));
                out.push((display_id, name));
            }
        }
        out
    }

    /// 按名称子串查找匹配的显示器 `CGDirectDisplayID`（大小写不敏感）。
    pub fn find_display_id_by_name(substr: &str) -> Option<(u32, String)> {
        let needle = substr.to_lowercase();
        list_displays().into_iter().find(|(_, name)| name.to_lowercase().contains(&needle))
    }

    /// 虚拟屏/后台测试模式下禁用 macOS App Nap，避免后台窗口被系统限频。
    pub fn disable_app_nap() {
        // NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical
        const OPTIONS: u64 = 0x00EF_FFFF | 0xFF_0000_0000;
        // SAFETY: 调用 `NSProcessInfo::beginActivityWithOptions:reason:` 并保留令牌至进程退出。
        unsafe {
            let info = send0(class("NSProcessInfo"), "processInfo");
            if info.is_null() {
                return;
            }
            let reason = ns_string("finyard test activity");
            let begin: unsafe extern "C" fn(Id, Sel, u64, Id) -> Id = std::mem::transmute(objc_msgSend as *const ());
            let token = begin(info, sel("beginActivityWithOptions:reason:"), OPTIONS, reason);
            if !token.is_null() {
                send0(token, "retain");
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    pub fn list_displays() -> Vec<(u32, String)> {
        Vec::new()
    }

    pub fn find_display_id_by_name(_substr: &str) -> Option<(u32, String)> {
        None
    }

    pub fn disable_app_nap() {}
}

pub use imp::{disable_app_nap, find_display_id_by_name, list_displays};
