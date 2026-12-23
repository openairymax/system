# SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
# SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
#
# configcheck 校验与解析测试
#
# 在临时根目录构造 sysctl 三层、/etc/agentrt 六份契约配置、systemd
# drop-in 与用户覆盖，覆盖每条规则的正反路径与解析器边界，不依赖宿主
# 的真实权限与真实配置。

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "services"))

from configcheck import checks  # noqa: E402
from configcheck import parse  # noqa: E402
from configcheck.model import (  # noqa: E402
    CONFIG_FAIL,
    CONFIG_OK,
    CONFIG_WARN,
    LAYER_USER,
    Result,
)
from configcheck.schema import (  # noqa: E402
    check_conf,
    check_flat,
    check_one,
    Spec,
)

SYSCTL_00 = "# system defaults\n"
SYSCTL_50 = (
    "kernel.panic = 10\n"
    "kernel.sysrq = 1\n"
    "kernel.hardlockup_panic = 1\n"
    "kernel.softlockup_panic = 1\n"
    "kernel.nmi_watchdog = 1\n"
)
SYSCTL_99 = (
    "kernel.sched_rt_runtime_us = 950000\n"
    "vm.swappiness = 10\n"
    "vm.max_map_count = 262144\n"
    "vm.watermark_scale_factor = 150\n"
    "vm.overcommit_memory = 1\n"
    "kernel.msgmax = 8192\n"
    "kernel.msgmni = 32768\n"
    "kernel.shmmax = 68719476736\n"
    "net.core.somaxconn = 4096\n"
    "net.ipv4.tcp_max_syn_backlog = 8192\n"
    "fs.file-max = 1048576\n"
    "fs.inotify.max_user_watches = 524288\n"
)
AGENTRT_CONF = """\
[main]
version = 1
[log]
min_level = 1
ring_capacity = 4096
[ipc]
ring_size = 1024
fastpath_budget_ns = 10
[sched]
rt_runtime_us = 950000
deadline_period_us = 50000
[superv]
heartbeat_interval = 1
heartbeat_timeout = 30
[cap]
max_agents = 1024
epoch_bits = 16
randtag_bits = 32
forge_threshold = 100
"""
AIRY_IPC_CONF = """\
[protocol]
version = 1
header_size = 128
max_payload = 1048576
checksum = crc32c
[transport]
backend = io_uring
queue_depth = 1024
buffer_pool = 256
[security]
auth_required = true
token_file = /etc/agentrt/keys/airy_ipc.token
"""
LOGGER_CONF = """\
[logger]
device = /dev/airy_log
path = /var/log/agentrt/airy.log
level = info
flush_ms = 200
max_bytes = 100M
max_age_s = 86400
keep = 16
"""
SUPERV_CONF = """\
[superv]
device = /dev/airy_superv
[policy]
cap_forged = terminate
cap_leak = terminate
ring_corrupt = pause
timeout = degrade
abnormal_cap = warn
vm_fault = warn
"""
DEVSTATION_CONF = """\
devstation.refresh_interval_s = 2
devstation.color_scheme = dark
devstation.default_panel = monitor
devstation.web_enabled = false
devstation.web_port = 8610
devstation.permission_level = view
devstation.log_buffer_lines = 500
devstation.alert_buffer_size = 100
"""
CHARSET_CONF = """\
CHARSET_ENC=UTF-8
CHARSET_SOURCES=GB18030,GBK
CHARSET_BOM=reject
CHARSET_NONCHAR=reject
CHARSET_COUNT=codepoint
"""
AGENTRT_FILES = {
    "agentrt.conf": AGENTRT_CONF,
    "airy_ipc.conf": AIRY_IPC_CONF,
    "logger.conf": LOGGER_CONF,
    "macro-superv.conf": SUPERV_CONF,
    "devstation.conf": DEVSTATION_CONF,
    "charset.conf": CHARSET_CONF,
}


