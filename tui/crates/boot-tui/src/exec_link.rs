// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 执行面客户端（A3-01）
//
// 与 airy-tui-exec 守护之间只走 Unix socket 上的 JSON Lines：请求与应答都
// 复用守护侧 proto 的同一张字段表，客户端不另写一份会漂移的副本。与 IME、
// 语音不同，exec 协议没有会话也没有序号——一行请求一行应答，一条连接可以
// 承载多条请求，因此这里不用 input::link 的会话骨架，自持一条连接，逐次
// 惰性建立。
//
// 状态收敛为几态——
//   · Ready：连接可收发。动作级失败（未知动作、执行出错）也是「守护有问
//     必答」，应答逐列带回来，不算链路故障；
//   · Unavailable：socket 不存在、无人监听或无权连接；
//   · Slow：对端接受连接却不在预算内应答、应答与请求对不上，或不是合法
//     JSON。链路故障一律先丢连接再回报，下一次 ask 时惰性重连。
//
// ask 的预算同源语音通道的 stop：注册表动作可能带起一个跑满外部窗口的
// 进程，不能按单帧超时判，调用方要在渲染循环之外发起它。需要更紧的取消
// 窗口时用 [`ExecLink::ask_within`] 收紧；[`ExecLink::ask`] 固定走协议预算。
//
// 成败判定只看应答带回来的状态串，不反向查 FailKind 表：守护的兜底应答
// 取不在表内的静态串，反向查表会替不认识的失败伪造一个码位。
//
// SSoT: 0.0.5 方案 §14.9、§17.19 A3-01；30-interfaces/11-input-ingress.md §5.1、§7。
// ===========================================================================

//! 执行面客户端：惰性连接、显式降级、动作级失败与链路故障分账。

use std::path::PathBuf;
use std::time::Duration;

use airy_tui_exec::proto::{Answer, Answered, Ask, MAX_FRAME};

use crate::input::link::{connect, Link, Trouble};

/// 建立连接的预算；与 IME、语音客户端的口径一致。
pub const CONNECT_MS: u64 = 50;

/// `ask` 的等待预算；同源语音通道 `stop` 的 8 秒——动作可能带起外部进程。
pub const ASK_MS: u64 = 8_000;

/// 客户端状态；任何非 Ready 状态都不阻断会话，但必须在状态栏可见。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    /// 尚未探测，或上一条链路故障后已丢弃连接。
    Unknown,
    /// 已建立连接并可收发。
    Ready,
    /// socket 缺失、无人监听或无权连接。
    Unavailable,
    /// 对端无应答、应答与请求对不上，或应答不是合法 JSON。
    Slow,
}

impl State {
    /// 状态栏取值；`None` 表示不显示该项（未探测或链路正常）。
    pub fn word(self) -> Option<&'static str> {
        if matches!(self, Self::Unknown | Self::Ready) {
            return None;
        }
        if self == Self::Unavailable {
            return Some("unavailable");
        }
        Some("slow")
    }
}

/// 链路建连失败的分档：没有 socket／没人监听算不可用，其余等待类算超时。
impl From<Trouble> for State {
    fn from(trouble: Trouble) -> Self {
        match trouble {
            Trouble::Missing => Self::Unavailable,
            Trouble::Slow => Self::Slow,
        }
    }
}

/// 一条待发送的执行请求；动作与追踪号成对，追踪号沿用意图的。
#[derive(Clone, Debug)]
pub struct ExecAsk {
    /// 已注册的动作名。
    pub action: String,
    /// 意图侧的追踪号，32 位十六进制。
    pub trace: String,
}

/// 一次执行请求的回执；动作名由执行方带回供回显。
#[derive(Debug)]
pub struct ExecReply {
    /// 请求里的动作名，原样带回。
    pub action: String,
    /// 应答与链路状态分两路：动作级失败也是 `Ok`，只有链路故障是 `Err`。
    pub outcome: Result<Answered, State>,
}

/// 执行面客户端；持有唯一的连接，没有会话与序号。
pub struct ExecLink {
    path: PathBuf,
    link: Option<Link>,
    state: State,
}

impl ExecLink {
    /// 只记下地址，不做任何 I/O。
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            link: None,
            state: State::Unknown,
        }
    }

    /// 当前状态；未探测或链路故障丢弃连接后为 [`State::Unknown`]。
    pub fn state(&self) -> State {
        self.state
    }

    /// 状态栏取值；未探测或链路正常时为 `None`。
    pub fn status(&self) -> Option<&'static str> {
        self.state.word()
    }

    /// 以协议预算发起一次执行；详见 [`ExecLink::ask_within`]。
    pub fn ask(&mut self, action: &str, trace: &str) -> Result<Answered, State> {
        self.ask_within(action, trace, Duration::from_millis(ASK_MS))
    }

    /// 发一次执行请求并取回完整应答。
    ///
    /// 连接是惰性的：首条 ask 才建连，链路故障丢连接后下一条再建。动作级
    /// 失败（未知动作、执行出错）不是链路故障，连接保留、状态保持 Ready，
    /// 失败列由 [`Answered`] 逐列带回，调用方按状态串自行处置。
    pub fn ask_within(
        &mut self,
        action: &str,
        trace: &str,
        wait: Duration,
    ) -> Result<Answered, State> {
        if let Err(state) = self.attach(Duration::from_millis(CONNECT_MS)) {
            return Err(self.degrade(state));
        }
        let ask = Ask {
            action: action.to_owned(),
            trace: trace.to_owned(),
        };
        // 两个字段都是 String，编码不可能失败；断了才值得当链路故障。
        let line = serde_json::to_string(&ask).expect("请求帧编码不会失败");
        match self.exchange(&line, wait, trace) {
            Ok(answered) => {
                self.state = State::Ready;
                Ok(answered)
            }
            Err(state) => Err(self.degrade(state)),
        }
    }

    /// 惰性建连；已有连接直接复用，失败时只落状态、不丢已有连接。
    fn attach(&mut self, wait: Duration) -> Result<(), State> {
        if self.link.is_some() {
            return Ok(());
        }
        self.link = Some(connect(&self.path, wait).map_err(State::from)?);
        Ok(())
    }

    /// 在当前连接上收发一帧并校验追踪号回带。
    fn exchange(&mut self, line: &str, wait: Duration, trace: &str) -> Result<Answered, State> {
        let link = self.link.as_mut().ok_or(State::Slow)?;
        link.wait(wait).map_err(State::from)?;
        send(link, line)?;
        take(link, trace)
    }

    /// 链路故障：丢连接、落到给定状态，下一次 ask 再建。
    fn degrade(&mut self, state: State) -> State {
        self.link = None;
        self.state = state;
        state
    }
}

/// 把一行请求写到连接上；换行由这里补，写失败按链路故障处理。
fn send(link: &mut Link, line: &str) -> Result<(), State> {
    let mut framed = line.to_owned();
    framed.push('\n');
    link.send(&framed).map_err(State::from)
}

/// 读一条应答并压成自有副本；超限、伪 JSON、追踪号对不上都算链路故障。
fn take(link: &mut Link, trace: &str) -> Result<Answered, State> {
    let line = link.take(MAX_FRAME).map_err(State::from)?;
    let answer: Answer =
        serde_json::from_str(line.trim_end_matches('\n')).map_err(|_| State::Slow)?;
    if answer.trace != trace {
        return Err(State::Slow);
    }
    Ok(Answered::from(answer))
}
