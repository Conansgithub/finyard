//! 像素画布（GUI 无关层）：共享内存段、内存记账、读线程钩子、原子读拷贝线程、画布队列与几何/凭条状态机。
//!
//! 一帧的路：
//! 1. 插件读线程经 [`on_frame`] 认帧、核对与限速，投入拷贝队列；
//! 2. 拷贝线程按 4 字节一个像素原子读出为 [`PixelStrip`]（RGBA8 紧密字节），放入完成队列并调用已注册的唤醒派发器（[`set_wake_hook`]）；
//! 3. GPUI 界面层在界面线程调用 [`take_done`] 结算：
//!    通过 [`PixelStrip::into_bgra`] 上传为 `RenderImage` 并在换帧时显式释放旧纹理。
//!
//! 核心不碰像素：读线程只经这里的钩子。

use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use finyard_core::host::Held;
use finyard_core::proto::HostMsg;
use serde_json::{Map, Value as J};

pub const MAX_DIM: u32 = 16384;
pub const MAX_ROW_H: u32 = 1024;
pub const MAX_ROWS: u32 = 2000;
/// 一段最大 64 MiB。
pub const MAX_SEG: u64 = 64 << 20;
/// 一个插件的账、全部插件的账。
pub const PLUGIN_BUDGET: u64 = 256 << 20;
pub const TOTAL_BUDGET: u64 = 512 << 20;
/// 一个插件每秒最多拷这么多字节。
pub const COPY_PER_SEC: u64 = 2 << 30;
/// 一块画布每秒最多几次 `canvas_size`。
pub const SIZE_PER_SEC: usize = 10;
/// `set` 最多几项。
pub const MAX_SET: usize = 8;
/// 复制凭条有效期（W1「复制」）。
pub const TOKEN_FOR: Duration = Duration::from_secs(2);
/// 画布大小报得勤时合并（和 `view_resize` 一样 100 毫秒）。
pub const GEOM_MERGE: Duration = Duration::from_millis(100);
/// 粘贴：发出去的整行最多这么多字节（C 节）。
pub const PASTE_LINE: usize = 256 * 1024;
/// 通知条文案：画布太大。
pub const TOO_BIG: &str = "画布太大，画不出来";

const MAX_ID: u64 = 1 << 53;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------- GUI 无关像素条带 ----------------

/// 从共享内存原子读出的一条 RGBA8 像素缓冲，不绑定任何 GUI 框架类型。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PixelStrip {
    pub width: u32,
    pub height: u32,
    /// 按行紧密排列的 RGBA8 字节，长度等于 `width * height * 4`。
    pub rgba: Vec<u8>,
}

impl PixelStrip {
    pub fn byte_len(&self) -> u64 {
        self.width as u64 * self.height as u64 * 4
    }

    /// 转换为 BGRA8（GPUI / Metal `RenderImage` 直接消费的像素格式）。
    pub fn to_bgra(&self) -> Vec<u8> {
        let mut out = self.rgba.clone();
        rgba_to_bgra_in_place(&mut out);
        out
    }

    /// 消费自身并就地转为 BGRA8，避免额外分配。
    pub fn into_bgra(mut self) -> Vec<u8> {
        rgba_to_bgra_in_place(&mut self.rgba);
        self.rgba
    }
}

/// 就地交换 RGBA ↔ BGRA 的 R、B 通道。
pub fn rgba_to_bgra_in_place(bytes: &mut [u8]) {
    for px in bytes.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
}

// ---------------- 账 ----------------

/// 一块画布的账：主程序这边实际拿着的三样（W2「内存的账」）。
pub struct Meter {
    pub plugin: String,
    map: AtomicU64,
    copy: AtomicU64,
    img: AtomicU64,
}

static METERS: Mutex<Vec<Weak<Meter>>> = Mutex::new(Vec::new());

impl Meter {
    pub fn new(plugin: &str) -> Arc<Meter> {
        let m = Arc::new(Meter {
            plugin: plugin.to_string(),
            map: AtomicU64::new(0),
            copy: AtomicU64::new(0),
            img: AtomicU64::new(0),
        });
        let mut all = lock(&METERS);
        all.retain(|w| w.strong_count() > 0);
        all.push(Arc::downgrade(&m));
        m
    }

    pub fn total(&self) -> u64 {
        self.map.load(Ordering::SeqCst) + self.copy.load(Ordering::SeqCst) + self.img.load(Ordering::SeqCst)
    }

    pub fn add_img(&self, n: u64) {
        self.img.fetch_add(n, Ordering::SeqCst);
        note_peak();
    }

    pub fn sub_img(&self, n: u64) {
        self.img.fetch_sub(n, Ordering::SeqCst);
    }

