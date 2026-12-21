// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 帧循环的装配面
//
// 一帧有四段：等输入、收意图与状态、把确认的请求交给执行线程、重排版面
// 并写出脏行。四段都依赖终端与后台线程，散落在二进制入口里就只能整机
// 手测；收进本模块后，集成判据可以用伪终端把同一条路径跑起来，量到的是
// 真解码、真布局、真写出，而不是 `App::draw()` 一段的读数。
//
// 后台线程一律经通道收发，帧循环只做非阻塞取用：等得最久的三处（输入法
// 往返、语音采集、外部进程）都在 8 秒量级，远超单帧 33 ms，进帧循环就把
// 预算变成外部服务的时延。
//
// SSoT: 0.0.5 方案 §14.1、§14.2、§9 QG-08。
// ===========================================================================

//! 帧循环的装配：真实通道、真实终端、一帧四段。

use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Instant;

use airy_tui_exec::proto;
use boot_ime::reply::Outcome;

use crate::compose::{Ask, Reply};
use crate::degrade;
use crate::display::{notify_ready, Display};
use crate::exec_link::{self, ExecAsk, ExecLink, ExecReply};
use crate::frame::{App, FRAME_MS, MAX_BATCH, SLOW_MS};
use crate::input::{
    Api, Ime, InputSource, Keys, Refusal, VoiceAsk, VoiceReply, VoiceSource, VoiceState, ASR_SOCKET,
};
use crate::status::{self, Face};

/// 意图入口打不开时降级为纯键盘会话：会话层照常，缺什么如实说明。
pub fn open_api(app: &mut App) -> Option<Api> {
    match Api::open() {
        Ok(source) => Some(source),
        Err(err) => {
            app.note(format!(
                "结构化输入不可用：{} ({})",
                err.status(),
                err.detail()
            ));
            None
        }
    }
}

/// 起一条命名线程把结果送回通道；起不来时回一句降级话，让降级先上脸。
fn watch_thread<T, F>(name: &str, fallback: T, body: F) -> Receiver<T>
where
    T: Send + 'static,
    F: FnOnce(Sender<T>) + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let rescue = tx.clone();
    let spawned = thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || body(tx));
    if spawned.is_err() {
        let _ = rescue.send(fallback);
    }
    rx
}

/// 在后台读状态面；结果经通道回传，读不到时写明原因。
fn watch() -> Receiver<Face> {
    watch_thread("face", status::failed("状态面线程未能启动"), |tx| {
        let _ = tx.send(status::read());
    })
}

/// 起一条语音工作线程：探测、开始、结束都在这里串行完成。
///
/// `stop` 最多等满采集窗口（8 秒），远超单帧预算，绝不能进帧循环。
/// 探测结果作为第一条应答回来，通道不在时状态栏照样标 `asr=unavailable`；
/// 识别结果经通道回到帧循环，先落草稿行，用户确认后才成为话语。
fn spawn_voice() -> (Sender<VoiceAsk>, Receiver<VoiceReply>) {
    let (tx, rx) = mpsc::channel::<VoiceAsk>();
    let (out, replies) = mpsc::channel::<VoiceReply>();
    let fallback = out.clone();
    let session = format!("boot-tui-{}", std::process::id());
    let spawned = thread::Builder::new()
        .name("voice".to_owned())
        .spawn(move || {
            let mut voice = VoiceSource::new(ASR_SOCKET, session);
            let _ = out.send(VoiceReply::new(VoiceAsk::Probe, voice.probe().word(), None));
            for ask in rx {
                if out.send(voice_step(&mut voice, ask)).is_err() {
                    break;
                }
            }
        });
    if spawned.is_err() {
        let _ = fallback.send(VoiceReply::new(VoiceAsk::Probe, Some("unavailable"), None));
    }
    (tx, replies)
}

/// 一条采集请求的应答；`stop` 带回识别结果，其余只带降级词。
fn voice_step(voice: &mut VoiceSource, ask: VoiceAsk) -> VoiceReply {
    match ask {
        VoiceAsk::Probe => VoiceReply::new(ask, voice.probe().word(), None),
        VoiceAsk::Start => {
            let state = voice.start().err();
            voice_reply(voice, ask, state)
        }
        VoiceAsk::Cancel => {
            let state = voice.cancel().err();
            voice_reply(voice, ask, state)
        }
        VoiceAsk::Stop => voice_stop(voice, ask),
    }
}

/// 开始或取消请求的应答：成功取当前状态，失败取降级词。
fn voice_reply(voice: &mut VoiceSource, ask: VoiceAsk, state: Option<VoiceState>) -> VoiceReply {
    match state {
        Some(state) => VoiceReply::new(ask, state.word(), None),
        None => VoiceReply::new(ask, voice.status(), None),
    }
}

