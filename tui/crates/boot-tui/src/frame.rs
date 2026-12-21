// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 引导期会话的帧循环
//
// 一帧只做四件事：等输入窗口、取一批事件、重排版面、把脏行交给绘制器。
// 版面每帧整体重排而绘制只走脏行——状态变化自然反映到屏上，静止时一帧
// 写不出一个字节。单帧最多吃 64 个事件，余下的留到下一帧，粘贴风暴不会
// 把帧时打爆；帧时超标只降级为标记，不丢事件也不静默跳帧。
//
// SSoT: 0.0.5 方案 §14.2、§14.5。
// ===========================================================================

//! 版面、事件处理与单帧绘制。

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::mpsc::Sender;
use std::time::Instant;

use airy_tui_exec::proto::Answered;
use intent::route::{decide, Reason, Verdict};
use intent::{AudioRef, Intent, PayloadKind, Trust};
use serde_json::Value;

use crate::compose::{Ask, Composition, Mode};
use crate::dialog::{Dialog, Reply};
use crate::exec_link::ExecReply;
use crate::input::{RawBody, RawEvent, VoiceAsk, VoiceReply};
use crate::keymap::{self, Action};
use crate::layout::{Layout, Rect};
use crate::paint::Painter;
use crate::palette::{Command, Palette};
use crate::screen::{fits, CellGrid, Style};
use crate::scrollback::Scroll;
use crate::session::{Role, Session, Stamp};
use crate::session_store::Record;
use crate::status::Face;
use crate::theme::Theme;
use crate::wcwidth::{clip_cols, display_width};

/// 单帧最多处理的输入事件，余下的留到下一帧。
pub const MAX_BATCH: usize = 64;

/// 单帧的等待窗口，毫秒。
pub const FRAME_MS: i32 = 16;

/// 超过此值的帧时在状态栏标记 `render=slow`。
pub const SLOW_MS: u128 = 33;

/// 顶栏文字。
const TITLE: &str = "AirymaxOS 极境 · TUI 会话";

/// 就绪提示。
const READY: &str = "会话层已就绪。";

/// 输入通道现状。
const INPUT: &str = "输入通道：键盘、语音、结构化意图（执行类经确认后执行）。";

/// 按键提示。
const KEYS: &str =
    "按键：q / Esc / Ctrl-C 退出，F2 输入法，F3 语音，PgUp/PgDn 回看，F5 重绘，F1 命令。";

/// 常态状态栏。
const FOOT: &str = "q 退出 · F2 输入法 · F3 语音 · F1 命令";

/// 回看中的状态栏；位置必须可见，否则用户不知道自己在哪一页。
const FOOT_BACK: &str = "PgDn/End 回底 · 回看 -";

/// 慢帧状态栏；降级必须可见，不得静默丢帧。
const FOOT_SLOW: &str = "render=slow · q 退出";

/// 终端小于最小尺寸时的单行提示。
const SMALL: &str = "终端过小（最小 40×12），请调整窗口后按 F5";

/// 面板动作落点签名。
type PanelStep = fn(&mut Palette);

/// 会话动作落点签名。
type AppStep = fn(&mut App);

/// 回看动作落点签名。
type ScrollStep = fn(&mut Scroll);

/// 面板按键落点表：关闭、上移与下移直接落到面板方法。
const PANEL_KEYS: [(Action, PanelStep); 5] = [
    (Action::Cancel, Palette::close),
    (Action::Menu, Palette::close),
    (Action::Quit, Palette::close),
    (Action::Up, Palette::up),
    (Action::Down, Palette::down),
];

/// 会话动作落点表：重绘与语音切换落到会话方法。
const APPLY_ACTS: [(Action, AppStep); 2] = [
    (Action::Redraw, App::repaint),
    (Action::Voice, App::toggle_voice),
];

/// 回看动作与滚动方法对照表。
const SCROLL_ACTS: [(Action, ScrollStep); 4] = [
    (Action::PageUp, Scroll::page_up),
    (Action::PageDown, Scroll::page_dn),
    (Action::Top, Scroll::home),
    (Action::Bottom, Scroll::tail),
];

/// 输入行编辑键落点签名。
type EditStep = fn(&mut App);

/// 输入行编辑键表：取消、提交与退格直接落到会话方法。
const EDIT_KEYS: [(u16, EditStep); 3] = [
    (crate::input::KEY_ESC, App::cancel_edit),
    (crate::input::KEY_ENTER, App::submit_edit),
    (crate::input::KEY_BACKSPACE, App::erase_edit),
];

/// 挂起中的执行确认：模态对话框与它将要提交的请求。
struct Confirm {
    dialog: Dialog,
    /// 将要执行的动作名。
    action: String,
    /// 意图的追踪号，执行与审计沿用同一个值。
    trace: String,
}

/// 引导期会话的状态与版面。
pub struct App {
    grid: CellGrid,
    painter: Painter,
    theme: Theme,
    out: Vec<u8>,
    /// 状态栏的文字缓冲：每帧清空重写，容量跨帧复用，稳态帧不申请堆。
    foot: String,
    scroll: Scroll,
    session: Session,
    palette: Palette,
    started: Instant,
    quit: bool,
    slow: bool,
    asr: Option<String>,
    ime: Option<&'static str>,
    edit: Composition,
    /// 当前语音草稿的置信度；非语音草稿为 `None`。
    heard: Option<f32>,
    /// 当前语音草稿的音频引用，确认后随话语留存。
    heard_ref: Option<AudioRef>,
    /// 采集是否进行中；F3 第一次置位，第二次置回。
    rec: bool,
    ime_ask: Option<Sender<Ask>>,
    voice_ask: Option<Sender<VoiceAsk>>,
    exec: Option<&'static str>,
    confirm: Option<Confirm>,
    asks: VecDeque<(String, String)>,
    /// 上一份读成功的状态面与取数时刻；读取失败时据它算 stale 秒数。
    snapshot: Option<(Face, Instant)>,
    /// 状态面已是旧快照时的秒数；有新鲜快照或首次失败为 `None`。
    stale: Option<u64>,
    /// 注入计数不可读时的状态词，与状态面同一批到达。
    inject: Option<&'static str>,
}

/// 语音降级词对应的可执行说明；词由输入层裁定，界面只补一句人能照着做的解释。
fn refusal(word: &str) -> &'static str {
    match word {
        "busy" => "语音设备忙：录音设备已被另一实例占用",
        "empty" => "语音未采到有效声音",
        "slow" => "语音通道无应答",
        _ => "语音通道不可用：未装载语音资产或无录音权限",
    }
}

impl App {
    /// 按终端尺寸建版面，使用内置主题。
    pub fn new(cols: u16, rows: u16) -> Self {
        Self::with(cols, rows, Theme::builtin())
    }

    /// 按终端尺寸与主题建版面。
    pub fn with(cols: u16, rows: u16, theme: Theme) -> Self {
        let mut app = Self {
            grid: CellGrid::new(cols, rows),
            painter: Painter::new(cols, rows),
            theme,
            out: Vec::new(),
            foot: String::new(),
            scroll: Scroll::new(),
            session: Session::new(),
            palette: Palette::new(),
            started: Instant::now(),
            quit: false,
            slow: false,
            asr: None,
            ime: None,
            edit: Composition::new(),
            heard: None,
            heard_ref: None,
            rec: false,
            ime_ask: None,
            voice_ask: None,
            exec: None,
            confirm: None,
            asks: VecDeque::new(),
            snapshot: None,
            stale: None,
            inject: None,
        };
        app.record(Role::System, READY);
        app.scroll.push(String::new());
        app.record(Role::System, INPUT);
        app.record(Role::System, KEYS);
        app
    }

    /// 收下状态面并重排；读失败时沿用上一份成功快照。
    pub fn set_face(&mut self, face: Face) {
        let face = self.settle(face);
        self.inject = face.inject;
        self.scroll.push(String::new());
        self.record(Role::System, "状态面");
        self.record(Role::System, face.probe.line());
        self.record(Role::System, face.rt.line());
        self.record(Role::System, face.disk.line());
        self.record(Role::System, face.model.line());
        self.scroll.push(String::new());
        self.record(Role::System, "追踪");
        for line in face.trace.lines() {
            self.record(Role::System, line);
        }
        self.grid.touch_all();
    }

    /// 失败读数换成上一份成功快照并记下秒数；首次失败没有快照，照实写错误。
    fn settle(&mut self, face: Face) -> Face {
        if face.reached {
            self.snapshot = Some((face.clone(), Instant::now()));
            self.stale = None;
            return face;
        }
        let Some((prior, at)) = self.snapshot.clone() else {
            self.stale = None;
            return face;
        };
        let secs = at.elapsed().as_secs();
        self.stale = Some(secs);
        self.record(
            Role::System,
            format!(
                "状态面读取失败：{}（沿用 {} 秒前的快照）",
                face.probe.text, secs
            ),
        );
        prior
    }