    /// （映射，在拷，贴图）
    pub fn parts(&self) -> (u64, u64, u64) {
        (
            self.map.load(Ordering::SeqCst),
            self.copy.load(Ordering::SeqCst),
            self.img.load(Ordering::SeqCst),
        )
    }
}

/// 全部插件的账到过的最大值（测试看峰值；`reset_peak` 清零）。
pub static PEAK: AtomicU64 = AtomicU64::new(0);

fn note_peak() {
    if cfg!(any(test, feature = "test-hooks")) {
        PEAK.fetch_max(accounted(None, None), Ordering::SeqCst);
    }
}

#[cfg(any(test, feature = "test-hooks"))]
pub fn reset_peak() {
    PEAK.store(accounted(None, None), Ordering::SeqCst);
}

/// 账上的合计。`plugin` 给了只算这个插件的；`except` 那块画布不算。
pub fn accounted(plugin: Option<&str>, except: Option<&Arc<Meter>>) -> u64 {
    lock(&METERS)
        .iter()
        .filter_map(Weak::upgrade)
        .filter(|m| plugin.is_none_or(|p| m.plugin == p))
        .filter(|m| except.is_none_or(|e| !Arc::ptr_eq(m, e)))
        .map(|m| m.total())
        .sum()
}

/// 要一段 `new` 大小的新段时这块画布最坏的峰值（W2）。旧段 `old`（第一次是 0）。
/// 两个阶段不同时：建段到新段第一帧之前（新映射、旧映射、在拷、旧图），新段第一帧换上以后（新映射、在拷、新图、旧图退账前）。
/// 第一帧换上时旧映射已经解除，所以不是五样相加（「只有一块 64 MiB 的画布换同样大小的段，峰值是 4 份」）。
pub fn peak(old: u64, new: u64) -> u64 {
    (new + old + old.max(new) + old).max(new * 3 + old)
}

/// 校验 `canvas_size` 几何参数是否合法；不合法返回可读原因。
pub fn validate_size(w: u32, h: u32, row_h: u32) -> Result<u32, String> {
    if !(1..=MAX_DIM).contains(&w) {
        return Err(format!("w 要在 1 到 {MAX_DIM} 之间"));
    }
    if !(1..=MAX_DIM).contains(&h) {
        return Err(format!("h 要在 1 到 {MAX_DIM} 之间"));
    }
    if !(1..=MAX_ROW_H).contains(&row_h) {
        return Err(format!("row_h 要在 1 到 {MAX_ROW_H} 之间"));
    }
    let rows = h.div_ceil(row_h);
    if rows > MAX_ROWS {
        return Err(format!("条数 ⌈h / row_h⌉ 超过 {MAX_ROWS}"));
    }
    if seg_len(w, row_h, rows).is_none_or(|l| l > MAX_SEG) {
        return Err("段 w × 4 × row_h × 条数 超过 64 MiB".into());
    }
    Ok(rows)
}

/// 构造 `canvas_buf` 错误回复消息。
pub fn buf_err_msg(view: u64, name: &str, req: u64, err: &str, text: &str) -> HostMsg {
    HostMsg::CanvasBuf {
        view,
        name: name.to_string(),
        req,
        buf: None,
        w: None,
        h: None,
        row_h: None,
        rows: None,
        err: Some(err.into()),
        text: Some(text.into()),
    }
}

/// 构造 `canvas_geom` 消息。
pub fn geom_msg(view: u64, name: &str, g: (u32, u32, f64)) -> HostMsg {
    HostMsg::CanvasGeom {
        view,
        name: name.to_string(),
        w: g.0,
        h: g.1,
        scale: g.2,
    }
}

// ---------------- 界面线程侧画布通用状态 ----------------

/// 一块画布在窗口里占的地方，单位是物理像素。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Place {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// 画布几何更新上报后的决策。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GeomAction {
    /// 无需发送也无需定时器。
    Ignore,
    /// 首次报大小：立刻发送给插件。
    SendNow((u32, u32, f64)),
    /// 后续变化：暂存并要求开启合并定时器（[`GEOM_MERGE`]）。
    ScheduleMerge,
}

/// 一块画布在壳层状态机中的 GUI 无关状态（账、段、限速、几何合并）。
pub struct BoardState {
    pub meter: Arc<Meter>,
    /// 声明式的树里当前是否包含这块画布
    pub shown_in_tree: bool,
    /// 在窗口里的哪儿（声明式的画布才报）。不在树里就没有
    pub place: Option<Place>,
    /// 贴着的是哪一段的图，每条的字节数（换下来时退账用）
    pub shown: Option<u64>,
    pub shown_bytes: Vec<u64>,
    /// 当前段有一帧回了 ok:true
    pub ok_current: bool,
    /// 最近一次 `canvas_size` 回了 bad
    pub bad: bool,
    /// 最近一秒的 `canvas_size`
    sizes: VecDeque<Instant>,
    /// 发出去的最后一个大小；等着合并的
    geom_sent: Option<(u32, u32, f64)>,
    geom_pending: Option<(u32, u32, f64)>,
}

