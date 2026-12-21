// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// QG-08 帧分配判据
//
// 常驻堆只能说明「有没有还回去」，不能说清「每帧是不是都在申请」。这里
// 用计数分配器把一帧之内的申请次数与字节数记下来，样本取自伪终端上的
// 整帧循环，与 `frame_pipeline` 同一条路径：
//   · 稳态：不写任何按键，帧循环只等输入；分配次数必须为 0，否则每帧
//     都在为「没有输入」付出分配代价；
//   · 重绘：每帧前写一条 F5 按下序列，整屏重排；单帧申请字节数上限
//     64 KiB（85×24 一整屏的字节量级），超出即说明有按格申请。
//
// 计数是全局的，故本程序单线程取样：帧循环里的后台线程在本判据下不存在
// （`Wires::quiet` 不起线程），测量区间内只有被测路径在申请。
//
// SSoT: 0.0.5 方案 §14.2、§9 QG-08。
// ===========================================================================

//! 帧分配判据：稳态零分配、重绘单帧 ≤ 64 KiB。

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};

use boot_tui::display::Display;
use boot_tui::frame::App;
use boot_tui::input::{Api, Keys};
use boot_tui::runtime::{self, Wires};
use rustix::fd::OwnedFd;
use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
use rustix::io::{read, Errno};
use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
use rustix::termios::{tcsetwinsize, Winsize};

/// 不变量规定的终端尺寸。
const COLS: u16 = 85;

/// 不变量规定的终端行数。
const ROWS: u16 = 24;

/// 每类样本的帧数；稳态帧每帧等满一个等待预算。
const FRAMES: usize = 30;

/// 预热帧数；首帧的惰性初始化与输出缓冲扩容不计入样本。
const WARMUP: usize = 3;

/// 单帧申请字节上限（85×24 一整屏的字节量级）。
const PAINT_BUDGET: usize = 64 * 1024;

/// F5 的按下序列：触发整屏重绘。
const F5: &[u8] = b"\x1b[15~";

/// 测量区间内的申请字节数。
static BYTES: AtomicUsize = AtomicUsize::new(0);

/// 测量区间内的申请次数。
static CALLS: AtomicUsize = AtomicUsize::new(0);

/// 把一次申请计入区间。
fn note(size: usize) {
    BYTES.fetch_add(size, Ordering::Relaxed);
    CALLS.fetch_add(1, Ordering::Relaxed);
}

/// 只数不拦的分配器：一切照旧交给系统分配器，额外的只有两个原子加。
struct Count;

// SAFETY: 四个方法都原样转交 `System`，不改变返回指针或布局语义；计数面
// 只用原子量，不在分配路径上再申请。全仓唯一的 unsafe 豁免，声明在
// crates/frame-alloc/Cargo.toml 的 `[lints.rust]` 里，不继承工作区。
unsafe impl GlobalAlloc for Count {
    // SAFETY: 转发系统分配器，调用方按 `GlobalAlloc` 契约给出合法布局。
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        unsafe { System.alloc(layout) }
    }

    // SAFETY: 同上，清零语义由系统分配器保证，本层只计尺寸。
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    // SAFETY: 同上，`ptr` 与 `layout` 的来历由调用方负责，本层不触碰内存。
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        note(new.saturating_sub(layout.size()));
        unsafe { System.realloc(ptr, layout, new) }
    }

    // SAFETY: 同上，释放交回系统分配器，本层不读取也不写该块。
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOC: Count = Count;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("frame-alloc: {why}");
            ExitCode::FAILURE
        }
    }
}

