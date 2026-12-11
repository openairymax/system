// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 状态面
//
// 状态面只回答两个问题：取证面能不能读、实时能力到哪一级。两条都来自
// 已冻结的 `--json` 契约，本模块只做「起进程、收 stdout、交给适配层」，
// 不重算任何判据——重算就会与生产侧口径分叉。
//
// 失败必须写在脸上。命令不存在、输出不合契约、进程被信号终止，都是状态面
// 的一行文字，而不是被吞掉后照样显示绿色：开机时看不到原因，用户只能
// 看到「一切正常」的假象，这比直接报错更难查。
//
// 契约命令的退出码是结论摘要（0 完整、3 部分、1 不可用），不是成败判据：
// 三种都会带载荷。把非零当失败，会让「软实时」这种正常结论在界面上伪装成
// 故障，用户看到的是命令报错而不是机器状态。
//
// 起进程在主线程之外：探针在异常机器上可能长时间不回，帧循环不能跟着
// 停摆。结果通过通道回传，读到之前状态面显示「读取中」。
//
// 读失败时不能把上一屏数据当成新结论：`reached` 为假，帧循环据此沿用上
// 一份成功快照，并在状态栏标出 `probe=stale:<秒>`；只有第一次就失败、还
// 没有快照可标时，才把错误原文留在状态面。注入计数（`cap_used` /
// `stc_total`）缺失时单列 `inject=unknown`——矩阵要求这一格一直可见。
//
// SSoT: 0.0.5 方案 §2.3 四个冻结契约、§14 状态面。
// ===========================================================================

//! 状态面：取证面与实时能力的只读摘要。

use std::io;
use std::process::Command;

use airy_adapters::probe::{Report, State, Stats};
use airy_adapters::rtcap::{Flag, Grade, Matrix};
use intent::Refusal;

use crate::trace_view::View;

/// 一个状态项。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Item {
    /// 项名。
    pub name: &'static str,
    /// 结论或失败原因。
    pub text: String,
}

impl Item {
    /// 渲染成一行。
    pub fn line(&self) -> String {
        format!("{}  {}", self.name, self.text)
    }
}

/// 一帧状态面的内容。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Face {
    /// 取证面。
    pub probe: Item,
    /// 实时能力。
    pub rt: Item,
    /// 追踪事件的逐条轨迹。
    pub trace: View,
    /// 探针是否读成功；失败时 `probe` 是错误文本。
    pub reached: bool,
    /// 注入计数读不到时的状态词；读得到为 `None`。
    pub inject: Option<&'static str>,
}

/// 探针一格的读数：摘要、轨迹、注入计数与成败一起回传。
struct Probe {
    item: Item,
    trace: View,
    inject: Option<&'static str>,
    reached: bool,
}

/// 读取两条状态与轨迹；各自失败互不影响。
pub fn read() -> Face {
    let probe = probe_face();
    Face {
        probe: probe.item,
        rt: item("实时", rt_text()),
        trace: probe.trace,
        reached: probe.reached,
        inject: probe.inject,
    }
}

/// 整面都无法读取时的兜底。
pub fn failed(why: &str) -> Face {
    let text = why.to_owned();
    Face {
        probe: Item {
            name: "探针",
            text: text.clone(),
        },
        rt: Item {
            name: "实时",
            text: text.clone(),
        },
        trace: View::failed(&text),
        reached: false,
        inject: None,
    }
}

/// 把一次读取折成一个状态项。
fn item(name: &'static str, outcome: Result<String, Refusal>) -> Item {
    Item {
        name,
        text: match outcome {
            Ok(text) => text,
            Err(err) => err.detail().to_owned(),
        },
    }
}

/// 取证面摘要与轨迹；一次解析同时喂给两者。
fn probe_face() -> Probe {
    match run("airy-probe", &["status", "--json"]).and_then(|raw| Report::parse(&raw)) {
        Ok(report) => Probe {
            item: Item {
                name: "探针",
                text: probe_text(&report),
            },
            trace: View::of(&report.events),
            inject: inject_word(&report.stats),
            reached: true,
        },
        Err(err) => Probe {
            item: Item {
                name: "探针",
                text: err.detail().to_owned(),
            },
            trace: View::failed(err.detail()),
            inject: None,
            reached: false,
        },
    }
}

/// 注入计数读不到时的状态词；读得到就不占位。
///
/// 两处静态计数任一缺失即算不可读——零是合法读数，不能用零冒充缺失。
/// 这一格不进摘要行而是单列在状态栏，矩阵要求它长期可见。
fn inject_word(stats: &Stats) -> Option<&'static str> {
    if stats.cap_used.is_some() && stats.stc_total.is_some() {
        return None;
    }
    Some("unknown")
}