impl BoardState {
    pub fn new(meter: Arc<Meter>) -> Self {
        Self {
            meter,
            shown_in_tree: true,
            place: None,
            shown: None,
            shown_bytes: Vec::new(),
            ok_current: false,
            bad: false,
            sizes: VecDeque::new(),
            geom_sent: None,
            geom_pending: None,
        }
    }

    /// 到位（F1）要的：当前段有过 `ok:true`，或者最近一次要段回了 `bad`；不在树里的不等它。
    pub fn settled_once(&self) -> bool {
        self.ok_current || self.bad || !self.shown_in_tree
    }

    pub fn geom_known(&self) -> bool {
        self.geom_sent.is_some()
    }

    /// 发给插件的最后一个大小：物理像素宽、高，缩放倍数。
    pub fn geom(&self) -> Option<(u32, u32, f64)> {
        self.geom_sent
    }

    /// 视图关了或画布撤了：贴着的图在第 `frame` 帧画完以后退账。
    pub fn retire_all(&self, frame: u64) {
        retire(frame, self.shown_bytes.iter().sum(), &self.meter);
    }

    /// 记录一次 `canvas_size` 请求并检查每秒 `SIZE_PER_SEC` 限速；通过则记入当前时间戳。
    pub fn allow_size_request(&mut self, now: Instant) -> bool {
        while self.sizes.front().is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(1)) {
            self.sizes.pop_front();
        }
        if self.sizes.len() >= SIZE_PER_SEC {
            return false;
        }
        self.sizes.push_back(now);
        true
    }

    /// 收到新的画布几何尺寸（宽、高均需 > 0）：决定立刻发送还是合入 100 ms 窗口。
    pub fn note_geom(&mut self, w: i32, h: i32, scale: f32) -> GeomAction {
        if w <= 0 || h <= 0 {
            return GeomAction::Ignore;
        }
        let g = (w as u32, h as u32, scale as f64);
        if self.geom_sent == Some(g) {
            self.geom_pending = None;
            return GeomAction::Ignore;
        }
        if self.geom_sent.is_none() {
            self.geom_sent = Some(g);
            return GeomAction::SendNow(g);
        }
        self.geom_pending = Some(g);
        GeomAction::ScheduleMerge
    }

    /// 合并定时器到期后取出待发几何尺寸。
    pub fn take_pending_geom(&mut self) -> Option<(u32, u32, f64)> {
        let g = self.geom_pending.take()?;
        if self.geom_sent == Some(g) {
            return None;
        }
        self.geom_sent = Some(g);
        Some(g)
    }
}

/// 复制凭条校验：号对得上、未过 2 秒有效期且当前分区有焦点。
pub fn copy_token_valid(issued: Option<(u64, Instant)>, token: u64, focused: bool, now: Instant) -> bool {
    focused && issued.is_some_and(|(t, at)| t == token && now.saturating_duration_since(at) < TOKEN_FOR)
}

// ---------------- 段 ----------------

/// 主程序这边的一段：带长度的映射。最后一个放手的 `munmap`、退账（W2「段的所有权」）。
pub struct Seg {
    pub buf: u64,
    pub w: u32,
    pub h: u32,
    pub row_h: u32,
    pub rows: u32,
    ptr: *mut u8,
    len: usize,
    meter: Arc<Meter>,
}

// SAFETY: 映射在 `Seg` 活着时一直有效；主程序这边只经 `AtomicU32::from_ptr` 原子读（见 `copy_row`），不建引用、不写。
unsafe impl Send for Seg {}
unsafe impl Sync for Seg {}

impl Drop for Seg {
    fn drop(&mut self) {
        // SAFETY: ptr、len 是 mmap 给的，只在这里解除一次。
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
        self.meter.map.fetch_sub(self.len as u64, Ordering::SeqCst);
    }
}

/// 段的字节数：`w × 4 × row_h × rows`，受检的乘法。
pub fn seg_len(w: u32, row_h: u32, rows: u32) -> Option<u64> {
    (w as u64).checked_mul(4)?.checked_mul(row_h as u64)?.checked_mul(rows as u64)
}

static NEXT_BUF: AtomicU64 = AtomicU64::new(1);

fn rand64() -> u64 {
    use std::hash::BuildHasher;
    static N: AtomicU64 = AtomicU64::new(0);
    std::collections::hash_map::RandomState::new().hash_one((std::time::SystemTime::now(), N.fetch_add(1, Ordering::Relaxed)))
}

