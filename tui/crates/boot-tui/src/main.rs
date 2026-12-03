// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 引导期 TUI 会话的二进制入口
//
// 打开键盘与显示面后进入单线程帧循环：等一个输入窗口、取一批事件、重排
// 版面、写出脏行。首帧上屏后按 NOTIFY_SOCKET 上报 READY=1，让绑定 tty1
// 的 unit 从 starting 转入 running；退出码 0 只表示用户主动退出。
//
// 失败只写一行 `status (detail)`：引导期没有日志系统可依赖，写到 stderr
// 就能进 journal。所有恢复动作都在 Drop 里，异常路径同样生效。
//
// SSoT: 0.0.5 方案 §14.1、§14.2。
// ===========================================================================

//! 引导期 TUI 会话入口。

use std::process::ExitCode;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Instant;

use airy_tui_exec::proto;
use boot_ime::reply::Outcome;
use boot_tui::compose::{Ask, Reply};
use boot_tui::degrade;
use boot_tui::display::{notify_ready, Display};
use boot_tui::exec_link::{self, ExecAsk, ExecLink, ExecReply};
use boot_tui::frame::{App, FRAME_MS, MAX_BATCH, SLOW_MS};
use boot_tui::input::{
    Api, Ime, InputSource, Keys, Refusal, VoiceAsk, VoiceReply, VoiceSource, ASR_SOCKET,
};
use boot_tui::recover::{self, Exit};
use boot_tui::session_store::{Record, State, Store};
use boot_tui::status::{self, Face};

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
    let mut keys = Keys::open()?;
    let mut display = Display::open()?;
    let mut app = start(&mut display)?;
    if let Some(gone) = prior.filter(|record| record.state != State::Done) {
        app.show_recovery(&gone);
    }
    save(&store, State::Ready, "first frame");
    let wires = Wires::spawn();
    app.attach_ime(wires.ime.0.clone());
    app.attach_voice(wires.voice.0.clone());
    let mut api = open_api(&mut app);
    while !app.done() {
        if let Some(sig) = stop.taken() {
            save(
                &store,
                State::Fallback,
                &format!("signal {}", recover::name(sig)),
            );
            return Ok(());
        }
        frame(&mut app, &mut keys, &mut api, &mut display, &wires)?;
    }
    save(&store, State::Done, "quit");
    Ok(())
}

/// 意图入口打不开时降级为纯键盘会话：会话层照常，缺什么如实说明。
fn open_api(app: &mut App) -> Option<Api> {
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
            let _ = out.send(VoiceReply::new(
                VoiceAsk::Probe,
                voice.probe().word(),
                None,
            ));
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
    let state = match ask {
        VoiceAsk::Probe => return VoiceReply::new(ask, voice.probe().word(), None),
        VoiceAsk::Start => voice.start().err(),
        VoiceAsk::Cancel => voice.cancel().err(),
        VoiceAsk::Stop => {
            return match voice.stop() {
                Ok(item) => VoiceReply::new(ask, voice.status(), Some(item)),
                Err(state) => VoiceReply::new(ask, state.word(), None),
            };
        }
    };
    match state {
        Some(state) => VoiceReply::new(ask, state.word(), None),
        None => VoiceReply::new(ask, voice.status(), None),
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
        .spawn(move || {
            let mut ime = Ime::new(boot_ime::SOCKET, session);
            ime.probe();
            let _ = out.send(Reply {
                status: ime.status(),
                outcome: None,
            });
            for ask in rx {
                let outcome = match ask {
                    Ask::Key(byte) => ime.key(char::from(byte).to_string()),
                    Ask::Select(at) => ime.select(at),
                    Ask::Commit => ime.commit().map(Outcome::Commit),
                    Ask::Reset => ime.reset(),
                };
                let reply = Reply {
                    status: ime.status(),
                    outcome,
                };
                if out.send(reply).is_err() {
                    break;
                }
            }
        });
    if spawned.is_err() {
        let _ = fallback.send(Reply {
            status: Some("down"),
            outcome: None,
        });
    }
    (tx, replies)
}

/// 后台状态面通道：起线程、回一条、主循环非阻塞取。
struct Signals {
    face: Receiver<Face>,
}

impl Signals {
    fn spawn() -> Self {
        Self { face: watch() }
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
fn start(display: &mut Display) -> Result<App, Refusal> {
    let (cols, rows) = display.size()?;
    let term = std::env::var("TERM").ok();
    let mut app = App::with(cols, rows, degrade::theme(term.as_deref()));
    app.draw();
    display.present(app.bytes())?;
    notify_ready();
    Ok(app)
}

/// 收意图入口的一批事件；被拒的意图逐条写明原因。
fn intake(app: &mut App, api: &mut Option<Api>) -> Result<(), Refusal> {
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
struct Wires {
    signals: Signals,
    ime: (Sender<Ask>, Receiver<Reply>),
    voice: (Sender<VoiceAsk>, Receiver<VoiceReply>),
    exec: (Sender<ExecAsk>, Receiver<ExecReply>),
}

impl Wires {
    fn spawn() -> Self {
        Self {
            signals: Signals::spawn(),
            ime: spawn_ime(),
            voice: spawn_voice(),
            exec: watch_exec(),
        }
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
fn frame(
    app: &mut App,
    keys: &mut Keys,
    api: &mut Option<Api>,
    display: &mut Display,
    wires: &Wires,
) -> Result<(), Refusal> {
    let started = Instant::now();
    keys.wait(FRAME_MS)?;
    let events = keys.drain(MAX_BATCH)?;
    app.step(&events);
    intake(app, api)?;
    wires.signals.take(app);
    pump_ime(app, &wires.ime);
    pump_voice(app, &wires.voice);
    pump_exec(app, &wires.exec);
    let (cols, rows) = display.size()?;
    app.resize(cols, rows);
    app.draw();
    if !app.bytes().is_empty() {
        display.present(app.bytes())?;
    }
    app.mark(started.elapsed().as_millis() > SLOW_MS);
    Ok(())
}
