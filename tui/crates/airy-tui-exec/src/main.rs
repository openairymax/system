// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// airy-tui-exec 进程入口
//
// 只做一件事：把控制权交给 `daemon::run`，由它绑定 /run/airy/exec.sock 并
// 进入监听循环。命令行不解析参数——执行面的输入只有套接字上的动作名，多
// 一个命令行参数就多一条绕过协议的路径。
//
// SSoT: 0.0.5 §14.9、§17.16.2 C3-06。
// ===========================================================================

//! 执行面守护的进程入口。

use std::process::ExitCode;

fn main() -> ExitCode {
    airy_tui_exec::daemon::run()
}