impl Seg {
    /// 建一段：`shm_open` 一个随机名字、马上 `shm_unlink`、`ftruncate`、`mmap`（可读可写，主程序只读）。
    /// 任何一步失败：关掉、解除已经做了的，返回错误。成功时账上记了映射。
    pub fn create(w: u32, h: u32, row_h: u32, meter: &Arc<Meter>) -> std::io::Result<(Arc<Seg>, OwnedFd)> {
        let rows = h.div_ceil(row_h);
        let len = seg_len(w, row_h, rows).ok_or_else(|| std::io::Error::other("段太大"))? as usize;
        let fd = shm_create(len)?;
        // SAFETY: fd 是刚建的共享内存，大小已经是 len。
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        meter.map.fetch_add(len as u64, Ordering::SeqCst);
        note_peak();
        let seg = Seg {
            buf: NEXT_BUF.fetch_add(1, Ordering::Relaxed),
            w,
            h,
            row_h,
            rows,
            ptr: p.cast(),
            len,
            meter: meter.clone(),
        };
        Ok((Arc::new(seg), fd))
    }

    pub fn len(&self) -> u64 {
        self.len as u64
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 第 `r` 条的高：最后一条是剩下的高。
    pub fn row_height(&self, r: u32) -> u32 {
        self.row_h.min(self.h - r * self.row_h)
    }

    /// 拷第 `r` 条：位置和长度只用主程序认可的几何算，最后一条按剩下的高裁（W2「拷的办法」）。
    pub fn copy_row(&self, r: u32) -> PixelStrip {
        let rh = self.row_height(r);
        let n = (self.w as usize) * (rh as usize);
        let start = (r as usize) * (self.w as usize) * 4 * (self.row_h as usize);
        debug_assert!(start + n * 4 <= self.len);
        let mut rgba = vec![0u8; n * 4];
        for i in 0..n {
            // SAFETY:
            // 映射可读可写、按页对齐，start 和 4·i 都是 4 的倍数，所以按 4 字节对齐；落在 len 以内；
            // 主程序对这块内存只有这一种 4 字节的原子读。
            let v = unsafe { AtomicU32::from_ptr(self.ptr.add(start + i * 4).cast::<u32>()) }.load(Ordering::Relaxed);
            rgba[i * 4..i * 4 + 4].copy_from_slice(&v.to_ne_bytes());
        }
        PixelStrip {
            width: self.w,
            height: rh,
            rgba,
        }
    }
}

fn shm_create(len: usize) -> std::io::Result<OwnedFd> {
    if FAIL_SHM.load(Ordering::SeqCst) {
        return Err(std::io::Error::other("测试钩子：建段失败"));
    }
    for _ in 0..8 {
        let name = std::ffi::CString::new(format!("/fy-{}-{:x}", std::process::id(), rand64())).expect("没有 0 字节");
        // SAFETY: name 以 0 结尾；macOS 的 shm_open 第三个参数按 unsigned int 传。
        let fd = unsafe { libc::shm_open(name.as_ptr(), libc::O_CREAT | libc::O_EXCL | libc::O_RDWR, 0o600 as libc::c_uint) };
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EEXIST) {
                continue;
            }
            return Err(e);
        }
        // 马上解除名字：之后只有拿着描述符的才碰得到（被强杀在这两步之间会留下名字，写进已知限制）
        // SAFETY: 同上。
        unsafe { libc::shm_unlink(name.as_ptr()) };
        // SAFETY: fd 是刚拿到的。
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: fd 有效。
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        // SAFETY: fd 有效。
        if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        return Ok(fd);
    }
    Err(std::io::Error::other("共享内存的名字撞了 8 次"))
}

// ---------------- 登记：读线程和界面线程共用 ----------------

#[derive(Default)]
struct Board {
    /// 认得的段：当前段，加上登记了、还没递成功的新段
    known: Vec<Arc<Seg>>,
    current: Option<u64>,
    last_seq: Option<u64>,
    /// 有一帧还没结算
    busy: bool,
}

struct ViewReg {
    plugin: String,
    generation: u64,
    boards: HashMap<String, Board>,
}

#[derive(Default)]
struct Reg {
    views: HashMap<u64, ViewReg>,
    /// 每个插件这一秒拷了多少字节：（这一秒从哪开始，字节数）
    rate: HashMap<String, (Instant, u64)>,
}

static REG: LazyLock<Mutex<Reg>> = LazyLock::new(Mutex::default);

