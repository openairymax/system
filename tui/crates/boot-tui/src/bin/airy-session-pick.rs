// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// airy-session-pick — 引导期会话选择入口
//
// 由 `airy-session-choice.service` 在 tty1 上以 root 启动，在 120 秒窗口内
// 等一个键：T 进 TUI，G 或回车进桌面，超时取 `--default`。结论只写
// `/run/airymaxos/session/desired`，随后退出；TUI 分支在这里显式拉起
// `boot-tui.service`，GUI 分支什么都不做（lightdm 由 graphical.target 拉起）。
//
// 120 秒只在第一次开机发生。交互一旦有结论，结果记进
// `/var/lib/airymaxos/session/preferred`；此后每次开机只留一个短窗口
// （`--repeat-timeout`），超时按记住的选择走，开机不再白等两分钟。
// 命令行旁路与无键盘是设备事实而不是用户选择，不写这份记录。
//
// 无键盘的机器不占这 120 秒：tty1 仍在，但没人能按键，白等只会拖慢开机
// （§14.1 A.2.7）。判据取内核键位图，读不到输入类时仍按原样等待。
//
// 判定、写盘与参数解析都在 `boot_tui::pick` 里，本文件只做四件事：读
// `/proc/cmdline`、驱动 tty1 的倒计时、把结论记进 journal、把交互结论留
// 给下次开机。终端一定被恢复成原样，输入队列一定被清空——否则残留的 `T`
// 会被 getty 或桌面收走。
//
// 退出码恒为 0：选择不是失败点，任何异常都回落默认值并留下 journal 行。
// 唯一例外是参数本身不合法（退出码 2），那是打包错误而不是开机故障。
//
// SSoT: 0.0.5 方案 §14.1、§14.15。
// ===========================================================================

//! 引导期会话选择入口。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::process::{Command, ExitCode};

use boot_tui::pick::{self, Choice, Opts};
use boot_tui::root;

/// 会话选择独占的终端。
const TTY: &str = "/dev/tty1";

/// 结论与拉起步骤同时写这里，串口日志即可判定引导期走向。
const CONSOLE: &str = "/dev/console";

/// 活动控制台列表：末位是 /dev/console 的实际落点。
const CON_ACTIVE: &str = "/sys/class/tty/console/active";

/// 串口设备名可由环境覆盖，控制台判据与 con.sh 共用这一项。
const CON_SER_ENV: &str = "AIRY_CON_SERIAL";

/// 拉起 TUI 会话的入口。
const SYSTEMCTL: &str = "/usr/bin/systemctl";

fn main() -> ExitCode {
    let opts = match pick::parse_args(std::env::args().skip(1)) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("AIRYMAX-SESSION parse={err}");
            return ExitCode::from(2);
        }
    };
    let (choice, reason) = decide(&opts);
    announce(&pick::summary_line(choice, reason, &opts));
    match pick::write_choice(&opts.dir, choice) {
        Ok(()) => eprintln!("AIRYMAX-SESSION choice={} reason={reason}", choice.word()),
        Err(err) => eprintln!(
            "AIRYMAX-SESSION choice={} reason={reason} write={err}",
            choice.word()
        ),
    }
    remember(choice, reason);
    if choice == Choice::Tui {
        start_tui();
    }
    ExitCode::SUCCESS
}

/// 命令行开关优先，其次无键盘，再次交互；都拿不到就取默认。
///
/// 有上次选择时窗口缩到 `--repeat-timeout`，超时落点就是上次的选择；
/// 第一次开机仍用完整窗口与 `--default`。
fn decide(opts: &Opts) -> (Choice, &'static str) {
    let cmdline = fs::read_to_string(root::path("/proc/cmdline")).unwrap_or_default();
    if pick::cmdline_off(&cmdline) {
        return (Choice::Gui, "cmdline");
    }
    if pick::keyboard_at(&root::path(pick::INPUTS)) == Some(false) {
        return (Choice::Gui, "no-keyboard");
    }
    match pick::read_preferred(&root::path(pick::PREFERRED)) {
        Some(last) => {
            let (choice, reason) = interactive(opts.repeat, last);
            let reason = if reason == "timeout" {
                "remembered"
            } else {
                reason
            };
            (choice, reason)
        }
        None => interactive(opts.timeout, opts.default),
    }
}

/// 把交互结论记成下次的起点；命令行旁路与无键盘不落盘。
///
/// 写失败只记一行：记住与否影响的是下次开机的窗口长度，不影响本次结论。
fn remember(choice: Choice, reason: &str) {
    if !matches!(reason, "key" | "timeout") {
        return;
    }
    if let Err(err) = pick::write_preferred(&root::path(pick::PREFERRED), choice) {
        eprintln!("AIRYMAX-SESSION preferred={err}");
    }
}

/// 串口设备名按架构派生：x86_64 的 8250 是 ttyS0，aarch64 的 PL011 是
/// ttyAMA0。写死一个名字会让另一架构的通道判定永远落空。
fn serial() -> std::path::PathBuf {
    if let Ok(dev) = std::env::var(CON_SER_ENV) {
        return std::path::PathBuf::from(dev);
    }
    if std::env::consts::ARCH == "aarch64" {
        root::path("/dev/ttyAMA0")
    } else {
        root::path("/dev/ttyS0")
    }
}

