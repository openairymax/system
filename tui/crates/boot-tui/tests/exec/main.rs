// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 执行面客户端的线上用例（A3-01）
//
// 全部对着真实协议形态跑：正常用例起真守护（daemon::bind + serve），链路
// 故障用例用最小假对端（accept 后写一行坏数据或伪造追踪号）。动作级失败
// 只做结构断言：注册表动作在开发机上指向的二进制未必存在，状态值随环境，
// 不在用例里钉死。
// ===========================================================================

//! boot-tui 对 exec.sock 的客户端行为。

use std::fs;
use std::io::{BufReader, Read, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use airy_tui_exec::daemon;
use airy_tui_exec::proto::Answer;
use boot_tui::exec_link::{ExecLink, State};
use intent::FailKind;

/// 与守护侧用例同型的追踪号。
const TRACE: &str = "9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b40";

/// 建连预算收紧到毫秒级，慢路径用例不拖门禁。
const FAST: Duration = Duration::from_millis(200);

/// 独立临时目录；并行用例之间不共享套接字。
fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("boot-tui-exec-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("建临时目录");
    dir
}

/// 在给定路径起一个真守护：绑定、收权限、进监听循环。
fn serve_at(path: &Path) {
    let listener = daemon::bind(path).expect("守护可绑定");
    thread::spawn(move || {
        let _ = daemon::serve(listener);
    });
}

/// 一个假对端：accept 后写一行给定的应答，随后阻塞到对端断开。
///
/// 返回线程句柄供用例 join——确认对端已退出，死套接字才能被重绑回收。
fn garbler(listener: UnixListener, answer: &str) -> thread::JoinHandle<()> {
    let reply = answer.to_owned();
    thread::spawn(move || {
        let Ok((stream, _)) = listener.accept() else {
            return;
        };
        {
            let mut writer = stream.try_clone().expect("可复制");
            writeln!(writer, "{reply}").expect("写入伪应答");
        }
        let mut reader = BufReader::new(stream);
        let mut sink = Vec::new();
        let _ = reader.read_to_end(&mut sink);
    })
}

#[test]
fn registered_action_brings_back_the_full_answer() {
    let dir = scratch("registered");
    let path = dir.join("exec.sock");
    serve_at(&path);
    let mut exec = ExecLink::new(&path);
    let answered = exec.ask("disk.status", TRACE).expect("守护必有应答");
    assert_eq!(answered.trace, TRACE, "追踪号原样带回");
    assert!(!answered.status.is_empty(), "状态串必有取值");
    assert!(!answered.advice.is_empty(), "建议列必有取值");
    assert_eq!(exec.state(), State::Ready);
    fs::remove_dir_all(&dir).expect("清理");
}

#[test]
fn unknown_action_is_action_level_failure_and_keeps_the_link_ready() {
    let dir = scratch("unknown");
    let path = dir.join("exec.sock");
    serve_at(&path);
    let mut exec = ExecLink::new(&path);
    let answered = exec.ask("no.such.action", TRACE).expect("拒绝也是应答");
    assert_eq!(answered.status, "unsupported");
    assert_eq!(answered.errno, FailKind::Unsupported.errno());
    assert_eq!(answered.code, None, "协议级拒绝没有退出码");
    assert_eq!(answered.approval, None);
    assert!(!answered.is_ok());
    // 动作级失败不算链路故障：连接还在，下一条 ask 直接走完。
    let again = exec.ask("disk.status", TRACE).expect("连接应保留");
    assert_eq!(again.trace, TRACE);
    assert_eq!(exec.state(), State::Ready);
    fs::remove_dir_all(&dir).expect("清理");
}

#[test]
fn a_missing_socket_is_unavailable_and_recovers_on_the_next_ask() {
    let dir = scratch("missing");
    let path = dir.join("exec.sock");
    let mut exec = ExecLink::new(&path);
    assert!(matches!(
        exec.ask("disk.status", TRACE),
        Err(State::Unavailable)
    ));
    assert_eq!(exec.state(), State::Unavailable);
    assert_eq!(exec.status(), Some("unavailable"));
    // 守护随后就位：惰性重连发生在下一次 ask，不需要显式 probe。
    serve_at(&path);
    let answered = exec.ask("disk.status", TRACE).expect("重连后必有应答");
    assert_eq!(answered.trace, TRACE);
    assert_eq!(exec.state(), State::Ready);
    fs::remove_dir_all(&dir).expect("清理");
}

#[test]
fn a_silent_peer_is_slow() {
    let dir = scratch("silent");
    let path = dir.join("exec.sock");
    // 只 bind 不 accept：连接进 backlog，请求写进内核缓冲，应答永不来。
    // 监听者要活到断言结束——提前 drop 会连不上，降级就变成不可用了。
    let listener = UnixListener::bind(&path).expect("可监听");
    let mut exec = ExecLink::new(&path);
    let started = Instant::now();
    let outcome = exec.ask_within("disk.status", TRACE, FAST);
    let elapsed = started.elapsed();
    drop(listener);
    assert!(matches!(outcome, Err(State::Slow)));
    assert_eq!(exec.state(), State::Slow);
    assert!(elapsed >= FAST, "至少等满预算才降级：{elapsed:?}");
    assert!(
        elapsed < Duration::from_millis(500),
        "预算收紧后不应拖到协议级 8 秒：{elapsed:?}"
    );
    fs::remove_dir_all(&dir).expect("清理");
}

#[test]
fn a_garbled_answer_is_slow_and_the_next_ask_recovers() {
    let dir = scratch("garbled");
    let path = dir.join("exec.sock");
    let listener = UnixListener::bind(&path).expect("可监听");
    let peer = garbler(listener, "not-json");
    let mut exec = ExecLink::new(&path);
    assert!(matches!(
        exec.ask_within("disk.status", TRACE, FAST),
        Err(State::Slow)
    ));
    // 等对端退出（读到 EOF），死套接字才能被守护的绑定路径回收重绑。
    peer.join().expect("假对端退出");
    serve_at(&path);
    let answered = exec.ask("disk.status", TRACE).expect("重绑后必有应答");
    assert_eq!(answered.trace, TRACE);
    fs::remove_dir_all(&dir).expect("清理");
}

#[test]
fn an_answer_with_a_foreign_trace_is_slow() {
    let dir = scratch("foreign");
    let path = dir.join("exec.sock");
    let listener = UnixListener::bind(&path).expect("可监听");
    // 用应答帧自己的序列化侧伪造一条全零追踪号的应答。
    let forged = Answer {
        trace: "0".repeat(32),
        status: "ok",
        errno: 0,
        code: Some(0),
        advice: "",
        reason: None,
        approval: None,
        stdout: "",
        stdout_cut: false,
        stderr: "",
        stderr_cut: false,
    };
    let line = serde_json::to_string(&forged).expect("伪造应答可编码");
    let peer = garbler(listener, &line);
    let mut exec = ExecLink::new(&path);
    assert!(matches!(
        exec.ask_within("disk.status", TRACE, FAST),
        Err(State::Slow)
    ));
    peer.join().expect("假对端退出");
    fs::remove_dir_all(&dir).expect("清理");
}

#[test]
fn repeated_asks_reuse_one_connection() {
    let dir = scratch("reuse");
    let path = dir.join("exec.sock");
    let listener = UnixListener::bind(&path).expect("可监听");
    let counter = Arc::new(AtomicUsize::new(0));
    let seen = counter.clone();
    let peer = thread::spawn(move || {
        let Ok((stream, _)) = listener.accept() else {
            return;
        };
        seen.fetch_add(1, Ordering::SeqCst);
        // 真守护的连接处理：循环读帧应答，EOF 才结束。
        let _ = daemon::exchange(&stream);
    });
    let mut exec = ExecLink::new(&path);
    let first = exec.ask("no.such.action", TRACE).expect("第一条");
    assert_eq!(first.status, "unsupported");
    let second = exec.ask("no.such.action", TRACE).expect("第二条");
    assert_eq!(second.status, "unsupported");
    drop(exec);
    peer.join().expect("对端随断开退出");
    assert_eq!(counter.load(Ordering::SeqCst), 1, "两条请求共用一条连接");
    fs::remove_dir_all(&dir).expect("清理");
}

#[test]
fn construction_does_not_touch_the_socket() {
    let dir = scratch("construct");
    let path = dir.join("absent.sock");
    let started = Instant::now();
    let exec = ExecLink::new(&path);
    assert!(
        started.elapsed() < Duration::from_millis(20),
        "构造不做 I/O"
    );
    assert_eq!(exec.state(), State::Unknown);
    assert_eq!(exec.status(), None);
    assert!(!path.exists(), "构造不应在盘上留下任何东西");
    fs::remove_dir_all(&dir).expect("清理");
}