/// 开了一个视图（不管有没有画布都登记：乱发的帧分得出 `closed` 和 `bad`）。返回每块画布的账。
pub fn open_view(plugin: &str, generation: u64, view: u64, names: &[String]) -> HashMap<String, Arc<Meter>> {
    let mut meters = HashMap::new();
    let boards = names
        .iter()
        .map(|n| {
            let m = Meter::new(plugin);
            meters.insert(n.clone(), m.clone());
            (n.clone(), Board::default())
        })
        .collect();
    lock(&REG).views.insert(
        view,
        ViewReg {
            plugin: plugin.to_string(),
            generation,
            boards,
        },
    );
    meters
}

/// 视图关了、这一代结束了：全部段放手（还在拷的那一份由拷贝线程拷完再放）。
pub fn close_view(view: u64) {
    let gone = lock(&REG).views.remove(&view);
    drop(gone);
}

/// 开着的视图添一块画布：声明式界面的画布写在树里，开视图时还不知道有哪几块。
pub fn add_board(view: u64, name: &str) -> Option<Arc<Meter>> {
    let mut reg = lock(&REG);
    let v = reg.views.get_mut(&view)?;
    v.boards.insert(name.to_string(), Board::default());
    Some(Meter::new(&v.plugin))
}

/// 撤掉一块画布：段放手，之后发给它的帧按「不是画布」回。
pub fn drop_board(view: u64, name: &str) {
    let gone = lock(&REG).views.get_mut(&view).and_then(|v| v.boards.remove(name));
    // 锁外放手：解除映射要几十微秒
    drop(gone);
}

/// 新段先登记成认得的（W2「先登记、再递」）。
pub fn add_seg(view: u64, name: &str, seg: Arc<Seg>) {
    if let Some(b) = lock(&REG).views.get_mut(&view).and_then(|v| v.boards.get_mut(name)) {
        b.known.push(seg);
    }
}

/// 递成功：新段成为当前段，旧段从此不认。
pub fn make_current(view: u64, name: &str, buf: u64) {
    let old: Vec<Arc<Seg>>;
    {
        let mut reg = lock(&REG);
        let Some(b) = reg.views.get_mut(&view).and_then(|v| v.boards.get_mut(name)) else {
            return;
        };
        b.current = Some(buf);
        old = b.known.iter().filter(|s| s.buf != buf).cloned().collect();
        b.known.retain(|s| s.buf == buf);
    }
    // 锁外放手：解除映射要几十微秒
    drop(old);
}

/// 递失败：撤掉新段的登记。
pub fn drop_seg(view: u64, name: &str, buf: u64) {
    let gone: Vec<Arc<Seg>>;
    {
        let mut reg = lock(&REG);
        let Some(b) = reg.views.get_mut(&view).and_then(|v| v.boards.get_mut(name)) else {
            return;
        };
        gone = b.known.iter().filter(|s| s.buf != buf).cloned().collect();
        b.known.retain(|s| s.buf != buf);
    }
    drop(gone);
}

/// 当前段。
pub fn current(view: u64, name: &str) -> Option<Arc<Seg>> {
    let reg = lock(&REG);
    let b = reg.views.get(&view)?.boards.get(name)?;
    b.known.iter().find(|s| Some(s.buf) == b.current).cloned()
}

/// 这一帧结算了：这块画布可以再收一帧。
pub fn settled(view: u64, name: &str) {
    if let Some(b) = lock(&REG).views.get_mut(&view).and_then(|v| v.boards.get_mut(name)) {
        b.busy = false;
    }
}

/// 测试看：登记着几个视图、几个序号记录（反复发不存在的画布名，表不变大）。
#[cfg(any(test, feature = "test-hooks"))]
pub fn reg_size() -> (usize, usize) {
    let reg = lock(&REG);
    (reg.views.len(), reg.views.values().map(|v| v.boards.len()).sum())
}

// ---------------- 测试钩子 ----------------

/// 拷贝线程拿到一帧以后、拷之前停住（造「排队拷」）。
pub static HOLD_COPY: AtomicBool = AtomicBool::new(false);
/// 界面线程不结算（造「拷完」、扣住 `canvas_ack`）。
pub static HOLD_SETTLE: AtomicBool = AtomicBool::new(false);
/// 建段失败（造 `busy`）。
pub static FAIL_SHM: AtomicBool = AtomicBool::new(false);
/// 递 `canvas_buf` 失败。
pub static FAIL_SEND: AtomicBool = AtomicBool::new(false);
/// 下一帧结算时整帧不要（回 `ok:false` `bad`），只一次。
pub static REJECT_NEXT: AtomicBool = AtomicBool::new(false);
/// 当成递过去了，其实没发（插件那头丢了）。
pub static LOSE_SEND: AtomicBool = AtomicBool::new(false);
/// 拷贝线程停在钩子上了几次（测试等它停住）。
pub static HELD_COPIES: AtomicU64 = AtomicU64::new(0);

