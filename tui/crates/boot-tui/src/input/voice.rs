// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 语音通道客户端（N-04 消费侧，C3-05）
//
// 与 asr-gateway 之间只走 Unix socket 上的 JSON Lines：帧模型、会话、序号
// 与失败状态全部复用 asr-gateway 的 ipc/asr 类型，客户端不另写一份字段表。
// 首帧必须是 open，一条连接只承载一个会话；采集不是幂等操作，因此序号只
// 递增、不像 IME 那样重放。
//
// 连接是惰性的：构造不碰 socket，首帧上屏的耗时与网关是否在跑无关。第一次
// 真正用到语音时才 probe，并把结果收敛为几态——
//   · Ready：open 得到 ready，通道可收发；
//   · Unavailable：socket 不存在、无人监听，或网关回复模型/设备不可用；
//   · Busy：录音设备被另一个网关实例持有；
//   · Empty：采集到静音或识别结果为空；
//   · Slow：对端接受连接却不在预算内应答，或应答与请求对不上。
// 每一种非 Ready 都有状态栏取值，绝不静默丢事件：失败时 `start`／`stop`
// 返回 `Err`，由调用方把状态写入状态栏，键盘路径完全不受影响。
//
// 与 IME 不同，`stop` 要等网关采集并识别，预算覆盖网关的 5 秒采集窗口，
// 因此调用方必须在渲染循环之外发起它。
//
// SSoT: 0.0.5 方案 §14.7、§14.13；asr-gateway/SPEC.md §3、§6。
// ===========================================================================

//! 语音通道客户端：惰性连接、显式降级、失败可见。

use std::path::PathBuf;
use std::time::Duration;

use asr_gateway::{Answer, Availability, Frame, Reply as Wire, Request, Transcript, MAX_FRAME};

pub use asr_gateway::SOCKET;

use super::link::{Client, Link, Trouble};

/// 建立连接后等待 open 应答的毫秒数；与 IME 客户端的口径一致。
pub const CONNECT_MS: u64 = 50;

/// `start`／`cancel`／`close` 等待应答的毫秒数；超时即降级为 [`State::Slow`]。
pub const READ_MS: u64 = 50;

/// `stop` 的等待预算：网关要录满 5 秒再识别，这条请求不能按单帧超时判。
pub const STOP_MS: u64 = 8_000;

/// 客户端状态；任何非 Ready 状态都不阻断键盘，但必须在状态栏可见。
#[repr(usize)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    /// 尚未探测，或已关闭连接。
    Unknown,
    /// 已建立会话并可收发。
    Ready,
    /// socket 缺失、无人监听，或网关回复模型/设备不可用。
    Unavailable,
    /// 录音设备被另一个网关实例持有。
    Busy,
    /// 采集到静音或识别结果为空。
    Empty,
    /// 对端无应答或应答与请求对不上。
    Slow,
}

/// 状态栏取值；顺序由下方编译期断言钉死。
const VOICE_WORDS: [(State, Option<&'static str>); 6] = [
    (State::Unknown, None),
    (State::Ready, None),
    (State::Unavailable, Some("unavailable")),
    (State::Busy, Some("busy")),
    (State::Empty, Some("empty")),
    (State::Slow, Some("slow")),
];

const _: () = {
    let mut n = 0;
    while n < VOICE_WORDS.len() {
        assert!(VOICE_WORDS[n].0 as usize == n);
        n += 1;
    }
};

impl State {
    /// 状态栏取值；`None` 表示不显示该项（未探测或通道正常）。
    pub fn word(self) -> Option<&'static str> {
        VOICE_WORDS[self as usize].1
    }

    /// 网关给出的降级状态；三种取值由 asr-gateway 裁定，客户端不自造。
    fn of(availability: Availability) -> Self {
        match availability {
            Availability::Ready => Self::Ready,
            Availability::Unavailable => Self::Unavailable,
            Availability::Busy => Self::Busy,
            Availability::Empty => Self::Empty,
        }
    }
}

/// 语音通道客户端；持有连接与最后一个已确认的序号。
pub struct VoiceSource {
    core: Client<State>,
}

/// 采集线程收到的请求；`Probe` 不是通道请求，只用来标注启动探测的应答。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ask {
    /// 启动时的一次通道探测。
    Probe,
    /// 开始一次采集。
    Start,
    /// 结束采集并取回识别结果。
    Stop,
    /// 放弃当前采集。
    Cancel,
}

