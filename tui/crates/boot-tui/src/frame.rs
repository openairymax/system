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

use std::time::Instant;

use std::collections::VecDeque;

use airy_tui_exec::proto::Answered;
use intent::route::{decide, Reason, Verdict};
use intent::{AudioRef, Intent, PayloadKind, Trust};
use serde_json::Value;

use crate::dialog::{Dialog, Reply};
use crate::exec_link::ExecReply;
use crate::input::{RawBody, RawEvent};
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
const INPUT: &str = "输入通道：键盘、结构化意图（执行类经确认后执行）。";

/// 按键提示。
const KEYS: &str = "按键：q / Esc / Ctrl-C 退出，PgUp/PgDn 回看，F5 重绘，F1 命令。";

/// 常态状态栏。
const FOOT: &str = "q 退出 · PgUp/PgDn 回看 · F1 命令";

/// 回看中的状态栏；位置必须可见，否则用户不知道自己在哪一页。
const FOOT_BACK: &str = "PgDn/End 回底 · 回看 -";

/// 慢帧状态栏；降级必须可见，不得静默丢帧。
const FOOT_SLOW: &str = "render=slow · q 退出";

/// 终端小于最小尺寸时的单行提示。
const SMALL: &str = "终端过小（最小 40×12），请调整窗口后按 F5";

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
    scroll: Scroll,
    session: Session,
    palette: Palette,
    started: Instant,
    quit: bool,
    slow: bool,
    asr: Option<String>,
    ime: Option<&'static str>,
    exec: Option<&'static str>,
    confirm: Option<Confirm>,
    asks: VecDeque<(String, String)>,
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
            scroll: Scroll::new(),
            session: Session::new(),
            palette: Palette::new(),
            started: Instant::now(),
            quit: false,
            slow: false,
            asr: None,
            ime: None,
            exec: None,
            confirm: None,
            asks: VecDeque::new(),
        };
        app.record(Role::System, READY);
        app.scroll.push(String::new());
        app.record(Role::System, INPUT);
        app.record(Role::System, KEYS);
        app
    }

    /// 收下状态面并重排。
    pub fn set_face(&mut self, face: Face) {
        self.scroll.push(String::new());
        self.record(Role::System, "状态面");
        self.record(Role::System, face.probe.line());
        self.record(Role::System, face.rt.line());
        self.scroll.push(String::new());
        self.record(Role::System, "追踪");
        for line in face.trace.lines() {
            self.record(Role::System, line);
        }
        self.grid.touch_all();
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
            match &event.body {
                RawBody::Key(key) => self.on_key(key),
                RawBody::Structured(value) => dirty |= self.on_intent(event, value),
                RawBody::Line(text) => dirty |= self.on_line(event, text),
                RawBody::Transcript { .. } => {}
            }
        }
        if dirty {
            self.grid.touch_all();
        }
    }

    /// 面板打开时按键先归面板；否则直接执行动作。
    fn on_key(&mut self, key: &crate::input::KeyEvent) {
        let Some(action) = keymap::lookup(key) else {
            return;
        };
        if self.confirm.is_some() {
            self.on_confirm(action);
            return;
        }
        if self.palette.is_open() {
            self.on_menu(action);
            return;
        }
        self.perform(action);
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
        match confirm.dialog.reply() {
            Reply::Yes => {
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
            Reply::No => {
                self.record(Role::Exec, format!("{} · 已取消", confirm.action));
            }
            _ => {}
        }
        self.grid.touch_all();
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
    /// 取值是客户端给出的三个词之一（`down` / `slow` / `recovering`）。
    /// 键入不产字是 IME 退出后的既定行为，状态栏必须同时给出原因，用户
    /// 才知道该等一等还是该直通。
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
        match action {
            Action::Cancel | Action::Menu | Action::Quit => self.palette.close(),
            Action::Up => self.palette.up(),
            Action::Down => self.palette.down(),
            Action::Enter => {
                let chosen = self.palette.chosen();
                self.palette.close();
                if let Some(command) = chosen {
                    self.perform(command.action());
                }
            }
            _ => return,
        }
        self.grid.touch_all();
    }

    /// 执行一个动作；直接按键与面板选中走同一条路径。
    fn perform(&mut self, action: Action) {
        match action {
            Action::Quit | Action::Cancel => self.quit = true,
            Action::Redraw => {
                self.grid.touch_all();
                self.painter.repaint();
            }
            Action::PageUp => self.scroll.page_up(),
            Action::PageDown => self.scroll.page_dn(),
            Action::Top => self.scroll.home(),
            Action::Bottom => self.scroll.tail(),
            Action::Menu => self.palette.toggle(),
            Action::Up | Action::Down | Action::Enter => return,
        }
        self.grid.touch_all();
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
        self.grid.fill_row(area.head.y, self.theme.bar);
        self.grid.put(
            area.head.x + 1,
            area.head.y,
            clip_cols(TITLE, area.head.w.saturating_sub(1)),
            self.theme.bar,
        );
        let lines = self.scroll.view(area.body.w, area.body.h);
        for (at, line) in lines.iter().enumerate() {
            let at = at as u16;
            if at >= area.body.h {
                break;
            }
            self.grid.put(
                area.body.x,
                area.body.y + at,
                clip_cols(line, area.body.w),
                Style::DEFAULT,
            );
        }
        if self.palette.is_open() {
            self.paint_menu(area.body);
        }
        if self.confirm.is_some() {
            self.paint_confirm(area.body);
        }
        if area.foot.is_empty() {
            return;
        }
        self.grid.fill_row(area.foot.y, self.theme.foot);
        let foot = self.footer();
        self.grid.put(
            area.foot.x + 1,
            area.foot.y,
            clip_cols(&foot, area.foot.w.saturating_sub(2)),
            self.theme.foot,
        );
    }

    /// 状态栏文字随慢帧与回看位置切换，语音与执行链路降级时各追一词。
    /// 状态栏一行：降级词打头，键位提示垫后。
    ///
    /// 最窄终端放不下整行时，被裁的只能是尾部的提示——降级词若被裁掉，
    /// 用户面对的就是「按了没反应」。
    fn footer(&self) -> String {
        let base = if self.slow {
            FOOT_SLOW.to_owned()
        } else if self.scroll.is_tail() {
            FOOT.to_owned()
        } else {
            format!("{FOOT_BACK}{}", self.scroll.back())
        };
        let mut foot = String::new();
        if let Some(word) = &self.exec {
            foot.push_str(&format!("exec={word} · "));
        }
        if let Some(status) = &self.asr {
            foot.push_str(&format!("asr={status} · "));
        }
        if let Some(word) = self.ime {
            foot.push_str(&format!("ime={word} · "));
        }
        foot.push_str(&base);
        foot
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
    if let Some(reason) = &answered.reason {
        lines.push(format!("原因 {reason}"));
    }
    if let Some(name) = &answered.approval {
        lines.push(format!("审批 {name}"));
    }
    let out = clip(&answered.stdout, answered.stdout_cut);
    if !out.is_empty() {
        lines.push(format!("输出：\n{}", indent(&out)));
    }
    let err = clip(&answered.stderr, answered.stderr_cut);
    if !err.is_empty() {
        lines.push(format!("错误：\n{}", indent(&err)));
    }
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
        KeyAction, KeyEvent, Mods, MonoTime, SourceKind, TraceId, Trust, KEY_C, KEY_DOWN, KEY_END,
        KEY_ENTER, KEY_ESC, KEY_F1, KEY_F5, KEY_PAGEUP, KEY_Q,
    };
    use crate::screen::{MIN_COLS, MIN_ROWS};
    use crate::session_store::{Record, State};
    use crate::status::Item;
    use crate::trace_view::View;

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
    fn a_small_terminal_shows_one_line() {
        let mut app = App::new(MIN_COLS - 4, MIN_ROWS - 2);
        app.draw();
        assert!(text(&app).contains("终端过小"));
    }

    #[test]
    fn paging_up_and_end_move_the_view() {
        let mut app = app();
        let face = || Face {
            probe: Item {
                name: "探针",
                text: "ok".to_owned(),
            },
            rt: Item {
                name: "实时",
                text: "ok".to_owned(),
            },
            trace: View::failed("未安装"),
        };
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
}