/// 对账（W4）：（视图，段，序号）→ 发生了什么。只在测试/启用 `test-hooks` 时记。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fate {
    Recognized,
    Ack(bool, Option<String>),
    /// 这一代结束了，按设计不送达
    GenEnded,
}

pub static FATES: Mutex<Vec<(u64, u64, u64, Fate)>> = Mutex::new(Vec::new());

/// 这一代结束了的帧：不回，只记一笔（测试对账）。
pub fn gen_ended(view: u64, buf: u64, seq: u64) {
    fate(view, buf, seq, Fate::GenEnded);
}

fn fate(view: u64, buf: u64, seq: u64, f: Fate) {
    if cfg!(any(test, feature = "test-hooks")) {
        lock(&FATES).push((view, buf, seq, f));
    }
}

// ---------------- 读线程：认帧 ----------------

/// 交给拷贝线程的一帧。
pub struct Job {
    pub id: String,
    pub generation: u64,
    pub view: u64,
    pub name: String,
    pub buf: u64,
    pub seq: u64,
    pub rows: Vec<u32>,
    pub set: Map<String, J>,
    seg: Arc<Seg>,
    pub held: Held,
}

/// 拷完的一帧：GUI 无关像素条带交给界面线程结算。
pub struct Done {
    pub job: Job,
    pub images: Vec<(u32, PixelStrip)>,
    /// 这些图在账上记的字节（结算时换上就转成贴图，不换就退）
    pub bytes: u64,
    pub meter: Arc<Meter>,
    pub geom: (u32, u32, u32, u32),
    /// 拷这一帧用了多少微秒
    pub copy_us: u64,
}

pub fn ack(view: u64, name: &str, buf: u64, seq: u64, why: Option<&str>) -> HostMsg {
    fate(view, buf, seq, Fate::Ack(why.is_none(), why.map(Into::into)));
    HostMsg::CanvasAck {
        view,
        name: name.to_string(),
        buf,
        seq,
        ok: why.is_none(),
        why: why.map(Into::into),
    }
}

/// 读线程的钩子（W2 表里「收到」到「排队拷」）。认不出返回 `false`：读线程只回 `warn` `canvas`，不回 `canvas_ack`。
pub fn on_frame(id: &str, generation: u64, v: J, held: Held) -> bool {
    let num = |k: &str| v.get(k).and_then(J::as_u64).filter(|n| *n <= MAX_ID);
    let (Some(view), Some(buf), Some(seq)) = (num("view"), num("buf"), num("seq")) else {
        return false;
    };
    let Some(name) = v.get("name").and_then(J::as_str).filter(|n| n.len() <= 64) else {
        return false;
    };
    let mut reg = lock(&REG);
    // 不是开着的画布：不记任何状态，直接回（乱发不存在的名字不让表变大）
    let Some(vr) = reg.views.get_mut(&view).filter(|v| v.plugin == id && v.generation == generation) else {
        held.send(&ack(view, name, buf, seq, Some("closed")));
        return true;
    };
    let Some(b) = vr.boards.get_mut(name) else {
        held.send(&ack(view, name, buf, seq, Some("bad")));
        return true;
    };
    // 每个关联键最多一个结局：序号不比上一个大的当认不出
    if b.last_seq.is_some_and(|l| seq <= l) {
        return false;
    }
    b.last_seq = Some(seq);
    fate(view, buf, seq, Fate::Recognized);
    let Some(seg) = b.known.iter().find(|s| s.buf == buf && Some(s.buf) == b.current).cloned() else {
        held.send(&ack(view, name, buf, seq, Some("stale")));
        return true;
    };
    let rows = match v.get("rows").and_then(J::as_array) {
        Some(a) if !a.is_empty() && a.len() <= MAX_ROWS as usize => {
            let mut out = Vec::with_capacity(a.len());
            let mut seen = std::collections::HashSet::new();
            for x in a {
                match x.as_u64() {
                    Some(r) if r < seg.rows as u64 && seen.insert(r) => out.push(r as u32),
                    _ => {
                        held.send(&ack(view, name, buf, seq, Some("bad")));
                        return true;
                    }
                }
            }
            out
        }
        _ => {
            held.send(&ack(view, name, buf, seq, Some("bad")));
            return true;
        }
    };
    let set = match v.get("set") {
        None => Map::new(),
        Some(J::Object(o)) if o.len() <= MAX_SET => o.clone(),
        Some(_) => {
            held.send(&ack(view, name, buf, seq, Some("bad")));
            return true;
        }
    };
    if b.busy {
        held.send(&ack(view, name, buf, seq, Some("busy")));
        return true;
    }
    let bytes: u64 = rows.iter().map(|r| seg.w as u64 * 4 * seg.row_height(*r) as u64).sum();
    let now = Instant::now();
    let r = reg.rate.entry(id.to_string()).or_insert((now, 0));
    if now.duration_since(r.0) >= Duration::from_secs(1) {
        *r = (now, 0);
    }
    if r.1 + bytes > COPY_PER_SEC {
        held.send(&ack(view, name, buf, seq, Some("busy")));
        return true;
    }
    r.1 += bytes;
    let Some(b) = reg.views.get_mut(&view).and_then(|v| v.boards.get_mut(name)) else {
        return true;
    };
    b.busy = true;
    drop(reg);
    push_job(Job {
        id: id.to_string(),
        generation,
        view,
        name: name.to_string(),
        buf,
        seq,
        rows,
        set,
        seg,
        held,
    });
    true
}

