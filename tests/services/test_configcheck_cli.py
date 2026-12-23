# SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
# SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
#
# airymaxos-config-check 命令行与告警测试
#
# 覆盖四模式选择、合并层级、JSON 与文本输出、0/1/5 退出码、--dry-run
# 静默以及 airy-alert 参数（source=audit_d、规则编号、告警级别）；告警
# 发送失败不改变判定结果。

from __future__ import annotations

import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "services"))

from airylib.err import EXIT_OK, EXIT_POLICY  # noqa: E402
from configcheck import alert, checks, cli  # noqa: E402
from configcheck.model import (  # noqa: E402
    CONFIG_FAIL,
    CONFIG_OK,
    CONFIG_WARN,
    LAYER_SYSTEM,
    LAYER_USER,
    Result,
)


def run(*argv: str) -> tuple[int, str, str]:
    out, err = io.StringIO(), io.StringIO()
    with redirect_stdout(out), redirect_stderr(err):
        code = cli.main(list(argv))
    return code, out.getvalue(), err.getvalue()


def fail_res(rule: str = "OS-OPS-131",
             key: str = "airy_ipc.header_size",
             note: str = "airy_ipc.header_size=256",
             code: int = 307) -> Result:
    res = Result(checked_path="/checked")
    res.fail(rule, key, code, "256", "128", note)
    return res


def warn_res(rule: str = "OS-OPS-119", key: str = "protocol.header_size",
             note: str = "用户层不得覆盖系统强制参数",
             code: int = 305) -> Result:
    res = Result(checked_path="/user", checked_layer=LAYER_USER,
                 forced_override_attempted=True,
                 forced_override_key="airy_ipc.header_size")
    res.warn(rule, key, "256", "128", note, code=code)
    return res


class ModesTest(unittest.TestCase):
    def modes(self, *argv: str) -> list[str]:
        return cli._modes(cli.build(list(argv)))

    def test_default_all(self) -> None:
        self.assertEqual(self.modes(), ["sysctl", "agentrt", "units"])
        self.assertEqual(self.modes("--all"), ["sysctl", "agentrt", "units"])

    def test_single_and_user(self) -> None:
        self.assertEqual(self.modes("--units"), ["units"])
        self.assertEqual(self.modes("--user"), ["user"])
        self.assertEqual(self.modes("--user", "--agentrt"),
                         ["agentrt", "user"])
        self.assertEqual(self.modes("--all", "--user"),
                         ["sysctl", "agentrt", "units", "user"])


class MergeTest(unittest.TestCase):
    def test_single_keeps_path_and_layer(self) -> None:
        one = fail_res()
        merged = cli._merge([one], Path("/root"), ["sysctl"])
        self.assertEqual(merged.checked_path, "/checked")
        self.assertEqual(merged.checked_layer, LAYER_SYSTEM)
        self.assertTrue(merged.has_fail)
        self.assertEqual(merged.alert_code, 307)
        self.assertEqual(merged.alert_rule, "OS-OPS-131")

    def test_user_only_layer(self) -> None:
        merged = cli._merge([warn_res()], Path("/root"), ["user"])
        self.assertEqual(merged.checked_layer, LAYER_USER)
        self.assertEqual(merged.checked_path, "/user")
        self.assertEqual(merged.alert_code, 305)
        self.assertTrue(merged.forced_override_attempted)
        self.assertEqual(merged.forced_override_key,
                         "airy_ipc.header_size")

    def test_multi_path_and_forced(self) -> None:
        first = Result(checked_path="/a", forced_override_key="k1")
        second = warn_res()
        merged = cli._merge([first, second], Path("/root"),
                            ["sysctl", "user"])
        self.assertEqual(merged.checked_path, "/root")
        self.assertTrue(merged.forced_override_attempted)
        self.assertEqual(merged.forced_override_key, "k1")
        self.assertEqual(merged.alert_code, 305)
        self.assertEqual(merged.alert_rule, "OS-OPS-119")

    def test_fail_beats_warn_rule_only(self) -> None:
        low = warn_res()
        high = fail_res()
        merged = cli._merge([low, high], Path("/root"),
                            ["sysctl", "units"])
        self.assertTrue(merged.has_fail)
        self.assertEqual(merged.alert_code, 307)
        self.assertEqual(merged.alert_rule, "OS-OPS-131")

    def test_rule_only(self) -> None:
        plain = Result(checked_path="/a")
        res = Result(checked_path="/b")
        res.warn("OS-OPS-105", "vm.x", "1", "2", "drift")
        merged = cli._merge([plain, res], Path("/root"),
                            ["sysctl", "units"])
        self.assertEqual(merged.alert_code, 0)
        self.assertEqual(merged.alert_rule, "OS-OPS-105")