/// 取证面摘要。
fn probe_text(report: &Report) -> String {
    let open = report.channels.iter().filter(|chan| chan.writable).count();
    format!(
        "{} · 事件 {}/{} · 通道 {}/{} · 见证{}",
        probe_word(report.state),
        report.readable,
        report.total,
        open,
        report.channels.len(),
        yes_no(report.witnessed),
    )
}

/// 实时能力摘要。
fn rt_text() -> Result<String, Refusal> {
    let matrix = Matrix::parse(&run("airy-rt-cap", &["matrix", "--json"])?)?;
    let ready = matrix
        .caps
        .iter()
        .filter(|cap| cap.flag == Flag::Yes)
        .count();
    Ok(format!(
        "{} · 就绪 {}/{} · 缺 {}",
        grade_word(matrix.grade),
        ready,
        matrix.caps.len(),
        matrix.pending.len(),
    ))
}

/// 取证面结论的词。
fn probe_word(state: State) -> &'static str {
    match state {
        State::Ok => "正常",
        State::Partial => "部分",
        State::Blocked => "不可用",
    }
}

/// 实时等级的词。
fn grade_word(grade: Grade) -> &'static str {
    match grade {
        Grade::Ready => "完整",
        Grade::Soft => "软实时",
        Grade::None => "不可用",
    }
}

/// 布尔值的词。
fn yes_no(value: bool) -> &'static str {
    if value {
        "是"
    } else {
        "否"
    }
}

/// 执行一条只读契约命令并收下 stdout。
///
/// 载荷本身就是结论，退出码只是给 shell 的摘要（0 完整、3 部分、1 不可用），
/// 三者都带载荷。只有载荷缺席才把退出码当失败原因：那时能把「命令没跑起来」
/// 与「机器处于降级」区分开。
fn run(bin: &str, args: &[&str]) -> Result<Vec<u8>, Refusal> {
    let out = Command::new(bin).args(args).output().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            Refusal::invalid(format!("{bin} 未安装"))
        } else {
            Refusal::invalid(format!("{bin} 无法执行：{err}"))
        }
    })?;
    if !out.stdout.is_empty() {
        return Ok(out.stdout);
    }
    Err(Refusal::invalid(format!(
        "{bin} 退出码 {} 且无输出",
        out.status.code().unwrap_or(-1)
    )))
}

#[cfg(test)]
mod tests {
    use super::{grade_word, inject_word, item, probe_word, run, yes_no};
    use airy_adapters::probe::{Avail, State, Stats};
    use airy_adapters::rtcap::Grade;
    use intent::Refusal;
    use std::collections::BTreeMap;

    #[test]
    fn a_failed_read_becomes_text_instead_of_vanishing() {
        let entry = item("探针", Err(Refusal::invalid("airy-probe 未安装")));
        assert_eq!(entry.line(), "探针  airy-probe 未安装");
    }

    #[test]
    fn probe_states_have_distinct_words() {
        assert_eq!(probe_word(State::Ok), "正常");
        assert_eq!(probe_word(State::Partial), "部分");
        assert_eq!(probe_word(State::Blocked), "不可用");
    }

    #[test]
    fn grades_have_distinct_words() {
        assert_eq!(grade_word(Grade::Ready), "完整");
        assert_eq!(grade_word(Grade::Soft), "软实时");
        assert_eq!(grade_word(Grade::None), "不可用");
    }

    #[test]
    fn yes_and_no_stay_short() {
        assert_eq!(yes_no(true), "是");
        assert_eq!(yes_no(false), "否");
    }

    /// 两处静态计数齐全时不占位；任一缺失都给 unknown，零不算缺失。
    #[test]
    fn a_lost_injection_count_is_named() {
        assert_eq!(inject_word(&counts(Some(7), Some(0))), None);
        assert_eq!(inject_word(&counts(None, Some(12))), Some("unknown"));
        assert_eq!(inject_word(&counts(Some(3), None)), Some("unknown"));
        assert_eq!(inject_word(&counts(None, None)), Some("unknown"));
    }

    /// 一份静态计数；`None` 表示节点缺失或读不出来。
    fn counts(cap: Option<u64>, total: Option<u64>) -> Stats {
        Stats {
            cap_used: cap,
            stc_total: total,
            stc_policies: BTreeMap::new(),
            policy: Avail::Readable,
            policy_reason: None,
            tables: Vec::new(),
        }
    }

    #[test]
    fn a_missing_command_is_reported_as_not_installed() {
        let err = run("airy-definitely-absent", &["status", "--json"]).unwrap_err();
        assert!(err.detail().contains("未安装"), "{}", err.detail());
    }

    #[test]
    fn a_non_zero_exit_is_reported_with_its_code() {
        let err = run("sh", &["-c", "exit 3"]).unwrap_err();
        assert!(err.detail().contains("退出码 3"), "{}", err.detail());
    }

    #[test]
    fn a_payload_outweighs_its_summary_code() {
        let raw = run("sh", &["-c", "printf '{}'; exit 3"]).expect("载荷");
        assert_eq!(raw, b"{}");
    }
}