    /// 上次会话未正常结束时，把结论写进会话流。
    pub fn show_recovery(&mut self, prior: &Record) {
        self.record(
            Role::System,
            format!(
                "上次会话未正常结束：{}（{}）",
                prior.state.word(),
                prior.note
            ),
        );
        self.grid.touch_all();
    }

    /// 追加一条会话消息并送到屏上。
    fn record(&mut self, role: Role, text: impl Into<String>) {
        let at = Stamp::of(self.started.elapsed());
        for line in self.session.push(at, role, text) {
            self.scroll.push(line);
        }
    }

    /// 尺寸变化后重排并整屏重画。
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.grid.resize(cols, rows);
    }

    /// 处理一批输入事件。
    pub fn step(&mut self, events: &[RawEvent]) {
        let mut dirty = false;
        for event in events {
            dirty |= self.on_event(event);
        }
        if dirty {
            self.grid.touch_all();
        }
    }

    /// 处理单个事件，返回是否改变了会话内容。
    fn on_event(&mut self, event: &RawEvent) -> bool {
        match &event.body {
            RawBody::Key(key) => {
                self.on_key(key);
                false
            }
            RawBody::Structured(value) => self.on_intent(event, value),
            RawBody::Line(text) => self.on_line(event, text),
            RawBody::Transcript {
                text,
                confidence,
                audio_ref,
            } => self.on_heard(text, *confidence, audio_ref),
        }
    }

    /// 模态层优先，其次输入行，最后才是会话动作。
    fn on_key(&mut self, key: &crate::input::KeyEvent) {
        if key.action == crate::input::KeyAction::Release || self.consumed(key) {
            return;
        }
        if let Some(action) = keymap::lookup(key) {
            self.act(action);
        }
    }

    /// 把按键动作落到对应的面板或会话入口。
    fn act(&mut self, action: Action) {
        match action {
            Action::Compose => self.open_edit(Mode::Ime),
            Action::Ascii => self.open_edit(Mode::Ascii),
            other => self.perform(other),
        }
    }

    /// 确认框、命令面板与输入行先消化按键。
    fn consumed(&mut self, key: &crate::input::KeyEvent) -> bool {
        self.take_modal(key) || self.take_edit(key)
    }

    /// 确认框与命令面板是真模态；返回是否已消化这次按键。
    fn take_modal(&mut self, key: &crate::input::KeyEvent) -> bool {
        if self.confirm.is_some() {
            if let Some(action) = keymap::lookup(key) {
                self.on_confirm(action);
            }
            return true;
        }
        if self.palette.is_open() {
            if let Some(action) = keymap::lookup(key) {
                self.on_menu(action);
            }
            return true;
        }
        false
    }

    /// 输入行打开时按键归组合区；Ctrl-C 仍归退出。
    fn take_edit(&mut self, key: &crate::input::KeyEvent) -> bool {
        if !self.edit.is_open() {
            return false;
        }
        if !self.on_edit_key(key) {
            self.perform(Action::Quit);
        }
        true
    }

    /// 接上输入法工作线程；没有工作线程时输入行只能走 ASCII 直通。
    pub fn attach_ime(&mut self, ask: Sender<Ask>) {
        self.ime_ask = Some(ask);
    }

    /// 收下工作线程的一条结果：状态词照常上脸，提交文本才进会话。
    pub fn ime_reply(&mut self, reply: crate::compose::Reply) {
        self.set_ime(reply.status);
        if let Some(outcome) = reply.outcome.as_ref() {
            if let Some(text) = self.edit.apply(outcome) {
                self.land_text(Some(&text));
            }
        }
        self.grid.touch_all();
    }

    /// 接上语音工作线程；没有工作线程时 F3 只报告通道不可用。
    pub fn attach_voice(&mut self, ask: Sender<VoiceAsk>) {
        self.voice_ask = Some(ask);
    }

    /// 收下语音工作线程的一条结果：识别结果先进草稿行，确认后才成话语。
    ///
    /// `stop` 的应答最多要等满采集窗口，因此只在帧循环里非阻塞取，不在
    /// 这里发起任何请求。
    pub fn voice_reply(&mut self, reply: VoiceReply) {
        self.set_asr(reply.status.map(str::to_owned));
        self.settle_ask(&reply);
        if let Some((text, confidence, audio)) = reply.heard() {
            self.on_heard(&text, confidence, &audio);
        }
        self.grid.touch_all();
    }

    /// 依请求类型更新采集标记，并把降级词记进会话流。
    fn settle_ask(&mut self, reply: &VoiceReply) {
        let word = match reply.ask {
            VoiceAsk::Probe => return,
            VoiceAsk::Start => {
                self.rec = reply.status.is_none();
                reply.status
            }
            VoiceAsk::Stop | VoiceAsk::Cancel => {
                self.rec = false;
                reply.status
            }
        };
        if let Some(word) = word {
            self.record(Role::System, refusal(word));
        }
    }

    /// 识别结果落进草稿行；输入行或模态层占用时如实拒绝，不覆盖用户输入。
    fn on_heard(&mut self, text: &str, confidence: f32, audio: &AudioRef) -> bool {
        let text = text.trim();
        if text.is_empty() {
            self.record(Role::System, "语音识别结果为空");
            return true;
        }
        if self.confirm.is_some() || self.palette.is_open() || self.edit.is_open() {
            self.record(Role::System, "语音结果未落入草稿：输入行正忙");
            return true;
        }
        self.edit.offer(text);
        self.heard = Some(confidence);
        self.heard_ref = Some(audio.clone());
        true
    }

    /// F3：开始或结束一次采集；请求交给工作线程，帧循环不等 `stop`。
    fn toggle_voice(&mut self) {
        if self.voice_ask.is_none() {
            self.record(Role::System, "语音通道不可用（未接线）");
            self.grid.touch_all();
            return;
        }
        if self.rec {
            self.rec = false;
            self.send_voice(VoiceAsk::Stop);
            self.record(Role::System, "语音采集结束，等待识别…");
        } else {
            self.rec = true;
            self.send_voice(VoiceAsk::Start);
            self.record(Role::System, "语音采集已请求，再按 F3 结束");
        }
        self.grid.touch_all();
    }

    /// 把一条采集请求交给工作线程；没有工作线程时已由 [`App::toggle_voice`] 拦下。
    fn send_voice(&mut self, ask: VoiceAsk) {
        if let Some(tx) = &self.voice_ask {
            let _ = tx.send(ask);
        }
    }

    /// 打开、切换或关闭输入行；离开输入法形态时清掉对端的组合。
    fn open_edit(&mut self, mode: Mode) {
        let before = self.edit.toggle(mode);
        if before == Mode::Ime && self.edit.mode() != Mode::Ime {
            self.ask(Ask::Reset);
        }
        if self.edit.mode() != Mode::Voice {
            self.heard = None;
            self.heard_ref = None;
        }
        self.grid.touch_all();
    }

    /// 发一条请求给工作线程；没有工作线程时如实丢弃（状态栏已标 ime）。
    fn ask(&mut self, ask: Ask) {
        if let Some(tx) = &self.ime_ask {
            let _ = tx.send(ask);
        }
    }

    /// 输入行内的按键：Ctrl-C 让位给退出，其余全部归组合区。
    ///
    /// 返回 `false` 只表示 Ctrl-C——退出键在任何层都必须有效。
    fn on_edit_key(&mut self, key: &crate::input::KeyEvent) -> bool {
        if key.mods.ctrl {
            return self.ctrl_edit(key.code);
        }
        self.edit_key(key);
        true
    }

    /// 输入行内的非 Ctrl 按键；未命中编辑键的字节交给组合区。
    fn edit_key(&mut self, key: &crate::input::KeyEvent) {
        if key.code == crate::input::KEY_F2 {
            self.open_edit(Mode::Ime);
            return;
        }
        let step = EDIT_KEYS
            .iter()
            .find_map(|&(code, act)| (code == key.code).then_some(act));
        if let Some(step) = step {
            step(self);
            return;
        }
        self.feed_edit(key);
    }

    /// Ctrl 组合：只把 Ctrl-C 让给退出层，其余按键留在输入行内。
    fn ctrl_edit(&mut self, code: u16) -> bool {
        match code {
            crate::input::KEY_C => false,
            crate::input::KEY_BACKSLASH => {
                self.open_edit(Mode::Ascii);
                true
            }
            _ => true,
        }
    }

    /// Esc：无论哪一侧都取消本次输入并关闭输入行；语音草稿不留下 Intent。
    fn cancel_edit(&mut self) {
        if self.edit.mode() == Mode::Ime {
            self.ask(Ask::Reset);
        }
        self.edit.close();
        self.heard = None;
        self.heard_ref = None;
        self.grid.touch_all();
    }

    /// 提交：输入法侧发 commit，草稿侧把缓冲区交给会话。
    ///
    /// 语音草稿确认后的产出是一条用户话语，不是动作：它只进会话流，
    /// 不挂确认框、不提交执行面——语音不绕过审批。
    fn submit_edit(&mut self) {
        match self.edit.mode() {
            Mode::Ime => self.ask(Ask::Commit),
            Mode::Voice => self.confirm_draft(),
            _ => {
                if let Some(text) = self.edit.submit() {
                    self.land_text(Some(&text));
                    self.grid.touch_all();
                }
            }
        }
    }

    /// 确认语音草稿：话语上屏，音频引用作为可回放的凭据随行留存。
    fn confirm_draft(&mut self) {
        let Some(text) = self.edit.submit() else {
            return;
        };
        self.land_text(Some(&text));
        if let Some(audio) = self.heard_ref.take() {
            self.record(
                Role::System,
                format!(
                    "语音引用 {}ms · {}",
                    audio.duration_ms,
                    digest_head(&audio.digest)
                ),
            );
        }
        self.edit.close();
        self.heard = None;
        self.grid.touch_all();
    }

    /// 退格：草稿侧删一个字符；输入法侧清空本轮组合（协议无逐键删）。
    fn erase_edit(&mut self) {
        if self.edit.is_editable() {
            if self.edit.backspace() {
                self.grid.touch_all();
            }
            return;
        }
        self.edit.clear();
        self.ask(Ask::Reset);
        self.grid.touch_all();
    }

    /// 一个可打印键：草稿侧进本地缓冲，输入法侧交给工作线程。
    fn feed_edit(&mut self, key: &crate::input::KeyEvent) {
        let Some(byte) = crate::input::key_byte_of(key) else {
            return;
        };
        if self.edit.is_editable() {
            if self.edit.feed(byte) {
                self.grid.touch_all();
            }
            return;
        }
        self.ask(Ask::Key(byte));
    }

    /// 确认框内的按键：Enter 确认、Esc 取消，其余一律不归会话。
    ///
    /// 确认框是真模态——`q` 与 Ctrl-C 在框上不退出，防止确认与退出同帧
    /// 发生；框答复之后才回到会话的按键流。
    fn on_confirm(&mut self, action: Action) {
        let Some(confirm) = self.confirm.as_mut() else {
            return;
        };
        match action {
            Action::Enter => confirm.dialog.enter(),
            Action::Cancel => confirm.dialog.cancel(),
            _ => return,
        }
        let confirm = self.confirm.take().expect("确认框在场");
        self.finish_confirm(confirm);
    }

    /// 确认框落定：同意则入队并记账，取消则只记一行。
    fn finish_confirm(&mut self, confirm: Confirm) {
        match confirm.dialog.reply() {
            Reply::Yes => self.accept_confirm(&confirm),
            Reply::No => self.record(Role::Exec, format!("{} · 已取消", confirm.action)),
            _ => {}
        }
        self.grid.touch_all();
    }

    /// 同意执行：动作与追踪号一起入队，并在会话流里记一行。
    fn accept_confirm(&mut self, confirm: &Confirm) {
        self.asks
            .push_back((confirm.action.clone(), confirm.trace.clone()));
        self.record(
            Role::Exec,
            format!(
                "{} · 已提交（追踪 {}…）",
                confirm.action,
                &confirm.trace[..8]
            ),
        );
    }

    /// 批处理的一行：适配器已按 §3.4 校验为一条完整意图，这里与结构化
    /// 来源共用同一条解析路径，不另立一份字段表。
    fn on_line(&mut self, event: &RawEvent, text: &str) -> bool {
        match serde_json::from_str::<Value>(text) {
            Ok(value) => self.on_intent(event, &value),
            Err(_) => {
                self.record(Role::System, "批处理行不可解析");
                true
            }
        }
    }

    /// 一条结构化意图：执行类走确认，文本与音频引用落到会话面。
    ///
    /// 文本与音频引用不是动作：前者是 IME 或语音确认后的用户话语，后者是
    /// 回放要用的引用记录。两者都只进会话，不挂确认框、不提交执行面。
    fn on_intent(&mut self, event: &RawEvent, value: &Value) -> bool {
        let Ok(intent) = serde_json::from_value::<Intent>(value.clone()) else {
            self.record(Role::System, "结构化意图不可解析");
            return true;
        };
        match intent.payload.kind {
            PayloadKind::Structured => self.offer_exec(&intent, event.trust),
            PayloadKind::Text => {
                self.land_text(intent.payload.text.as_deref());
                true
            }
            PayloadKind::AudioRef => {
                self.land_audio(intent.payload.audio_ref.as_ref());
                true
            }
        }
    }

    /// 文本意图：去空白后按用户话语上屏；空文本是明确的失败路径。
    fn land_text(&mut self, text: Option<&str>) {
        match text.map(str::trim).filter(|text| !text.is_empty()) {
            Some(text) => self.record(Role::User, text),
            None => self.record(Role::System, "文本意图缺少文本"),
        }
    }

    /// 音频引用意图：只显示时长与摘要头，路径与全文留在意图记录里。
    fn land_audio(&mut self, audio: Option<&AudioRef>) {
        match audio {
            Some(audio) => self.record(
                Role::User,
                format!(
                    "[语音 {}ms · {}]",
                    audio.duration_ms,
                    digest_head(&audio.digest)
                ),
            ),
            None => self.record(Role::System, "音频引用缺少引用"),
        }
    }

    /// 执行类意图：约束预检通过才挂确认框；同一时刻只挂一个。
    fn offer_exec(&mut self, intent: &Intent, trust: Trust) -> bool {
        let Some(structured) = intent.payload.structured.as_ref() else {
            self.record(Role::System, "结构化意图缺少动作");
            return true;
        };
        let action = structured.action.clone();
        if let Verdict::Deny(reason) = decide(&intent.constraints, trust, &action) {
            self.record(
                Role::Exec,
                format!("{action} · 拒绝执行（{}）", reason_word(reason)),
            );
            return true;
        }
        if self.confirm.is_some() {
            self.record(Role::Exec, format!("{action} · 待确认中，本条已忽略"));
            return true;
        }
        self.confirm = Some(Confirm {
            dialog: Dialog::confirm(
                "确认执行",
                vec![
                    format!("动作：{action}"),
                    String::new(),
                    "Enter 确认 · Esc 取消".to_owned(),
                ],
            ),
            action,
            trace: intent.trace_id.to_hex(),
        });
        true
    }

    /// 重排版面并生成这一帧的字节。
    pub fn draw(&mut self) {
        self.compose();
        self.out.clear();
        let Self {
            grid, painter, out, ..
        } = self;
        painter.paint(grid, out);
    }

    /// 只重排版面并交出脏行网格，供帧缓冲后端逐格上屏。
    pub fn plot(&mut self) -> &mut CellGrid {
        self.compose();
        &mut self.grid
    }

    /// 这一帧要写出的字节；空表示屏幕无需变化。
    pub fn bytes(&self) -> &[u8] {
        &self.out
    }

    /// 帧缓冲的常驻堆字节数：输出缓冲、前后两张网格与脏标记。
    ///
    /// 每帧的临时字符串不进这个数——它们在同一帧内分配并释放，容量
    /// 不随帧数增长；QG-08 判的是这份常驻堆不超标、帧间不增长。
    pub fn heap_bytes(&self) -> usize {
        self.out.capacity() + self.grid.heap() + self.painter.heap()
    }

    /// 用户是否已要求退出。
    pub fn done(&self) -> bool {
        self.quit
    }

    /// 记录本帧是否超出预算；标记变化时只重画状态栏。
    pub fn mark(&mut self, slow: bool) {
        if slow == self.slow {
            return;
        }
        self.slow = slow;
        self.grid.touch(self.grid.rows().saturating_sub(1));
    }

    /// 收下语音通道的降级状态；就绪传 `None`。
    ///
    /// 取值是网关给出的三个词之一（`unavailable` / `busy` / `empty`）。
    /// 降级必须出现在状态栏：静默掉它，用户只会觉得「按了没反应」，
    /// 而真正的原因（没有模型、设备被别的实例占着）再也查不到。
    pub fn set_asr(&mut self, status: Option<String>) {
        if status == self.asr {
            return;
        }
        self.asr = status;
        self.grid.touch(self.grid.rows().saturating_sub(1));
    }

    /// 收下输入法的降级状态；就绪传 `None`。
    ///
    /// 取值是客户端给出的四个词之一（`down` / `slow` / `recovering` /
    /// `no-dict`）。键入不产字是 IME 退出后的既定行为，状态栏必须同时给出
    /// 原因，用户才知道该等一等还是该直通；`no-dict` 说明会话通着、只是
    /// 没有词典，组合照常而候选为空。
    pub fn set_ime(&mut self, status: Option<&'static str>) {
        if status == self.ime {
            return;
        }
        self.ime = status;
        self.grid.touch(self.grid.rows().saturating_sub(1));
    }

    /// 写一条系统提示；启动期降级与入口拒绝从这里上屏。
    pub fn note(&mut self, text: impl Into<String>) {
        self.record(Role::System, text);
        self.grid.touch_all();
    }

    /// 收下执行链路的降级词（`unavailable` / `slow`）；就绪传 `None`。
    ///
    /// 口径与语音一致：四态里任何非就绪态都必须在状态栏可见，静默掉它，
    /// 用户只会觉得「按了没反应」。
    pub fn set_exec(&mut self, word: Option<&'static str>) {
        if word == self.exec {
            return;
        }
        self.exec = word;
        self.grid.touch(self.grid.rows().saturating_sub(1));
    }

    /// 取走已确认、等待发送的执行请求；帧循环每帧取一次。
    pub fn take_asks(&mut self) -> Vec<(String, String)> {
        self.asks.drain(..).collect()
    }

    /// 收下一次执行的回执：应答逐列回显，链路故障落状态栏并写明原因。
    ///
    /// 状态三列（状态串、返回码、建议）加上两条输出是回显的全部内容；
    /// 不反查失败码表，守护带回什么列就说什么话。
    pub fn exec_reply(&mut self, reply: ExecReply) {
        match reply.outcome {
            Ok(answered) => {
                self.set_exec(None);
                self.record(Role::Exec, render_answer(&reply.action, &answered));
            }
            Err(state) => {
                self.set_exec(state.word());
                self.note(format!(
                    "执行面链路降级：exec={}",
                    state.word().unwrap_or("unknown")
                ));
            }
        }
        self.grid.touch_all();
    }

    /// 面板内的按键：上下选、回车执行、Esc 或 F1 关闭。
    fn on_menu(&mut self, action: Action) {
        if !self.menu_step(action) {
            return;
        }
        self.grid.touch_all();
    }

    /// 面板按键的落点；未命中的动作不改面板也不标脏。
    fn menu_step(&mut self, action: Action) -> bool {
        if action == Action::Enter {
            self.commit_menu();
            return true;
        }
        let Some(act) = PANEL_KEYS
            .iter()
            .find_map(|&(want, act)| (want == action).then_some(act))
        else {
            return false;
        };
        act(&mut self.palette);
        true
    }

    /// 面板确认：先收起面板，再把选中的动作交给统一执行路径。
    fn commit_menu(&mut self) {
        let chosen = self.palette.chosen();
        self.palette.close();
        if let Some(command) = chosen {
            self.perform(command.action());
        }
    }

    /// 执行一个动作；直接按键与面板选中走同一条路径。
    fn perform(&mut self, action: Action) {
        match action {
            Action::Up | Action::Down | Action::Enter => return,
            Action::Compose | Action::Ascii => return,
            Action::PageUp | Action::PageDown | Action::Top | Action::Bottom => {
                return self.scroll_to(action);
            }
            _ => {}
        }
        self.apply(action);
        self.grid.touch_all();
    }

    /// 执行不改变回看位置的会话动作。
    fn apply(&mut self, action: Action) {
        if matches!(action, Action::Quit | Action::Cancel) {
            self.quit = true;
            return;
        }
        if action == Action::Menu {
            self.palette.toggle();
            return;
        }
        let Some(act) = APPLY_ACTS
            .iter()
            .find_map(|&(want, act)| (want == action).then_some(act))
        else {
            return;
        };
        act(self);
    }

    /// 整屏重画：版面清空交给下一帧，绘制器丢掉脏行记录。
    fn repaint(&mut self) {
        self.grid.force_all();
        self.painter.repaint();
    }

    /// 回看动作；只有上下页与首尾四键到这里，其余动作原样忽略。
    fn scroll_to(&mut self, action: Action) {
        let Some(act) = SCROLL_ACTS
            .iter()
            .find_map(|&(want, act)| (want == action).then_some(act))
        else {
            return;
        };
        act(&mut self.scroll);
        self.grid.touch_all();
    }

    /// 正文流：从正文区顶端逐行落格，超出高度即停。
    fn paint_lines(&mut self, body: Rect, view: u16) {
        let lines = self.scroll.view(body.w, view);
        for (at, line) in lines.iter().enumerate() {
            let at = at as u16;
            if at >= body.h {
                break;
            }
            self.grid
                .put(body.x, body.y + at, clip_cols(line, body.w), Style::DEFAULT);
        }
    }

    /// 全屏重排：顶栏、会话流与状态栏；尺寸不足时只留一行提示。
    fn compose(&mut self) {
        let cols = self.grid.cols();
        let rows = self.grid.rows();
        self.grid.clear(Style::DEFAULT);
        if !fits(cols, rows) {
            self.grid.put(0, 0, clip_cols(SMALL, cols), Style::DEFAULT);
            return;
        }
        let area = Layout::of(cols, rows);
        self.paint_head(&area);
        self.paint_body(&area);
        self.paint_foot(&area);
    }

    /// 顶栏底色加标题。
    fn paint_head(&mut self, area: &Layout) {
        let head = area.head;
        let style = self.theme.bar;
        self.grid.fill_row(head.y, style);
        self.grid.put(
            head.x + 1,
            head.y,
            clip_cols(TITLE, head.w.saturating_sub(1)),
            style,
        );
    }

    /// 正文流与压在其上的面板、确认框与输入行。
    fn paint_body(&mut self, area: &Layout) {
        // 输入行压在正文最后一行：先为它留出一行，最新一条话语才不会被盖住。
        let banner = self.edit.is_open() as u16;
        self.paint_lines(area.body, area.body.h.saturating_sub(banner));
        if self.palette.is_open() {
            self.paint_menu(area.body);
        }
        if self.confirm.is_some() {
            self.paint_confirm(area.body);
        }
        if self.edit.is_open() && area.body.h > 1 {
            self.paint_edit(area.body);
        }
    }

    /// 状态栏：先铺底色，再写入降级词与键位提示。
    fn paint_foot(&mut self, area: &Layout) {
        if area.foot.is_empty() {
            return;
        }
        self.grid.fill_row(area.foot.y, self.theme.foot);
        self.footer();
        let Self {
            grid, foot, theme, ..
        } = self;
        grid.put(
            area.foot.x + 1,
            area.foot.y,
            clip_cols(foot.as_str(), area.foot.w.saturating_sub(2)),
            theme.foot,
        );
    }

    /// 状态栏文字随慢帧与回看位置切换；语音、输入法、状态面与注入计数的
    /// 降级各追一词。
    /// 状态栏一行：降级词打头，键位提示垫后。
    ///
    /// 最窄终端放不下整行时，被裁的只能是尾部的提示——降级词若被裁掉，
    /// 用户面对的就是「按了没反应」。
    /// 状态栏写进自己的缓冲：每帧只清空与追加，容量跨帧保留，稳态帧因此
    /// 一次堆申请都不发生；每帧新建字符串会让「静止时一帧写不出一个字节」
    /// 仍然花掉两次分配。
    fn footer(&mut self) {
        let Self {
            foot,
            rec,
            exec,
            asr,
            ime,
            inject,
            stale,
            slow,
            scroll,
            ..
        } = self;
        foot.clear();
        if *rec {
            foot.push_str("asr=rec · ");
        }
        push_opt(foot, "exec", exec.as_deref());
        push_opt(foot, "asr", asr.as_deref());
        push_opt(foot, "ime", ime.as_deref());
        push_opt(foot, "inject", inject.as_deref());
        if let Some(secs) = stale {
            let _ = write!(foot, "probe=stale:{secs} · ");
        }
        footer_tail(foot, *slow, scroll);
    }

    /// 输入行压在会话流最后一行；整行着色，明确「按键归这里」。
    fn paint_edit(&mut self, body: Rect) {
        let row = body.y + body.h - 1;
        self.grid.fill_row(row, self.theme.foot);
        let text = self.edit_text();
        self.grid.put(
            body.x + 1,
            row,
            clip_cols(&text, body.w.saturating_sub(2)),
            self.theme.foot,
        );
    }

    /// 输入行文字：输入法侧给全拼与候选，草稿侧给带置信度的缓冲区。
    fn edit_text(&self) -> String {
        match self.edit.mode() {
            Mode::Closed => String::new(),
            Mode::Ascii => format!("直通：{}▏（Enter 提交 · Esc 取消）", self.edit.typed()),
            Mode::Voice => self.draft_text(),
            Mode::Ime => self.ime_text(),
        }
    }

    /// 语音草稿行：置信度与待确认文本；确认前不产生任何话语。
    fn draft_text(&self) -> String {
        let head = match self.heard {
            Some(given) => format!("语音 {:.0}%：", given * 100.0),
            None => "语音：".to_owned(),
        };
        format!("{head}{}▏（Enter 确认 · Esc 放弃）", self.edit.typed())
    }

    /// 输入法组合行：全拼、候选与降级词；无候选时如实写「无候选」。
    fn ime_text(&self) -> String {
        let keys = self.edit.preedit();
        if keys.is_empty() {
            let mut line = "输入：键入拼音 · Enter 提交 · Esc 取消".to_owned();
            if let Some(word) = self.ime {
                line.push_str(&format!(" · ime={word}"));
            }
            return line;
        }
        if self.edit.candidates().is_empty() {
            return format!("输入：{keys}（无候选）");
        }
        let mut line = format!("输入：{keys} ▏");
        for (at, text) in self.edit.candidates().iter().take(8).enumerate() {
            line.push_str(&format!(" {}{text}", at + 1));
        }
        line
    }

    /// 在正文区域居中画出命令面板；放不下时宁可不画，也不压掉正文。
    fn paint_menu(&mut self, body: Rect) {
        let h = Command::ALL.len() as u16 + 2;
        let w = body.w.min(34);
        let Some((x, y, inner)) = centered(body, h, w) else {
            return;
        };
        self.grid
            .put(x, y, &top_rule(inner, "命令"), Style::DEFAULT);
        for (at, command) in Command::ALL.iter().enumerate() {
            let style = if at == self.palette.at() {
                self.theme.foot
            } else {
                Style::DEFAULT
            };
            let row = menu_row(*command, inner);
            self.grid
                .put(x, y + 1 + at as u16, &format!("│{row}│"), style);
        }
        self.grid
            .put(x, y + h - 1, &bottom_rule(inner), Style::DEFAULT);
    }

    /// 在正文区域居中画出执行确认框；放不下时宁可不画。
    fn paint_confirm(&mut self, body: Rect) {
        let Some(confirm) = self.confirm.as_ref() else {
            return;
        };
        let rows = confirm.dialog.rows();
        let h = rows.len() as u16 + 2;
        let w = body.w.min(40);
        let Some((x, y, inner)) = centered(body, h, w) else {
            return;
        };
        self.grid
            .put(x, y, &top_rule(inner, "确认"), Style::DEFAULT);
        for (at, row) in rows.iter().enumerate() {
            let line = body_row(row, inner);
            self.grid
                .put(x, y + 1 + at as u16, &format!("│{line}│"), Style::DEFAULT);
        }
        self.grid
            .put(x, y + h - 1, &bottom_rule(inner), Style::DEFAULT);
    }
}

