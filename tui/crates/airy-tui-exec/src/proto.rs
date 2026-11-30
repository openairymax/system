// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 执行面的线协议
//
// 客户端只发两件东西：已注册的动作名与追踪号。实参由本侧注册表按名字查
// 出来，客户端没有任何位置可以塞进第三个词——这不是「转义写得好」，而是
// 「根本没有参数通道」。未知动作、坏 JSON、坏追踪号一律回显式失败。
//
// 协议级拒绝的审计行只写占位动作名，不回显客户端文本：把请求原文写进日
// 志，等于让攻击者决定日志内容的形状，审计行本身就成了注入目标。
//
// 应答帧把归一结果的每一列原样带出：状态串、返回码、退出码、建议、审批
// 命中与两条输出。输出另带裁剪标记，调用方不必数长度才知道有没有漏字节。
// 请求与应答都在这里双向派生：客户端（boot-tui）反序列化同一张字段表，
// 不另写一份会漂移的副本。
//
// SSoT: 0.0.5 §14.9；30-interfaces/11-input-ingress.md §5.1、§7。
// ===========================================================================

//! exec.sock 的请求帧、应答帧与一次交换；两侧共用同一份字段表。

use intent::{FailKind, TraceId};
use serde::{Deserialize, Serialize};

use crate::audit::Entry;
use crate::exec::{self, Action};
use crate::normalize::Outcome;

/// 守护监听的套接字路径。
pub const SOCKET: &str = "/run/airy/exec.sock";

/// 单帧上限；超过即判超长，不进入解析。
pub const MAX_FRAME: usize = 64 * 1024;

/// 未知动作在审计行里的写法；不回显客户端原文。
const UNKNOWN: &str = "<unknown>";

/// 解析彻底失败时的兜底应答；正常路径不触发。
const INTERNAL: &str = r#"{"status":"internal"}"#;

/// 请求帧：只有动作名与追踪号，没有实参字段。
///
/// 客户端（boot-tui）也用这一份定义构造请求，因此双向派生；字段名只有
/// 这一张表，不存在第二份会漂移的手拼 JSON。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ask {
    /// 已注册的动作名。
    pub action: String,
    /// 请求方的追踪号，32 位十六进制。
    pub trace: String,
}

/// 应答帧：一次执行的全部可观测列。
///
/// 守护侧序列化、客户端侧反序列化同一份定义；省略字段读回来补默认值，
/// 所以不在 `deny_unknown_fields` 之列——客户端必须容忍守护侧未来新增列。
#[derive(Serialize, Deserialize)]
pub struct Answer<'a> {
    /// 追踪号。
    pub trace: String,
    /// 契约 §7 的状态串。
    pub status: &'a str,
    /// 与状态串配对的返回码。
    pub errno: i32,
    /// 子进程退出码；没跑起来时省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    /// 可执行建议。
    pub advice: &'a str,
    /// 审批拒绝原因；其余情形省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'a str>,
    /// 命中的批准文件名；未命中时省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<&'a str>,
    /// 标准输出。
    pub stdout: &'a str,
    /// 标准输出是否被截断。
    pub stdout_cut: bool,
    /// 标准错误。
    pub stderr: &'a str,
    /// 标准错误是否被截断。
    pub stderr_cut: bool,
}

/// 一次交换的产物：回写客户端的应答行与写入日志的审计行。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Exchange {
    /// 单行 JSON 应答。
    pub answer: String,
    /// 单行审计记录。
    pub audit: String,
}

/// 应答的客户端侧副本：全部持有所有权，供 boot-tui 等客户端跨帧留存。
///
/// 判定成功只与状态串比较，不反向查 [`intent::FailKind`] 表：守护的兜底
/// 应答取不在表内的静态串，反向查表会替不认识的失败伪造一个码位。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Answered {
    /// 追踪号。
    pub trace: String,
    /// 契约 §7 的状态串。
    pub status: String,
    /// 与状态串配对的返回码。
    pub errno: i32,
    /// 子进程退出码；没跑起来时为 `None`。
    pub code: Option<i32>,
    /// 可执行建议。
    pub advice: String,
    /// 审批拒绝原因；其余情形为 `None`。
    pub reason: Option<String>,
    /// 命中的批准文件名；未命中时为 `None`。
    pub approval: Option<String>,
    /// 标准输出。
    pub stdout: String,
    /// 标准输出是否被截断。
    pub stdout_cut: bool,
    /// 标准错误。
    pub stderr: String,
    /// 标准错误是否被截断。
    pub stderr_cut: bool,
}

impl Answered {
    /// 是否执行成功；判定依据只有状态串本身。
    pub fn is_ok(&self) -> bool {
        self.status == Outcome::OK
    }
}

impl<'a> From<Answer<'a>> for Answered {
    fn from(answer: Answer<'a>) -> Self {
        Self {
            trace: answer.trace,
            status: answer.status.to_owned(),
            errno: answer.errno,
            code: answer.code,
            advice: answer.advice.to_owned(),
            reason: answer.reason.map(str::to_owned),
            approval: answer.approval.map(str::to_owned),
            stdout: answer.stdout.to_owned(),
            stdout_cut: answer.stdout_cut,
            stderr: answer.stderr.to_owned(),
            stderr_cut: answer.stderr_cut,
        }
    }
}

/// 一次执行的执行器：生产路径取 [`exec::run`]，用例可注入同一签名实现。
///
/// 入参已由协议层解析并查表，执行器只负责拉起与归约，不再接触客户端文本。
pub type Runner = fn(&exec::Request) -> Outcome;