/// 两类样本各取一遍，先判稳态再看重绘。
fn run() -> Result<(), String> {
    let (master, path) = tty()?;
    let mut keys = Keys::at(&path).expect("键盘面可用");
    let mut display = Display::at(&path).expect("显示面可用");
    let mut app = runtime::start(&mut display).expect("首帧");
    let wires = Wires::quiet();
    wires.attach(&mut app);
    let mut api = None;

    let mut stage = Stage {
        master: &master,
        app: &mut app,
        keys: &mut keys,
        api: &mut api,
        display: &mut display,
        wires: &wires,
    };
    let steady = stage.sample(false);
    let paint = stage.sample(true);

    println!(
        "帧分配：稳态 {} 帧 申请 {} 次 {} B；重绘 {} 帧 单帧上限 {} B",
        steady.0, steady.1, steady.2, paint.0, paint.2
    );
    if steady.1 != 0 || steady.2 != 0 {
        return Err(format!(
            "稳态帧每帧都在申请：{} 次 {} B",
            steady.1, steady.2
        ));
    }
    if paint.2 > PAINT_BUDGET {
        return Err(format!(
            "重绘单帧申请 {} B，超出 {} B",
            paint.2, PAINT_BUDGET
        ));
    }
    Ok(())
}

/// 一帧所需的全部把手；两类样本只差 `repaint` 一个开关。
struct Stage<'a> {
    master: &'a OwnedFd,
    app: &'a mut App,
    keys: &'a mut Keys,
    api: &'a mut Option<Api>,
    display: &'a mut Display,
    wires: &'a Wires,
}

impl Stage<'_> {
    /// 取一类样本：返回（帧数、申请次数、单帧最大申请字节）。
    fn sample(&mut self, repaint: bool) -> (usize, usize, usize) {
        let (mut calls, mut most) = (0usize, 0usize);
        for at in 0..WARMUP + FRAMES {
            if repaint {
                rustix::io::write(self.master, F5).expect("可写按键序列");
            }
            BYTES.store(0, Ordering::Relaxed);
            CALLS.store(0, Ordering::Relaxed);
            runtime::frame(self.app, self.keys, self.api, self.display, self.wires).expect("一帧");
            if at >= WARMUP {
                let bytes = BYTES.load(Ordering::Relaxed);
                calls += CALLS.load(Ordering::Relaxed);
                most = most.max(bytes);
            }
            take(self.master);
        }
        (FRAMES, calls, most)
    }
}

/// 开一对伪终端并把窗口定成 85×24；主端非阻塞。
fn tty() -> Result<(OwnedFd, PathBuf), String> {
    let master = open_tty()?;
    win_size(&master)?;
    let name = ptsname(&master, Vec::new()).map_err(|err| format!("取从端路径失败: {err}"))?;
    Ok((master, PathBuf::from(name.to_string_lossy().into_owned())))
}

/// 打开伪终端主端并设为非阻塞。
fn open_tty() -> Result<OwnedFd, String> {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)
        .map_err(|err| format!("开伪终端主端失败: {err}"))?;
    grantpt(&master)
        .map_err(|err| format!("授权伪终端失败: {err}"))
        .and_then(|()| unlockpt(&master).map_err(|err| format!("解锁伪终端失败: {err}")))?;
    fcntl_getfl(&master)
        .map_err(|err| format!("读主端标志失败: {err}"))
        .and_then(|flags| {
            fcntl_setfl(&master, flags | OFlags::NONBLOCK)
                .map_err(|err| format!("设主端非阻塞失败: {err}"))
        })?;
    Ok(master)
}

/// 设置伪终端窗口尺寸。
fn win_size(master: &OwnedFd) -> Result<(), String> {
    tcsetwinsize(
        master,
        Winsize {
            ws_row: ROWS,
            ws_col: COLS,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .map_err(|err| format!("设窗口尺寸失败: {err}"))
}

/// 取走主端已到达的全部字节；终端缓冲不排空会把写出堵住。
fn take(master: &OwnedFd) -> Vec<u8> {
    let mut all = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match read(master, &mut buf[..]) {
            Ok(0) | Err(Errno::AGAIN) => break,
            Ok(got) => all.extend_from_slice(&buf[..got]),
            Err(err) => panic!("读伪终端失败: {err}"),
        }
    }
    all
}
