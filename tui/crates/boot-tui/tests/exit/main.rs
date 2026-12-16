// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// AC-A2 退出路径的终端回收取证
//
// 判据只有一条：会话无论怎么结束，控制终端属性都必须与进入前逐项一致，
// 否则退回 agetty 的登录提示就会无回显、无行缓冲。这里跑的是真实二进制，
// 由 `script` 分配一台独占伪终端并把它设为控制终端——测试自己造终端状态，
// 就证明不了产品代码的 Drop 路径。
//
// 外部可触发的三条路径各跑一次：用户退出、终止信号、入口不可用；第四条
// panic 只能在进程内制造异常展开，由 src/input/term.rs 的
// `a_panic_restores_the_terminal` 用例覆盖，两者合起来才是 AC-A2 的四条。
//
// 属性比对用 `stty -a` 的原文：它逐项列出全部标志与控制字符，正是验收
// 判据的措辞；用某几个字段自己拼指纹会漏掉没列进来的项。
// ===========================================================================

//! 退出路径的终端回收判据。

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// 被测的引导期会话入口。
const BIN: &str = env!("CARGO_BIN_EXE_boot-tui");
/// 等一份落盘结果的耐心上限；冷启动机器上首帧可能要等几秒。
const WAIT: Duration = Duration::from_secs(30);

/// 一次脚本化会话：临时目录存前后读数，`script` 提供控制终端。
struct Run {
    dir: PathBuf,
    child: Child,
}

impl Run {
    /// 在独占伪终端上跑 `body`，前后各记一次 `stty -a` 与退出码。
    ///
    /// `body` 里的 `{d}` 会换成这次会话的临时目录，读数与 pid 都落在那里。
    fn start(tag: &str, body: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("airy-exit-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("建临时目录");
        let body = body.replace("{d}", &dir.to_string_lossy());
        let inner = format!(
            "stty -a > {d}/before; {body}; echo $? > {d}/rc; stty -a > {d}/after",
            d = dir.display()
        );
        let child = Command::new("script")
            .args(["-qefc", &inner, "/dev/null"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("拉起 script");
        Self { dir, child }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// 读到为止；文件一直空着说明被测进程没有走完该路径。
    fn take(&self, name: &str) -> String {
        let path = self.at(name);
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if let Ok(text) = fs::read_to_string(&path) {
                if !text.trim().is_empty() {
                    return text.trim().to_owned();
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("等不到 {name}");
    }

    /// 把字节送进伪终端；会话已退出时写失败不算错。
    fn press(&mut self, bytes: &[u8]) {
        if let Some(stdin) = self.child.stdin.as_mut() {
            let _ = stdin.write_all(bytes);
            let _ = stdin.flush();
        }
    }

    /// 会话跑完了才算一条路径走通；比对前必须先收齐两份读数。
    fn settle(&self) -> (String, String, String) {
        let code = self.take("rc");
        (self.take("before"), self.take("after"), code)
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// 用户按退出键结束会话：退出码 0，属性逐项复原。
#[test]
fn a_normal_quit_restores_the_terminal() {
    let mut run = Run::start(
        "quit",
        &format!("\"{BIN}\" & p=$!; echo $p > {{d}}/pid; wait $p"),
    );
    run.take("pid");
    std::thread::sleep(Duration::from_millis(1500));
    run.press(b"q");
    let (before, after, code) = run.settle();
    assert_eq!(code, "0", "主动退出必须是 0");
    assert_eq!(before, after, "退出后终端属性必须逐项复原");
}

/// 终止信号让会话收尾：退出码 0，属性逐项复原。
#[test]
fn a_termination_signal_restores_the_terminal() {
    let run = Run::start(
        "signal",
        &format!("\"{BIN}\" & p=$!; echo $p > {{d}}/pid; wait $p"),
    );
    let pid = run.take("pid");
    std::thread::sleep(Duration::from_millis(1500));
    Command::new("kill")
        .args(["-TERM", pid.trim()])
        .status()
        .expect("发终止信号");
    let (before, after, code) = run.settle();
    assert_eq!(code, "0", "被信号终止也按主动退出收尾");
    assert_eq!(before, after, "信号退出后终端属性必须逐项复原");
}

/// 入口不可用（没有控制终端）：只报一行并以失败退出，终端一个字节都不动。
#[test]
fn an_unavailable_tty_leaves_the_terminal_alone() {
    let run = Run::start(
        "refusal",
        &format!("setsid \"{BIN}\" </dev/null >{{d}}/out 2>{{d}}/err"),
    );
    let (before, after, code) = run.settle();
    assert_eq!(code, "1", "入口不可用必须失败退出");
    assert!(
        run.take("err").contains("unavailable (tty)"),
        "诊断行必须点名缺的是控制终端"
    );
    assert_eq!(before, after, "未拿到终端时属性不得有任何变化");
}

/// 单元必须在会话退出后把 tty1 还给 agetty：这是「回落登录提示」的静态半边。
///
/// TTYReset 必须为 no：systemd 若在启动后复位终端，会把 boot-tui 刚设好的
/// KD_GRAPHICS 打回 KD_TEXT，fbcon 随即重绘清空帧缓冲；终端恢复由 boot-tui
/// 自己负责，退出后的 getty@tty1 自带 TTYReset=yes 会清理干净。
#[test]
fn the_unit_returns_tty1_to_agetty() {
    let unit = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../units/boot-tui.service");
    let text = fs::read_to_string(&unit).expect("读 boot-tui 单元");
    for key in [
        "TTYReset=no",
        "TTYVTDisallocate=yes",
        "Conflicts=getty@tty1.service",
        "ExecStopPost=+-/usr/bin/systemctl --no-block start getty@tty1.service",
    ] {
        let found = text.lines().any(|line| line.trim() == key);
        assert!(found, "单元缺少回落判据: {key}");
    }
}
