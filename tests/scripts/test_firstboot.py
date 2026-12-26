# SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
# SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
#
# AirymaxOS 首启初始化脚本行为回归测试
#
# 在临时根目录中构造 machine-id、sysctl 配置、LSM 探针与完成标记，
# 并以 PATH 注入的假 sysctl、modprobe、systemctl、
# systemd-machine-id-setup 与 airymaxos-config-check 驱动脚本分支，验证
# 六步初始化、幂等语义、八种退出码契约，以及「载荷不在位时不起整栈」
# 与「配置校验失败阻断启动」的门控语义。

from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))

import units_lint  # noqa: E402

SCRIPT = ROOT / "scripts" / "firstboot.sh"
MID = "0123456789abcdef0123456789abcdef"

SYSCTL = """#!/usr/bin/env bash
set -euo pipefail
printf 'sysctl %s\\n' "$*" >>"${FAKE_LOG:?}"
if [ -n "${FAKE_SYSCTL_ERR:-}" ]; then
    printf '%s\\n' "${FAKE_SYSCTL_ERR}" >&2
fi
exit "${FAKE_SYSCTL_RC:-0}"
"""

MODPROBE = """#!/usr/bin/env bash
set -euo pipefail
printf 'modprobe %s\\n' "$*" >>"${FAKE_LOG:?}"
if [ -n "${FAKE_MODPROBE_PROBE:-}" ]; then
    printf '1\\n' >"${FAKE_MODPROBE_PROBE}"
fi
exit "${FAKE_MODPROBE_RC:-0}"
"""

SYSTEMCTL = """#!/usr/bin/env bash
set -euo pipefail
printf 'systemctl %s\\n' "$*" >>"${FAKE_LOG:?}"
exit "${FAKE_SYSTEMCTL_RC:-0}"
"""

CONFIGCHECK = """#!/usr/bin/env bash
set -euo pipefail
printf 'configcheck %s\\n' "$*" >>"${FAKE_LOG:?}"
if [ -n "${FAKE_CONFIG_ERR:-}" ]; then
    printf '%s\\n' "${FAKE_CONFIG_ERR}" >&2
fi
exit "${FAKE_CONFIG_RC:-0}"
"""

MIDSETUP = """#!/usr/bin/env bash
set -euo pipefail
printf 'machine-id-setup %s\\n' "$*" >>"${FAKE_LOG:?}"
[ "${FAKE_MIDSETUP_RC:-0}" = 0 ] || exit "${FAKE_MIDSETUP_RC}"
printf '%s\\n' "${FAKE_MID:?}" >"${FAKE_MID_DIR:?}/machine-id"
"""


class FirstbootCase(unittest.TestCase):
    """构造隔离根目录与假命令环境。"""

    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        base = Path(self.tmp.name)
        self.root = base / "root"
        self.bin = base / "bin"
        self.etc = self.root / "etc"
        self.state = self.root / "var" / "lib" / "airymaxos"
        self.probe = self.root / "proc" / "sys" / "agentrt" / "present"
        self.uuid = self.root / "proc" / "sys" / "kernel" / "random" / "uuid"
        self.log = base / "calls.log"
        self.etc.mkdir(parents=True)
        self.state.mkdir(parents=True)
        self.probe.parent.mkdir(parents=True)
        self.uuid.parent.mkdir(parents=True)
        self.bin.mkdir()
        self.fake("sysctl", SYSCTL)
        self.fake("modprobe", MODPROBE)
        self.fake("systemctl", SYSTEMCTL)
        self.fake("systemd-machine-id-setup", MIDSETUP)
        self.fake("airymaxos-config-check", CONFIGCHECK)
        self.mid(MID)
        self.ready()

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def fake(self, name: str, body: str) -> None:
        path = self.bin / name
        path.write_text(body, encoding="utf-8")
        path.chmod(0o755)

    def mid(self, value: str) -> Path:
        path = self.etc / "machine-id"
        path.write_text(value + "\n", encoding="utf-8")
        return path

    def ready(self) -> None:
        self.probe.write_text("1\n", encoding="utf-8")

    def payload(self) -> Path:
        """构造 agentrt 载荷同位判据文件（/usr/sbin/airyctl）。"""
        path = self.root / "usr" / "sbin" / "airyctl"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("#!/usr/bin/env bash\n", encoding="utf-8")
        path.chmod(0o755)
        return path

    def marker(self) -> Path:
        return self.state / ".firstboot-done"

    def run_fb(self, **env: str) -> subprocess.CompletedProcess[str]:
        extra = {
            "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}",
            "AIRY_FIRSTBOOT_ROOT": str(self.root),
            "AIRY_FIRSTBOOT_SYSCTL": "sysctl",
            "AIRY_FIRSTBOOT_MODPROBE": "modprobe",
            "AIRY_FIRSTBOOT_SYSTEMCTL": "systemctl",
            "AIRY_FIRSTBOOT_MIDSETUP": "systemd-machine-id-setup",
            "AIRY_FIRSTBOOT_CONFIGCHECK": "airymaxos-config-check",
            "AIRY_FIRSTBOOT_UUID": str(self.uuid),
            "FAKE_LOG": str(self.log),
            "FAKE_MID": MID,
            "FAKE_MID_DIR": str(self.etc),
        }
        extra.update(env)
        base = dict(os.environ)
        base.pop("JOURNAL_STREAM", None)
        base.update(extra)
        return subprocess.run(
            ["bash", str(SCRIPT)],
            env=base,
            capture_output=True,
            text=True,
            check=False,
        )

    def calls(self) -> str:
        if not self.log.exists():
            return ""
        return self.log.read_text(encoding="utf-8")