// ---------------- 拷贝线程与唤醒派发器 ----------------

/// 拷贝线程完成一帧后叫醒界面线程的派发器。
/// 返回 `true` 表示已成功投递到界面事件循环（界面线程运行后应调用 [`clear_woken`]）；返回 `false` 表示当前无事件循环代理。
pub type WakeHook = Arc<dyn Fn() -> bool + Send + Sync>;

static JOBS: LazyLock<(Mutex<VecDeque<Job>>, Condvar)> = LazyLock::new(Default::default);
static COPIER: std::sync::Once = std::sync::Once::new();
static DONE: Mutex<VecDeque<Done>> = Mutex::new(VecDeque::new());
/// 已经叫过界面线程、它还没来取
static WOKEN: AtomicBool = AtomicBool::new(false);
static WAKE_HOOK: Mutex<Option<WakeHook>> = Mutex::new(None);

/// 注册界面线程唤醒派发器（GPUI 注册异步唤醒通道）。
pub fn set_wake_hook(hook: WakeHook) {
    *lock(&WAKE_HOOK) = Some(hook);
}

/// 界面线程响应唤醒时调用，允许后续新帧再次触发唤醒。
pub fn clear_woken() {
    WOKEN.store(false, Ordering::SeqCst);
}

fn push_job(j: Job) {
    COPIER.call_once(|| {
        let _ = std::thread::Builder::new().name("finyard-canvas-copy".into()).spawn(copier);
    });
    let (q, cv) = &*JOBS;
    lock(q).push_back(j);
    cv.notify_one();
}

