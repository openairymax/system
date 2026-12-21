// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// boot-ime 守护进程
//
// 一条连接一个会话：accept 之后读到的第一帧必须是 `open`，会话标识取自
// 这一帧；连接断开就丢弃会话，下一次连接重新建一个。这样「断连可恢复」
// 不依赖守护进程记住客户端是谁——客户端按 seq 重放未提交按键，新会话从
// last=0 开始，重放的帧自然继续生效。
//
// 每个连接独立一个线程：卡住的客户端只会占住自己的线程，不会让其他连接
// 连不上。词典只读共享，线程之间没有可变状态。
//
// 帧损坏（超长、非法 JSON、未知消息、字段与类别不符、按键非法、下标越界）
// 一律断开当前连接，不猜、不纠正、不截断。守护进程继续 accept，下一次
// 连接从 `open` 重新开始——这正是「拒绝一帧」与「守护进程不可用」的区别。
//
// 状态串按 §14.6：词典缺失在启动时打一次 `ime=no-dict`；单次按键处理超过
// SLOW_MS 打 `ime=slow`，两者都不改变结果。守护进程自身的启动与拒绝走
// `AIRYMAX-IME` 前缀，便于在 journal 里与状态栏串区分。`ime=no-dict` 另写
// 一份到套接字旁的词典状态文件（[`dict_state`]）：journal 只有 root 能翻，
// 会话状态栏要的是同一次开机里可读的一行字。
//
// 绑定撞上 EADDRINUSE 时不按「路径存在即失败」处理：崩溃或被杀留下的套接字
// 文件会让重启一直卡在这里，被 start-limit 打进 failed。这里用一次 connect
// 区分两种情况——连接被拒说明没人监听，删掉重绑；连得上说明另一个实例在
// 服务，仍然拒绝启动。非套接字文件一律不删。
//
// SSoT: 0.0.5 方案 §14.6、§17.16.2 C3-09；本 crate 的 SPEC.md §5.2。
// ===========================================================================

//! socket 生命周期与按连接会话。

use std::fs;
use std::io::{self, BufReader};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::dict::Dictionary;
use crate::ipc::{self, IpcError, Msg, SLOW_MS};
use crate::reply::{self, Reply};
use crate::session::{Effect, Session};

/// 守护进程默认监听的套接字；与 boot-ime.service 的 RuntimeDirectory 一致。
pub const SOCKET: &str = "/run/airy/ime.sock";

/// 已绑定的守护进程；`serve` 之后只负责 accept 与派生连接线程。
pub struct Daemon {
    listener: UnixListener,
    path: PathBuf,
}

impl Daemon {
    /// 在 `path` 上监听；活实例占着路径时拒绝，残留死套接字回收后重绑。
    ///
    /// 判据不是「文件存在」而是「有没有人在听」：见 [`run_sock::bind`]。
    pub fn at(path: &Path) -> io::Result<Self> {
        let listener = run_sock::bind(path)?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
        })
    }

    /// 监听的套接字路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 把本次装载的词典状态写到套接字旁，供会话状态栏识别 `ime=no-dict`。
    ///
    /// 这条降级原本只写在 journal 里，界面读不到；套接字旁留一行字，
    /// 不改动任何线上帧，也不要求客户端去读进程的日志。
    pub fn announce(&self, dict: &Dictionary) -> io::Result<()> {
        let path = dict_state(&self.path);
        let temp = path.with_extension("new");
        let word = if dict.is_empty() { "no-dict" } else { "ready" };
        fs::write(&temp, format!("{word}\n"))?;
        fs::rename(&temp, &path)
    }

    /// 接受连接直到监听套接字出错；每个连接交给独立线程。
    pub fn serve(&self, dict: Arc<Dictionary>) -> io::Result<()> {
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => spawn_conn(Arc::clone(&dict), stream),
                Err(error) => {
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
        }
    }
}

/// 独立线程接管一条连接。
fn spawn_conn(dict: Arc<Dictionary>, stream: UnixStream) {
    thread::spawn(move || handle(stream, &dict));
}

/// 词典状态文件：与套接字同目录，客户端据此认出 `ime=no-dict`。
pub fn dict_state(socket: &Path) -> PathBuf {
    socket.with_extension("dict")
}

/// 服务一条连接：首帧必须是 `open`，之后逐帧推进并写回应答。
///
/// 返回即表示该连接已结束；调用方（[`Daemon::serve`] 的连接线程）不关心
/// 结束原因，下一个连接会重新建立会话。
pub fn handle(stream: UnixStream, dict: &Dictionary) {
    let outcome = match stream.try_clone() {
        Ok(clone) => drive(clone, stream, dict),
        Err(error) => Err(IpcError::Io(error)),
    };
    match outcome {
        Ok(()) | Err(IpcError::Eof) => {}
        Err(error) => eprintln!("AIRYMAX-IME reject reason={error}"),
    }
}

/// 单帧推进：建会话、应用、写应答；返回 `false` 表示这条连接应当结束。
fn step<'d>(
    frame: &ipc::Frame,
    session: &mut Option<Session<'d>>,
    dict: &'d Dictionary,
    output: &mut UnixStream,
) -> Result<bool, IpcError> {
    if !open_if_needed(session, dict, frame) {
        return Ok(false);
    }
    let Some(sess) = session.as_mut() else {
        return Ok(false);
    };
    let started = Instant::now();
    let effect = match sess.apply(frame) {
        Ok(effect) => effect,
        Err(error) => {
            eprintln!("AIRYMAX-IME reject reason={error}");
            return Ok(false);
        }
    };
    log_slow(frame, started);
    let reply = Reply::of(sess.id(), frame.seq, &effect);
    reply::write(output, &reply)?;
    Ok(effect != Effect::Closed)
}

/// 实际的帧循环；把读写分开以便同时借用。
fn drive(input: UnixStream, mut output: UnixStream, dict: &Dictionary) -> Result<(), IpcError> {
    let mut reader = BufReader::new(input);
    let mut session: Option<Session<'_>> = None;
    loop {
        let frame = ipc::read(&mut reader)?;
        if !step(&frame, &mut session, dict, &mut output)? {
            return Ok(());
        }
    }
}

/// 首帧必须是 `open`；返回 `false` 表示这条连接应当结束（原因已打印）。
fn open_if_needed<'d>(
    session: &mut Option<Session<'d>>,
    dict: &'d Dictionary,
    frame: &ipc::Frame,
) -> bool {
    if session.is_some() {
        return true;
    }
    if frame.msg != Msg::Open {
        eprintln!(
            "AIRYMAX-IME reject reason=first-frame msg={}",
            frame.msg.name()
        );
        return false;
    }
    match Session::open(dict, frame.session.clone()) {
        Ok(opened) => {
            *session = Some(opened);
            true
        }
        Err(error) => {
            eprintln!("AIRYMAX-IME reject reason={error}");
            false
        }
    }
}

/// 单次按键处理超过 `SLOW_MS` 时记一条状态串；不影响结果。
fn log_slow(frame: &ipc::Frame, started: Instant) {
    if frame.msg != Msg::Key {
        return;
    }
    let spent = started.elapsed();
    if spent >= Duration::from_millis(SLOW_MS) {
        eprintln!("ime=slow ms={}", spent.as_millis());
    }
}
