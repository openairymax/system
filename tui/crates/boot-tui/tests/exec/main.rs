// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 执行面客户端的线上用例（A3-01、A3-04）
//
// 全部对着真实协议形态跑：正常用例起真守护（daemon::bind + serve），链路
// 故障用例用最小假对端（accept 后写一行坏数据或伪造追踪号）。动作级失败
// 只做结构断言：注册表动作在开发机上指向的二进制未必存在，状态值随环境，
// 不在用例里钉死。
// ===========================================================================

//! boot-tui 对 exec.sock 的客户端行为。

use std::fs;
use std::io::{BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use airy_tui_exec::daemon;
use airy_tui_exec::exec::{self, Request};
use airy_tui_exec::normalize::Outcome;
use airy_tui_exec::proto::Answer;
use boot_tui::exec_link::{ExecLink, ExecReply, State};
use boot_tui::frame::App;
use boot_tui::input::{
    Api, InputSource, KeyAction, KeyEvent, Mods, MonoTime, RawBody, RawEvent, SourceKind, TraceId,
    Trust, KEY_ENTER,
};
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
        status: "ok".to_owned(),
        errno: 0,
        code: Some(0),
        advice: String::new(),
        reason: None,
        approval: None,
        stdout: String::new(),
        stdout_cut: false,
        stderr: String::new(),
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

// === A3-02：执行面 UI 接线的端到端用例 ===
//
// 从真意图入口或结构化事件进确认框，确认后的请求由用例扮演的执行线程
// 打到真守护上，回显与降级按会话流的实际屏面文本断言。

/// 一条执行类意图行；`constraints` 直接拼进尾部。
fn intent_line(action: &str, constraints: &str) -> String {
    format!(
        r#"{{"schema":"airy.intent/1","trace_id":"{TRACE}","ts":"2026-11-17T10:02:11+08:00","source":{{"kind":"api","device":"sock"}},"trust":{{"level":"T1","principal":"uid:1000"}},"session":{{"mode":"tui","id":"s-1"}},"payload":{{"kind":"structured","structured":{{"action":"{action}"}}}}{constraints}}}"#
    )
}

/// 一条 C3 来源的结构化意图事件；追踪号取自意图 JSON 本身。
fn structured_event(action: &str) -> RawEvent {
    let value = serde_json::from_str(&intent_line(action, "")).expect("意图可解析");
    RawEvent {
        trace_id: TraceId([0x11; 16]),
        source: SourceKind::Api,
        trust: Trust::T1,
        at: MonoTime(0),
        body: RawBody::Structured(value),
    }
}

/// 一枚按下键。
fn key(code: u16) -> RawEvent {
    RawEvent {
        trace_id: TraceId([0; 16]),
        source: SourceKind::Key,
        trust: Trust::T1,
        at: MonoTime(0),
        body: RawBody::Key(KeyEvent {
            code,
            mods: Mods::default(),
            action: KeyAction::Press,
        }),
    }
}

/// 整屏文本，供断言。
fn screen(app: &App) -> String {
    String::from_utf8_lossy(app.bytes()).into_owned()
}

/// 把几行意图写进真入口并等事件全部浮出；超时按已收到的继续。
fn intake(api: &mut Api, path: &Path, lines: &[&str]) -> Vec<RawEvent> {
    let mut stream = UnixStream::connect(path).expect("客户端可连入口");
    for line in lines {
        writeln!(stream, "{line}").expect("可写");
    }
    stream.flush().expect("可冲刷");
    let mut got = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(500);
    while got.len() < lines.len() && Instant::now() < deadline {
        got.extend(api.drain(8).expect("入口恒可读"));
        if got.len() < lines.len() {
            thread::sleep(Duration::from_millis(10));
        }
    }
    got
}

#[test]
fn a_structured_intent_confirms_then_the_answer_lands_with_its_columns() {
    let dir = scratch("ui-confirm");
    let exec_path = dir.join("exec.sock");
    serve_at(&exec_path);
    let input_path = dir.join("input.sock");
    let mut api = Api::at(&input_path).expect("入口可建");
    let mut app = App::new(100, 30);

    // 意图经真入口进来，确认框带动作名上屏。
    let got = intake(&mut api, &input_path, &[&intent_line("disk.status", "")]);
    app.step(&got);
    app.draw();
    let seen = screen(&app);
    assert!(seen.contains("确认执行"), "确认框应上屏：{seen}");
    assert!(seen.contains("disk.status"));

    // Enter 确认：请求成对取出，会话流记下提交与追踪号。
    app.step(&[key(KEY_ENTER)]);
    assert_eq!(
        app.take_asks(),
        vec![("disk.status".to_owned(), TRACE.to_owned())]
    );

    // 执行线程的角色：直接对真守护发一次 ask，回执按帧回显。
    let mut link = ExecLink::new(&exec_path);
    let answered = link.ask("disk.status", TRACE).expect("守护必有应答");
    let status_row = format!("状态 {} · 返回码 {}", answered.status, answered.errno);
    let advice_row = format!("建议 {}", answered.advice);
    let has_output = !answered.stdout.is_empty() || !answered.stderr.is_empty();
    app.exec_reply(ExecReply {
        action: "disk.status".to_owned(),
        outcome: Ok(answered),
    });
    app.draw();
    let seen = screen(&app);
    assert!(
        seen.contains("已提交（追踪 9f2c1b7e…）"),
        "提交应可见：{seen}"
    );
    // 动作级结果随环境（开发机上注册表指向的依赖未必存在），按真实应答
    // 断言回显忠实；三列的固定形态由 lib 用例钉死。
    assert!(seen.contains(&status_row), "状态列应上屏：{seen}");
    assert!(seen.contains(&advice_row), "建议列应上屏：{seen}");
    if has_output {
        assert!(seen.contains("输出："), "输出应上屏：{seen}");
    }
    fs::remove_dir_all(&dir).expect("清理");
}

#[test]
fn an_unsupported_action_echoes_the_failure_columns() {
    let dir = scratch("ui-unsupported");
    let exec_path = dir.join("exec.sock");
    serve_at(&exec_path);
    let mut app = App::new(100, 30);
    app.step(&[structured_event("no.such.action")]);
    app.step(&[key(KEY_ENTER)]);
    let mut link = ExecLink::new(&exec_path);
    let answered = link.ask("no.such.action", TRACE).expect("拒绝也是应答");
    assert_eq!(answered.status, "unsupported");
    app.exec_reply(ExecReply {
        action: "no.such.action".to_owned(),
        outcome: Ok(answered),
    });
    app.draw();
    let seen = screen(&app);
    assert!(seen.contains("状态 unsupported"), "拒绝态应上屏：{seen}");
    assert!(seen.contains("建议"), "拒绝也带建议列：{seen}");
    fs::remove_dir_all(&dir).expect("清理");
}

#[test]
fn a_dead_link_marks_the_status_bar_and_names_itself() {
    let dir = scratch("ui-dead");
    let exec_path = dir.join("absent.sock");
    let mut app = App::new(100, 30);
    app.step(&[structured_event("disk.status")]);
    app.step(&[key(KEY_ENTER)]);
    let mut link = ExecLink::new(&exec_path);
    let state = match link.ask("disk.status", TRACE) {
        Err(state) => state,
        Ok(_) => panic!("链路应故障"),
    };
    app.exec_reply(ExecReply {
        action: "disk.status".to_owned(),
        outcome: Err(state),
    });
    app.draw();
    let seen = screen(&app);
    assert!(seen.contains("exec=unavailable"), "状态栏应标降级：{seen}");
    assert!(
        seen.contains("执行面链路降级：exec=unavailable"),
        "会话流应写明降级原因：{seen}"
    );
    fs::remove_dir_all(&dir).expect("清理");
}

// === A3-04：真守护的慢执行样本 ===
//
// A3-01 的慢路径只由假对端触发（裸监听、伪造应答），验的是帧层分档；这里
// 让真守护跑一条真动作、只把耗时拉到预算之外，降级与恢复全程走生产的
// 读帧、执行与归约路径。执行器由守护注入，解析与审计仍是同一条。

/// 慢执行器：先等过客户端预算，再按生产路径拉起真入口并归约。
fn slow(req: &Request) -> Outcome {
    thread::sleep(SLOW);
    exec::run(req)
}

/// 慢样本地动作耗时；比客户端预算宽出数倍，时序断言留足调度余量。
const SLOW: Duration = Duration::from_millis(500);

/// 慢路径用例的客户端预算；只在该组用例里收短，不碰生产口径。
const TIGHT: Duration = Duration::from_millis(100);

/// 起一个注入慢执行器的真守护。
fn serve_slow(path: &Path) {
    let listener = daemon::bind(path).expect("守护可绑定");
    thread::spawn(move || {
        let _ = daemon::serve_with(listener, slow);
    });
}

#[test]
fn a_real_daemon_running_past_the_budget_is_slow() {
    let dir = scratch("real-slow");
    let path = dir.join("exec.sock");
    serve_slow(&path);
    let mut exec = ExecLink::new(&path);
    let started = Instant::now();
    let outcome = exec.ask_within("disk.status", TRACE, TIGHT);
    let elapsed = started.elapsed();
    assert!(matches!(outcome, Err(State::Slow)), "真守护超预算应判慢");
    assert_eq!(exec.state(), State::Slow);
    assert_eq!(exec.status(), Some("slow"));
    assert!(elapsed >= TIGHT, "至少等满预算：{elapsed:?}");
    assert!(
        elapsed < SLOW - Duration::from_millis(100),
        "不应拖到动作跑完：{elapsed:?}"
    );
    fs::remove_dir_all(&dir).expect("清理");
}

#[test]
fn a_slow_real_daemon_keeps_serving_and_the_next_ask_recovers() {
    let dir = scratch("real-slow-retry");
    let path = dir.join("exec.sock");
    serve_slow(&path);
    let mut exec = ExecLink::new(&path);
    assert!(matches!(
        exec.ask_within("disk.status", TRACE, TIGHT),
        Err(State::Slow)
    ));
    // 上一条连接被客户端丢弃时，守护侧仍在跑；新连接由新线程接住，
    // 监听循环不被慢动作占住。
    let answered = exec.ask("disk.status", TRACE).expect("重连后必有应答");
    assert_eq!(answered.trace, TRACE, "追踪号原样带回");
    assert_eq!(exec.state(), State::Ready);
    fs::remove_dir_all(&dir).expect("清理");
}