/// 追加一个可选键值段，缺席时不写任何文本。
fn push_opt(foot: &mut String, key: &str, val: Option<&str>) {
    if let Some(word) = val {
        let _ = write!(foot, "{key}={word} · ");
    }
}

/// 状态栏尾段：慢帧提示优先，其次回看位置与底部提示。
fn footer_tail(foot: &mut String, slow: bool, scroll: &Scroll) {
    if slow {
        foot.push_str(FOOT_SLOW);
    } else if scroll.is_tail() {
        foot.push_str(FOOT);
    } else {
        let _ = write!(foot, "{FOOT_BACK}{}", scroll.back());
    }
}

/// 在正文上给一个 h 行、w 列的框求居中落点；放不下时返回空。
///
/// 面板与确认框共用这一套落点：`w < 16` 是边框可读的下限，整块放弃
/// 而不是画出半截框。
fn centered(body: Rect, h: u16, w: u16) -> Option<(u16, u16, u16)> {
    if w < 16 || body.h < h {
        return None;
    }
    Some((body.x + (body.w - w) / 2, body.y + (body.h - h) / 2, w - 2))
}

/// 面板上边框，带标题。
fn top_rule(inner: u16, head: &str) -> String {
    let title = format!("─ {head} ");
    let rest = usize::from(inner).saturating_sub(display_width(&title));
    format!("┌{title}{}┐", "─".repeat(rest))
}

