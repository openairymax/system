// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 输入法客户端（N-03 消费侧，C3-03）
//
// 与 boot-ime 守护之间只走 Unix socket 上的 JSON Lines：帧模型、会话与
// seq 全部复用 boot-ime 的 ipc/reply，客户端不另写一份字段表。协议要求
// 首帧必须是 open，一条连接只承载一个会话；断连会丢会话，重连后由守护
// 按 seq 重放未提交按键，因此这里的 seq 只递增、不回绕。
//
// 连接是惰性的：构造不碰 socket，首帧上屏的耗时与 IME 是否在跑无关。
// 第一次真正用到输入法时才 probe，并把结果收敛为三态——
//   · Ready：open 得到 idle，后续请求照常收发；
//   · Missing：socket 不存在或无人监听，按键按普通字符继续走；
//   · Slow：对端接受连接却不在 READ_MS 内应答，或应答与请求对不上。
// Missing 与 Slow 都是显式降级，不重试、不阻塞：下一次按键再探一次，
// 守护恢复后自然回到 Ready。慢与缺失的阈值来自 boot-ime 的观测口径，
// 本模块不重新发明数字。
//
// SSoT: 0.0.5 方案 §14.6；boot-ime/SPEC.md §5.2。
// ===========================================================================

//! 输入法客户端：惰性连接、三态降级、按 seq 对齐应答。

use std::path::PathBuf;
use std::time::Duration;

use boot_ime::ipc::{self, Frame, Msg};
use boot_ime::reply::{self, Outcome};

use super::link::{Client, Trouble};

/// 建立连接后等待 open 应答的毫秒数；与守护的慢阈值同量级。
pub const CONNECT_MS: u64 = 50;

/// 单次请求等待应答的毫秒数；超时即降级为 [`State::Slow`]。
pub const READ_MS: u64 = 50;

/// 客户端三态；任何非 Ready 状态都不阻断按键。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    /// 尚未探测，或已关闭连接。
    Unknown,
    /// 已建立会话并可收发。
    Ready,
    /// socket 不存在或无人监听。
    Missing,
    /// 对端无应答或应答与请求对不上。
    Slow,
}

/// 输入法客户端；持有连接与最后一个已发送的序号。
pub struct Ime {
    core: Client<State>,
}

impl Ime {
    /// 只记下地址与会话名，不做任何 I/O，也不解析环境变量。
    pub fn new(path: impl Into<PathBuf>, session: impl Into<String>) -> Self {
        Self {
            core: Client::new(path, session, State::Unknown),
        }
    }

    /// 当前状态；未探测过时为 [`State::Unknown`]。
    pub fn state(&self) -> State {
        self.core.state()
    }

    /// 探测一次：连上并完成 open 才回到 Ready。
    pub fn probe(&mut self) -> State {
        self.core.probe(State::Ready, |core| {
            core.attach(Duration::from_millis(READ_MS)).map_err(grade)?;
            handshake(core)
        })
    }

    /// 送一个键；返回守护给出的组合结果，降级时为 `None`。
    pub fn key(&mut self, text: impl Into<String>) -> Option<Outcome> {
        self.request(Msg::Key, Some(text.into()), None)
    }

    /// 选中第几号候选。
    pub fn select(&mut self, index: u8) -> Option<Outcome> {
        self.request(Msg::Select, None, Some(index))
    }

    /// 提交当前组合；只有 commit 应答才返回文本。
    pub fn commit(&mut self) -> Option<String> {
        match self.request(Msg::Commit, None, None)? {
            Outcome::Commit(text) => Some(text),
            _ => None,
        }
    }

    /// 清空未提交组合。
    pub fn reset(&mut self) -> Option<Outcome> {
        self.request(Msg::Reset, None, None)
    }

    /// 结束会话；无论守护是否应答都丢弃连接。
    pub fn close(&mut self) {
        let _ = self.request(Msg::Close, None, None);
        self.core.reset(State::Unknown);
    }

    /// 发一帧并读回应答；序号在发送前递增，open 固定为 0。
    fn request(&mut self, msg: Msg, key: Option<String>, index: Option<u8>) -> Option<Outcome> {
        if self.probe() != State::Ready {
            return None;
        }
        let seq = self.core.next();
        let session = self.core.session.clone();
        let mut frame = Frame::new(session.clone(), seq, msg);
        frame.key = key;
        frame.index = index;
        let link = self.core.link()?;
        let got = match ipc::write(&mut link.stream, &frame) {
            Ok(()) => reply::read(&mut link.reader),
            Err(_) => return self.drop_link(),
        };
        match got {
            Ok(reply) if reply.session == session && reply.seq == seq => Some(reply.outcome),
            _ => self.drop_link(),
        }
    }

    /// 协议或 I/O 出错：丢连接、落到 Slow，下一次按键再探。
    fn drop_link<T>(&mut self) -> Option<T> {
        self.core.cut();
        self.core.mark(State::Slow);
        None
    }
}

