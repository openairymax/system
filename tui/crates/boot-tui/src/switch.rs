// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 运行期会话切换
//
// 引导期选择只决定这一次开机进哪个会话；运行期还需要一条不重启机器的双向
// 通路。本模块只放判定与状态页读写，进程编排（起停单元、等就绪、切前台）在
// 二进制 `airy-session-mode` 里，因此判定部分可在没有 systemd 的测试里断言。
//
// 两页的分工：`desired` 是意图，只在启单元前写，唯一的读者是单元的
// `ExecCondition`；`mode` 是实际态，只在会话真正就绪后写，其余程序只读它。
// 这里不提供读 `desired` 的入口：运行期入口若读了意图面，就会在切换进行中
// 把「已在切」判成「已就绪」。
//
// 失败只落 journal，不在状态目录留第三页：任何第三个文件都会变成第二处
// 真相（§A.2.2），而 S-6 的判据本身也只认 journal 的 `switch=failed:`。
//
// `.switching` 是事务凭据，不是第三页：它只在切换进行中存在，里面写持锁
// 进程的 PID，事务结束即删除；状态页的写法与含义都不因它改变。
//
// SSoT: 0.0.5 方案 §14.15 不变量 1–8。
// ===========================================================================

//! 运行期会话切换的判定与状态页读写。

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::pick::Choice;

/// GUI 方向等就绪的秒数；与就绪探针自己的 90 秒窗口一致。
pub const GUI_WAIT: u64 = 90;

/// TUI 方向等就绪的秒数：`Type=notify` 的 READY 在首帧渲染后到达。
pub const TUI_WAIT: u64 = 15;

/// lightdm 就绪后等 X 自行激活所在 VT 的秒数；超时未变才兜底 `chvt`。
///
/// 取 30 秒不是保守，而是 §14.15 不变量 8 与 F-51 的结论：X 启动时自己就会
/// 切 VT，兜底切得太早会与它竞争，出现「切过去又被拉回来」。这个值曾经
/// 只是声明、未接线，实际等 5 秒——比 X 常见的启动路径还短。
pub const FG_WAIT: u64 = 30;

/// 切换事务的锁文件；存在且持锁进程存活即表示有切换在途。
pub const LOCK: &str = ".switching";

/// 持锁凭据：离开作用域即释放，异常返回也不会留下锁。
pub struct Guard {
    path: PathBuf,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// 状态目录里的实际态；缺文件或无法解析都返回 `None`。
pub fn read_mode(dir: &Path) -> Option<Choice> {
    let text = fs::read_to_string(dir.join("mode")).ok()?;
    Choice::parse(text.trim())
}

/// 取切换锁；已有存活事务时返回 `None`。
///
/// 写入与判活各一步：`create_new` 保证只有一个进程能写锁，锁内记 PID，
/// 判活看 `/proc/<pid>`。切换单元可能被作业超时杀掉，残留的锁文件不能把
/// 后续切换永久挡在外面；读不出 PID 的锁按陈旧处理——半写窗口只存在于
/// `create_new` 到一次写入之间，留锁比误判陈旧更危险，但这里选的是
/// 「陈旧即可回收」，因为永久卡死无法自愈。
pub fn begin(dir: &Path) -> io::Result<Option<Guard>> {
    ensure_dir(dir)?;
    let path = dir.join(LOCK);
    if claim(dir, &path, std::process::id())? {
        return Ok(Some(Guard { path }));
    }
    Ok(None)
}

/// 取锁：陈旧锁回收后重试一次，仍被占用或仍不可取则放弃。
fn claim(dir: &Path, path: &Path, pid: u32) -> io::Result<bool> {
    for _ in 0..2 {
        let attempt = acquire(dir, path, pid)?;
        if !matches!(attempt, Attempt::Stale) {
            return Ok(matches!(attempt, Attempt::Held));
        }
    }
    Ok(false)
}

/// 取锁的一次尝试结论。
enum Attempt {
    /// 已写入 PID 并持有锁。
    Held,
    /// 已有存活事务持锁。
    Busy,
    /// 锁文件陈旧并已回收，可再试一次。
    Stale,
}

/// 单次取锁：新建锁写入 PID，遇已有锁则判活或回收。
fn acquire(dir: &Path, path: &Path, pid: u32) -> io::Result<Attempt> {
    let mut file = match create_lock(path) {
        Ok(file) => file,
        Err(err) => {
            if err.kind() == io::ErrorKind::AlreadyExists {
                return reclaim(dir, path);
            }
            return Err(err);
        }
    };
    write_pid(&mut file, pid)?;
    Ok(Attempt::Held)
}

/// 独占新建锁文件。
fn create_lock(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

/// 把持锁进程号写进锁文件。
fn write_pid(file: &mut fs::File, pid: u32) -> io::Result<()> {
    use std::io::Write;
    writeln!(file, "{pid}")
}

/// 已有锁文件：存活判占用，否则回收为陈旧。
fn reclaim(dir: &Path, path: &Path) -> io::Result<Attempt> {
    if busy(dir) {
        return Ok(Attempt::Busy);
    }
    fs::remove_file(path).ok();
    Ok(Attempt::Stale)
}

/// 是否有存活事务持锁；锁文件不可读按持锁处理，宁可拒绝也不双写。
pub fn busy(dir: &Path) -> bool {
    match fs::read_to_string(dir.join(LOCK)) {
        Ok(text) => match text.trim().parse::<u32>() {
            Ok(pid) => Path::new("/proc").join(pid.to_string()).exists(),
            Err(_) => false,
        },
        Err(err) => err.kind() != io::ErrorKind::NotFound,
    }
}

/// 状态目录：写者自建，权限固定 0755，用户侧只读。
fn ensure_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755))
}

