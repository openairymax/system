// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 状态面
//
// 状态面回答四个问题：取证面能不能读、实时能力到哪一级、磁盘拓扑与
// 安装记录是否对得上、模型服务停在哪一档。四条都来自已冻结的 `--json`
// 契约，本模块只做「起进程、收 stdout、交给适配层」，不重算任何判据——
// 重算就会与生产侧口径分叉。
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
// 每条契约命令都有等待上限。外部命令是黑盒，机器被占满或命令自身挂住时
// 可以长时间不回；没有上限时状态面一直不落屏，屏幕上没有一行能说明是在
// 读、还是坏了。有上限时最坏是四条各留一行超时，用户知道卡在哪条命令上。
//
// SSoT: 0.0.5 方案 §2.3 四个冻结契约、§14 状态面。
// ===========================================================================

//! 状态面：四份契约读数的只读摘要。

use std::io::{self, Read};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use airy_adapters::disk::{self, InstallState, Topo, Verdict};
use airy_adapters::model::{self, Reason, State as ModelState};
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
    /// 磁盘拓扑与安装记录的比对。
    pub disk: Item,
    /// 模型服务的运行判定。
    pub model: Item,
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

/// 读取四条状态与轨迹；各自失败互不影响。
pub fn read() -> Face {
    let probe = probe_face();
    Face {
        probe: probe.item,
        rt: item("实时", rt_text()),
        disk: item("磁盘", disk_text()),
        model: item("服务", model_text()),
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
        disk: Item {
            name: "磁盘",
            text: text.clone(),
        },
        model: Item {
            name: "服务",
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
///
/// 结论不是「正常」时补上 tracefs 根：缺项只说缺几条，不告诉人去哪个
/// 挂载点查；正常时不占宽度，那一行留给计数。
fn probe_text(report: &Report) -> String {
    let open = report.channels.iter().filter(|chan| chan.writable).count();
    let base = format!(
        "{} · 事件 {}/{} · 通道 {}/{} · 见证{}",
        probe_word(report.state),
        report.readable,
        report.total,
        open,
        report.channels.len(),
        yes_no(report.witnessed),
    );
    if report.state == State::Ok {
        return base;
    }
    format!("{base} · {}", report.tracefs)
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

/// 磁盘摘要：拓扑、盘数、分区数与安装记录比对。
fn disk_text() -> Result<String, Refusal> {
    disk_text_of("airy-disk")
}

/// 同上，命令名可注入，缺席命令的用例据此造环境。
fn disk_text_of(bin: &str) -> Result<String, Refusal> {
    let raw = run(bin, &["status", "--json"])?;
    disk::Status::parse(&raw).map(|status| disk_summary(&status))
}

/// 磁盘载荷折成一行：安装段与结论都在，缺字段已由解析拦下。
fn disk_summary(status: &disk::Status) -> String {
    let parts: usize = status.disks.iter().map(|drive| drive.parts.len()).sum();
    format!(
        "{} · 盘 {} · 分区 {} · 安装 {} · 结论 {}",
        topo_word(status.kind),
        status.disks.len(),
        parts,
        install_word(status.install.state),
        verdict_word(status.install.verdict),
    )
}

/// 模型服务摘要：状态与原因。
fn model_text() -> Result<String, Refusal> {
    let raw = run("airy-model", &["status", "--json"])?;
    model::Status::parse(&raw).map(|status| model_token(&status))
}

/// 与生产侧同形的状态 token；无原因时只剩枚举值本身。
fn model_token(status: &model::Status) -> String {
    let state = state_token(status.state);
    let Some(reason) = status.reason else {
        return state.to_owned();
    };
    format!("{state}:{}", reason_token(reason))
}

/// 拓扑种类的词。
fn topo_word(kind: Topo) -> &'static str {
    match kind {
        Topo::Empty => "无盘",
        Topo::Single => "单盘",
        Topo::Multi => "多盘",
        Topo::DualBoot => "双系统",
    }
}

/// 安装记录状态的词。
fn install_word(state: InstallState) -> &'static str {
    match state {
        InstallState::Absent => "无记录",
        InstallState::Invalid => "损坏",
        InstallState::Ok => "有记录",
    }
}

/// 记录与现场关系的词。
fn verdict_word(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Match => "一致",
        Verdict::Mismatch => "不一致",
        Verdict::Absent => "无记录",
        Verdict::Invalid => "记录无效",
    }
}

/// 运行状态的稳定 token，与生产侧逐字一致。
fn state_token(state: ModelState) -> &'static str {
    match state {
        ModelState::Ready => "ready",
        ModelState::Degraded => "degraded",
        ModelState::Failed => "failed",
    }
}