class ExitCase(FirstbootCase):
    """退出码与完成标记生命周期。"""

    def test_pass(self) -> None:
        self.payload()
        res = self.run_fb()
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(self.marker().exists())
        self.assertIn("sysctl --system --quiet", self.calls())
        self.assertIn(
            f"configcheck --all --root {self.root}", self.calls())
        self.assertIn("start --no-block agentrt.target", self.calls())
        self.assertRegex(
            res.stdout,
            r"^\[ 2/9 \] firstboot       \.\.\. +up=\d+s\n"
            r"\[ 2/9 \] firstboot       ok   "
            r"mid=present sysctl=ok cfg=ok lsm=present target=queued\n$",
        )

    def test_payload_absent(self) -> None:
        """缺载荷时不起整栈，照常落标记，不让它变成一屏 failed。"""
        res = self.run_fb()
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(self.marker().exists())
        self.assertNotIn("agentrt.target", self.calls())
        self.assertIn("target=absent", res.stdout)

    def test_idem(self) -> None:
        self.marker().write_text("done\n", encoding="utf-8")
        res = self.run_fb()
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(self.calls(), "")
        self.assertRegex(
            res.stdout,
            r"^\[ 2/9 \] firstboot       \.\.\. +up=\d+s\n"
            r"\[ 2/9 \] firstboot       note done=1\n$",
        )

    def test_ui_lib_missing(self) -> None:
        res = self.run_fb(AIRY_FIRSTBOOT_UI=str(self.bin / "no-ui.sh"))
        self.assertEqual(res.returncode, 6, res.stderr)
        self.assertIn("打印契约库缺失", res.stderr)
        self.assertFalse(self.marker().exists())

    def test_mid_setup(self) -> None:
        (self.etc / "machine-id").unlink()
        res = self.run_fb()
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(
            (self.etc / "machine-id").read_text(encoding="utf-8").strip(),
            MID,
        )
        self.assertIn("machine-id-setup", self.calls())
        self.assertIn("mid=setup", res.stdout)

    def test_mid_uuid(self) -> None:
        (self.etc / "machine-id").unlink()
        self.uuid.write_text(f"{MID[:8]}-{MID[8:12]}-{MID[12:16]}"
                             f"-{MID[16:20]}-{MID[20:]}\n", encoding="utf-8")
        res = self.run_fb(FAKE_MIDSETUP_RC="1")
        self.assertEqual(res.returncode, 0, res.stderr)
        path = self.etc / "machine-id"
        self.assertEqual(path.read_text(encoding="utf-8").strip(), MID)
        self.assertEqual(path.stat().st_mode & 0o777, 0o444)

    def test_mid_bad(self) -> None:
        (self.etc / "machine-id").unlink()
        self.uuid.write_text("not-a-uuid\n", encoding="utf-8")
        res = self.run_fb(FAKE_MIDSETUP_RC="1")
        self.assertEqual(res.returncode, 1, res.stderr)
        self.assertFalse(self.marker().exists())

    def test_sysctl_fail(self) -> None:
        res = self.run_fb(
            FAKE_SYSCTL_RC="1",
            FAKE_SYSCTL_ERR="sysctl: cannot stat /proc/sys/vm/airymax: No such file",
        )
        self.assertEqual(res.returncode, 2, res.stderr)
        self.assertFalse(self.marker().exists())
        self.assertIn("FAIL step=sysctl rc=2", res.stdout)
        self.assertIn("err=sysctl:_cannot_stat_/proc/sys/vm/airymax:_No_such_file", res.stdout)

    def test_config_warn(self) -> None:
        """配置校验告警（rc=1，本地漂移）不阻断启动。"""
        res = self.run_fb(FAKE_CONFIG_RC="1")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(self.marker().exists())
        self.assertIn("cfg=warn", res.stdout)

    def test_config_fail(self) -> None:
        """配置校验失败（rc=5）阻断启动并保留归因行。"""
        res = self.run_fb(
            FAKE_CONFIG_RC="5",
            FAKE_CONFIG_ERR="OS-OPS-131 violated: header_size=256",
        )
        self.assertEqual(res.returncode, 7, res.stderr)
        self.assertFalse(self.marker().exists())
        self.assertIn("FAIL step=config rc=7", res.stdout)
        self.assertIn("OS-OPS-131_violated:_header_size=256", res.stdout)
        self.assertNotIn("agentrt.target", self.calls())

    def test_config_fail_detail(self) -> None:
        """配置校验失败时逐条落明细，并把首条归因带进失败行。"""
        res = self.run_fb(
            FAKE_CONFIG_RC="5",
            FAKE_CONFIG_ERR=(
                "airymaxos-config-check: FAIL OS-OPS-107 charset.conf: "
                "charset.conf 权限为 0644 root:root\n"
                "AIRYMAX-CONFIG-CHECK fail mode=all entries=2 fail=2 warn=0"
            ),
        )
        self.assertEqual(res.returncode, 7, res.stderr)
        self.assertIn("OS-OPS-107", res.stdout)
        self.assertIn("[首启] 配置校验: airymaxos-config-check: FAIL", res.stderr)
        self.assertIn(
            "AIRYMAX-CONFIG-CHECK fail mode=all entries=2 fail=2 warn=0",
            res.stderr,
        )
        self.assertFalse(self.marker().exists())

    def test_lsm_absent(self) -> None:
        self.probe.unlink()
        res = self.run_fb()
        self.assertEqual(res.returncode, 3, res.stderr)
        self.assertIn("ENOTSUP", res.stderr)
        self.assertFalse(self.marker().exists())

    def test_lsm_module(self) -> None:
        self.probe.unlink()
        res = self.run_fb(FAKE_MODPROBE_PROBE=str(self.probe))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("modprobe airy_lsm", self.calls())

    def test_start_fail(self) -> None:
        self.payload()
        res = self.run_fb(FAKE_SYSTEMCTL_RC="1")
        self.assertEqual(res.returncode, 4, res.stderr)
        self.assertFalse(self.marker().exists())

    def test_mark_fail(self) -> None:
        self.state.rmdir()
        self.state.write_text("blocked\n", encoding="utf-8")
        res = self.run_fb()
        self.assertEqual(res.returncode, 5, res.stderr)
        self.assertFalse(self.marker().exists())


class LintCase(unittest.TestCase):
    """脚本静态契约校验器。"""

    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.path = Path(self.tmp.name) / SCRIPT.name
        shutil.copy2(SCRIPT, self.path)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def assert_bad(self, needle: str) -> None:
        errs = units_lint.check_script(self.path)
        self.assertTrue(
            any(needle in err for err in errs),
            f"missing {needle!r} in {errs}",
        )

    def test_lint_ok(self) -> None:
        self.assertEqual(units_lint.check_firstboot(self.path), [])

    def test_lint_mode(self) -> None:
        self.path.chmod(0o644)
        self.assert_bad("mode must be 0755")

    def test_shebang(self) -> None:
        text = self.path.read_text(encoding="utf-8")
        self.path.write_text(text.replace("bash", "sh", 1), encoding="utf-8")
        self.assert_bad("shebang")

    def test_set_e(self) -> None:
        text = self.path.read_text(encoding="utf-8")
        self.path.write_text(
            text.replace("set -euo pipefail", "# no flags"),
            encoding="utf-8",
        )
        self.assert_bad("set -euo pipefail")


if __name__ == "__main__":
    unittest.main()
