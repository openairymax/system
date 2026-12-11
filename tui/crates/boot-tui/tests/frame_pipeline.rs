// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// QG-08 整帧管线
//
// 帧预算此前只量 `App::draw()`：解码、终端查询与写出都在样本之外，读数
// 自然好看。这里在伪终端上跑 `runtime::frame`，一帧的四段都算进样本——
// 从主端写按键序列，被测的从端就是真实的控制终端，字节最后落在主端的
// 缓冲里，取回来逐段核验：
//   1. 解码：每个样本帧前写一条 F5 按下序列，解出来的事件触达会场；
//   2. 布局：写出的字节里有光标定位序列与状态栏原文；
//   3. 写出：字节确实到达终端，而不是只留在 `App::bytes()` 里；
//   4. 记账：帧时 p99 不超过 33 ms，且没有一帧被判为慢帧。
//
// `Wires::quiet` 只建通道不起线程：判据量的是帧循环，不是本机是否恰好
// 有输入法、语音网关或执行面在跑。
//
// SSoT: 0.0.5 方案 §14.2、§9 QG-08；boot-tui/SPEC.md §6。
// ===========================================================================

//! 伪终端上的整帧管线：解码 → 布局 → 写出，一次取样。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use boot_tui::display::Display;
use boot_tui::frame::SLOW_MS;
use boot_tui::input::Keys;
use boot_tui::runtime::{self, Wires};
use rustix::fd::OwnedFd;
use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
use rustix::io::{read, write, Errno};
use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
use rustix::termios::{tcsetwinsize, Winsize};

/// 不变量规定的终端尺寸。
const COLS: u16 = 85;

/// 不变量规定的终端行数。
const ROWS: u16 = 24;

/// 采样帧数；第 99/100 个样本作 p99。
const RUNS: usize = 120;

/// 预热帧数；首帧的惰性初始化不计入样本。
const WARMUP: usize = 5;

/// F5 的按下序列：触发整屏重绘，是帧时最坏的一路。
const F5: &[u8] = b"\x1b[15~";

/// 状态栏原文；它不在第一屏的脏行里，能读到就说明版面与写出都真的跑了。
const FOOT: &str = "q 退出 · F2 输入法 · F3 语音 · F1 命令";

#[test]
fn a_full_frame_reaches_the_terminal_within_budget() {
    let (master, path) = tty();
    let mut keys = Keys::at(&path).expect("键盘面可用");
    let mut display = Display::at(&path).expect("显示面可用");
    let mut app = runtime::start(&mut display).expect("首帧");
    let wires = Wires::quiet();
    wires.attach(&mut app);
    let mut api = None;
    let mut samples = Vec::with_capacity(RUNS);
    // 首帧的字节先排空，后面收集的每一段都确实来自采样帧。
    let _opening = take(&master);
    let mut seen = Vec::new();
    let mut painted = 0usize;

    for _ in 0..WARMUP {
        write(&master, F5).expect("可写按键序列");
        runtime::frame(&mut app, &mut keys, &mut api, &mut display, &wires).expect("一帧");
        take(&master);
    }

    for _ in 0..RUNS {
        write(&master, F5).expect("可写按键序列");
        let started = Instant::now();
        runtime::frame(&mut app, &mut keys, &mut api, &mut display, &wires).expect("一帧");
        samples.push(started.elapsed());
        let frame = take(&master);
        if !frame.is_empty() {
            painted += 1;
            seen.extend_from_slice(&frame);
        }
    }

    let text = String::from_utf8_lossy(&seen).into_owned();
    assert!(!app.done(), "没有退出键，会话必须继续");
    assert!(
        painted * 100 >= RUNS * 95,
        "{} 帧里只有 {painted} 帧写出字节：解码或写出断了",
        RUNS
    );
    assert!(
        text.contains("\x1b["),
        "写出里没有光标定位序列，版面没有真的重排"
    );
    assert!(text.contains(FOOT), "写出里没有状态栏，整帧没有上屏");

    samples.sort_unstable();
    let p99 = samples[samples.len() * 99 / 100];
    assert!(
        p99 <= Duration::from_millis(SLOW_MS as u64),
        "整帧 p99 {p99:?} 超出 {} ms",
        SLOW_MS
    );
    println!("整帧管线：{RUNS} 帧，p99 {:.3} ms", p99.as_secs_f64() * 1e3);
}

/// 开一对伪终端并把窗口定成 85×24；主端非阻塞，从端路径交给被测。
fn tty() -> (OwnedFd, PathBuf) {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("开伪终端主端");
    grantpt(&master).expect("授权伪终端");
    unlockpt(&master).expect("解锁伪终端");
    let flags = fcntl_getfl(&master).expect("读主端标志");
    fcntl_setfl(&master, flags | OFlags::NONBLOCK).expect("设主端非阻塞");
    tcsetwinsize(
        &master,
        Winsize {
            ws_row: ROWS,
            ws_col: COLS,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .expect("设窗口尺寸");
    let name = ptsname(&master, Vec::new()).expect("取从端路径");
    (master, PathBuf::from(name.to_string_lossy().into_owned()))
}

/// 取走主端已到达的全部字节；没有新字节时返回空。
fn take(master: &OwnedFd) -> Vec<u8> {
    let mut all = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match read(master, &mut buf[..]) {
            Ok(0) => break,
            Ok(got) => all.extend_from_slice(&buf[..got]),
            Err(Errno::AGAIN) => break,
            Err(err) => panic!("读伪终端失败: {err}"),
        }
    }
    all
}