class AlertTest(unittest.TestCase):
    def test_send_params(self) -> None:
        calls: list[list[str]] = []

        class Proc:
            returncode = 0

        def fake(argv, **kwargs):
            calls.append(list(argv))
            self.assertEqual(kwargs["timeout"], 10)
            self.assertTrue(kwargs["capture_output"])
            return Proc()

        long_msg = "x" * 300
        ok = alert.send(long_msg, "CRITICAL", 307, "OS-OPS-131",
                        "sysctl", cmd="/usr/bin/airy-alert", run=fake)
        self.assertTrue(ok)
        argv = calls[0]
        self.assertEqual(argv[:4], ["/usr/bin/airy-alert", "send",
                                    "--severity", "CRITICAL"])
        self.assertIn("audit_d", argv)
        self.assertIn("307", argv)
        self.assertIn("rule=OS-OPS-131", argv)
        self.assertIn("mode=sysctl", argv)
        msg = argv[argv.index("--message") + 1]
        self.assertEqual(len(msg), 256)

    def test_send_failures(self) -> None:
        def boom(argv, **kwargs):
            raise OSError("missing")

        self.assertFalse(alert.send("m", "WARNING", 1, "R", "all",
                                    run=boom))

        def bad_rc(argv, **kwargs):
            raise ValueError("bad")

        with self.assertRaises(ValueError):
            alert.send("m", "WARNING", 1, "R", "all", run=bad_rc)

        class Proc:
            returncode = 3

        self.assertFalse(alert.send("m", "WARNING", 1, "R", "all",
                                    run=lambda a, **k: Proc()))


class NotifyTest(unittest.TestCase):
    def test_critical_and_fallback(self) -> None:
        with mock.patch.object(alert, "send", return_value=True) as send:
            cli._notify(fail_res(), "sysctl", None)
        args = send.call_args[0]
        self.assertEqual(args[1], "CRITICAL")
        self.assertEqual(args[2], 307)
        self.assertIn("OS-OPS-131 violated", args[0])
        with mock.patch.object(alert, "send", return_value=True) as send:
            cli._notify(Result(), "all", "/bin/a")
        args = send.call_args[0]
        self.assertEqual(args[1], "WARNING")
        self.assertEqual(args[0], "config check failed")
        self.assertEqual(args[3], "CONFIG")
        self.assertEqual(args[5], "/bin/a")

    def test_send_failure_prints(self) -> None:
        err = io.StringIO()
        with mock.patch.object(alert, "send", return_value=False), \
                redirect_stderr(err):
            cli._notify(warn_res(), "user", None)
        self.assertIn("告警发送失败", err.getvalue())


class RunTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.user = self.root / "user"
        self.user.mkdir()
        (self.user / "a.conf").write_text(
            "[protocol]\nheader_size = 256\n", encoding="utf-8")

    def test_ok_all(self) -> None:
        with mock.patch.object(checks, "check_sysctl",
                               return_value=Result()), \
                mock.patch.object(checks, "check_agentrt",
                                  return_value=Result()), \
                mock.patch.object(checks, "check_units",
                                  return_value=Result()):
            code, out, err = run("--all", "--dry-run",
                                 "--root", str(self.root))
        self.assertEqual(code, EXIT_OK)
        self.assertIn("AIRYMAX-CONFIG-CHECK ok mode=all", out)
        self.assertEqual(err, "")

    def test_fail_dry_run_no_alert(self) -> None:
        with mock.patch.object(checks, "check_sysctl",
                               return_value=fail_res()), \
                mock.patch.object(alert, "send") as send:
            code, out, err = run("--sysctl", "--dry-run",
                                 "--root", str(self.root))
        self.assertEqual(code, EXIT_POLICY)
        send.assert_not_called()
        self.assertIn("FAIL OS-OPS-131", err)
        self.assertIn("fail mode=sysctl entries=1 fail=1 warn=0", out)

    def test_fail_alerts(self) -> None:
        with mock.patch.object(checks, "check_sysctl",
                               return_value=fail_res()), \
                mock.patch.object(alert, "send",
                                  return_value=True) as send:
            code, out, err = run("--sysctl", "--root", str(self.root))
        self.assertEqual(code, EXIT_POLICY)
        self.assertNotIn("告警发送失败", err)
        args = send.call_args[0]
        self.assertEqual(args[1], "CRITICAL")
        self.assertEqual(args[2], 307)
        self.assertEqual(args[3], "OS-OPS-131")
        self.assertEqual(args[4], "sysctl")
        self.assertIn("header_size=256", args[0])

    def test_alert_failure_stderr(self) -> None:
        with mock.patch.object(checks, "check_units",
                               return_value=fail_res()), \
                mock.patch.object(alert, "send", return_value=False):
            code, out, err = run("--units", "--root", str(self.root))
        self.assertEqual(code, EXIT_POLICY)
        self.assertIn("告警发送失败", err)

    def test_user_and_json(self) -> None:
        with mock.patch.object(alert, "send", return_value=True) as send:
            code, out, err = run("--user", "--json", "--dry-run",
                                 "--root", str(self.root),
                                 "--user-dir", str(self.user))
        self.assertEqual(code, CONFIG_WARN)
        send.assert_not_called()
        self.assertEqual(err, "")
        body = json.loads(out)
        self.assertEqual(body["overall_status"], CONFIG_WARN)
        self.assertEqual(body["checked_layer"], LAYER_USER)
        self.assertEqual(body["warn_count"], 1)
        self.assertTrue(body["forced_override_attempted"])
        self.assertEqual(body["forced_override_key"],
                         "airy_ipc.header_size")
        self.assertIn("entries", body)
        self.assertEqual(set(body), {
            "overall_status", "checked_path", "checked_layer", "entries",
            "entry_count", "fail_count", "warn_count",
            "forced_override_attempted", "forced_override_key"})

    def test_multi_merge_label(self) -> None:
        with mock.patch.object(checks, "check_sysctl",
                               return_value=fail_res()), \
                mock.patch.object(checks, "check_agentrt",
                                  return_value=Result()), \
                mock.patch.object(checks, "check_units",
                                  return_value=Result()), \
                mock.patch.object(alert, "send",
                                  return_value=True) as send:
            code, out, _ = run("--root", str(self.root))
        self.assertEqual(code, EXIT_POLICY)
        self.assertIn("AIRYMAX-CONFIG-CHECK fail mode=all", out)
        self.assertEqual(send.call_args[0][4], "all")

    def test_all_json_fail(self) -> None:
        with mock.patch.object(checks, "check_sysctl",
                               return_value=fail_res()), \
                mock.patch.object(checks, "check_agentrt",
                                  return_value=Result()), \
                mock.patch.object(checks, "check_units",
                                  return_value=Result()), \
                mock.patch.object(alert, "send", return_value=True):
            code, out, _ = run("--all", "--json", "--dry-run",
                               "--root", str(self.root))
        self.assertEqual(code, EXIT_POLICY)
        body = json.loads(out)
        self.assertEqual(body["overall_status"], CONFIG_FAIL)
        self.assertEqual(body["checked_path"], str(self.root))
        self.assertEqual(body["checked_layer"], LAYER_SYSTEM)

    def test_dispatch_modes(self) -> None:
        with mock.patch.object(checks, "check_sysctl",
                               return_value=Result()) as a, \
                mock.patch.object(checks, "check_agentrt",
                                  return_value=Result()) as b, \
                mock.patch.object(checks, "check_units",
                                  return_value=Result()) as c, \
                mock.patch.object(checks, "check_user",
                                  return_value=Result()) as d:
            code, _, _ = run("--all", "--user", "--dry-run",
                             "--root", str(self.root),
                             "--user-dir", str(self.user))
        self.assertEqual(code, EXIT_OK)
        for item in (a, b, c, d):
            item.assert_called_once()

    def test_exit_code_table(self) -> None:
        self.assertEqual(cli._exit_code(CONFIG_OK), EXIT_OK)
        self.assertEqual(cli._exit_code(CONFIG_WARN), CONFIG_WARN)
        self.assertEqual(cli._exit_code(CONFIG_FAIL), EXIT_POLICY)


if __name__ == "__main__":
    unittest.main()
