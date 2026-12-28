//! 画布插件这边：主程序递来的共享内存（[`Mem`]），和一块画布的往来（[`Surface`]）。
//!
//! 一块画布的样子：先等 `canvas_geom` 知道多大，[`Surface::want`] 要一段；段到了（[`Surface::on_buf`]）往里写像素，
//! [`Surface::frame`] 发一帧；收到这一帧的 `canvas_ack` 以前不再写、不再发。等 1 秒还没有：这一段不再写，要一段新的，
//! 在新段里整屏重画（[`Surface::full_redraw`]）。要段 2 秒没回音：用新的请求号再要。都在 [`Surface::tick`] 里。
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::proto::PluginMsg;
use crate::{Error, Sender};

/// 主程序递来的一段共享内存，映射成可读可写。每个像素 4 字节 R、G、B、A，第 k 条从 `k × w × 4 × row_h` 字节开始。
pub struct Mem {
    pub buf: u64,
    pub w: u32,
    pub h: u32,
    pub row_h: u32,
    pub rows: u32,
    ptr: *mut u8,
    len: usize,
    fd: OwnedFd,
}

// SAFETY: 映射在 `Mem` 活着时一直有效，只经 `&mut self` 写。
unsafe impl Send for Mem {}

impl Mem {
    /// 映射主程序递来的描述符。大小按主程序给的几何算；描述符比它小就不映射（读写会出总线错误）。
    pub fn map(fd: OwnedFd, buf: u64, w: u32, h: u32, row_h: u32, rows: u32) -> std::io::Result<Mem> {
        let len = (w as u64)
            .checked_mul(4)
            .and_then(|x| x.checked_mul(row_h as u64))
            .and_then(|x| x.checked_mul(rows as u64))
            .filter(|l| *l > 0 && *l <= 64 << 20)
            .ok_or_else(|| std::io::Error::other("段的几何不对"))? as usize;
        // SAFETY: fstat 写进一个本地的结构。
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if (st.st_size as u64) < len as u64 {
            return Err(std::io::Error::other("段比说的小"));
        }
        // SAFETY: fd 有效，大小够 len。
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
        Ok(Mem {
            buf,
            w,
            h,
            row_h,
            rows,
            ptr: p.cast(),
            len,
            fd,
        })
    }

    /// 整段。
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: 映射有 len 字节，只有这个 `&mut self` 能写。主程序那边的读是别的进程的事（W2）。
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    /// 第 `r` 条（最后一条在内存里也是整条高）。
    pub fn row_mut(&mut self, r: u32) -> &mut [u8] {
        let n = self.w as usize * 4 * self.row_h as usize;
        let s = r as usize * n;
        &mut self.bytes_mut()[s..s + n]
    }

