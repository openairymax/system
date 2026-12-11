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
// 第一次真正用到输入法时才 probe，并把结果收敛为五态——
//   · Ready：open 得到 idle，后续请求照常收发；
//   · NoDict：会话可用，但守护的词典缺失或校验不过，候选恒为空；
//   · Missing：socket 不存在或无人监听，按键按普通字符继续走；
//   · Slow：握手阶段对端接受连接却不在 READ_MS 内应答（会话尚未建立）；
//   · Recovering：会话曾经建立，随后任何一次收发失败。
// 会话建立之后不区分「对端已死」与「对端卡住」：写可能成功而读超时，
// 也可能直接 EPIPE，客户端都只能按链路断处理——保留连接会让这次按键
// 静默丢失，切连接、重连并按 seq 重放才能把组合补回来。Slow 因此只属于
// 探测阶段。Missing 与 Slow 都是显式降级，不重试、不阻塞：下一次按键再
// 探一次，守护恢复后自然回到 Ready。慢与缺失的阈值来自 boot-ime 的观测
// 口径，本模块不重新发明数字。
//
// NoDict 不阻断收发：守护此时用空词典继续服务，组合照常推进、候选为空、
// 提交不回填字母。这条结论守护只写 journal，帧又已冻结，因此它另在套接字
// 旁留一行 `no-dict`（见 boot_ime::daemon::dict_state）；握手成功后再读，
// 读到才算降级，文件缺席按正常处理——旧守护没留这一行，不能据此误报。
//
// 崩溃恢复靠一份未提交键环：组合期间的每个帧在发出前就进环，收到应答
// 也不出环——守护可能在下一次应答前被杀，出环就丢了 preedit。提交或
// 重置成功才清环。重连时先按 0 序号 open 新会话，再把环里的帧按原 seq
// 重放；守护对 `seq <= 已处理` 的帧按重放丢弃，因此重复重连不会打出
// 双份字母。环上限与守护的重放窗口同为 REPLAY，超出丢最旧一条。
//
// SSoT: 0.0.5 方案 §14.6；boot-ime/SPEC.md §5.2。
// ===========================================================================

//! 输入法客户端：惰性连接、五态降级、断连后按 seq 重放未提交键。

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use boot_ime::ipc::{self, Frame, Msg, REPLAY};
use boot_ime::reply::{self, Outcome};

use super::link::{Client, Trouble};

/// 建立连接后等待 open 应答的毫秒数；与守护的慢阈值同量级。
pub const CONNECT_MS: u64 = 50;

/// 单次请求等待应答的毫秒数；超时按链路断处理，走重连重放。
pub const READ_MS: u64 = 50;

/// 客户端五态；任何非 Ready 状态都不阻断按键。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    /// 尚未探测，或已关闭连接。
    Unknown,
    /// 已建立会话并可收发。
    Ready,
    /// 会话可用，但词典缺失；组合照常，候选恒为空。
    NoDict,
    /// socket 不存在或无人监听。
    Missing,
    /// 握手阶段对端无应答或应答与请求对不上。
    Slow,
    /// 会话曾建立，链路随后断开；重连并重放未提交键中。
    Recovering,
}

impl State {
    /// 状态栏取值；未探测或正常时不显示。
    pub fn word(self) -> Option<&'static str> {
        match self {
            Self::Unknown | Self::Ready => None,
            Self::NoDict => Some("no-dict"),
            Self::Missing => Some("down"),
            Self::Slow => Some("slow"),
            Self::Recovering => Some("recovering"),
        }
    }

    /// 会话能否收发；词典缺失仍要组合，只有真正没建链才挡。
    fn usable(self) -> bool {
        matches!(self, Self::Ready | Self::NoDict)
    }
}

/// 输入法客户端；持有连接、词典状态地址与未提交键环。
pub struct Ime {
    core: Client<State>,
    dict: PathBuf,
    recall: VecDeque<Frame>,
    restored: Option<(u64, Outcome)>,
}