/// 只写意图面：切换开始前落盘，让 `ExecCondition` 立即按新目标判定。
pub fn write_want(dir: &Path, choice: Choice) -> io::Result<()> {
    write_page(dir, "desired", choice)
}

/// 成对写两页：`mode` 先落，`desired` 随后对齐为同一值。
pub fn write_pages(dir: &Path, choice: Choice) -> io::Result<()> {
    write_page(dir, "mode", choice)?;
    write_page(dir, "desired", choice)
}

/// 同目录临时文件加 rename：读方要么看到旧值，要么看到新值，不会读到半行。
fn write_page(dir: &Path, name: &str, choice: Choice) -> io::Result<()> {
    ensure_dir(dir)?;
    let temp = dir.join(format!(".{name}.new"));
    fs::write(&temp, format!("{}\n", choice.word()))?;
    fs::rename(&temp, dir.join(name))
}

/// 该方向等就绪的秒数。
pub fn wait_secs(want: Choice) -> u64 {
    match want {
        Choice::Gui => GUI_WAIT,
        Choice::Tui => TUI_WAIT,
    }
}

/// 回滚目标：旧模式缺失即 GUI，与「缺文件即 GUI」的失败安全默认同向。
pub fn fallback(old: Option<Choice>) -> Choice {
    old.unwrap_or(Choice::Gui)
}

/// 只有 `running` 与 `degraded` 允许切换：`starting`／`stopping` 期间启停
/// 单元会与关机或早期引导抢同一个作业队列。
pub fn ready_state(state: &str) -> bool {
    matches!(state.trim(), "running" | "degraded")
}

/// 切换成功后的 journal 行。
pub fn mode_line(from: Option<Choice>, to: Choice, reason: &str) -> String {
    let from = from.map_or("none", Choice::word);
    format!(
        "AIRYMAX-SESSION-MODE from={from} to={} reason={reason}",
        to.word()
    )
}

/// 回滚时的 journal 行；`cause` 是判负原因而不是退出码。
pub fn fail_line(to: Choice, cause: &str) -> String {
    format!(
        "AIRYMAX-SESSION-SWITCH to={} switch=failed:{cause}",
        to.word()
    )
}