/// 降级原因的稳定 token；原样上屏，不做改写。
fn reason_token(reason: Reason) -> &'static str {
    match reason {
        Reason::NoAccel => "no-accel",
        Reason::NoRuntime => "no-runtime",
        Reason::NoModel => "no-model",
        Reason::NoManifest => "no-manifest",
        Reason::ManifestUnreadable => "manifest-unreadable",
        Reason::DigestMismatch => "digest-mismatch",
        Reason::AssetCorrupt => "asset-corrupt",
        Reason::StateUnwritable => "state-unwritable",
    }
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

/// 一条契约命令的等待上限。
///
/// 四条串行最坏 32 秒，远小于实机取证的采集窗口，而正常机器上每条都在
/// 毫秒级返回；上限只在外部件不回时生效。
const LIMIT: Duration = Duration::from_secs(8);

/// 执行一条只读契约命令并收下 stdout。
///
/// 载荷本身就是结论，退出码只是给 shell 的摘要（0 完整、3 部分、1 不可用），
/// 三者都带载荷。只有载荷缺席才把退出码当失败原因：那时能把「命令没跑起来」
/// 与「机器处于降级」区分开。
fn run(bin: &str, args: &[&str]) -> Result<Vec<u8>, Refusal> {
    run_at(bin, args, LIMIT)
}

/// 同上，等待上限可注入；回归用例用短上限造「命令不回」的现场。
fn run_at(bin: &str, args: &[&str], limit: Duration) -> Result<Vec<u8>, Refusal> {
    let mut child = spawn(bin, args)?;
    let pipe = child.stdout.take().expect("stdout 已接管");
    let payload = drain(pipe, bin, limit)?;
    let _ = child.kill();
    let code = child.wait().map(|st| st.code().unwrap_or(-1)).unwrap_or(-1);
    judge(bin, payload, code)
}

/// 起一条只读命令，stdout 单独接管。
fn spawn(bin: &str, args: &[&str]) -> Result<Child, Refusal> {
    Command::new(bin)
        .args(args)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|err| match err.kind() {
            io::ErrorKind::NotFound => Refusal::invalid(format!("{bin} 未安装")),
            _ => Refusal::invalid(format!("{bin} 无法执行：{err}")),
        })
}

/// 收到 EOF 或超过上限为止；读在旁路线程里，载荷再大也不会把上限拖住。
fn drain(mut pipe: ChildStdout, bin: &str, limit: Duration) -> Result<Vec<u8>, Refusal> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    rx.recv_timeout(limit)
        .map_err(|_| Refusal::invalid(format!("{bin} {} 秒内未返回", limit.as_secs_f64())))
}