impl Ime {
    /// 只记下地址、会话名与词典状态地址，不做任何 I/O，也不解析环境变量。
    pub fn new(path: impl Into<PathBuf>, session: impl Into<String>) -> Self {
        let path = path.into();
        Self {
            dict: boot_ime::daemon::dict_state(&path),
            core: Client::new(path, session, State::Unknown),
            recall: VecDeque::new(),
            restored: None,
        }
    }

    /// 当前状态；未探测过时为 [`State::Unknown`]。
    pub fn state(&self) -> State {
        self.core.state()
    }

    /// 状态栏取值；未探测或通道正常时为 `None`。
    pub fn status(&self) -> Option<&'static str> {
        self.state().word()
    }

    /// 探测一次：连上、open、按需重放未提交键，全部成功才回到 Ready。
    ///
    /// 已是 Recovering 时，重连失败不退回 Missing／Slow——那会让界面在
    /// 守护重启的几百毫秒里闪成「没有输入法」；保持 Recovering 直到成功。
    pub fn probe(&mut self) -> State {
        if self.core.link().is_some() {
            return self.core.state();
        }
        let before = self.core.state();
        let state = match self.open() {
            Ok(()) => self.landed(),
            Err(state) => {
                self.core.cut();
                if before == State::Recovering {
                    State::Recovering
                } else {
                    state
                }
            }
        };
        self.core.mark(state)
    }

    /// 握手成功后的分档：守护留下 `no-dict` 就是词典降级，否则照常。
    fn landed(&self) -> State {
        if no_dict(&self.dict) {
            State::NoDict
        } else {
            State::Ready
        }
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

    /// 结束会话；无论守护是否应答都丢弃连接与未提交键。
    pub fn close(&mut self) {
        let _ = self.request(Msg::Close, None, None);
        self.recall.clear();
        self.core.reset(State::Unknown);
    }

    /// 连上、开新会话，并把环里的帧按原 seq 重放。
    fn open(&mut self) -> Result<(), State> {
        self.core
            .attach(Duration::from_millis(READ_MS))
            .map_err(grade)?;
        handshake(&mut self.core)?;
        self.replay()
    }

    /// 重放未提交键；最后一帧的结果留给刚失败的那次请求取用。
    fn replay(&mut self) -> Result<(), State> {
        let frames: Vec<Frame> = self.recall.iter().cloned().collect();
        for frame in frames {
            let Some(outcome) = self.exchange(&frame) else {
                self.core.cut();
                return Err(State::Recovering);
            };
            self.restored = Some((frame.seq, outcome));
        }
        Ok(())
    }

    /// 发一帧并读回应答；序号在发送前递增，open 固定为 0。
    ///
    /// 会话已建立，任何失败都按链路断处理：写失败与 EOF 是显式的链路
    /// 消失，读超时则可能是对端已死或卡住，客户端无从区分；保留连接会让
    /// 这次按键静默丢失，重连重放才能把组合补回来。
    fn request(&mut self, msg: Msg, key: Option<String>, index: Option<u8>) -> Option<Outcome> {
        if !self.probe().usable() {
            return None;
        }
        let seq = self.core.next();
        let session = self.core.session.clone();
        let mut frame = Frame::new(session, seq, msg);
        frame.key = key;
        frame.index = index;
        self.remember(&frame);
        match self.exchange(&frame) {
            Some(outcome) => {
                self.after(msg);
                Some(outcome)
            }
            None => self.fail(seq),
        }
    }

    /// 按会话与序号校验一次收发；任何失败都按链路断上报（`None`）。
    fn exchange(&mut self, frame: &Frame) -> Option<Outcome> {
        let link = self.core.link()?;
        ipc::write(&mut link.stream, frame).ok()?;
        match reply::read(&mut link.reader) {
            Ok(reply) if reply.session == frame.session && reply.seq == frame.seq => {
                Some(reply.outcome)
            }
            _ => None,
        }
    }

    /// 失败落状态：切连接、进 Recovering，并立即重连重放一次。
    ///
    /// Recovering 期间重连失败不退回 Missing／Slow——那会让界面在守护
    /// 重启的几百毫秒里闪成「没有输入法」；保持 Recovering 直到成功。
    fn fail(&mut self, seq: u64) -> Option<Outcome> {
        self.core.cut();
        self.core.mark(State::Recovering);
        self.restored = None;
        if !self.probe().usable() {
            return None;
        }
        match self.restored.take() {
            Some((got, outcome)) if got == seq => Some(outcome),
            _ => None,
        }
    }

    /// 发出前就把帧记进环；环满丢最旧一条，与守护的重放窗口同宽。
    fn remember(&mut self, frame: &Frame) {
        if self.recall.len() == REPLAY {
            self.recall.pop_front();
        }
        self.recall.push_back(frame.clone());
    }

    /// 提交或重置成功后组合已结束，环里没有可恢复的内容。
    fn after(&mut self, msg: Msg) {
        if matches!(msg, Msg::Commit | Msg::Reset) {
            self.recall.clear();
        }
    }
}