/// 一行正文：左侧起，宽度不足时先截断再补空格。
fn body_row(text: &str, inner: u16) -> String {
    let width = inner.saturating_sub(2);
    let clipped = clip_cols(text, width).to_owned();
    let pad = usize::from(width).saturating_sub(display_width(&clipped));
    format!(" {clipped}{}", " ".repeat(pad))
}

/// 把一次执行的可观测列折成会话行：状态三列在前，输出按行缩进在后。
fn render_answer(action: &str, answered: &Answered) -> String {
    let mut lines = vec![action.to_owned()];
    let mut head = format!("状态 {} · 返回码 {}", answered.status, answered.errno);
    if let Some(code) = answered.code {
        head.push_str(&format!(" · 退出码 {code}"));
    }
    lines.push(head);
    lines.push(format!("建议 {}", answered.advice));
    lines.extend(
        answered
            .reason
            .as_deref()
            .map(|reason| format!("原因 {reason}")),
    );
    lines.extend(
        answered
            .approval
            .as_deref()
            .map(|name| format!("审批 {name}")),
    );
    let mut push = |label: &str, text: &str, cut: bool| {
        let body = clip(text, cut);
        if !body.is_empty() {
            lines.push(format!("{label}：\n{}", indent(&body)));
        }
    };
    push("输出", &answered.stdout, answered.stdout_cut);
    push("错误", &answered.stderr, answered.stderr_cut);
    lines.join("\n")
}