/// 结束采集请求的应答：识别结果随成功应答带回，失败只带降级词。
fn voice_stop(voice: &mut VoiceSource, ask: VoiceAsk) -> VoiceReply {
    match voice.stop() {
        Ok(item) => VoiceReply::new(ask, voice.status(), Some(item)),
        Err(state) => VoiceReply::new(ask, state.word(), None),
    }
}

/// 起一条输入法工作线程：请求与应答都走通道，帧循环只做非阻塞收发。
///
/// 一次往返最多等到 50ms，超过单帧预算，所以绝不能进帧循环。工作线程
/// 串行处理请求，顺序与用户按键顺序一致；探测结果作为第一条应答回来，
/// 输入法不在时状态栏照样能看到 `ime=down`，键位不产字（AC-B1）。
fn spawn_ime() -> (Sender<Ask>, Receiver<Reply>) {
    let (tx, rx) = mpsc::channel::<Ask>();
    let (out, replies) = mpsc::channel::<Reply>();
    let fallback = out.clone();
    let session = format!("boot-tui-{}", std::process::id());
    let spawned = thread::Builder::new()
        .name("ime".to_owned())
        .spawn(move || ime_thread(Ime::new(boot_ime::SOCKET, session), rx, out));
    if spawned.is_err() {
        let _ = fallback.send(Reply {
            status: Some("down"),
            outcome: None,
        });
    }
    (tx, replies)
}

/// 输入法工作线程体：先报探测状态，再按序处理请求直到输出端关闭。
fn ime_thread(mut ime: Ime, rx: Receiver<Ask>, out: Sender<Reply>) {
    ime.probe();
    let _ = out.send(Reply {
        status: ime.status(),
        outcome: None,
    });
    for ask in rx {
        if out.send(ime_reply(&mut ime, ask)).is_err() {
            break;
        }
    }
}

/// 处理一条按键或命令请求并刷新状态栏快照。
fn ime_reply(ime: &mut Ime, ask: Ask) -> Reply {
    let outcome = match ask {
        Ask::Key(byte) => ime.key(char::from(byte).to_string()),
        Ask::Select(at) => ime.select(at),
        Ask::Commit => ime.commit().map(Outcome::Commit),
        Ask::Reset => ime.reset(),
    };
    Reply {
        status: ime.status(),
        outcome,
    }
}

/// 后台状态面通道：起线程、回一条、主循环非阻塞取。
struct Signals {
    face: Receiver<Face>,
}

impl Signals {
    fn spawn() -> Self {
        Self { face: watch() }
    }

    /// 不起线程的状态面：应答端已经在手里，帧循环读到的是「本帧没有」。
    fn quiet() -> Self {
        let (_tx, face) = mpsc::channel();
        Self { face }
    }

    /// 取本帧已到达的状态面；没到就保持上一帧的显示。
    fn take(&self, app: &mut App) {
        if let Ok(next) = self.face.try_recv() {
            app.set_face(next);
        }
    }
}