    /// 段的描述符（测试拿它试 `ftruncate`）。
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for Mem {
    fn drop(&mut self) {
        // SAFETY: ptr、len 是 mmap 给的。
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

/// `canvas_buf` 的回答。失败时是（`err`，`text`）。
pub struct CanvasReply {
    pub view: u64,
    pub name: String,
    pub req: u64,
    pub result: Result<Mem, (String, String)>,
}

/// `canvas_ack`。
#[derive(Debug, Clone, PartialEq)]
pub struct Ack {
    pub view: u64,
    pub name: String,
    pub buf: u64,
    pub seq: u64,
    pub ok: bool,
    pub why: Option<String>,
}

/// 等 `canvas_ack` 最多多久（W2 最后一条）。
pub const ACK_WAIT: Duration = Duration::from_secs(1);
/// 要段多久没回音就再要（W2 `canvas_size`）。
pub const SIZE_WAIT: Duration = Duration::from_secs(2);

/// 一块画布的往来。
pub struct Surface {
    pub view: u64,
    pub name: String,
    /// 主程序报的物理像素宽高、缩放倍数
    pub geom: Option<(u32, u32, f64)>,
    pub mem: Option<Mem>,
    /// 要的段：宽、高、条高
    want: Option<(u32, u32, u32)>,
    /// 在等回答的请求：号、发出的时刻
    pending: Option<(u64, Instant)>,
    /// 在等结局的一帧：段、序号、发出的时刻
    inflight: Option<(u64, u64, Instant)>,
    next: u64,
    /// 换了新段：下一帧要整屏重画
    pub full_redraw: bool,
    /// 等 `canvas_ack` 超时、扔掉的段的个数
    pub abandoned: u64,
    /// 最近一次要段失败：（`err`，`text`）
    pub last_err: Option<(String, String)>,
}

impl Surface {
    pub fn new(view: u64, name: &str) -> Surface {
        Surface {
            view,
            name: name.to_string(),
            geom: None,
            mem: None,
            want: None,
            pending: None,
            inflight: None,
            next: 1,
            full_redraw: false,
            abandoned: 0,
            last_err: None,
        }
    }

    /// 请求号、帧的序号：整个进程里一直往上加。同一个视图换了一个新的 `Surface`（终端换本机、远程的会话）时，
    /// 主程序按视图记着上一个序号，新的不能从 1 重来（不比上一个大的当认不出，W2）。
    fn id(&mut self) -> u64 {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed).max(self.next);
        self.next = n + 1;
        n
    }

    /// 要一段 `w × h`、条高 `row_h` 的。手里的就是这个大小、或者已经在要这个大小：不再要。
    pub fn want(&mut self, tx: &Sender, w: u32, h: u32, row_h: u32) -> Result<(), Error> {
        let same = self.want == Some((w, h, row_h));
        self.want = Some((w, h, row_h));
        if same && (self.pending.is_some() || self.mem.as_ref().is_some_and(|m| (m.w, m.h, m.row_h) == (w, h, row_h))) {
            return Ok(());
        }
        self.request(tx)
    }

    fn request(&mut self, tx: &Sender) -> Result<(), Error> {
        let Some((w, h, row_h)) = self.want else { return Ok(()) };
        let req = self.id();
        tx.try_send(&PluginMsg::CanvasSize {
            view: self.view,
            name: self.name.clone(),
            req,
            w,
            h,
            row_h,
        })?;
        self.pending = Some((req, Instant::now()));
        Ok(())
    }

    /// 段的回答。是在等的那个就收下（返回 `true`）：新段要整屏重画。不是（顶掉了的、过期再要过的）：丢掉，段跟着放手。
    pub fn on_buf(&mut self, r: CanvasReply) -> bool {
        if r.view != self.view || r.name != self.name || self.pending.map(|p| p.0) != Some(r.req) {
            return false;
        }
        self.pending = None;
        match r.result {
            Ok(m) => {
                self.mem = Some(m);
                self.inflight = None;
                self.full_redraw = true;
                self.last_err = None;
            }
            Err(e) => self.last_err = Some(e),
        }
        true
    }

    /// 一帧的结局。是在等的那一帧就放开（返回 `true`）。
    pub fn on_ack(&mut self, a: &Ack) -> bool {
        if a.view != self.view || a.name != self.name {
            return false;
        }
        match self.inflight {
            Some((buf, seq, _)) if buf == a.buf && seq == a.seq => {
                self.inflight = None;
                // 这一段主程序不认了（换段了、太旧）：不再往里写
                if a.why.as_deref() == Some("stale") {
                    self.mem = None;
                }
                true
            }
            _ => false,
        }
    }

    /// 到期的：要段 2 秒没回音再要；一帧 1 秒没结局，这一段不再写，要新的。
    pub fn tick(&mut self, tx: &Sender) -> Result<(), Error> {
        if self.pending.is_some_and(|p| p.1.elapsed() >= SIZE_WAIT) {
            self.pending = None;
            self.request(tx)?;
        }
        if self.inflight.is_some_and(|f| f.2.elapsed() >= ACK_WAIT) {
            // 不知道主程序是不是还在拷：原段上不能重画
            self.inflight = None;
            self.mem = None;
            self.abandoned += 1;
            if self.pending.is_none() {
                self.request(tx)?;
            }
        }
        Ok(())
    }

    /// 想要的大小：（宽，高，条高）。
    pub fn want_size(&self) -> Option<(u32, u32, u32)> {
        self.want
    }

    /// 在等的那次要段是什么时候发的。
    pub fn pending_since(&self) -> Option<Instant> {
        self.pending.map(|p| p.1)
    }

    /// 能往段里写、能发下一帧。
    pub fn can_draw(&self) -> bool {
        self.mem.is_some() && self.inflight.is_none()
    }

    /// 在等结局的那一帧：（段，序号）。
    pub fn inflight(&self) -> Option<(u64, u64)> {
        self.inflight.map(|f| (f.0, f.1))
    }

    /// 发一帧：`rows` 是写了的条号，`set` 是和画面一起变的属性。发出队列满了返回 `Error::Full`，这一帧没发。
    pub fn frame(&mut self, tx: &Sender, rows: Vec<u32>, set: Map<String, Value>) -> Result<u64, Error> {
        let Some(buf) = self.mem.as_ref().map(|m| m.buf) else {
            return Err(Error::ViewClosed(self.view));
        };
        let seq = self.id();
        tx.try_send(&PluginMsg::CanvasFrame {
            view: self.view,
            name: self.name.clone(),
            buf,
            seq,
            rows,
            set,
        })?;
        self.inflight = Some((buf, seq, Instant::now()));
        self.full_redraw = false;
        Ok(seq)
    }
}