/// 串口恒入选；/dev/console 仅当它不是串口时才补一份，避免同一行落两次。
fn con_devs() -> Vec<std::path::PathBuf> {
    let ser = serial();
    let last = fs::read_to_string(root::path(CON_ACTIVE))
        .ok()
        .and_then(|s| s.split_whitespace().last().map(str::to_owned));
    let mut devs = vec![ser.clone()];
    if last.as_deref() != ser.file_name().and_then(|n| n.to_str()) {
        devs.push(root::path(CONSOLE));
    }
    devs
}

/// 写串口与本地控制台：只接串口的现场靠它判定，本地屏保留同一行。
/// 控制台是引导期的现场：journal 要等系统起来才读得到，串口日志就是
/// 验收的判定输入。写不进去不影响选择，结论已经落盘。
fn announce(line: &str) {
    for dev in con_devs() {
        let Ok(mut con) = OpenOptions::new().append(true).open(dev) else {
            continue;
        };
        let _ = writeln!(con, "{line}");
    }
}

/// 打开 tty1 并在原始终端里等一个键。
///
/// 窗口为 0 时立即取默认值：没有可等的时间，就不该为一次不会发生的读键
/// 去改终端属性。无终端可用的机器（如无人值守或串口旁路）因此拿到的是
/// 明确的 timeout，而不是被终端错误改写成另一条依据。
///
/// 进入等待前先在串口留一行 `AIRYMAX-SESSION-PICK wait=<秒>`：自动化注入
/// 按键的助手以它为准才开始发键。早于用户态送达的按键会停在固件菜单里
/// 打断倒计时，而那段停滞在串口上没有任何输出，事后无法归因。
fn interactive(secs: u64, fallback: Choice) -> (Choice, &'static str) {
    if secs == 0 {
        return (fallback, "timeout");
    }
    let Ok(mut tty) = open_tty() else {
        return (fallback, "no-tty");
    };
    let Ok(saved) = rustix::termios::tcgetattr(&tty) else {
        return (fallback, "no-termios");
    };
    let mut raw = saved.clone();
    raw.make_raw();
    if rustix::termios::tcsetattr(&tty, rustix::termios::OptionalActions::Now, &raw).is_err() {
        return (fallback, "no-raw");
    }
    eprintln!("AIRYMAX-SESSION-PICK wait={secs}");
    announce(&format!("AIRYMAX-SESSION-PICK wait={secs}"));
    let outcome = wait_key(&mut tty, secs, fallback);
    let _ = rustix::termios::tcsetattr(&tty, rustix::termios::OptionalActions::Now, &saved);
    let _ = rustix::termios::tcflush(&tty, rustix::termios::QueueSelector::IFlush);
    let _ = write!(tty, "\x1b[2J\x1b[H");
    let _ = tty.flush();
    outcome
}

/// 倒计时与按键循环；每轮最多阻塞一秒，便于按秒重绘。
fn wait_key(tty: &mut File, secs: u64, fallback: Choice) -> (Choice, &'static str) {
    draw_all(tty, secs, fallback);
    let mut left = secs;
    loop {
        if let Some(done) = wait_once(tty, &mut left, fallback) {
            return done;
        }
    }
}

/// 单轮等待：一秒超时重绘倒计时，可读则判定按键，poll 出错即回落。
fn wait_once(tty: &mut File, left: &mut u64, fallback: Choice) -> Option<(Choice, &'static str)> {
    let mut fds = [rustix::event::PollFd::new(
        &*tty,
        rustix::event::PollFlags::IN,
    )];
    let tick = rustix::event::Timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    match rustix::event::poll(&mut fds, Some(&tick)) {
        Ok(0) => {
            *left -= 1;
            draw_left(tty, *left, fallback);
            if *left == 0 {
                return Some((fallback, "timeout"));
            }
            None
        }
        Ok(_) => read_choice(tty).map(|choice| (choice, "key")),
        Err(_) => Some((fallback, "poll")),
    }
}

/// 读一个键并判定；读不到一个字节或不是有效选择时返回 `None`。
fn read_choice(tty: &mut File) -> Option<Choice> {
    let mut byte = [0u8; 1];
    if !matches!(tty.read(&mut byte), Ok(1)) {
        return None;
    }
    pick::judge(byte[0])
}

/// 首屏：固定说明一次画完。
fn draw_all(tty: &mut File, secs: u64, fallback: Choice) {
    let _ = write!(
        tty,
        "\x1b[2J\x1b[HAirymaxOS 0.0.5  会话选择\r\n\r\n\
         \x20 [T] 进入 TUI 终端会话\r\n\
         \x20 [G/Enter] 进入图形桌面\r\n\r\n"
    );
    draw_left(tty, secs, fallback);
}

/// 只重绘倒计时那一行，避免整屏闪烁。
fn draw_left(tty: &mut File, secs: u64, fallback: Choice) {
    let _ = write!(
        tty,
        "\x1b[6;1H\x1b[2K{}",
        pick::countdown_line(secs, fallback)
    );
    let _ = tty.flush();
}

/// tty1 只以读写方式打开；打开失败视为没有可交互终端。
fn open_tty() -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(root::path(TTY))
}

/// TUI 分支显式拉起会话单元；失败只记一行，不改变已经落盘的结论。
fn start_tui() {
    match Command::new(root::path(SYSTEMCTL))
        .args(["--no-block", "start", "boot-tui.service"])
        .status()
    {
        Ok(status) if status.success() => announce("AIRYMAX-SESSION start=boot-tui status=ok"),
        Ok(status) => eprintln!("AIRYMAX-SESSION start=boot-tui status={status}"),
        Err(err) => eprintln!("AIRYMAX-SESSION start=boot-tui error={err}"),
    }
}