/// 采集线程回给帧循环的一条结果。
///
/// 识别结果不在这里直接成文本：帧循环先把它落进可编辑草稿行，用户确认
/// 后才成为话语。`status` 与 `transcript` 同时为空表示通道就绪且无结果。
#[derive(Clone, Debug)]
pub struct Reply {
    /// 这条应答回答的是哪一次请求；探测应答不得改动采集状态。
    pub ask: Ask,
    /// 状态栏降级词；就绪为 `None`。
    pub status: Option<&'static str>,
    /// 本次采集的识别结果。
    pub transcript: Option<Transcript>,
}

impl Reply {
    /// 一条应答。
    pub fn new(ask: Ask, status: Option<&'static str>, transcript: Option<Transcript>) -> Self {
        Self {
            ask,
            status,
            transcript,
        }
    }

    /// 识别结果转成草稿行要的三元组：文本、置信度与意图侧音频引用。
    ///
    /// 网关与意图各有一份 `AudioRef`：前者校验采集产物，后者随载荷入库。
    /// 转换只在客户端这一处做，帧循环不再认识两套字段。
    pub fn heard(&self) -> Option<(String, f32, intent::AudioRef)> {
        let item = self.transcript.as_ref()?;
        let audio = item.audio();
        Some((
            item.text().to_owned(),
            item.confidence(),
            intent::AudioRef {
                path: audio.path().to_owned(),
                digest: audio.digest().to_owned(),
                duration_ms: audio.duration_ms(),
            },
        ))
    }
}