/// 在后台逐条执行已确认的动作；请求经通道进，回执经通道出。
///
/// 执行的等待预算与语音 stop 同源（8 秒）——动作可能带起一个跑满外部
/// 窗口的进程，绝不能进帧循环，所以由独立线程处理。线程起不来时回一条
/// 不可用回执，让状态栏先把降级写上脸。
fn watch_exec() -> (Sender<ExecAsk>, Receiver<ExecReply>) {
    let (tx, rx) = mpsc::channel::<ExecAsk>();
    let (out, replies) = mpsc::channel::<ExecReply>();
    let fallback = out.clone();
    let spawned = thread::Builder::new()
        .name("exec".to_owned())
        .spawn(move || {
            let mut link = ExecLink::new(proto::SOCKET);
            for ask in rx {
                let outcome = link.ask(&ask.action, &ask.trace);
                if out
                    .send(ExecReply {
                        action: ask.action,
                        outcome,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
    if spawned.is_err() {
        let _ = fallback.send(ExecReply {
            action: String::new(),
            outcome: Err(exec_link::State::Unavailable),
        });
    }
    (tx, replies)
}

/// 首帧：按终端尺寸建版面、上屏并上报就绪。
pub fn start(display: &mut Display) -> Result<App, Refusal> {
    let (cols, rows) = display.size()?;
    let term = std::env::var("TERM").ok();
    let mut app = App::with(cols, rows, degrade::theme(term.as_deref()));
    show(&mut app, display)?;
    notify_ready();
    Ok(app)
}

/// 把一帧送上屏：帧缓冲接管时画网格，否则走 ANSI 字节。
fn show(app: &mut App, display: &mut Display) -> Result<(), Refusal> {
    if display.is_fb() {
        let grid = app.plot();
        display.paint(grid);
        return Ok(());
    }
    app.draw();
    if !app.bytes().is_empty() {
        display.present(app.bytes())?;
    }
    Ok(())
}

/// 收意图入口的一批事件；被拒的意图逐条写明原因。
pub fn intake(app: &mut App, api: &mut Option<Api>) -> Result<(), Refusal> {
    let Some(api) = api.as_mut() else {
        return Ok(());
    };
    let intents = api.drain(MAX_BATCH)?;
    app.step(&intents);
    while let Some(reject) = api.next_reject() {
        app.note(format!(
            "意图被拒：{} ({})",
            reject.refusal().status(),
            reject.refusal().detail()
        ));
    }
    Ok(())
}

/// 帧循环外接的四条通道：状态面、输入法、语音、执行面。
///
/// 收成一组后，帧函数只多一个参数；新增通道也不会把参数表撑爆。
pub struct Wires {
    signals: Signals,
    ime: (Sender<Ask>, Receiver<Reply>),
    voice: (Sender<VoiceAsk>, Receiver<VoiceReply>),
    exec: (Sender<ExecAsk>, Receiver<ExecReply>),
}

impl Wires {
    /// 起齐四条通道；每条线程起不来都在对应的应答端留一句降级词。
    pub fn spawn() -> Self {
        Self {
            signals: Signals::spawn(),
            ime: spawn_ime(),
            voice: spawn_voice(),
            exec: watch_exec(),
        }
    }

    /// 只建通道、不起线程：请求端留在帧循环手里，应答端永不回话。
    ///
    /// 集成判据量的是帧循环本身，不是外部服务；真起线程还会去连真实
    /// 套接字，读数就混进了本机另一套服务的状态。
    pub fn quiet() -> Self {
        let (ime_tx, _ime_rx) = mpsc::channel::<Ask>();
        let (_ime_out, ime_reply) = mpsc::channel::<Reply>();
        let (voice_tx, _voice_rx) = mpsc::channel::<VoiceAsk>();
        let (_voice_out, voice_reply) = mpsc::channel::<VoiceReply>();
        let (exec_tx, _exec_rx) = mpsc::channel::<ExecAsk>();
        let (_exec_out, exec_reply) = mpsc::channel::<ExecReply>();
        Self {
            signals: Signals::quiet(),
            ime: (ime_tx, ime_reply),
            voice: (voice_tx, voice_reply),
            exec: (exec_tx, exec_reply),
        }
    }

    /// 把请求端交给会场：按键与语音的请求此后由帧循环派发。
    pub fn attach(&self, app: &mut App) {
        app.attach_ime(self.ime.0.clone());
        app.attach_voice(self.voice.0.clone());
    }
}

/// 把已确认的请求交给执行线程，并收下这一帧内完成的回执。
fn pump_exec(app: &mut App, exec: &(Sender<ExecAsk>, Receiver<ExecReply>)) {
    for (action, trace) in app.take_asks() {
        let _ = exec.0.send(ExecAsk { action, trace });
    }
    while let Ok(reply) = exec.1.try_recv() {
        app.exec_reply(reply);
    }
}

/// 收下这一帧内完成的输入法应答；提交文本由 App 落进会话。
fn pump_ime(app: &mut App, ime: &(Sender<Ask>, Receiver<Reply>)) {
    while let Ok(reply) = ime.1.try_recv() {
        app.ime_reply(reply);
    }
}

/// 收下这一帧内完成的语音应答；识别结果先落草稿行。
fn pump_voice(app: &mut App, voice: &(Sender<VoiceAsk>, Receiver<VoiceReply>)) {
    while let Ok(reply) = voice.1.try_recv() {
        app.voice_reply(reply);
    }
}

/// 一帧：等输入、收意图与状态、把确认的请求交给执行线程、重排版面、
/// 写出脏行，最后记下帧时。
pub fn frame(
    app: &mut App,
    keys: &mut Keys,
    api: &mut Option<Api>,
    display: &mut Display,
    wires: &Wires,
) -> Result<(), Refusal> {
    let started = Instant::now();
    let events = keys.wait(FRAME_MS).and_then(|()| keys.drain(MAX_BATCH))?;
    app.step(&events);
    intake(app, api)?;
    wires.signals.take(app);
    pump_ime(app, &wires.ime);
    pump_voice(app, &wires.voice);
    pump_exec(app, &wires.exec);
    display.size().and_then(|(cols, rows)| {
        app.resize(cols, rows);
        show(app, display)
    })?;
    app.mark(started.elapsed().as_millis() > SLOW_MS);
    Ok(())
}
