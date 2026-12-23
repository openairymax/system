# SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
# SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
#
# 配置校验的错误码、层级与结果结构
#
# 取值与 docs-linux/100-operations/02-configuration.md 附录 A 一一对应：
# 错误码 A.3.1、结果结构 A.1.5、层级枚举 A.3.2。调用方据这里的结果决定
# 退出码与告警，不再自行拼装字段。

"""Error codes, layers and validation result model."""

from __future__ import annotations

from dataclasses import dataclass, field

CONFIG_OK = 0
CONFIG_WARN = 1
CONFIG_FAIL = -1

CONFIG_E_SCHEMA = -301
CONFIG_E_TYPE = -302
CONFIG_E_RANGE = -303
CONFIG_E_DEPRECATED = -304
CONFIG_E_FORCED_OVERRIDE = -305
CONFIG_E_DUPLICATE = -306
CONFIG_E_HEADER_SIZE = -307
CONFIG_E_FILE_PERM = -308
CONFIG_E_DROPIN_DIFF = -309
CONFIG_E_PARSE = -310

LAYER_AGENT = 1
LAYER_USER = 2
LAYER_SYSTEM = 3

HEADER_SIZE = 128
MAX_MAP_MIN = 262144
MSGMNI_MIN = 32768
RING_MIN = 256
RING_MAX = 32768
CAP_MAX_AGENTS = 1024

# OS-OPS-119/136：系统级强制参数，用户级与 Agent 级不得覆盖。
FORCED = {
    "airy_ipc.header_size": "128",
    "microcorert.probe": "on",
    "selinux": "enforcing",
    "gpgcheck": "1",
    "vm.max_map_count": "262144",
}


@dataclass
class Entry:
    """一条校验结论；字段与附录 A.1.5 的 entries 元素一致。"""

    rule_id: str
    config_key: str
    status: int
    actual_value: str = ""
    expected_value: str = ""
    diagnostic: str = ""

    def to_dict(self) -> dict[str, object]:
        return {
            "rule_id": self.rule_id,
            "config_key": self.config_key,
            "status": self.status,
            "actual_value": self.actual_value,
            "expected_value": self.expected_value,
            "diagnostic": self.diagnostic,
        }


@dataclass
class Result:
    """一次校验的完整结果；overall_status 由条目状态归并得出。"""

    entries: list[Entry] = field(default_factory=list)
    checked_path: str = ""
    checked_layer: int = LAYER_SYSTEM
    forced_override_attempted: bool = False
    forced_override_key: str = ""
    alert_code: int = 0
    alert_rule: str = ""
    has_fail: bool = False

    def fail(self, rule: str, key: str, code: int,
             actual: object = "", expected: object = "",
             note: str = "") -> None:
        text = note or f"{key}={actual}"
        diag = f"{rule} violated: {text}"
        self.entries.append(Entry(rule, key, CONFIG_FAIL, str(actual),
                                  str(expected), diag))
        if not self.has_fail:
            self.has_fail = True
            self.alert_code = abs(code)
            self.alert_rule = rule

    def warn(self, rule: str, key: str, actual: object = "",
             expected: object = "", note: str = "", code: int = 0) -> None:
        text = note or f"{key}={actual}"
        diag = f"{rule} warning: {text}"
        self.entries.append(Entry(rule, key, CONFIG_WARN, str(actual),
                                  str(expected), diag))
        if code and not self.alert_code and not self.has_fail:
            self.alert_code = abs(code)
            self.alert_rule = rule
        if not self.alert_rule:
            self.alert_rule = rule

    def count(self, status: int) -> int:
        return sum(1 for item in self.entries if item.status == status)

    @property
    def fail_count(self) -> int:
        return self.count(CONFIG_FAIL)

    @property
    def warn_count(self) -> int:
        return self.count(CONFIG_WARN)

    @property
    def overall(self) -> int:
        if self.fail_count:
            return CONFIG_FAIL
        if self.warn_count:
            return CONFIG_WARN
        return CONFIG_OK

    def to_dict(self) -> dict[str, object]:
        return {
            "overall_status": self.overall,
            "checked_path": self.checked_path,
            "checked_layer": self.checked_layer,
            "entries": [item.to_dict() for item in self.entries],
            "entry_count": len(self.entries),
            "fail_count": self.fail_count,
            "warn_count": self.warn_count,
            "forced_override_attempted": self.forced_override_attempted,
            "forced_override_key": self.forced_override_key,
        }