fn copier() {
    let (q, cv) = &*JOBS;
    let mut last = String::new();
    loop {
        let job = {
            let mut g = lock(q);
            while g.is_empty() {
                g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            // 轮流拷各个插件的：有别的插件的就先拷它的
            let i = g.iter().position(|j| j.id != last).unwrap_or(0);
            g.remove(i).expect("刚看过不空")
        };
        last = job.id.clone();
        if HOLD_COPY.load(Ordering::SeqCst) {
            HELD_COPIES.fetch_add(1, Ordering::SeqCst);
            while HOLD_COPY.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        // 这一代已经结束：不拷，什么都不回
        if !job.held.alive() {
            gen_ended(job.view, job.buf, job.seq);
            continue;
        }
        let seg = job.seg.clone();
        seg.meter.copy.fetch_add(seg.len(), Ordering::SeqCst);
        note_peak();
        let t = Instant::now();
        let images: Vec<(u32, PixelStrip)> = job.rows.iter().map(|r| (*r, seg.copy_row(*r))).collect();
        let bytes: u64 = images.iter().map(|(_, p)| p.byte_len()).sum();
        let copy_us = t.elapsed().as_micros() as u64;
        seg.meter.img.fetch_add(bytes, Ordering::SeqCst);
        note_peak();
        seg.meter.copy.fetch_sub(seg.len(), Ordering::SeqCst);
        let done = Done {
            geom: (seg.w, seg.h, seg.row_h, seg.rows),
            meter: seg.meter.clone(),
            job,
            images,
            bytes,
            copy_us,
        };
        drop(seg);
        lock(&DONE).push_back(done);
        wake();
    }
}

/// 叫醒界面线程：没叫过才投一个唤醒回调。未注册或投递失败也不丢帧，下一轮 `pump` 照常取。
fn wake() {
    if !WOKEN.swap(true, Ordering::SeqCst) {
        let hook = lock(&WAKE_HOOK).clone();
        let ok = hook.is_some_and(|f| f());
        if !ok {
            WOKEN.store(false, Ordering::SeqCst);
        }
    }
}

/// 界面线程取一帧拷完的。
pub fn take_done() -> Option<Done> {
    if HOLD_SETTLE.load(Ordering::SeqCst) {
        return None;
    }
    lock(&DONE).pop_front()
}

/// 有拷完还没结算的。
pub fn has_done() -> bool {
    !lock(&DONE).is_empty()
}

// ---------------- 界面这边贴的图 ----------------

/// 从列表里换下来的图：界面再画完一帧才退账（渲染器多留的那一帧也在账上）。
struct Retired {
    after: u64,
    bytes: u64,
    meter: Arc<Meter>,
}

thread_local! {
    static RETIRED: std::cell::RefCell<Vec<Retired>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// 换下来的图记着，`frame_done` 以后退账。`after` 是换下来时已经开画的帧数。
pub fn retire(after: u64, bytes: u64, meter: &Arc<Meter>) {
    if bytes > 0 {
        RETIRED.with(|r| {
            r.borrow_mut().push(Retired {
                after,
                bytes,
                meter: meter.clone(),
            })
        });
    }
}

/// 第 `frame` 帧画完了：之前换下来的退账。
pub fn frame_done(frame: u64) {
    RETIRED.with(|r| {
        r.borrow_mut().retain(|x| {
            if frame > x.after {
                x.meter.sub_img(x.bytes);
                false
            } else {
                true
            }
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peak_matches_design() {
        let m = 64 << 20;
        // 只有一块 64 MiB 的画布换同样大小的段：4 份，正好 256 MiB
        assert_eq!(peak(m, m), 4 * m);
        // 第一次建段：新映射、在拷、贴图
        assert_eq!(peak(0, m), 3 * m);
        assert!(peak(m / 2, m) <= PLUGIN_BUDGET);
    }

    #[test]
    fn seg_round_trip_and_bgra_swizzle() {
        let meter = Meter::new("t");
        let (seg, fd) = Seg::create(3, 5, 2, &meter).unwrap();
        assert_eq!((seg.rows, seg.len()), (3, 3 * 4 * 2 * 3));
        assert_eq!(meter.parts().0, seg.len());
        // 插件那边：另映射一份写像素
        // SAFETY: fd 是这一段。
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                seg.len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        // SAFETY: 刚映射的，长度够。
        let px = unsafe { std::slice::from_raw_parts_mut(p.cast::<u8>(), seg.len) };
        for (i, b) in px.iter_mut().enumerate() {
            *b = i as u8;
        }
        let last = seg.copy_row(2);
        // 最后一条只有剩下的 1 行高
        assert_eq!((last.width, last.height), (3, 1));
        let start = 2 * 3 * 4 * 2;
        assert_eq!(last.rgba.as_slice(), &px[start..start + 12]);
        let bgra = last.to_bgra();
        assert_eq!(&bgra[0..4], &[last.rgba[2], last.rgba[1], last.rgba[0], last.rgba[3]]);
        // SAFETY: 上面映射的。
        unsafe { libc::munmap(p, seg.len) };
        drop(seg);
        assert_eq!(meter.parts().0, 0);
    }

    #[test]
    fn validate_size_and_board_state_rules() {
        assert_eq!(validate_size(800, 600, 32), Ok(19));
        assert!(validate_size(0, 600, 32).is_err());
        assert!(validate_size(MAX_DIM + 1, 10, 10).is_err());
        assert!(validate_size(10, 10, MAX_ROW_H + 1).is_err());
        assert!(validate_size(10, MAX_ROWS + 1, 1).is_err());
        assert!(validate_size(16384, 16384, 1024).is_err());

        let m = Meter::new("p");
        let mut b = BoardState::new(m);
        assert!(!b.settled_once());
        assert_eq!(b.note_geom(0, 100, 2.0), GeomAction::Ignore);
        assert_eq!(b.note_geom(400, 300, 2.0), GeomAction::SendNow((400, 300, 2.0)));
        assert_eq!(b.note_geom(400, 300, 2.0), GeomAction::Ignore);
        assert_eq!(b.note_geom(500, 300, 2.0), GeomAction::ScheduleMerge);
        assert_eq!(b.take_pending_geom(), Some((500, 300, 2.0)));
        assert_eq!(b.take_pending_geom(), None);

        let t0 = Instant::now();
        for _ in 0..SIZE_PER_SEC {
            assert!(b.allow_size_request(t0));
        }
        assert!(!b.allow_size_request(t0));
        assert!(b.allow_size_request(t0 + Duration::from_secs(1)));

        assert!(copy_token_valid(Some((5, t0)), 5, true, t0 + Duration::from_millis(500)));
        assert!(!copy_token_valid(Some((5, t0)), 5, false, t0 + Duration::from_millis(500)));
        assert!(!copy_token_valid(Some((5, t0)), 5, true, t0 + TOKEN_FOR));
    }
}