/// 输出取前四行，超出行数以省略行收尾；字节级截断标记如实保留。
fn clip(text: &str, cut: bool) -> String {
    const LINES: usize = 4;
    let total = text.lines().count();
    let mut rows: Vec<String> = text.lines().take(LINES).map(str::to_owned).collect();
    if total > LINES {
        rows.push(format!("……（余 {} 行略）", total - LINES));
    }
    let mut joined = rows.join("\n");
    if cut {
        joined.push_str("（已截断）");
    }
    joined
}

/// 每行缩进两格，与会话正文区分。
fn indent(text: &str) -> String {
    text.lines()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 约束预检拒绝的原因词；只说门禁说了什么，不翻译成别的口径。
fn reason_word(reason: Reason) -> &'static str {
    match reason {
        Reason::DenyList => "命中黑名单",
        Reason::AllowList => "不在白名单",
        Reason::NoList => "自动化来源未列白名单",
    }
}

/// 摘要前八位；去掉 `sha256:` 前缀，不足八位则原样返回。
fn digest_head(digest: &str) -> &str {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
    hex.char_indices()
        .nth(8)
        .map_or(hex, |(end, _)| &hex[..end])
}

/// 面板下边框。
fn bottom_rule(inner: u16) -> String {
    format!("└{}┘", "─".repeat(usize::from(inner)))
}