#[cfg(test)]
mod tests {
    use super::{
        begin, busy, fail_line, fallback, mode_line, read_mode, ready_state, wait_secs,
        write_pages, write_want, GUI_WAIT, LOCK, TUI_WAIT,
    };
    use crate::pick::{Choice, DIR};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn scratch(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("boot-tui-switch-{tag}-{}", std::process::id()))
    }

    #[test]
    fn a_missing_or_bad_page_reads_as_none() {
        let dir = scratch("read");
        assert_eq!(read_mode(&dir), None, "目录都不存在");
        std::fs::create_dir_all(&dir).expect("建目录");
        std::fs::write(dir.join("mode"), "desktop\n").expect("写入");
        assert_eq!(read_mode(&dir), None, "非两词的取值不猜");
        std::fs::write(dir.join("mode"), "tui\n").expect("写入");
        assert_eq!(read_mode(&dir), Some(Choice::Tui));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn both_pages_are_written_atomically() {
        let dir = scratch("both");
        write_pages(&dir, Choice::Gui).expect("写入");
        for name in ["mode", "desired"] {
            assert_eq!(
                std::fs::read_to_string(dir.join(name)).expect("读取"),
                "gui\n",
                "{name}"
            );
            assert!(
                !dir.join(format!(".{name}.new")).exists(),
                "{name} 临时文件残留"
            );
        }
        let perms = std::fs::metadata(&dir)
            .expect("元数据")
            .permissions()
            .mode();
        assert_eq!(perms & 0o777, 0o755, "状态目录对用户只读");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_intent_page_is_written_alone() {
        let dir = scratch("want");
        write_pages(&dir, Choice::Gui).expect("先写两页");
        write_want(&dir, Choice::Tui).expect("只写意图");
        assert_eq!(read_mode(&dir), Some(Choice::Gui), "实际态不能被意图态改写");
        assert_eq!(
            std::fs::read_to_string(dir.join("desired")).expect("读取"),
            "tui\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn each_direction_has_its_own_window() {
        assert_eq!(wait_secs(Choice::Gui), GUI_WAIT);
        assert_eq!(wait_secs(Choice::Tui), TUI_WAIT);
    }

    #[test]
    fn only_settled_states_may_switch() {
        for state in ["running", "degraded", "running\n"] {
            assert!(ready_state(state), "{state:?}");
        }
        for state in ["starting", "stopping", "offline", "maintenance", ""] {
            assert!(!ready_state(state), "{state:?}");
        }
    }

    #[test]
    fn rollback_target_defaults_to_gui() {
        assert_eq!(fallback(None), Choice::Gui);
        assert_eq!(fallback(Some(Choice::Tui)), Choice::Tui);
    }

    #[test]
    fn one_switch_at_a_time() {
        let dir = scratch("lock");
        let first = begin(&dir).expect("取锁").expect("首次应当取到");
        assert!(busy(&dir), "取锁后应为忙");
        assert!(begin(&dir).expect("再取").is_none(), "第二个事务必须被拒绝");
        drop(first);
        assert!(!busy(&dir), "释放后不忙");
        assert!(!dir.join(LOCK).exists(), "释放后不得留锁");
        assert!(begin(&dir).expect("再取").is_some(), "释放后可再取");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_stale_lock_is_reclaimed() {
        let dir = scratch("stale");
        std::fs::create_dir_all(&dir).expect("建目录");
        std::fs::write(dir.join(LOCK), "4294967295\n").expect("写陈旧锁");
        assert!(!busy(&dir), "不存在的 PID 不算持锁");
        assert!(begin(&dir).expect("取锁").is_some(), "陈旧锁应被回收");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn journal_lines_carry_the_fields_the_gate_reads() {
        let line = mode_line(Some(Choice::Tui), Choice::Gui, "logout");
        assert_eq!(line, "AIRYMAX-SESSION-MODE from=tui to=gui reason=logout");
        assert!(mode_line(None, Choice::Tui, "key").contains("from=none"));
        assert_eq!(
            fail_line(Choice::Gui, "ready-timeout"),
            "AIRYMAX-SESSION-SWITCH to=gui switch=failed:ready-timeout"
        );
        assert_eq!(DIR, "/run/airymaxos/session");
    }
}