impl VoiceSource {
    /// 只记下地址与会话名，不做任何 I/O。
    pub fn new(path: impl Into<PathBuf>, session: impl Into<String>) -> Self {
        Self {
            core: Client::new(path, session, State::Unknown),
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

    /// 探测一次：连上并完成 open 才回到 Ready。
    pub fn probe(&mut self) -> State {
        self.core.probe(State::Ready, |core| {
            core.attach(Duration::from_millis(CONNECT_MS))
                .map_err(grade)?;
            handshake(core)
        })
    }

    /// 开始一次采集；失败时返回网关给出的降级态。
    pub fn start(&mut self) -> Result<(), State> {
        self.request(Request::Start, READ_MS).map(|_| ())
    }

    /// 结束采集并取回可编辑文本；失败时返回降级态，不返回空串冒充结果。
    pub fn stop(&mut self) -> Result<Transcript, State> {
        match self.request(Request::Stop, STOP_MS)? {
            Wire::Result(item) => Ok(item),
            _ => Err(self.degrade(State::Slow)),
        }
    }

    /// 放弃当前采集；非采集期由网关按空操作处理。
    pub fn cancel(&mut self) -> Result<(), State> {
        self.request(Request::Cancel, READ_MS).map(|_| ())
    }

    /// 结束会话；无论网关是否应答都丢弃连接，下次用到时重新探测。
    pub fn close(&mut self) {
        if self.probe() == State::Ready {
            let _ = self.exchange(Request::Close, Duration::from_millis(READ_MS));
        }
        self.core.reset(State::Unknown);
    }

    /// 发一帧、校验应答并落到状态；所有失败都先丢连接再回报。
    fn request(&mut self, request: Request, wait_ms: u64) -> Result<Wire, State> {
        if self.probe() != State::Ready {
            return Err(self.core.state());
        }
        let waited = Duration::from_millis(wait_ms);
        let answer = match self.exchange(request, waited) {
            Ok(answer) => answer,
            Err(state) => return Err(self.degrade(state)),
        };
        self.settle(answer.reply().clone())
    }

    /// 收发一帧；序号只在应答校验通过后前移。
    fn exchange(&mut self, request: Request, wait: Duration) -> Result<Answer, State> {
        let seq = self.core.next();
        let session = self.core.session.clone();
        let frame = Frame::new(session.clone(), seq, request);
        let link = self.core.link().ok_or(State::Slow)?;
        let answer = roundtrip(link, wait, &frame, &session, seq)?;
        self.core.settle(seq);
        Ok(answer)
    }

    /// 按应答落状态：失败保留连接（降级原因来自网关而非链路）。
    fn settle(&mut self, reply: Wire) -> Result<Wire, State> {
        match reply {
            Wire::Ready | Wire::Result(_) => {
                self.core.mark(State::Ready);
                Ok(reply)
            }
            Wire::Fail(fail) => {
                let state = State::of(fail.status());
                Err(self.core.mark(state))
            }
            Wire::Closed => {
                self.core.cut();
                Err(self.core.mark(State::Unavailable))
            }
        }
    }

    /// 协议或 I/O 出错：丢连接、落到给定状态，下一次请求再探。
    fn degrade(&mut self, state: State) -> State {
        self.core.cut();
        self.core.mark(state)
    }
}

/// 发 open 并校验应答：会话名与序号原样回来、结果必须是 ready。
///
/// 网关的会话以已处理序号 0 起始且要求严格递增，因此 open 用 `seq=1`；
/// IME 从 0 起算，这条差异由 asr-gateway/SPEC.md §4 裁定。
fn handshake(core: &mut Client<State>) -> Result<(), State> {
    let seq = core.next();
    let session = core.session.clone();
    let frame = Frame::new(session.clone(), seq, Request::Open);
    let link = core.link().ok_or(State::Slow)?;
    send(link, &frame)?;
    let answer = matched(take(link)?, &session, seq)?;
    reply_state(core, seq, &answer)
}

/// 落定 open 应答：只有 ready 前移序号，其余按失败态回报。
fn reply_state(core: &mut Client<State>, seq: u64, answer: &Answer) -> Result<(), State> {
    match answer.reply() {
        Wire::Ready => {
            core.settle(seq);
            Ok(())
        }
        Wire::Fail(fail) => Err(State::of(fail.status())),
        Wire::Closed => Err(State::Unavailable),
        Wire::Result(_) => Err(State::Slow),
    }
}

/// 等读窗口、发帧、收应答，再核对会话与序号。
fn roundtrip(
    link: &mut Link,
    wait: Duration,
    frame: &Frame,
    session: &str,
    seq: u64,
) -> Result<Answer, State> {
    link.wait(wait).map_err(grade)?;
    send(link, frame)?;
    let answer = take(link)?;
    matched(answer, session, seq)
}

/// 应答必须回到本次会话与本次序号，否则按超时处理。
fn matched(answer: Answer, session: &str, seq: u64) -> Result<Answer, State> {
    if answer.session() != session || answer.seq() != seq {
        return Err(State::Slow);
    }
    Ok(answer)
}

/// 把一帧写到连接上；编码失败或写失败都按链路故障处理。
fn send(link: &mut Link, frame: &Frame) -> Result<(), State> {
    let mut line = frame.encode().map_err(|_| State::Slow)?;
    line.push('\n');
    link.send(&line).map_err(grade)
}

/// 读一条应答；超过帧上限或不是合法 JSON 都算链路故障，不截断。
fn take(link: &mut Link) -> Result<Answer, State> {
    let line = link.take(MAX_FRAME).map_err(grade)?;
    Answer::parse(&line).map_err(|_| State::Slow)
}

/// 连接失败的分档：没有 socket／没人监听算不可用，其余等待类算超时。
fn grade(trouble: Trouble) -> State {
    match trouble {
        Trouble::Missing => State::Unavailable,
        Trouble::Slow => State::Slow,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use asr_gateway::{read_frame, write_answer, AsrError, AudioRef, Session, Step};
    use std::io::BufReader;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::thread;
    use std::time::Instant;

    use super::super::link::TICK;

    static NEXT: AtomicU32 = AtomicU32::new(1);

    /// 每次用不同的临时 socket，避免并行测试互相抢地址。
    fn sock(tag: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "boot-tui-voice-{}-{}-{tag}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    fn audio() -> AudioRef {
        let digest = format!("sha256:{}", "0".repeat(64));
        AudioRef::new("/run/airy/asr-1.wav", digest, 1_200).expect("音频引用")
    }

    fn heard() -> Transcript {
        Transcript::new("打开终端", 0.9, audio()).expect("识别结果")
    }

    #[test]
    fn a_reply_carries_the_transcript_as_a_draft() {
        let reply = Reply::new(Ask::Stop, None, Some(heard()));
        let (text, given, audio) = reply.heard().expect("识别结果");
        assert_eq!(text, "打开终端");
        assert!((given - 0.9).abs() < f32::EPSILON);
        assert_eq!(audio.path, "/run/airy/asr-1.wav");
        assert_eq!(audio.duration_ms, 1_200);
        assert!(audio.digest.starts_with("sha256:"));
        assert!(Reply::new(Ask::Stop, Some("empty"), None).heard().is_none());
    }

    /// 一个按契约应答的假网关；采集直接以固定结果交回，不碰设备。
    ///
    /// 门禁不可用时客户端每次探测都会重连（失败会把半开连接丢掉），因此
    /// 假网关必须按序接纳多条连接，一条收尾后再接一条，只服务首条会让
    /// 第二次请求落在无人应答的积压连接上，把降级误判成超时。
    fn serve(listener: UnixListener, refusal: Option<AsrError>) {
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    return;
                };
                serve_one(stream, refusal);
            }
        });
    }

    /// 服务一条连接直到对端断开；协议出错即结束这条连接。
    fn serve_one(stream: UnixStream, refusal: Option<AsrError>) {
        let Ok(mut writer) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(stream);
        let Ok(mut session) = Session::open("s-1", refusal) else {
            return;
        };
        while let Ok(frame) = read_frame(&mut reader) {
            let reply = match session.apply(&frame) {
                Ok(Step::Capture) => match session.submit(frame.seq(), Ok(heard())) {
                    Ok(reply) => reply,
                    Err(_) => return,
                },
                Ok(Step::Reply(reply)) => reply,
                Err(_) => return,
            };
            let answer = Answer::new(frame.session(), frame.seq(), reply);
            if write_answer(&mut writer, &answer).is_err() {
                return;
            }
            if frame.request() == Request::Close {
                return;
            }
        }
    }

    #[test]
    fn ready_roundtrip_follows_the_reply_contract() {
        let path = sock("ready");
        let listener = UnixListener::bind(&path).expect("可监听");
        serve(listener, None);
        let mut voice = VoiceSource::new(&path, "s-1");
        assert_eq!(voice.state(), State::Unknown, "构造不做 I/O");
        assert_eq!(voice.probe(), State::Ready);
        assert_eq!(voice.status(), None, "通道正常时不占状态栏");
        assert_eq!(voice.start(), Ok(()));
        let item = voice.stop().expect("识别结果");
        assert_eq!(item.text(), "打开终端");
        assert_eq!(voice.cancel(), Ok(()));
        voice.close();
        assert_eq!(voice.state(), State::Unknown);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_missing_model_is_reported_rather_than_swallowed() {
        let path = sock("nomodel");
        let listener = UnixListener::bind(&path).expect("可监听");
        serve(listener, Some(AsrError::NoModel));
        let mut voice = VoiceSource::new(&path, "s-1");
        assert_eq!(voice.probe(), State::Unavailable, "门禁不可用时探测即回报");
        assert_eq!(voice.status(), Some("unavailable"));
        assert_eq!(voice.start(), Err(State::Unavailable));
        assert_eq!(
            voice.start(),
            Err(State::Unavailable),
            "不得把不可用静默回退成成功"
        );
        assert_eq!(
            voice.stop(),
            Err(State::Unavailable),
            "失败不得返回空文本冒充识别结果"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// 设备被占用走 `busy`，不被压成 `unavailable`。
    #[test]
    fn a_held_device_is_reported_at_probe() {
        let path = sock("busy");
        let listener = UnixListener::bind(&path).expect("可监听");
        serve(listener, Some(AsrError::Busy));
        let mut voice = VoiceSource::new(&path, "s-1");
        assert_eq!(voice.probe(), State::Busy);
        assert_eq!(voice.status(), Some("busy"));
        assert_eq!(voice.start(), Err(State::Busy));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_missing_socket_degrades_without_blocking() {
        let path = sock("missing");
        let started = Instant::now();
        let mut voice = VoiceSource::new(&path, "s-2");
        assert_eq!(voice.probe(), State::Unavailable);
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "缺失必须快速返回"
        );
        assert_eq!(voice.start(), Err(State::Unavailable));
        assert_eq!(voice.status(), Some("unavailable"));
    }

    #[test]
    fn a_silent_gateway_times_out_visibly() {
        let path = sock("silent");
        let listener = UnixListener::bind(&path).expect("可监听");
        let server = thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            thread::sleep(Duration::from_millis(250));
            drop(stream);
        });
        let mut voice = VoiceSource::new(&path, "s-3");
        let started = Instant::now();
        assert_eq!(voice.probe(), State::Slow);
        let waited = started.elapsed();
        assert!(
            waited + TICK >= Duration::from_millis(CONNECT_MS),
            "必须等满读超时（实际 {waited:?}）"
        );
        assert!(waited < Duration::from_millis(500), "不得无限等待");
        assert_eq!(voice.status(), Some("slow"), "超时必须在状态栏可见");
        assert_eq!(voice.start(), Err(State::Slow));
        server.join().expect("假网关退出");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn construction_does_not_touch_the_socket() {
        let path = sock("lazy");
        let started = Instant::now();
        let voice = VoiceSource::new(&path, "s-4");
        assert_eq!(voice.state(), State::Unknown);
        assert_eq!(voice.status(), None);
        assert!(
            started.elapsed() < Duration::from_millis(20),
            "首帧不得为语音通道缺席付出等待"
        );
    }
}