/// 一行命令：左侧名称、右侧直接键；宽度不足时先截断再补空格。
fn menu_row(command: Command, inner: u16) -> String {
    let left = format!(" {}", command.label());
    let right = format!("{} ", command.hint());
    let used = display_width(&left) + display_width(&right);
    if used <= usize::from(inner) {
        return format!("{left}{}{right}", " ".repeat(usize::from(inner) - used));
    }
    let text = format!(" {} {}", command.label(), command.hint());
    let clipped = clip_cols(&text, inner).to_owned();
    let pad = usize::from(inner).saturating_sub(display_width(&clipped));
    format!("{clipped}{}", " ".repeat(pad))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{
        KeyAction, KeyEvent, Mods, MonoTime, SourceKind, TraceId, Trust, KEY_BACKSLASH, KEY_C,
        KEY_DOWN, KEY_END, KEY_ENTER, KEY_ESC, KEY_F1, KEY_F2, KEY_F5, KEY_PAGEUP, KEY_Q,
    };
    use crate::screen::{MIN_COLS, MIN_ROWS};
    use crate::session_store::{Record, State};
    use crate::status::Item;
    use crate::trace_view::View;
    use boot_ime::reply::Outcome;

    fn event(key: KeyEvent) -> RawEvent {
        RawEvent {
            trace_id: TraceId([0; 16]),
            source: SourceKind::Key,
            trust: Trust::T0,
            at: MonoTime(0),
            body: RawBody::Key(key),
        }
    }

    fn key(code: u16, ctrl: bool) -> RawEvent {
        let mods = Mods {
            shift: false,
            ctrl,
            alt: false,
        };
        event(KeyEvent {
            code,
            mods,
            action: KeyAction::Press,
        })
    }

    fn app() -> App {
        App::new(MIN_COLS, MIN_ROWS)
    }

    /// 宽终端：执行回显行带角色与时间前缀，超过最小宽度会换行拆词，
    /// 按整行取词断言时用这一档。
    fn wide() -> App {
        App::new(80, 24)
    }

    fn text(app: &App) -> String {
        String::from_utf8_lossy(app.bytes()).into_owned()
    }

    /// 一份读成功的状态面。
    fn ok_face() -> Face {
        Face {
            probe: Item {
                name: "探针",
                text: "ok".to_owned(),
            },
            rt: Item {
                name: "实时",
                text: "ok".to_owned(),
            },
            disk: Item {
                name: "磁盘",
                text: "ok".to_owned(),
            },
            model: Item {
                name: "服务",
                text: "ok".to_owned(),
            },
            trace: View::failed("未安装"),
            reached: true,
            inject: None,
        }
    }

    /// 一份读空的状态面：探针项就是错误原文。
    fn lost_face() -> Face {
        Face {
            probe: Item {
                name: "探针",
                text: "读取超时".to_owned(),
            },
            rt: Item {
                name: "实时",
                text: "读取超时".to_owned(),
            },
            disk: Item {
                name: "磁盘",
                text: "读取超时".to_owned(),
            },
            model: Item {
                name: "服务",
                text: "读取超时".to_owned(),
            },
            trace: View::failed("读取超时"),
            reached: false,
            inject: None,
        }
    }

    #[test]
    fn the_first_frame_draws_the_title() {
        let mut app = app();
        app.draw();
        assert!(text(&app).contains(TITLE));
    }

    #[test]
    fn a_settled_screen_writes_nothing() {
        let mut app = app();
        app.draw();
        app.draw();
        assert!(app.bytes().is_empty());
    }

    #[test]
    fn a_release_does_not_quit() {
        let mut app = app();
        app.step(&[event(KeyEvent {
            code: KEY_Q,
            mods: Mods::default(),
            action: KeyAction::Release,
        })]);
        assert!(!app.done());
    }

    #[test]
    fn q_and_escape_end_the_session() {
        for key in [key(KEY_Q, false), key(KEY_ESC, false), key(KEY_C, true)] {
            let mut app = app();
            app.step(&[key]);
            assert!(app.done());
        }
    }

    #[test]
    fn a_plain_c_does_not_quit() {
        let mut app = app();
        app.step(&[key(KEY_C, false)]);
        assert!(!app.done());
    }

    #[test]
    fn f5_repaints_every_row() {
        let mut app = app();
        app.draw();
        app.step(&[key(KEY_F5, false)]);
        app.draw();
        assert!(!app.bytes().is_empty());
    }

    #[test]
    fn a_slow_frame_is_visible_in_the_status_bar() {
        let mut app = app();
        app.draw();
        app.mark(true);
        app.draw();
        assert!(text(&app).contains(FOOT_SLOW));
    }

    #[test]
    fn a_degraded_voice_channel_is_visible_and_clearable() {
        let mut app = App::new(80, 24);
        app.draw();
        app.set_asr(Some("busy".to_owned()));
        app.draw();
        assert!(text(&app).contains("asr=busy"));
        app.set_asr(Some("busy".to_owned()));
        app.draw();
        assert!(app.bytes().is_empty(), "同一状态不该重画");
        app.set_asr(None);
        app.draw();
        assert!(!text(&app).contains("asr="));
    }

    #[test]
    fn a_down_ime_is_visible_and_clearable() {
        let mut app = App::new(80, 24);
        app.draw();
        app.set_ime(Some("down"));
        app.draw();
        assert!(text(&app).contains("ime=down"));
        app.set_ime(Some("down"));
        app.draw();
        assert!(app.bytes().is_empty(), "同一状态不该重画");
        app.set_ime(None);
        app.draw();
        assert!(!text(&app).contains("ime="));
    }

    #[test]
    fn a_dictless_ime_is_visible_and_clearable() {
        let mut app = App::new(80, 24);
        app.draw();
        app.set_ime(Some("no-dict"));
        app.draw();
        assert!(text(&app).contains("ime=no-dict"));
        app.set_ime(None);
        app.draw();
        assert!(!text(&app).contains("ime="));
    }

    #[test]
    fn a_lost_injection_count_is_visible() {
        let mut app = App::new(80, 24);
        app.draw();
        let mut face = ok_face();
        face.inject = Some("unknown");
        app.set_face(face);
        app.draw();
        assert!(text(&app).contains("inject=unknown"));
    }

    /// 先成功再失败：状态栏标出秒数，面板仍是上一份快照。
    #[test]
    fn a_failed_probe_marks_the_snapshot_stale() {
        let mut app = App::new(80, 24);
        app.draw();
        app.set_face(ok_face());
        app.draw();
        assert!(!text(&app).contains("probe=stale:"));
        app.set_face(lost_face());
        app.draw();
        let screen = text(&app);
        assert!(screen.contains("probe=stale:"), "{screen}");
        let secs: String = screen
            .split("probe=stale:")
            .nth(1)
            .expect("有 stale 标记")
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        assert!(!secs.is_empty(), "必须带整秒数：{screen}");
    }

    /// 第一次就读不到：没有快照可沿用，照实把错误写进状态面。
    #[test]
    fn a_first_failed_probe_shows_the_error() {
        let mut app = App::new(80, 24);
        app.draw();
        app.set_face(lost_face());
        app.draw();
        let screen = text(&app);
        assert!(!screen.contains("probe=stale:"), "{screen}");
        assert!(screen.contains("读取超时"), "{screen}");
    }

    #[test]
    fn a_small_terminal_shows_one_line() {
        let mut app = App::new(MIN_COLS - 4, MIN_ROWS - 2);
        app.draw();
        assert!(text(&app).contains("终端过小"));
    }

    #[test]
    fn paging_up_and_end_move_the_view() {
        let mut app = app();
        let face = ok_face;
        for _ in 0..5 {
            app.set_face(face());
        }
        app.draw();
        app.step(&[key(KEY_PAGEUP, false)]);
        app.draw();
        assert!(text(&app).contains("回看 -"));
        app.step(&[key(KEY_END, false)]);
        app.draw();
        assert!(text(&app).contains(FOOT));
        assert!(!text(&app).contains("回看 -"));
    }

    #[test]
    fn f1_opens_the_command_menu() {
        let mut app = app();
        app.draw();
        app.step(&[key(KEY_F1, false)]);
        app.draw();
        let screen = text(&app);
        assert!(screen.contains("命令"));
        assert!(screen.contains("退出会话"));
    }

    #[test]
    fn escape_closes_the_menu_without_quitting() {
        let mut app = app();
        app.step(&[key(KEY_F1, false)]);
        app.step(&[key(KEY_ESC, false)]);
        assert!(!app.done());
        app.draw();
        assert!(!text(&app).contains("退出会话"));
    }

    #[test]
    fn enter_runs_the_selected_command() {
        let mut app = app();
        app.step(&[key(KEY_F1, false)]);
        for _ in 0..3 {
            app.step(&[key(KEY_DOWN, false)]);
        }
        app.step(&[key(KEY_ENTER, false)]);
        assert!(app.done());
    }

    #[test]
    fn a_previous_bad_session_is_named_on_screen() {
        let mut app = app();
        app.show_recovery(&Record {
            state: State::Fallback,
            note: "panic: gone".to_owned(),
        });
        app.draw();
        let screen = text(&app);
        assert!(screen.contains("上次会话未正常结束"));
        assert!(screen.contains("panic: gone"));
    }

    #[test]
    fn a_resize_redraws_at_the_new_width() {
        let mut app = app();
        app.draw();
        app.resize(80, 24);
        app.draw();
        assert!(text(&app).contains(TITLE));
        assert!(text(&app).contains(FOOT));
    }

    /// 一条执行类意图，`constraints` 直接拼进 JSON 尾部。
    fn intent(action: &str, constraints: &str) -> RawEvent {
        let text = format!(
            r#"{{"schema":"airy.intent/1","trace_id":"9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b40","ts":"2026-11-17T10:02:11+08:00","source":{{"kind":"api","device":"sock"}},"trust":{{"level":"T1","principal":"uid:1000"}},"session":{{"mode":"tui","id":"s-1"}},"payload":{{"kind":"structured","structured":{{"action":"{action}"}}}}{constraints}}}"#
        );
        structured(text.as_str())
    }

    /// 一条文本类意图。
    fn text_intent() -> RawEvent {
        structured(
            r#"{"schema":"airy.intent/1","trace_id":"9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b40","ts":"2026-11-17T10:02:11+08:00","source":{"kind":"api","device":"sock"},"trust":{"level":"T1","principal":"uid:1000"},"session":{"mode":"tui","id":"s-1"},"payload":{"kind":"text","text":"看看磁盘"}}"#,
        )
    }

    /// 一条音频引用意图。
    fn audio_intent() -> RawEvent {
        structured(
            r#"{"schema":"airy.intent/1","trace_id":"9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b40","ts":"2026-11-17T10:02:11+08:00","source":{"kind":"api","device":"sock"},"trust":{"level":"T1","principal":"uid:1000"},"session":{"mode":"tui","id":"s-1"},"payload":{"kind":"audio-ref","audio_ref":{"path":"asr/s-1.wav","digest":"sha256:a1b2c3d4e5f60718","duration_ms":1200}}}"#,
        )
    }

    /// 把一条意图 JSON 包成 C3 来源的结构化事件。
    fn structured(text: &str) -> RawEvent {
        let value = serde_json::from_str(text).expect("意图可解析");
        RawEvent {
            trace_id: TraceId([9; 16]),
            source: SourceKind::Api,
            trust: Trust::T1,
            at: MonoTime(0),
            body: RawBody::Structured(value),
        }
    }

    /// 把一条意图 JSON 包成 C4 批处理事件；行内容原样保留。
    fn batch(text: &str) -> RawEvent {
        RawEvent {
            trace_id: TraceId([8; 16]),
            source: SourceKind::Batch,
            trust: Trust::T3,
            at: MonoTime(0),
            body: RawBody::Line(text.to_owned()),
        }
    }

    #[test]
    fn a_structured_intent_opens_a_confirm_box_and_traps_quit() {
        let mut app = app();
        app.step(&[intent("disk.status", "")]);
        assert!(!app.done(), "意图到达不该退出");
        app.step(&[key(KEY_Q, false)]);
        assert!(!app.done(), "确认框是真模态，q 不退出");
        app.draw();
        let screen = text(&app);
        assert!(screen.contains("确认执行"));
        assert!(screen.contains("disk.status"));
    }

    #[test]
    fn enter_queues_the_ask_and_names_the_trace() {
        let mut app = wide();
        app.step(&[intent("disk.status", "")]);
        app.step(&[key(KEY_ENTER, false)]);
        assert_eq!(
            app.take_asks(),
            vec![(
                "disk.status".to_owned(),
                "9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b40".to_owned()
            )]
        );
        app.draw();
        assert!(text(&app).contains("已提交（追踪 9f2c1b7e…）"));
    }

    #[test]
    fn a_cancel_lands_a_line_and_never_asks() {
        let mut app = app();
        app.step(&[intent("disk.status", "")]);
        app.step(&[key(KEY_ESC, false)]);
        assert!(app.take_asks().is_empty());
        app.draw();
        assert!(text(&app).contains("disk.status · 已取消"));
    }

    #[test]
    fn a_denied_action_is_named_before_any_dialog() {
        let mut app = wide();
        app.step(&[intent(
            "disk.status",
            r#","constraints":{"deny":["disk.status"]}"#,
        )]);
        app.draw();
        let screen = text(&app);
        assert!(screen.contains("拒绝执行（命中黑名单）"));
        assert!(!screen.contains("确认执行"));
        assert!(app.take_asks().is_empty());
    }

    #[test]
    fn a_text_intent_lands_as_the_users_words() {
        let mut app = app();
        app.step(&[text_intent()]);
        app.draw();
        let screen = text(&app);
        assert!(screen.contains("[你]") || screen.contains("你 ·"));
        assert!(screen.contains("看看磁盘"));
        assert!(!screen.contains("暂未接入"));
    }

    #[test]
    fn a_batch_line_lands_as_a_text_intent() {
        let mut app = app();
        app.step(&[batch(
            r#"{"schema":"airy.intent/1","trace_id":"9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b40","ts":"2026-11-17T10:02:11+08:00","source":{"kind":"batch","device":"stdin"},"trust":{"level":"T3","principal":"svc:batch"},"session":{"mode":"headless","id":"b-1"},"payload":{"kind":"text","text":"导出磁盘清单"}}"#,
        )]);
        app.draw();
        let screen = text(&app);
        assert!(screen.contains("[你]") || screen.contains("你 ·"));
        assert!(screen.contains("导出磁盘清单"));
    }

    #[test]
    fn a_batch_action_is_denied_by_its_trust_level() {
        let mut app = wide();
        app.step(&[batch(
            r#"{"schema":"airy.intent/1","trace_id":"9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b40","ts":"2026-11-17T10:02:11+08:00","source":{"kind":"batch","device":"stdin"},"trust":{"level":"T3","principal":"svc:batch"},"session":{"mode":"headless","id":"b-1"},"payload":{"kind":"structured","structured":{"action":"disk.status"}}}"#,
        )]);
        app.draw();
        let screen = text(&app);
        assert!(screen.contains("disk.status · 拒绝执行（自动化来源未列白名单）"));
        assert!(!screen.contains("确认执行"));
        assert!(app.take_asks().is_empty());
    }

    #[test]
    fn a_bad_batch_line_is_named() {
        let mut app = app();
        app.step(&[batch("{")]);
        app.draw();
        assert!(text(&app).contains("批处理行不可解析"));
    }

    #[test]
    fn a_text_intent_without_text_is_named() {
        let mut app = app();
        app.step(&[structured(
            r#"{"schema":"airy.intent/1","trace_id":"9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b40","ts":"2026-11-17T10:02:11+08:00","source":{"kind":"api","device":"sock"},"trust":{"level":"T1","principal":"uid:1000"},"session":{"mode":"tui","id":"s-1"},"payload":{"kind":"text"}}"#,
        )]);
        app.draw();
        assert!(text(&app).contains("文本意图缺少文本"));
    }

    #[test]
    fn an_audio_intent_lands_as_a_reference() {
        let mut app = app();
        app.step(&[audio_intent()]);
        app.draw();
        let screen = text(&app);
        assert!(screen.contains("1200ms"));
        assert!(screen.contains("a1b2c3d4"));
        assert!(!screen.contains("暂未接入"));
    }

    #[test]
    fn an_audio_intent_without_ref_is_named() {
        let mut app = app();
        app.step(&[structured(
            r#"{"schema":"airy.intent/1","trace_id":"9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b40","ts":"2026-11-17T10:02:11+08:00","source":{"kind":"api","device":"sock"},"trust":{"level":"T1","principal":"uid:1000"},"session":{"mode":"tui","id":"s-1"},"payload":{"kind":"audio-ref"}}"#,
        )]);
        app.draw();
        assert!(text(&app).contains("音频引用缺少引用"));
    }

    #[test]
    fn a_second_intent_while_a_confirm_is_pending_is_ignored_by_name() {
        let mut app = wide();
        app.step(&[intent("disk.status", "")]);
        app.step(&[intent("disk.status", "")]);
        app.draw();
        assert!(text(&app).contains("待确认中，本条已忽略"));
        assert!(app.take_asks().is_empty());
    }

    #[test]
    fn an_answer_is_echoed_with_the_status_columns_and_output() {
        let mut app = app();
        app.step(&[intent("disk.status", "")]);
        app.step(&[key(KEY_ENTER, false)]);
        let answered = Answered {
            trace: "9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b40".to_owned(),
            status: "ok".to_owned(),
            errno: 0,
            code: Some(0),
            advice: "两块盘都在。".to_owned(),
            reason: None,
            approval: None,
            stdout: "1\n2\n3\n4\n5\n6\n7".to_owned(),
            stdout_cut: false,
            stderr: String::new(),
            stderr_cut: false,
        };
        app.exec_reply(ExecReply {
            action: "disk.status".to_owned(),
            outcome: Ok(answered),
        });
        app.draw();
        let screen = text(&app);
        assert!(screen.contains("状态 ok · 返回码 0 · 退出码 0"));
        assert!(screen.contains("建议 两块盘都在。"));
        assert!(screen.contains("输出："));
        assert!(screen.contains("……（余 3 行略）"));
    }

    #[test]
    fn an_exec_degradation_is_visible_in_the_status_bar() {
        let mut app = wide();
        app.draw();
        app.exec_reply(ExecReply {
            action: "disk.status".to_owned(),
            outcome: Err(crate::exec_link::State::Unavailable),
        });
        app.draw();
        let screen = text(&app);
        assert!(screen.contains("exec=unavailable"));
        assert!(screen.contains("执行面链路降级：exec=unavailable"));
        app.set_exec(None);
        app.draw();
        assert!(!text(&app).contains("exec="));
    }

    /// 把输入行接到测试通道；返回工作线程侧收到的请求。
    fn line(app: &mut App) -> std::sync::mpsc::Receiver<Ask> {
        let (tx, rx) = std::sync::mpsc::channel();
        app.attach_ime(tx);
        rx
    }

    /// 一条组合应答。
    fn answer(status: Option<&'static str>, outcome: Outcome) -> crate::compose::Reply {
        crate::compose::Reply {
            status,
            outcome: Some(outcome),
        }
    }

    #[test]
    fn typing_into_the_line_waits_for_the_ime_commit() {
        let mut app = wide();
        let asks = line(&mut app);
        app.step(&[key(KEY_F2, false)]);
        app.step(&[key(35, false)]);
        assert_eq!(asks.try_recv(), Ok(Ask::Key(b'h')));
        app.ime_reply(answer(
            None,
            Outcome::Composing {
                keys: "h".to_owned(),
                candidates: Vec::new(),
                picked: 0,
            },
        ));
        app.draw();
        assert!(text(&app).contains("输入：h（无候选）"));
        app.ime_reply(answer(None, Outcome::Commit("好".to_owned())));
        app.draw();
        assert!(text(&app).contains("好"));
    }

    #[test]
    fn a_commit_stays_visible_when_the_view_is_full() {
        let mut app = wide();
        let _asks = line(&mut app);
        for n in 0..40 {
            app.note(format!("填充 {n}"));
        }
        app.step(&[key(KEY_F2, false)]);
        app.ime_reply(answer(None, Outcome::Commit("中".to_owned())));
        app.draw();
        let screen = text(&app);
        assert!(screen.contains("你 · 中"), "满屏时最新话语不得被输入行盖住");
        assert!(screen.contains("输入：键入拼音"), "输入行仍在正文末行");
    }

    #[test]
    fn a_missing_ime_keeps_letters_off_the_screen() {
        let mut app = wide();
        let _asks = line(&mut app);
        app.step(&[key(KEY_F2, false)]);
        app.ime_reply(crate::compose::Reply {
            status: Some("down"),
            outcome: None,
        });
        app.step(&[key(KEY_Q, false)]);
        assert!(!app.done());
        assert!(app.edit.preedit().is_empty());
        app.draw();
        assert!(text(&app).contains("ime=down"));
    }

    #[test]
    fn ctrl_c_still_quits_from_the_line() {
        let mut app = wide();
        let _asks = line(&mut app);
        app.step(&[key(KEY_F2, false)]);
        app.step(&[key(KEY_C, true)]);
        assert!(app.done());
    }

    #[test]
    fn ascii_passthrough_only_lands_on_enter() {
        let mut app = wide();
        let _asks = line(&mut app);
        app.step(&[key(KEY_BACKSLASH, true)]);
        for byte in b"ok" {
            app.step(&[event(crate::input::key_byte(*byte).expect("可打印键"))]);
        }
        assert_eq!(app.edit.typed(), "ok");
        app.draw();
        assert!(text(&app).contains("直通：ok▏"));
        app.step(&[key(KEY_ENTER, false)]);
        assert_eq!(app.edit.typed(), "");
        app.draw();
        assert!(text(&app).contains("直通：▏"));
    }

    #[test]
    fn escape_cancels_the_line_and_resets_the_ime() {
        let mut app = wide();
        let asks = line(&mut app);
        app.step(&[key(KEY_F2, false)]);
        app.step(&[key(KEY_ESC, false)]);
        assert!(!app.edit.is_open());
        assert_eq!(asks.try_recv(), Ok(Ask::Reset));
    }

    /// 一条语音识别结果；音频引用按网关契约带摘要与前缀。
    fn heard(text: &str, confidence: f32) -> RawEvent {
        RawEvent {
            trace_id: TraceId([7; 16]),
            source: SourceKind::Voice,
            trust: Trust::T2,
            at: MonoTime(0),
            body: RawBody::Transcript {
                text: text.to_owned(),
                confidence,
                audio_ref: AudioRef {
                    path: "/run/airy/asr-7.wav".to_owned(),
                    digest: format!("sha256:{}", "a".repeat(64)),
                    duration_ms: 1_200,
                },
            },
        }
    }

    #[test]
    fn a_transcript_opens_a_draft_that_lands_only_on_enter() {
        let mut app = wide();
        app.step(&[heard("打开终端", 0.92)]);
        assert_eq!(app.edit.mode(), Mode::Voice);
        assert_eq!(app.edit.typed(), "打开终端");
        app.draw();
        assert!(text(&app).contains("语音 92%：打开终端▏"));
        app.step(&[event(crate::input::key_byte(b'!').expect("可打印键"))]);
        assert_eq!(app.edit.typed(), "打开终端!");
        app.step(&[key(KEY_ENTER, false)]);
        assert!(!app.edit.is_open());
        app.draw();
        let screen = text(&app);
        assert!(screen.contains("打开终端!"), "话语以确认后的文本上屏");
        assert!(
            screen.contains("语音引用 1200ms · aaaaaaaa"),
            "音频引用随行留存"
        );
    }

    #[test]
    fn an_abandoned_draft_leaves_no_words() {
        let mut app = wide();
        app.step(&[heard("删除数据", 0.88)]);
        app.step(&[key(KEY_ESC, false)]);
        assert!(!app.edit.is_open());
        app.draw();
        let screen = text(&app);
        assert!(!screen.contains("删除数据"), "放弃的草稿不得进会话");
        assert!(!screen.contains("语音引用"));
    }

    #[test]
    fn a_busy_line_refuses_the_transcript_by_name() {
        let mut app = wide();
        app.step(&[key(KEY_BACKSLASH, true)]);
        app.step(&[event(crate::input::key_byte(b'x').expect("可打印键"))]);
        app.step(&[heard("打开终端", 0.9)]);
        assert_eq!(app.edit.mode(), Mode::Ascii);
        assert_eq!(app.edit.typed(), "x", "用户输入不被语音结果覆盖");
        app.draw();
        assert!(text(&app).contains("语音结果未落入草稿"));
    }

    #[test]
    fn an_empty_transcript_is_named() {
        let mut app = wide();
        app.step(&[heard("  ", 0.0)]);
        assert!(!app.edit.is_open());
        app.draw();
        assert!(text(&app).contains("语音识别结果为空"));
    }

    #[test]
    fn f3_starts_and_stops_one_capture() {
        let mut app = wide();
        let (tx, rx) = std::sync::mpsc::channel();
        app.attach_voice(tx);
        app.step(&[key(crate::input::KEY_F3, false)]);
        assert_eq!(rx.try_recv(), Ok(VoiceAsk::Start));
        app.draw();
        assert!(text(&app).contains("asr=rec"));
        app.step(&[key(crate::input::KEY_F3, false)]);
        assert_eq!(rx.try_recv(), Ok(VoiceAsk::Stop));
        assert!(!app.rec);
    }

    #[test]
    fn a_missing_voice_channel_is_named_on_f3() {
        let mut app = wide();
        app.step(&[key(crate::input::KEY_F3, false)]);
        app.draw();
        assert!(text(&app).contains("语音通道不可用"));
    }

    #[test]
    fn a_voice_reply_clears_the_capture_flag() {
        let mut app = wide();
        let (tx, _rx) = std::sync::mpsc::channel();
        app.attach_voice(tx);
        app.step(&[key(crate::input::KEY_F3, false)]);
        app.voice_reply(VoiceReply::new(VoiceAsk::Stop, Some("busy"), None));
        assert!(!app.rec);
        app.draw();
        assert!(text(&app).contains("asr=busy"));
    }

    #[test]
    fn only_a_requested_failure_is_explained() {
        let mut app = wide();
        app.voice_reply(VoiceReply::new(VoiceAsk::Probe, Some("unavailable"), None));
        app.draw();
        assert!(text(&app).contains("asr=unavailable"));
        assert!(!text(&app).contains("语音通道不可用"));
        let (tx, _rx) = std::sync::mpsc::channel();
        app.attach_voice(tx);
        app.step(&[key(crate::input::KEY_F3, false)]);
        app.voice_reply(VoiceReply::new(VoiceAsk::Start, Some("unavailable"), None));
        app.draw();
        assert!(text(&app).contains("语音通道不可用"));
        assert!(!app.rec);
    }
}
