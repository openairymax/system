# SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
# SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
#
# OS-OPS-115 告警出口
#
# 校验失败统一经 airy-alert 送 audit_d 与 Alertmanager，消息保留失败规则
# 编号；发送失败不改变判定结果，只返回 False 由调用方决定是否记录。

"""Alert dispatch through the airy-alert command line."""

from __future__ import annotations

import subprocess
from collections.abc import Callable, Sequence

__all__ = ["send"]


def send(message: str, severity: str, code: int, rule: str,
         mode: str, cmd: str | None = None,
         run: Callable[..., object] | None = None) -> bool:
    """调用 airy-alert 发送一条带规则编号的告警。"""
    argv = [
        cmd or "airy-alert", "send",
        "--severity", severity,
        "--source", "audit_d",
        "--code", str(code),
        "--message", message[:256],
        "--label", f"rule={rule}",
        "--label", f"mode={mode}",
    ]
    runner = run or subprocess.run
    try:
        proc = runner(argv, capture_output=True, text=True, timeout=10)
    except (OSError, subprocess.SubprocessError):
        return False
    return getattr(proc, "returncode", 1) == 0