/// 载荷缺席时把退出码写进失败原因，有载荷则原样交付。
fn judge(bin: &str, payload: Vec<u8>, code: i32) -> Result<Vec<u8>, Refusal> {
    if payload.is_empty() {
        return Err(Refusal::invalid(format!("{bin} 退出码 {code} 且无输出")));
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::{disk_summary, disk_text_of, item, model_token};
    use super::{grade_word, inject_word, probe_text, probe_word, run, run_at, yes_no};
    use airy_adapters::disk::{Bus, Disk, Fs, Install, InstallState, Part};
    use airy_adapters::disk::{Role, Status as DiskStatus, Table, Topo, Verdict};
    use airy_adapters::model::{Backend, Reason};
    use airy_adapters::model::{State as ModelState, Status as ModelStatus};
    use airy_adapters::probe::{Avail, Report, State, Stats};
    use airy_adapters::rtcap::Grade;
    use intent::Refusal;
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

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

    /// 取证面不全时把探针找过的根带上：缺几条之外还要能回答「查哪儿」。
    #[test]
    fn a_blocked_probe_names_the_root_it_looked_in() {
        let text = probe_text(&report(State::Blocked));
        assert!(text.contains(TRACE), "{text}");
    }

    /// 齐全时不带路径，宽度留给计数。
    #[test]
    fn a_ready_probe_keeps_its_line_short() {
        let text = probe_text(&report(State::Ok));
        assert!(!text.contains(TRACE), "{text}");
    }

    /// 样张里的根取中性值：消费面不得出现系统节点字面量，判据见
    /// `ci/checks/path_contract.py`。
    const TRACE: &str = "/tracing";

    /// 一份最小载荷；字段集与生产侧一致，缺字段会被解析拦下。
    fn report(state: State) -> Report {
        let word = match state {
            State::Ok => "ok",
            State::Partial => "partial",
            State::Blocked => "blocked",
        };
        let raw = format!(
            r#"{{"probe": "airy-probe", "version": "0.0.5", "mode": "status",
            "tracefs": "{TRACE}", "state": "{word}", "hint": "-",
            "readable": 0, "total": 10, "events": [], "missing": [],
            "channels": [], "attempts": [],
            "stats": {{"cap_used": null, "stc_total": null, "stc_policies": {{}},
            "policy": "unavailable", "policy_reason": "missing", "tables": []}},
            "samples": [], "witnessed": false}}"#
        );
        Report::parse(raw.as_bytes()).expect("样例可解析")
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

    /// 不回的命令不能把状态面留在空状态：到上限就落一行超时。
    #[test]
    fn a_silent_command_cannot_hold_the_face() {
        let started = Instant::now();
        let err = run_at("sleep", &["30"], Duration::from_millis(120)).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(err.detail().contains("未返回"), "{}", err.detail());
    }

    /// 磁盘一格：拓扑、盘数、分区数与安装比对都要在摘要里。
    #[test]
    fn a_disk_read_names_topology_and_install() {
        let status = DiskStatus {
            schema: 1,
            kind: Topo::Single,
            disks: vec![drive(2)],
            install: install(InstallState::Ok, Verdict::Match),
        };
        let text = disk_summary(&status);
        assert!(text.contains("单盘"), "{text}");
        assert!(text.contains("盘 1"), "{text}");
        assert!(text.contains("分区 2"), "{text}");
        assert!(text.contains("安装 有记录"), "{text}");
        assert!(text.contains("结论 一致"), "{text}");
    }

    /// 降级必须带上原因原文。
    #[test]
    fn a_degraded_model_carries_its_reason() {
        let status = ModelStatus {
            state: ModelState::Degraded,
            backend: Backend::Cpu,
            reason: Some(Reason::NoAccel),
            digest: String::new(),
        };
        assert_eq!(model_token(&status), "degraded:no-accel");
    }

    /// 原因缺失时只剩枚举值本身，不补一个猜的词。
    #[test]
    fn a_degraded_model_without_reason_keeps_its_token() {
        let status = ModelStatus {
            state: ModelState::Degraded,
            backend: Backend::Cpu,
            reason: None,
            digest: String::new(),
        };
        assert_eq!(model_token(&status), "degraded");
    }

    /// 命令不存在时原因写在格子文本里，不吞成正常。
    #[test]
    fn a_missing_disk_command_is_named_on_its_line() {
        let entry = item("磁盘", disk_text_of("airy-absent-disk"));
        assert_eq!(entry.line(), "磁盘  airy-absent-disk 未安装");
    }

    /// 一块带 `parts` 个分区的盘。
    fn drive(parts: usize) -> Disk {
        Disk {
            name: "sda".to_owned(),
            size: 1,
            bus: Bus::Sata,
            table: Table::Gpt,
            ro: false,
            removable: false,
            model: String::new(),
            serial: String::new(),
            parts: (0..parts).map(|_| part()).collect(),
        }
    }

    /// 一个系统分区。
    fn part() -> Part {
        Part {
            name: "sda1".to_owned(),
            size: 1,
            fs: Fs::Ext4,
            mount: None,
            label: None,
            partuuid: None,
            role: Role::System,
        }
    }

    /// 一份安装期选盘记录。
    fn install(state: InstallState, verdict: Verdict) -> Install {
        Install {
            state,
            verdict,
            diff: Vec::new(),
            disk: "sda".to_owned(),
            bytes: 1,
            bus: "-".to_owned(),
            firmware: "uefi".to_owned(),
            layout: "single".to_owned(),
            medium: "disk".to_owned(),
        }
    }
}
