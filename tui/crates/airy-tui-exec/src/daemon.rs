// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 执行面守护
//
// 套接字路径由 systemd 建好目录、本进程 bind 后再把权限收到 0660：属主与
// 属组可读写，其他用户连不上。单元以 root 属主、amuser 属组运行，于是
// amuser 能连、也能被审计行记到真实 uid。
//
// 每条连接一个线程，收到一行处理一行，应答后继续等下一行。审计行走
// stderr，由 journald 收集——协议级拒绝与执行失败都留一行，所以「被拒绝」
// 也是可归因的事实，而不是一段静默。
//
// 不删除已存在的普通文件，但会回收残留套接字：bind 撞上 EADDRINUSE 时先
// connect 探测，被拒说明上次进程留下的死文件，删掉重绑；连得上说明另一个
// 实例在服务，仍然拒绝启动。非套接字路径不删。
//
// SSoT: 0.0.5 §14.9、§17.16.2 C3-06、C3-09；30-interfaces/11-input-ingress.md §5.1。
// ===========================================================================

//! 执行面守护：套接字绑定、按连接读取与审计落行。

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::ExitCode;
use std::thread;

use rustix::net::sockopt::socket_peercred;

use crate::exec;
use crate::proto::{self, Exchange, MAX_FRAME};

/// 套接字权限：属主与属组可读写，其他用户无权限。
const MODE: u32 = 0o660;

/// 绑定固定路径并收紧权限；活实例占用时拒绝，残留死套接字回收后重绑。
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    let listener = run_sock::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(MODE))?;
    Ok(listener)
}

/// 接受连接直到监听套接字出错；每条连接一个线程。
pub fn serve(listener: UnixListener) -> io::Result<()> {
    serve_with(listener, exec::run)
}

/// 以指定执行器进入监听循环；帧处理、权限与审计路径与 [`serve`] 同一条。
pub fn serve_with(listener: UnixListener, runner: proto::Runner) -> io::Result<()> {
    for stream in listener.incoming() {
        let stream = stream?;
        thread::spawn(move || {
            let _ = exchange_with(&stream, runner);
        });
    }
    Ok(())
}

/// 在一条连接上逐行处理请求；读到 EOF 或 I/O 失败即结束。
pub fn exchange(stream: &UnixStream) -> io::Result<()> {
    exchange_with(stream, exec::run)
}

/// 以指定执行器在一条连接上逐行处理请求；读帧与应答写回与 [`exchange`] 同一条。
pub fn exchange_with(stream: &UnixStream, runner: proto::Runner) -> io::Result<()> {
    let principal = principal_of(stream);
    let mut writer = stream;
    let mut reader = BufReader::new(stream);
    while pump(&mut reader, &mut writer, &principal, runner)? {}
    Ok(())
}

/// 读一帧并应答；返回是否继续读下一帧。
///
/// 无换行的半帧一律丢弃：客户端要么写完整一行，要么等下一次连接；把半帧
/// 当请求解析会让「超长」与「断在半路」混成同一种结果。编码非法同样只回
/// 一次拒绝就断开——后续字节已经无法按文本解释。
fn pump<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    principal: &str,
    runner: proto::Runner,
) -> io::Result<bool> {
    let mut line = Vec::new();
    let got = reader
        .take(MAX_FRAME as u64 + 1)
        .read_until(b'\n', &mut line)?;
    if got == 0 {
        return Ok(false);
    }
    let Some(body) = line.strip_suffix(b"\n") else {
        if line.len() > MAX_FRAME {
            send(writer, proto::refuse("oversize", principal))?;
        }
        return Ok(false);
    };
    answer(writer, body, principal, runner)
}

/// 对一帧正文解码并应答；非法编码只回一次拒绝即断开。
fn answer<W: Write>(
    writer: &mut W,
    body: &[u8],
    principal: &str,
    runner: proto::Runner,
) -> io::Result<bool> {
    match std::str::from_utf8(body) {
        Ok(text) => {
            send(writer, proto::handle_with(text, principal, runner))?;
            Ok(true)
        }
        Err(_) => {
            send(writer, proto::refuse("encoding", principal))?;
            Ok(false)
        }
    }
}

/// 取对端凭据作为审计主体；读不到时写 `uid:?`，不猜。
fn principal_of(stream: &UnixStream) -> String {
    socket_peercred(stream).map_or_else(
        |_| "uid:?".to_owned(),
        |cred| format!("uid:{}", cred.uid.as_raw()),
    )
}

/// 回写一行应答并落一行审计。
fn send<W: Write>(writer: &mut W, exchange: Exchange) -> io::Result<()> {
    writeln!(writer, "{}", exchange.answer)?;
    eprintln!("{}", exchange.audit);
    Ok(())
}

/// 进程入口：绑定固定路径并进入监听循环。
pub fn run() -> ExitCode {
    let path = Path::new(proto::SOCKET);
    match bind(path).and_then(serve) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("airy-tui-exec：{} 无法提供服务：{err}", path.display());
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// 独立临时目录；并行用例之间不共享套接字。
    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("airy-exec-bind-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    /// 回收后重绑的套接字仍要收紧到 0660：回收走的是同一条 bind 路径。
    #[test]
    fn stale_socket_is_rebound_with_mode() {
        let dir = scratch("stale");
        let path = dir.join("exec.sock");
        drop(UnixListener::bind(&path).expect("先留下残留套接字"));
        let listener = bind(&path).expect("残留套接字应被回收后重绑");
        let mode = fs::metadata(&path)
            .expect("套接字仍在")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, MODE);
        drop(listener);
        fs::remove_dir_all(&dir).expect("清理");
    }
}