class Base(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.orig_perm = checks.file_perm
        self.addCleanup(setattr, checks, "file_perm", self.orig_perm)
        checks.file_perm = lambda p: (0o640, "root", "airy")

    def write(self, rel: str, text: str) -> Path:
        path = self.root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
        return path

    def sysctl_ok(self) -> None:
        self.write("etc/sysctl.d/00-system-default.conf", SYSCTL_00)
        self.write("etc/sysctl.d/50-kernel-tuning.conf", SYSCTL_50)
        self.write("etc/sysctl.d/99-airymaxos-microcorert.conf", SYSCTL_99)

    def agentrt_ok(self) -> None:
        for name, text in AGENTRT_FILES.items():
            self.write(f"etc/agentrt/{name}", text)

    def rules(self, res: Result) -> set[str]:
        return {item.rule_id for item in res.entries}

    def keys(self, res: Result) -> set[str]:
        return {item.config_key for item in res.entries}

    def find(self, res: Result, key: str):
        return next(item for item in res.entries if item.config_key == key)


class ParseTest(unittest.TestCase):
    def test_strip_note(self) -> None:
        self.assertEqual(parse.strip_note("# hi"), "")
        self.assertEqual(parse.strip_note("a=1 # tail"), "a=1 ")
        self.assertEqual(parse.strip_note("a=1;tail"), "a=1;tail")

    def test_ini_errors(self) -> None:
        data, bad = parse.parse_ini(
            "orphan = 1\n[main]\nnoeq\nbad key = 1\nx = 1\nx = 2\n"
            "[main]\n")
        self.assertIn("main", data)
        self.assertEqual(len(bad), 5)
        self.assertTrue(any("缺少分组" in item for item in bad))
        self.assertTrue(any("缺少等号" in item for item in bad))
        self.assertTrue(any("键名非法" in item for item in bad))
        self.assertTrue(any("重复键" in item for item in bad))
        self.assertTrue(any("重复分组" in item for item in bad))

    def test_kv_and_sysctl(self) -> None:
        rows, bad = parse.parse_kv(
            'A="quoted"\nB=1\nnoeq\n=bad\nB=2\n\n')
        self.assertEqual(rows, [("A", "quoted"), ("B", "1")])
        self.assertEqual(len(bad), 3)
        rows, bad = parse.parse_sysctl("vm.swappiness = 10\nvm.empty =\n")
        self.assertEqual(rows, [("vm.swappiness", "10")])
        self.assertTrue(any("值为空" in item for item in bad))

    def test_unit_allows_override(self) -> None:
        data, bad = parse.parse_unit(
            "[Service]\nMemoryMax=1G\nMemoryMax=2G\nnoeq\nbad key=1\n"
            "orphan=1\n")
        self.assertEqual(data["Service"]["MemoryMax"], "2G")
        self.assertEqual(len(bad), 2)

    def test_bool_and_size(self) -> None:
        self.assertTrue(parse.parse_bool(" YES "))
        self.assertFalse(parse.parse_bool("off"))
        self.assertIsNone(parse.parse_bool("maybe"))
        self.assertEqual(parse.parse_size("inf"), ("inf", 0))
        self.assertEqual(parse.parse_size("50%"), ("pct", 50))
        self.assertEqual(parse.parse_size("2G"), ("bytes", 2 << 30))
        self.assertIsNone(parse.parse_size("abc"))
        self.assertIsNone(parse.parse_size("%"))

    def test_secret(self) -> None:
        self.assertTrue(parse.is_secret("db.password"))
        self.assertFalse(parse.is_secret("token_file"))
        self.assertFalse(parse.is_secret("api_key_path"))
        self.assertFalse(parse.is_secret("main.version"))


class SysctlTest(Base):
    def test_ok(self) -> None:
        self.sysctl_ok()
        res = checks.check_sysctl(self.root)
        self.assertEqual(res.overall, CONFIG_OK)
        self.assertEqual(res.entries, [])

    def test_missing_dir(self) -> None:
        res = checks.check_sysctl(self.root)
        self.assertEqual(res.overall, CONFIG_FAIL)
        self.assertIn("OS-OPS-105", self.rules(res))

    def test_bad_name_and_parse(self) -> None:
        self.sysctl_ok()
        self.write("etc/sysctl.d/badname.conf", "vm.swappiness=10\n")
        self.write("etc/sysctl.d/60-broken.conf", "noeq\n")
        res = checks.check_sysctl(self.root)
        rules = self.rules(res)
        self.assertIn("OS-OPS-124", rules)

    def test_duplicate_and_dead(self) -> None:
        self.sysctl_ok()
        self.write("etc/sysctl.d/60-local.conf",
                   "vm.swappiness = 20\nkernel.sched_latency_ns = 1\n")
        res = checks.check_sysctl(self.root)
        self.assertIn("OS-OPS-125", self.rules(res))
        self.assertIn("OS-OPS-138", self.rules(res))
        self.assertEqual(res.overall, CONFIG_FAIL)

    def test_limits(self) -> None:
        self.write("etc/sysctl.d/00-system-default.conf", SYSCTL_00)
        self.write("etc/sysctl.d/50-kernel-tuning.conf", SYSCTL_50)
        bad = SYSCTL_99.replace("vm.max_map_count = 262144",
                                "vm.max_map_count = 100")
        bad = bad.replace("kernel.msgmni = 32768", "kernel.msgmni = x")
        self.write("etc/sysctl.d/99-airymaxos-microcorert.conf", bad)
        res = checks.check_sysctl(self.root)
        self.assertEqual(self.find(res, "vm.max_map_count").status,
                         CONFIG_FAIL)
        self.assertEqual(self.find(res, "kernel.msgmni").diagnostic,
                         "OS-OPS-104 violated: kernel.msgmni=x")

    def test_missing_files_and_keys(self) -> None:
        self.write("etc/sysctl.d/99-airymaxos-microcorert.conf",
                   "vm.swappiness = 10\n")
        res = checks.check_sysctl(self.root)
        rules = self.rules(res)
        self.assertIn("OS-OPS-105", rules)
        self.assertIn("OS-OPS-138", rules)

    def test_drift_warns(self) -> None:
        self.write("etc/sysctl.d/00-system-default.conf", SYSCTL_00)
        self.write("etc/sysctl.d/50-kernel-tuning.conf", SYSCTL_50)
        self.write("etc/sysctl.d/99-airymaxos-microcorert.conf",
                   SYSCTL_99.replace("vm.swappiness = 10",
                                     "vm.swappiness = 60"))
        res = checks.check_sysctl(self.root)
        self.assertEqual(res.overall, CONFIG_WARN)
        item = self.find(res, "vm.swappiness")
        self.assertEqual(item.status, CONFIG_WARN)
        self.assertIn("偏离包默认值", item.diagnostic)


class AgentrtTest(Base):
    def test_ok(self) -> None:
        self.agentrt_ok()
        res = checks.check_agentrt(self.root)
        self.assertEqual(res.overall, CONFIG_OK, res.to_dict())

    def test_missing_dir(self) -> None:
        res = checks.check_agentrt(self.root)
        self.assertEqual(res.overall, CONFIG_FAIL)
        self.assertIn("OS-OPS-114", self.rules(res))

    def test_missing_file(self) -> None:
        self.agentrt_ok()
        (self.root / "etc/agentrt/airy_ipc.conf").unlink()
        res = checks.check_agentrt(self.root)
        self.assertIn("airy_ipc.conf", self.keys(res))

    def test_perm_bad(self) -> None:
        self.agentrt_ok()
        checks.file_perm = lambda p: (0o644, "root", "root")
        res = checks.check_agentrt(self.root)
        self.assertIn("OS-OPS-107", self.rules(res))

    def test_perm_oserror(self) -> None:
        self.agentrt_ok()

        def boom(path: Path):
            raise OSError("denied")

        checks.file_perm = boom
        res = checks.check_agentrt(self.root)
        self.assertIn("OS-OPS-107", self.rules(res))

    def test_header_size(self) -> None:
        self.agentrt_ok()
        self.write("etc/agentrt/airy_ipc.conf",
                   AIRY_IPC_CONF.replace("header_size = 128",
                                         "header_size = 256"))
        res = checks.check_agentrt(self.root)
        item = self.find(res, "airy_ipc.header_size")
        self.assertEqual(item.diagnostic,
                         "OS-OPS-131 violated: header_size=256")
        self.assertEqual(res.alert_code, 307)

    def test_unknown_and_deprecated(self) -> None:
        self.agentrt_ok()
        self.write("etc/agentrt/agentrt.conf",
                   AGENTRT_CONF.replace("min_level = 1",
                                        "min_level = 1\nlatency_ns = 5"))
        res = checks.check_agentrt(self.root)
        rules = self.rules(res)
        self.assertIn("OS-OPS-110", rules)

    def test_range_and_type(self) -> None:
        self.agentrt_ok()
        text = AGENTRT_CONF.replace("min_level = 1", "min_level = 99")
        text = text.replace("ring_capacity = 4096", "ring_capacity = abc")
        text = text.replace("epoch_bits = 16", "epoch_bits = 8")
        self.write("etc/agentrt/agentrt.conf", text)
        res = checks.check_agentrt(self.root)
        self.assertEqual(self.find(res, "log.min_level").status, CONFIG_FAIL)
        self.assertIn("log.ring_capacity", self.keys(res))
        self.assertNotIn("cap.epoch_bits", self.keys(res))

    def test_empty_and_path(self) -> None:
        self.agentrt_ok()
        text = LOGGER_CONF.replace("path = /var/log/agentrt/airy.log",
                                   "path = relative.log")
        text = text.replace("level = info", "level = ")
        self.write("etc/agentrt/logger.conf", text)
        res = checks.check_agentrt(self.root)
        keys = self.keys(res)
        self.assertIn("logger.path", keys)
        self.assertIn("logger.level", keys)

    def test_bool_and_size_bad(self) -> None:
        self.agentrt_ok()
        text = AIRY_IPC_CONF.replace("auth_required = true",
                                     "auth_required = maybe")
        self.write("etc/agentrt/airy_ipc.conf", text)
        text = LOGGER_CONF.replace("max_bytes = 100M", "max_bytes = nope")
        self.write("etc/agentrt/logger.conf", text)
        res = checks.check_agentrt(self.root)
        self.assertIn("OS-OPS-131", self.rules(res))

    def test_secret_plaintext(self) -> None:
        self.agentrt_ok()
        self.write("etc/agentrt/logger.conf",
                   LOGGER_CONF + "api_token = plain\n")
        res = checks.check_agentrt(self.root)
        self.assertIn("OS-OPS-122", self.rules(res))

    def test_parse_error(self) -> None:
        self.agentrt_ok()
        self.write("etc/agentrt/logger.conf", "[logger]\nnoeq\n")
        res = checks.check_agentrt(self.root)
        self.assertIn("OS-OPS-114", self.rules(res))

    def test_dropin_ok_and_bad(self) -> None:
        self.agentrt_ok()
        self.write("etc/agentrt/conf.d/10-tune.conf",
                   "[log]\nmin_level = 3\n")
        res = checks.check_agentrt(self.root)
        self.assertEqual(res.overall, CONFIG_OK, res.to_dict())
        self.write("etc/agentrt/conf.d/bad.conf", "[log]\nmin_level = 3\n")
        (self.root / "etc/agentrt/conf.d/sub").mkdir()
        self.write("etc/agentrt/conf.d/20-broken.conf", "noeq\n")
        res = checks.check_agentrt(self.root)
        rules = self.rules(res)
        self.assertIn("OS-OPS-128", rules)
        self.assertIn("OS-OPS-114", rules)

    def test_charset_rules(self) -> None:
        self.agentrt_ok()
        self.write("etc/agentrt/charset.conf", """\
CHARSET_ENC=utf-8
CHARSET_SOURCES=GBK,GBK,BOGUS,GB18030,A,B,C,D,E,F,G,H,I,J,K,L,M,N
CHARSET_BOM=reject
CHARSET_NONCHAR=reject
CHARSET_COUNT=codepoint
""")
        res = checks.check_agentrt(self.root)
        diags = [item.diagnostic for item in res.entries]
        self.assertTrue(any("超过" in d for d in diags), diags)
        self.assertTrue(any("重复编码" in d for d in diags), diags)
        self.assertTrue(any("未知编码" in d for d in diags), diags)
        self.write("etc/agentrt/charset.conf", """\
CHARSET_ENC=UTF-8
CHARSET_SOURCES=[]
CHARSET_BOM=reject
CHARSET_NONCHAR=reject
CHARSET_COUNT=codepoint
""")
        res = checks.check_agentrt(self.root)
        self.assertIn("CHARSET_SOURCES", self.keys(res))
        self.assertTrue(
            any("GB18030" in item.diagnostic for item in res.entries))


class UnitsTest(Base):
    def test_no_dir(self) -> None:
        res = checks.check_units(self.root)
        self.assertEqual(res.overall, CONFIG_OK)

    def test_dropin_limit(self) -> None:
        self.write("usr/lib/systemd/system/agentrt.service",
                   "[Service]\nMemoryMax=2G\nTasksMax=4096\n")
        self.write("etc/systemd/system/agentrt.service.d/10-low.conf",
                   "[Service]\nMemoryMax=1G\nTasksMax=1024\n")
        res = checks.check_units(self.root)
        self.assertEqual(res.overall, CONFIG_FAIL)
        self.assertEqual(self.rules(res), {"OS-OPS-109"})
        self.assertEqual(res.alert_code, 309)
        self.assertEqual(res.fail_count, 2)

    def test_dropin_high_and_unparsed(self) -> None:
        self.write("usr/lib/systemd/system/agentrt.service",
                   "[Service]\nMemoryMax=2G\nTasksMax=infinity\n")
        self.write("etc/systemd/system/agentrt.service.d/10-ok.conf",
                   "[Service]\nMemoryMax=4G\nTasksMax=infinity\n")
        res = checks.check_units(self.root)
        self.assertEqual(res.overall, CONFIG_OK, res.to_dict())
        self.write("etc/systemd/system/agentrt.service.d/20-bad.conf",
                   "[Service]\nMemoryMax=weird\n")
        res = checks.check_units(self.root)
        self.assertIn("OS-OPS-109", self.rules(res))

    def test_dropin_parse_and_default_missing(self) -> None:
        self.write("etc/systemd/system/ghost.service.d/10-a.conf",
                   "noeq\n")
        res = checks.check_units(self.root)
        self.assertIn("OS-OPS-109", self.rules(res))
        self.write("etc/systemd/system/agentrt.service.d/10-b.conf",
                   "[Service]\nMemoryMax=1G\n")
        self.write("usr/lib/systemd/system/agentrt.service", "noeq\n")
        (self.root / "etc/systemd/system/ghost.service.d/10-a.conf").unlink()
        res = checks.check_units(self.root)
        self.assertEqual(res.entries, [])

    def test_default_read_error(self) -> None:
        self.write("etc/systemd/system/agentrt.service.d/10-a.conf",
                   "[Service]\nMemoryMax=1G\n")
        path = self.write("usr/lib/systemd/system/agentrt.service",
                          "[Service]\nMemoryMax=2G\n")
        path.chmod(0o000)
        try:
            res = checks.check_units(self.root)
        finally:
            path.chmod(0o644)
        self.assertEqual(res.entries, [])


class UserTest(Base):
    def test_absent(self) -> None:
        res = checks.check_user(self.root / "none")
        self.assertEqual(res.overall, CONFIG_OK)
        self.assertEqual(res.checked_layer, LAYER_USER)

    def test_forced_override(self) -> None:
        user = self.root / "user"
        self.write("user/sub/a.conf",
                   "[protocol]\nheader_size = 256\n[selinux]\nselinux = permissive\n"
                   "[vm]\nmax_map_count = 1\n[gpg]\ngpgcheck = 0\n"
                   "[microcorert]\nprobe = off\n")
        res = checks.check_user(user)
        self.assertEqual(res.overall, CONFIG_WARN)
        self.assertTrue(res.forced_override_attempted)
        self.assertEqual(res.forced_override_key, "airy_ipc.header_size")
        self.assertEqual(res.warn_count, 5)
        self.assertEqual(res.alert_code, 305)

    def test_parse_secret_and_read(self) -> None:
        user = self.root / "user"
        self.write("user/a.conf",
                   "[main]\nnoeq\napi_key = plain\n")
        res = checks.check_user(user)
        self.assertIn("OS-OPS-137", self.rules(res))
        self.assertIn("OS-OPS-122", self.rules(res))
        bad = self.write("user/b.conf", "[main]\nversion = 1\n")
        bad.chmod(0o000)
        res = checks.check_user(user)
        self.assertIn("OS-OPS-137", self.rules(res))


class SchemaTest(unittest.TestCase):
    def test_conf_missing_section(self) -> None:
        res = Result()
        check_conf(res, "", {}, {"s": {"k": Spec("int", "OS-OPS-110")}})
        self.assertEqual(res.fail_count, 1)

    def test_check_one_bool_and_empty(self) -> None:
        res = Result()
        check_one(res, "k", "k", "maybe", Spec("bool", "OS-OPS-114"))
        check_one(res, "s", "s", "", Spec("str", "OS-OPS-114"))
        self.assertEqual(res.fail_count, 2)

    def test_default_note(self) -> None:
        res = Result()
        res.fail("R", "k", 1, "v")
        res.fail("R2", "k2", 2, "v2")
        res.warn("W", "k", "v")
        self.assertEqual(res.entries[0].diagnostic, "R violated: k=v")
        self.assertEqual(res.alert_code, 1)

    def test_unknown_section_and_flat(self) -> None:
        res = Result()
        check_conf(res, "", {"bad": {"k": "1"}},
                   {"s": {"k": Spec("int", "OS-OPS-110")}})
        self.assertTrue(any("未知分组 [bad]" in d for d in self.diag(res)))
        res = Result()
        check_flat(res, "", [("x", "1")],
                   {"k": Spec("str", "OS-OPS-114")})
        self.assertEqual(res.fail_count, 2)
        self.assertTrue(any("未知配置键" in d for d in self.diag(res)))
        self.assertTrue(any("缺少必填键" in d for d in self.diag(res)))

    def test_size_int_and_str_ranges(self) -> None:
        res = Result()
        check_one(res, "s", "s", "1K",
                  Spec("size", "OS-OPS-114", low=4096))
        check_one(res, "e", "e", "7",
                  Spec("int", "OS-OPS-110", enum=("8", "16")))
        check_one(res, "n", "n", "0",
                  Spec("int", "OS-OPS-110", low=1, high=10))
        check_one(res, "x", "x", "other",
                  Spec("str", "OS-OPS-114", exact="exact"))
        check_one(res, "m", "m", "other",
                  Spec("str", "OS-OPS-114", enum=("a", "b")))
        self.assertEqual(res.fail_count, 5)

    def diag(self, res: Result) -> list[str]:
        return [item.diagnostic for item in res.entries]


if __name__ == "__main__":
    unittest.main()