/// 发 open 并校验应答：会话名与序号原样回来、结果必须是 idle。
///
/// IME 的序号从 0 起算，首帧 open 就用 0；语音网关从 1 起算，两者不同。
fn handshake(core: &mut Client<State>) -> Result<(), State> {
    let seq = core.seq;
    let session = core.session.clone();
    let frame = Frame::new(session.clone(), seq, Msg::Open);
    let link = core.link().ok_or(State::Slow)?;
    ipc::write(&mut link.stream, &frame).map_err(|_| State::Slow)?;
    let reply = reply::read(&mut link.reader).map_err(|_| State::Slow)?;
    let ours = reply.session == session && reply.seq == seq;
    if ours && reply.outcome == Outcome::Idle {
        core.settle(seq);
        Ok(())
    } else {
        Err(State::Slow)
    }
}

/// 连接失败的分档：没有 socket／没人监听算缺失，其余等待类算超时。
fn grade(trouble: Trouble) -> State {
    match trouble {
        Trouble::Missing => State::Missing,
        Trouble::Slow => State::Slow,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boot_ime::reply::Reply;
    use std::io::BufReader;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::thread;
    use std::time::Instant;

    use super::super::link::TICK;

    static NEXT: AtomicU32 = AtomicU32::new(1);

    /// 每次用不同的临时 socket，避免并行测试互相抢地址。
    fn sock(tag: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "boot-tui-ime-{}-{}-{tag}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    fn answer(frame: &Frame) -> Outcome {
        match frame.msg {
            Msg::Open | Msg::Reset => Outcome::Idle,
            Msg::Key => Outcome::Composing {
                keys: frame.key.clone().unwrap_or_default(),
                candidates: vec!["中".to_string()],
                picked: 0,
            },
            Msg::Commit => Outcome::Commit("中".to_string()),
            Msg::Close => Outcome::Closed,
            Msg::Select => Outcome::Composing {
                keys: "z".to_string(),
                candidates: vec!["中".to_string()],
                picked: 0,
            },
        }
    }

    /// 一个按契约应答的假守护；收到 close 或对端关闭即退出。
    fn serve(listener: UnixListener) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let Ok(mut writer) = stream.try_clone() else {
                return;
            };
            let mut reader = BufReader::new(stream);
            while let Ok(frame) = ipc::read(&mut reader) {
                let reply = Reply::new(frame.session.clone(), frame.seq, answer(&frame));
                if reply::write(&mut writer, &reply).is_err() {
                    return;
                }
                if frame.msg == Msg::Close {
                    return;
                }
            }
        })
    }

    #[test]
    fn ready_roundtrip_follows_the_reply_contract() {
        let path = sock("ready");
        let listener = UnixListener::bind(&path).expect("可监听");
        let server = serve(listener);
        let mut ime = Ime::new(&path, "s-1");
        assert_eq!(ime.state(), State::Unknown, "构造不做 I/O");
        assert_eq!(ime.probe(), State::Ready);
        assert_eq!(
            ime.key("z"),
            Some(Outcome::Composing {
                keys: "z".to_string(),
                candidates: vec!["中".to_string()],
                picked: 0,
            })
        );
        assert_eq!(ime.commit(), Some("中".to_string()));
        ime.close();
        server.join().expect("假守护退出");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn missing_socket_degrades_without_blocking() {
        let path = sock("missing");
        let mut ime = Ime::new(&path, "s-2");
        let started = Instant::now();
        assert_eq!(ime.probe(), State::Missing);
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "缺失必须快速返回"
        );
        assert_eq!(ime.key("z"), None, "降级后按键继续走普通字符");
        assert_eq!(ime.state(), State::Missing);
    }

    #[test]
    fn silent_daemon_times_out_and_keeps_serving() {
        let path = sock("silent");
        let listener = UnixListener::bind(&path).expect("可监听");
        let server = thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            thread::sleep(Duration::from_millis(250));
            drop(stream);
        });
        let mut ime = Ime::new(&path, "s-3");
        let started = Instant::now();
        assert_eq!(ime.probe(), State::Slow);
        let waited = started.elapsed();
        assert!(
            waited + TICK >= Duration::from_millis(READ_MS),
            "必须等满读超时（实际 {waited:?}）"
        );
        assert!(waited < Duration::from_millis(500), "不得无限等待");
        assert_eq!(ime.key("z"), None);
        server.join().expect("假守护退出");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn construction_does_not_touch_the_socket() {
        let path = sock("lazy");
        let started = Instant::now();
        let ime = Ime::new(&path, "s-4");
        assert_eq!(ime.state(), State::Unknown);
        assert!(
            started.elapsed() < Duration::from_millis(20),
            "首帧不得为 IME 缺席付出等待"
        );
    }
}
