// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 终端显示面
//
// 一帧只做一次写出：进备用屏、藏光标，之后整帧字节一次 write_all；Drop
// 里无条件恢复光标与主屏，异常退出也不把控制台留在备用屏。尺寸每帧查一次，
// 窗口变化不装信号处理器——被打断的 poll 已按「本轮无输入」处理。
//
// 首帧写出后按 NOTIFY_SOCKET 通知 systemd；没有该变量就静默跳过，开发机
// 上直接跑二进制时不需要 systemd 在场。抽象命名空间的套接字 std 无法寻址，
// 跳过而不是猜一个路径。
//
// SSoT: 0.0.5 方案 §14.3、§14.5。
// ===========================================================================

//! 备用屏、尺寸查询与一次性写出。

use std::fs::File;
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixDatagram;
use std::path::Path;

use intent::Refusal;
use rustix::termios::{isatty, tcgetwinsize};

use crate::fb;
use crate::screen::CellGrid;

/// 控制终端路径。
const TTY: &str = "/dev/tty";

/// 进备用屏、藏光标，并把样式复位。
const ENTER: &[u8] = b"\x1b[0m\x1b[?1049h\x1b[?25l";

/// 显示光标、回主屏。
const LEAVE: &[u8] = b"\x1b[?25h\x1b[?1049l";

/// 内核还没报出真实尺寸时的列数。
const FALLBACK_COLS: u16 = 80;

/// 内核还没报出真实尺寸时的行数。
const FALLBACK_ROWS: u16 = 24;

/// 写侧的终端；Drop 时恢复主屏或帧缓冲的文本态。
pub struct Display {
    fb: Option<fb::Screen>,
    tty: File,
}

impl Display {
    /// 打开控制终端并进入备用屏。
    pub fn open() -> Result<Self, Refusal> {
        Self::at(Path::new(TTY))
    }

    /// 当前窗口的列数与行数；帧缓冲接管时取帧缓冲网格的尺寸。
    pub fn size(&self) -> Result<(u16, u16), Refusal> {
        if let Some(fb) = &self.fb {
            return Ok(fb.size());
        }
        let winsize = tcgetwinsize(&self.tty).map_err(|_| lost())?;
        Ok((
            or_default(winsize.ws_col, FALLBACK_COLS),
            or_default(winsize.ws_row, FALLBACK_ROWS),
        ))
    }

    /// 整帧写出并立即刷新；帧缓冲接管时由 [`Display::paint`] 上屏。
    pub fn present(&mut self, frame: &[u8]) -> Result<(), Refusal> {
        if self.fb.is_some() {
            return Ok(());
        }
        self.tty.write_all(frame).map_err(|_| lost())?;
        self.tty.flush().map_err(|_| lost())
    }

    /// 是否已接管帧缓冲；决定帧循环走网格直写还是 ANSI 字节。
    pub fn is_fb(&self) -> bool {
        self.fb.is_some()
    }

    /// 帧缓冲模式下把脏行画上屏，返回是否走了帧缓冲路径。
    pub fn paint(&mut self, grid: &mut CellGrid) -> bool {
        match self.fb.as_mut() {
            Some(screen) => {
                screen.paint(grid);
                true
            }
            None => false,
        }
    }

    /// 在指定终端上开显示面；集成判据用伪终端从端走同一条写出路径。
    pub fn at(path: &Path) -> Result<Self, Refusal> {
        let mut tty = File::options()
            .write(true)
            .open(path)
            .ok()
            .filter(|tty| isatty(tty))
            .ok_or_else(lost)?;
        let fb = if is_vt(&tty) {
            fb::Screen::open(&tty)
        } else {
            None
        };
        if fb.is_none() {
            return tty
                .write_all(ENTER)
                .map_err(|_| lost())
                .map(|()| Self { fb, tty });
        }
        Ok(Self { fb, tty })
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        if self.fb.take().is_some() {
            return;
        }
        let _ = self.tty.write_all(LEAVE);
        let _ = self.tty.flush();
    }
}

/// 终端描述符是否指向 Linux 虚拟终端 `/dev/ttyN`。
///
/// 生产路径打开的是 `/dev/tty`：它的描述符符号链接保持为 `/dev/tty`，
/// 不随控制终端解析成 `/dev/tty1`，所以还需读 `/proc/self/stat` 的
/// `tty_nr` 字段（第 7 列）确认控制终端本身是虚拟终端而不是串口或伪终端。
fn is_vt(tty: &File) -> bool {
    let link = format!("/proc/self/fd/{}", tty.as_raw_fd());
    let Ok(target) = std::fs::read_link(link) else {
        return false;
    };
    let Some(name) = target.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if let Some(num) = name.strip_prefix("tty") {
        if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
    }
    name == "tty" && ctrl_is_vt()
}

/// 控制终端本身是不是 `/dev/tty1..63`。
fn ctrl_is_vt() -> bool {
    let Ok(stat) = std::fs::read_to_string("/proc/self/stat") else {
        return false;
    };
    let Some(rest) = stat.rsplit_once(')').map(|(_, tail)| tail) else {
        return false;
    };
    let Some(nr) = rest.split_whitespace().nth(4).and_then(|s| s.parse().ok()) else {
        return false;
    };
    vt_nr(nr)
}

/// 把 `/proc/self/stat` 的 `tty_nr` 解成主次设备号后判断是否 VT。
fn vt_nr(nr: i32) -> bool {
    let nr = nr as u32;
    let major = (nr >> 8) & 0xfff;
    let minor = (nr & 0xff) | ((nr >> 12) & 0xfff00);
    major == 4 && (1..=63).contains(&minor)
}

fn lost() -> Refusal {
    Refusal::unavailable("tty")
}

/// 内核报 0 时取默认值；真实尺寸原样返回。
fn or_default(value: u16, fallback: u16) -> u16 {
    if value == 0 {
        fallback
    } else {
        value
    }
}

/// 首帧写出后通知 systemd；未配置或不可寻址时静默返回。
pub fn notify_ready() {
    let Ok(socket) = std::env::var("NOTIFY_SOCKET") else {
        return;
    };
    let Some(target) = notify_target(&socket) else {
        return;
    };
    let Ok(dgram) = UnixDatagram::unbound() else {
        return;
    };
    let _ = dgram.send_to(b"READY=1", target);
}

/// 抽象套接字以 `@` 开头，std 的 `send_to` 只能走文件系统路径。
fn notify_target(socket: &str) -> Option<&str> {
    if socket.is_empty() || socket.starts_with('@') {
        return None;
    }
    Some(socket)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_zero_winsize_takes_the_default() {
        assert_eq!(or_default(0, FALLBACK_COLS), FALLBACK_COLS);
        assert_eq!(or_default(132, FALLBACK_COLS), 132);
    }

    #[test]
    fn a_plain_file_is_refused_before_any_escape() {
        let err = Display::at(Path::new("/dev/null"))
            .err()
            .expect("非 tty 必须拒绝");
        assert_eq!(err.status(), "unavailable");
    }

    #[test]
    fn virtual_console_numbers_are_recognized() {
        assert!(vt_nr((4 << 8) | 1));
        assert!(vt_nr((4 << 8) | 63));
        assert!(!vt_nr((4 << 8) | 64));
        assert!(!vt_nr(136 << 8));
        assert!(!vt_nr(0));
    }

    #[test]
    fn abstract_notify_sockets_are_skipped() {
        assert_eq!(notify_target(""), None);
        assert_eq!(notify_target("@/run/notify"), None);
        assert_eq!(
            notify_target("/run/systemd/notify"),
            Some("/run/systemd/notify")
        );
    }
}
