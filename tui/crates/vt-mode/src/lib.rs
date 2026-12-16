// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// Linux VT 图形态切换
//
// 引导期 TUI 在 Linux 虚拟终端上要画中文字形，而 VT 控制台字体上限
// 512 个字形、宽字符也只画一格宽，只能由调用方自己写帧缓冲。写帧缓冲
// 期间须把控制台切到 KD_GRAPHICS，否则 fbcon 的光标、内核日志与重绘
// 会盖住画面；退出路径必须切回 KD_TEXT。
//
// 整个 crate 只有这一处 FFI，参数全是整数：ioctl 不解引用用户指针，
// 也不在返回后保留调用方的内存。
// SSoT: system/tui/UNSAFE.md、0.0.5 方案 §14.4 修订。
// ===========================================================================

//! `KDSETMODE` 的安全封装。

use std::ffi::{c_int, c_ulong};
use std::os::unix::io::RawFd;

/// Linux `KDSETMODE` 请求码，取自 `include/uapi/linux/kd.h`。
const KDSETMODE: c_ulong = 0x4B3A;

/// 文本态，VT 控制台正常绘制。
const KD_TEXT: c_int = 0x00;

/// 图形态，VT 控制台停止向帧缓冲输出。
const KD_GRAPHICS: c_int = 0x01;

extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
}

/// 把控制终端切到图形态或文本态；失败返回 `false`。
///
/// 调用方的描述符必须是自己的控制终端或持有 `CAP_SYS_TTY_CONFIG`；
/// 成功返回后由调用方负责在退出路径切回文本态。
pub fn set_mode(fd: RawFd, graphics: bool) -> bool {
    let mode = if graphics { KD_GRAPHICS } else { KD_TEXT };
    // SAFETY: fd 由调用方保证是已打开的描述符；KDSETMODE 只读取一个
    // c_int 参数，不读写任何指针，也不保留调用后的内存；返回 0 表示成功。
    unsafe { ioctl(fd, KDSETMODE, mode) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bad_descriptor_is_refused() {
        assert!(!set_mode(-1, true));
        assert!(!set_mode(-1, false));
    }
}