/// 发 open 并校验应答：会话名与序号原样回来、结果必须是 idle。
///
/// open 固定用 0 号，且不前移客户端的序号：守护重启后会从 0 重新计序，
/// 随后按原 seq 重放未提交键；若 open 沿用旧序号，守护会把整段重放当成
/// 重复帧丢掉，组合就断了。
fn handshake(core: &mut Client<State>) -> Result<(), State> {
    let session = core.session.clone();
    let frame = Frame::new(session.clone(), 0, Msg::Open);
    let link = core.link().ok_or(State::Slow)?;
    ipc::write(&mut link.stream, &frame).map_err(|_| State::Slow)?;
    let reply = reply::read(&mut link.reader).map_err(|_| State::Slow)?;
    if reply.session == session && reply.seq == 0 && reply.outcome == Outcome::Idle {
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

/// 守护是否写下词典缺失；文件缺席按正常处理（旧守护没有这一行）。
fn no_dict(path: &Path) -> bool {
    fs::read_to_string(path).is_ok_and(|text| text.trim() == "no-dict")
}

#[cfg(test)]
mod tests {
    use super::*;
    use boot_ime::reply::Reply;
    use std::io::BufReader;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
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
        assert_eq!(ime.key("z"), None, "降级后按键只走键位映射，不产文本");
        assert_eq!(ime.commit(), None, "关闭后提交不得产出文本");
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

    /// 降级态都有状态栏取值，正常与未探测不占位。
    #[test]
    fn status_words_cover_each_degraded_state() {
        assert_eq!(State::Unknown.word(), None);
        assert_eq!(State::Ready.word(), None);
        assert_eq!(State::NoDict.word(), Some("no-dict"));
        assert_eq!(State::Missing.word(), Some("down"));
        assert_eq!(State::Slow.word(), Some("slow"));
        assert_eq!(State::Recovering.word(), Some("recovering"));
    }

    /// 守护写下 no-dict 时：状态词显式可见，会话照常收发。
    #[test]
    fn a_dictless_daemon_is_named_and_keeps_serving() {
        let path = sock("nodict");
        let listener = UnixListener::bind(&path).expect("可监听");
        let state = boot_ime::daemon::dict_state(&path);
        std::fs::write(&state, "no-dict\n").expect("可写词典状态");
        let server = serve(listener);
        let mut ime = Ime::new(&path, "s-5");
        assert_eq!(ime.probe(), State::NoDict);
        assert_eq!(ime.status(), Some("no-dict"));
        assert_eq!(
            ime.key("z"),
            Some(Outcome::Composing {
                keys: "z".to_string(),
                candidates: vec!["中".to_string()],
                picked: 0,
            }),
            "词典缺失只是没有候选，收发不得被挡"
        );
        ime.close();
        server.join().expect("假守护退出");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&state);
    }

    /// 守护被杀后：组合先落 recovering，重连时按原 seq 重放，字母不丢不重。
    #[test]
    fn a_crash_keeps_the_composition_and_replays_it() {
        let path = sock("crash");
        let first = {
            let listener = UnixListener::bind(&path).expect("可监听");
            let gone = path.clone();
            thread::spawn(move || {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                let Ok(mut writer) = stream.try_clone() else {
                    return;
                };
                let mut reader = BufReader::new(stream);
                for _ in 0..3 {
                    let Ok(frame) = ipc::read(&mut reader) else {
                        return;
                    };
                    let reply = Reply::new(frame.session.clone(), frame.seq, answer(&frame));
                    if reply::write(&mut writer, &reply).is_err() {
                        return;
                    }
                }
                drop(reader);
                drop(writer);
                let _ = std::fs::remove_file(&gone);
            })
        };
        let mut ime = Ime::new(&path, "s-5");
        assert_eq!(ime.probe(), State::Ready);
        assert!(matches!(ime.key("z"), Some(Outcome::Composing { .. })));
        assert!(matches!(ime.key("h"), Some(Outcome::Composing { .. })));
        first.join().expect("首个守护退出");

        let started = Instant::now();
        assert_eq!(ime.key("o"), None, "守护已死，本次按键没有应答");
        assert_eq!(ime.state(), State::Recovering);
        assert_eq!(ime.status(), Some("recovering"));
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "恢复态必须在 200 ms 内可见（实际 {:?}）",
            started.elapsed()
        );

        let seen = Arc::new(Mutex::new(Vec::new()));
        let listener = UnixListener::bind(&path).expect("重新监听");
        let second = {
            let seen = Arc::clone(&seen);
            thread::spawn(move || {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                let Ok(mut writer) = stream.try_clone() else {
                    return;
                };
                let mut reader = BufReader::new(stream);
                while let Ok(frame) = ipc::read(&mut reader) {
                    seen.lock().expect("记录帧").push(frame.clone());
                    let reply = Reply::new(frame.session.clone(), frame.seq, answer(&frame));
                    if reply::write(&mut writer, &reply).is_err() || frame.msg == Msg::Close {
                        return;
                    }
                }
            })
        };

        assert!(
            matches!(ime.key("n"), Some(Outcome::Composing { .. })),
            "重放之后新键照常应答"
        );
        assert_eq!(ime.state(), State::Ready);
        let keys: Vec<(u64, Option<String>)> = seen
            .lock()
            .expect("读取记录")
            .iter()
            .filter(|frame| frame.msg == Msg::Key)
            .map(|frame| (frame.seq, frame.key.clone()))
            .collect();
        assert_eq!(
            keys,
            vec![
                (1, Some("z".to_string())),
                (2, Some("h".to_string())),
                (3, Some("o".to_string())),
                (4, Some("n".to_string())),
            ],
            "重放必须按原 seq 补齐全组合"
        );
        ime.close();
        second.join().expect("第二个守护退出");
        let _ = std::fs::remove_file(&path);
    }

    /// 会话建立后对端沉默：写成功、读超时，必须按链路断恢复而不是报 slow。
    #[test]
    fn a_silent_session_recovers_instead_of_reporting_slow() {
        let path = sock("silent-session");
        let listener = UnixListener::bind(&path).expect("可监听");
        let server = thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let Ok(mut writer) = stream.try_clone() else {
                return;
            };
            let mut reader = BufReader::new(stream);
            for _ in 0..2 {
                let Ok(frame) = ipc::read(&mut reader) else {
                    return;
                };
                let reply = Reply::new(frame.session.clone(), frame.seq, answer(&frame));
                if reply::write(&mut writer, &reply).is_err() {
                    return;
                }
            }
            let _ = ipc::read(&mut reader);
            thread::sleep(Duration::from_millis(120));
            drop(reader);
            drop(writer);
        });
        let mut ime = Ime::new(&path, "s-6");
        assert_eq!(ime.probe(), State::Ready);
        assert!(matches!(ime.key("z"), Some(Outcome::Composing { .. })));
        let started = Instant::now();
        assert_eq!(ime.key("h"), None, "对端沉默，本次按键没有应答");
        assert_eq!(ime.state(), State::Recovering, "已建会话的超时必须走恢复");
        assert_eq!(ime.status(), Some("recovering"));
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "恢复态必须在 200 ms 内可见（实际 {:?}）",
            started.elapsed()
        );
        server.join().expect("沉默守护退出");
        let _ = std::fs::remove_file(&path);
    }
}
