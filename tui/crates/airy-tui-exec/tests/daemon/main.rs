// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 执行面守护的线上用例
//
// 在真实 Unix 套接字上驱动 `daemon::exchange`：客户端只发动作名与追踪号，
// 守护按注册表查实参。这里验证的是「没有参数通道」这一结构性质——未知动
// 作、注入形状的动作名、坏 JSON、坏追踪号与超长帧都必须被显式拒绝，且拒
// 绝不依赖字符串转义是否写得全。
//
// 注入形状的用例故意覆盖 `;`、`$()`、反引号、换行、NUL、Unicode 同形字符
// 与路径穿越：如果实参来自客户端，这些形状就得靠转义来挡；既然实参来自
// 注册表，它们退化成普通的未知名字，不需要任何转义规则。超长帧由单独的
// 用例覆盖，七类形状都必须先被拒绝，才轮得到注册表查表。
// ===========================================================================

//! exec.sock 的协议负例。

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};

use airy_tui_exec::daemon;
use airy_tui_exec::proto::MAX_FRAME;

/// 合法追踪号。
const TRACE: &str = "9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b40";

/// 每个用例独占一个临时路径。
fn stage(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("airy-exec-{}-{name}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

/// 建立一对已连通的套接字，守护一侧在线程里跑。
fn pair(path: &Path) -> (UnixStream, JoinHandle<()>) {
    let listener = UnixListener::bind(path).expect("绑定临时套接字");
    let client = UnixStream::connect(path).expect("连接守护");
    let server = listener.accept().expect("接受连接").0;
    let worker = thread::spawn(move || {
        daemon::exchange(&server).expect("交换成功");
    });
    (client, worker)
}

/// 构造请求帧；动作名按 JSON 规则转义，保证送进去的是一个名字而不是坏 JSON。
fn frame(action: &str, trace: &str) -> String {
    let action = action
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
        .replace('\u{0}', "\\u0000");
    format!(r#"{{"action":"{action}","trace":"{trace}"}}"#)
}

/// 发一行、读一行。
///
/// 超长帧的契约是「先拒绝再关闭」：守护读满上限即回拒绝并断开，写端在
/// 断开后可能命中 EPIPE。这是预期路径而非失败——拒绝应答已在断开前写入
/// 读方向，仍按读取结果断言。
fn ask(client: &UnixStream, line: &str) -> String {
    let mut writer = client;
    if let Err(err) = writeln!(writer, "{line}") {
        assert!(
            line.len() > MAX_FRAME && err.kind() == std::io::ErrorKind::BrokenPipe,
            "写请求: {err}"
        );
    }
    let mut reader = BufReader::new(client);
    let mut answer = String::new();
    reader.read_line(&mut answer).expect("读应答");
    answer
}

/// 断言应答状态串，并回收守护线程与临时文件。
fn expect_status(
    path: &Path,
    client: UnixStream,
    worker: JoinHandle<()>,
    line: &str,
    status: &str,
) {
    let answer = ask(&client, line);
    assert!(answer.contains(status), "{line} → {answer}");
    drop(client);
    worker.join().expect("守护线程");
    let _ = std::fs::remove_file(path);
}

#[test]
fn unknown_action_is_refused() {
    let path = stage("unknown");
    let (client, worker) = pair(&path);
    let line = frame("disk.grow", TRACE);
    expect_status(&path, client, worker, &line, r#""status":"unsupported""#);
}

#[test]
fn injection_shaped_action_names_are_unknown() {
    let names = [
        "disk.status; rm -rf /",
        "disk.status$(id)",
        "disk.status`id`",
        "disk.status\nrm -rf /",
        "disk.status\u{0}x",
        "disk.status；rm -rf /",
        "ｄｉｓｋ．ｓｔａｔｕｓ",
        "../../disk.status",
    ];
    for (index, name) in names.iter().enumerate() {
        let path = stage(&format!("inject-{index}"));
        let (client, worker) = pair(&path);
        let line = frame(name, TRACE);
        expect_status(&path, client, worker, &line, r#""status":"unsupported""#);
    }
}

#[test]
fn malformed_trace_is_refused() {
    let path = stage("trace");
    let (client, worker) = pair(&path);
    let line = frame("disk.status", "not-hex");
    expect_status(&path, client, worker, &line, r#""status":"invalid""#);
}

#[test]
fn malformed_frame_is_refused() {
    let path = stage("json");
    let (client, worker) = pair(&path);
    expect_status(
        &path,
        client,
        worker,
        r#"{"action":"#,
        r#""status":"invalid""#,
    );
}

#[test]
fn extra_fields_are_refused() {
    let path = stage("extra");
    let (client, worker) = pair(&path);
    let line = format!(r#"{{"action":"disk.status","trace":"{TRACE}","argv":["x"]}}"#);
    expect_status(&path, client, worker, &line, r#""status":"invalid""#);
}

#[test]
fn oversize_frame_is_refused_then_closed() {
    let path = stage("oversize");
    let (client, worker) = pair(&path);
    let line = format!(r#"{{"action":"{}"#, "x".repeat(MAX_FRAME));
    let answer = ask(&client, &line);
    assert!(answer.contains(r#""status":"invalid""#), "{answer}");
    drop(client);
    worker.join().expect("守护线程");
    let _ = std::fs::remove_file(&path);
}