/// 处理一行请求；不做 I/O，便于在用例里直接驱动。
pub fn handle(line: &str, principal: &str) -> Exchange {
    handle_with(line, principal, exec::run)
}

/// 以指定执行器处理一行请求；解析、拒绝与审计路径与 [`handle`] 完全同一条。
pub fn handle_with(line: &str, principal: &str, runner: Runner) -> Exchange {
    if line.len() > MAX_FRAME {
        return refuse("oversize", principal);
    }
    let Ok(ask) = serde_json::from_str::<Ask>(line) else {
        return refuse("malformed", principal);
    };
    let Ok(trace) = TraceId::parse(&ask.trace) else {
        return refuse("trace", principal);
    };
    match Action::find(&ask.action) {
        Some(action) => run(action, trace, principal, runner),
        None => reject(UNKNOWN, trace, FailKind::Unsupported, principal),
    }
}

/// 以注册表里的固定实参执行一次；审计行按同一请求重算摘要。
fn run(action: &'static Action, trace: TraceId, principal: &str, runner: Runner) -> Exchange {
    let request = action.request(trace);
    let outcome = runner(&request);
    let audit = Entry::of(&request, principal, outcome.clone()).line();
    Exchange {
        answer: render(&outcome),
        audit,
    }
}

/// 协议级拒绝：没有可信追踪号时用全零号占位，动作名记在尖括号里。
pub fn refuse(tag: &str, principal: &str) -> Exchange {
    let action = format!("<{tag}>");
    reject(&action, TraceId([0; 16]), FailKind::Invalid, principal)
}

/// 未进入执行就失败：应答取失败三列，审计行不携带 argv 摘要。
fn reject(action: &str, trace: TraceId, kind: FailKind, principal: &str) -> Exchange {
    let outcome = Outcome::failed(kind, trace);
    let answer = render(&outcome);
    let audit = Entry::rejected(principal, action, outcome).line();
    Exchange { answer, audit }
}

/// 把归一结果压成一行 JSON；序列化失败（不应发生）时回 `internal`。
fn render(outcome: &Outcome) -> String {
    let answer = Answer {
        trace: outcome.trace.to_hex(),
        status: outcome.status,
        errno: outcome.errno,
        code: outcome.code,
        advice: outcome.advice,
        reason: outcome.reason,
        approval: outcome.approval.as_deref(),
        stdout: &outcome.stdout.text,
        stdout_cut: outcome.stdout.truncated,
        stderr: &outcome.stderr.text,
        stderr_cut: outcome.stderr.truncated,
    };
    serde_json::to_string(&answer).unwrap_or_else(|_| INTERNAL.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRACE: &str = "9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b40";

    fn ask(action: &str, trace: &str) -> String {
        format!(r#"{{"action":"{action}","trace":"{trace}"}}"#)
    }

    #[test]
    fn unknown_action_is_unsupported_without_echoing_the_name() {
        let out = handle(&ask("disk.grow", TRACE), "uid:1000");
        assert!(out.answer.contains(r#""status":"unsupported""#));
        assert!(out.answer.contains(TRACE), "追踪号可用时原样带回");
        assert!(out.audit.contains("action=<unknown>"), "{}", out.audit);
        assert!(!out.audit.contains("disk.grow"), "不回显客户端文本");
    }

    #[test]
    fn malformed_frames_are_invalid() {
        for line in [r#"{"action":""#.to_string(), ask("disk.status", "zz")] {
            let out = handle(&line, "uid:1000");
            assert!(out.answer.contains(r#""status":"invalid""#), "{line}");
        }
        let extra = format!(r#"{{"action":"disk.status","trace":"{TRACE}","argv":[]}}"#);
        assert!(handle(&extra, "uid:1000").answer.contains("invalid"));
    }

    #[test]
    fn registered_action_carries_the_registry_argv() {
        let out = handle(&ask("disk.status", TRACE), "uid:1000");
        assert!(out.audit.contains("action=disk.status"), "{}", out.audit);
        assert!(
            out.audit.contains("digest=") && !out.audit.contains("digest=-"),
            "已注册动作带 argv 摘要：{}",
            out.audit
        );
    }

    #[test]
    fn refusal_uses_the_placeholder_trace() {
        let out = refuse("oversize", "uid:1000");
        assert!(out.answer.contains(r#""status":"invalid""#));
        assert!(out.audit.contains("action=<oversize>"), "{}", out.audit);
        assert!(out.audit.contains(&"0".repeat(32)), "{}", out.audit);
    }

    /// 客户端反序列化同一张字段表：省略列补默认值，失败列逐一对得上。
    #[test]
    fn answer_frames_round_trip_through_the_client_side() {
        let out = handle(&ask("disk.grow", TRACE), "uid:1000");
        let answer: Answer =
            serde_json::from_str(&out.answer).expect("守护自己的应答必须能按表读回");
        let answered = Answered::from(answer);
        assert_eq!(answered.trace, TRACE);
        assert_eq!(answered.status, "unsupported");
        assert_eq!(answered.errno, FailKind::Unsupported.errno());
        assert_eq!(answered.code, None, "协议级拒绝没有退出码");
        assert_eq!(answered.approval, None);
        assert!(!answered.stdout_cut && !answered.stderr_cut);
        assert!(!answered.is_ok(), "unsupported 不是成功");

        // 成功路径的同型往返：状态串转回借用形态再读一遍，仍逐列一致。
        let reparsed: Answer = serde_json::from_str(&out.answer).expect("再读一遍仍成立");
        assert_eq!(Answered::from(reparsed), answered);
    }
}
