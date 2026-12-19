// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 引导期 TUI 会话的二进制入口
//
// 本文件只有进程入口：取会话记录、开键盘与显示面、按帧循环跑到用户退出。
// 帧循环的四段装配在 `boot_tui::runtime`——那里同样被集成判据用伪终端
// 驱动，接线只有一份，测到的就是跑的。
//
// 首帧上屏后按 NOTIFY_SOCKET 上报 READY=1，让绑定 tty1 的 unit 从 starting
// 转入 running；退出码 0 只表示用户主动退出。
//
// 失败只写一行 `status (detail)`：引导期没有日志系统可依赖，写到 stderr
// 就能进 journal。所有恢复动作都在 Drop 里，异常路径同样生效。
//
// SSoT: 0.0.5 方案 §14.1、§14.2。
// ===========================================================================

//! 引导期 TUI 会话入口。

use std::process::ExitCode;

use boot_tui::display::Display;
use boot_tui::frame::App;
use boot_tui::input::{Api, Keys, Refusal};
use boot_tui::recover::{self, Exit};
use boot_tui::runtime::{self, Wires};
use boot_tui::session_store::{Record, State, Store};

fn main() -> ExitCode {
    match recover::guard(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(exit) => report(exit),
    }
}

/// 失败只写一行；panic 先补记结局再报原因。
fn report(exit: Exit) -> ExitCode {
    match exit {
        Exit::Refused(err) => eprintln!("boot-tui: {} ({})", err.status(), err.detail()),
        Exit::Panicked(why) => {
            save(&Store::system(), State::Fallback, &format!("panic: {why}"));
            eprintln!("boot-tui: fallback (panic: {why})");
        }
    }
    ExitCode::FAILURE
}

/// 一次会话从首帧走到用户退出。
fn run() -> Result<(), Refusal> {
    let store = Store::system();
    let prior = store.load();
    let stop = recover::Stop::arm()?;
    let (mut keys, mut display, mut app) = open_session()?;
    if let Some(gone) = prior.filter(|record| record.state != State::Done) {
        app.show_recovery(&gone);
    }
    save(&store, State::Ready, "first frame");
    let wires = Wires::spawn();
    wires.attach(&mut app);
    let mut api = runtime::open_api(&mut app);
    let mut stage = Stage {
        app: &mut app,
        keys: &mut keys,
        api: &mut api,
        display: &mut display,
        wires: &wires,
    };
    drive(&store, &stop, &mut stage)?;
    save(&store, State::Done, "quit");
    Ok(())
}

/// 装配界面资源并上首帧。
fn open_session() -> Result<(Keys, Display, App), Refusal> {
    let keys = Keys::open()?;
    let mut display = Display::open()?;
    let app = runtime::start(&mut display)?;
    Ok((keys, display, app))
}

/// 帧循环要驱动的界面资源；借用集中在一次调用期间。
struct Stage<'a> {
    app: &'a mut App,
    keys: &'a mut Keys,
    api: &'a mut Option<Api>,
    display: &'a mut Display,
    wires: &'a Wires,
}

/// 按帧推进直到用户退出；收到停止信号先记结局再返回。
fn drive(store: &Store, stop: &recover::Stop, stage: &mut Stage<'_>) -> Result<(), Refusal> {
    while !stage.app.done() {
        if let Some(sig) = stop.taken() {
            save(
                store,
                State::Fallback,
                &format!("signal {}", recover::name(sig)),
            );
            return Ok(());
        }
        runtime::frame(stage.app, stage.keys, stage.api, stage.display, stage.wires)?;
    }
    Ok(())
}

/// 写一条会话结局；写不进去也不能影响退出。
fn save(store: &Store, state: State, note: &str) {
    let record = Record {
        state,
        note: note.to_owned(),
    };
    if let Err(err) = store.save(&record) {
        eprintln!("boot-tui: session store ({err})");
    }
}
