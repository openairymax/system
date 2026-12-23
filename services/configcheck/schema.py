# SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
# SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
#
# 配置项 schema
#
# 键名与取值范围取自 config_d 的 cfg_core.c、logger_d、macro_d 与
# devstation/config.py；未知键按 OS-OPS-110 快速失败，不静默回退默认值。
# 废弃键单独归入 CONFIG_E_DEPRECATED，便于日志与 --json 区分「拼错」与
# 「内核契约已删」。

"""Schema tables and generic field validation."""

from __future__ import annotations

from dataclasses import dataclass

from .model import (
    CAP_MAX_AGENTS,
    CONFIG_E_DEPRECATED,
    CONFIG_E_HEADER_SIZE,
    CONFIG_E_RANGE,
    CONFIG_E_SCHEMA,
    CONFIG_E_TYPE,
    HEADER_SIZE,
    RING_MAX,
    RING_MIN,
    Result,
)
from .parse import parse_bool, parse_size

INT = "int"
STR = "str"
BOOL = "bool"
SIZE = "size"

DEPRECATED = frozenset({
    "latency_ns",
    "min_granularity_ns",
    "sched.latency_ns",
    "sched.min_granularity_ns",
    "kernel.sched_latency_ns",
    "kernel.sched_min_granularity_ns",
})


@dataclass(frozen=True)
class Spec:
    kind: str
    rule: str
    required: bool = True
    low: int | None = None
    high: int | None = None
    enum: tuple[str, ...] = ()
    exact: str | None = None
    path: bool = False
    code: int = 0


AGENTRT = {
    "main": {"version": Spec(INT, "OS-OPS-110", exact="1")},
    "log": {
        "min_level": Spec(INT, "OS-OPS-110", low=0, high=7),
        "ring_capacity": Spec(INT, "OS-OPS-110", low=256, high=1048576),
    },
    "ipc": {
        "ring_size": Spec(INT, "OS-OPS-110", low=16, high=65536),
        "fastpath_budget_ns": Spec(INT, "OS-OPS-110", low=5, high=50),
    },
    "sched": {
        "rt_runtime_us": Spec(INT, "OS-OPS-110", low=0, high=1000000),
        "deadline_period_us": Spec(INT, "OS-OPS-110", low=1000,
                                   high=1000000),
    },
    "superv": {
        "heartbeat_interval": Spec(INT, "OS-OPS-110", low=1, high=300),
        "heartbeat_timeout": Spec(INT, "OS-OPS-110", low=2, high=3600),
    },
    "cap": {
        "max_agents": Spec(INT, "OS-OPS-110", low=1, high=CAP_MAX_AGENTS),
        "epoch_bits": Spec(INT, "OS-OPS-110", enum=("8", "16", "32")),
        "randtag_bits": Spec(INT, "OS-OPS-110", enum=("16", "32")),
        "forge_threshold": Spec(INT, "OS-OPS-110", low=10, high=10000),
    },
}

AIRY_IPC = {
    "protocol": {
        "version": Spec(INT, "OS-OPS-131", low=1, high=16),
        "header_size": Spec(INT, "OS-OPS-131", exact=str(HEADER_SIZE),
                            code=CONFIG_E_HEADER_SIZE),
        "max_payload": Spec(INT, "OS-OPS-131", low=1, high=1 << 30),
        "checksum": Spec(STR, "OS-OPS-131",
                         enum=("crc32c", "crc32", "none")),
    },
    "transport": {
        "backend": Spec(STR, "OS-OPS-131",
                        enum=("io_uring", "epoll", "poll")),
        "queue_depth": Spec(INT, "OS-OPS-131", low=RING_MIN, high=RING_MAX),
        "buffer_pool": Spec(INT, "OS-OPS-131", low=1, high=65536),
    },
    "security": {
        "auth_required": Spec(BOOL, "OS-OPS-131"),
        "token_file": Spec(STR, "OS-OPS-131", path=True),
    },
}

LOGGER = {
    "logger": {
        "device": Spec(STR, "OS-OPS-114", exact="/dev/airy_log"),
        "path": Spec(STR, "OS-OPS-114", path=True),
        "level": Spec(STR, "OS-OPS-114",
                      enum=("debug", "info", "warn", "error", "fatal")),
        "flush_ms": Spec(INT, "OS-OPS-114", low=0, high=3600000),
        "max_bytes": Spec(SIZE, "OS-OPS-114", low=0),
        "max_age_s": Spec(INT, "OS-OPS-114", low=0, high=31536000),
        "keep": Spec(INT, "OS-OPS-114", low=1, high=1024),
    },
}

SUPERV = {
    "superv": {"device": Spec(STR, "OS-OPS-114", exact="/dev/airy_superv")},
    "policy": {
        name: Spec(STR, "OS-OPS-114",
                   enum=("warn", "degrade", "pause", "terminate"))
        for name in ("cap_forged", "cap_leak", "ring_corrupt",
                     "timeout", "abnormal_cap", "vm_fault")
    },
}

DEVSTATION = {
    "devstation.refresh_interval_s": Spec(INT, "OS-OPS-114",
                                          low=1, high=86400),
    "devstation.color_scheme": Spec(STR, "OS-OPS-114",
                                    enum=("dark", "light")),
    "devstation.default_panel": Spec(
        STR, "OS-OPS-114",
        enum=("monitor", "logs", "agents", "alerts", "incidents",
              "memory", "backup", "config")),
    "devstation.web_enabled": Spec(BOOL, "OS-OPS-114"),
    "devstation.web_port": Spec(INT, "OS-OPS-114", low=1, high=65535),
    "devstation.permission_level": Spec(STR, "OS-OPS-114",
                                        enum=("view", "operate", "admin")),
    "devstation.log_buffer_lines": Spec(INT, "OS-OPS-114",
                                        low=10, high=100000),
    "devstation.alert_buffer_size": Spec(INT, "OS-OPS-114",
                                         low=1, high=100000),
}

CHARSET = {
    "CHARSET_ENC": Spec(STR, "OS-OPS-114", exact="UTF-8"),
    "CHARSET_SOURCES": Spec(STR, "OS-OPS-114"),
    "CHARSET_BOM": Spec(STR, "OS-OPS-114", exact="reject"),
    "CHARSET_NONCHAR": Spec(STR, "OS-OPS-114", exact="reject"),
    "CHARSET_COUNT": Spec(STR, "OS-OPS-114", exact="codepoint"),
}


def check_conf(res: Result, prefix: str,
               data: dict[str, dict[str, str]],
               schema: dict[str, dict[str, Spec]],
               flat: bool = False, need: bool = True) -> None:
    """按 schema 校验一份 INI 数据；缺键、未知键与取值越界逐项落结果。"""
    for section, values in data.items():
        fields = schema.get(section)
        if fields is None:
            _bad_section(res, prefix, section, schema)
            continue
        _check_rows(res, prefix, section, values, fields, flat)
    if not need:
        return
    _need_sections(res, prefix, data, schema, flat)


def _bad_section(res: Result, prefix: str, section: str,
                 schema: dict[str, dict[str, Spec]]) -> None:
    res.fail("OS-OPS-110", _join(prefix, section), CONFIG_E_SCHEMA,
             section, "/".join(schema), f"未知分组 [{section}]")


def _check_rows(res: Result, prefix: str, section: str,
                values: dict[str, str], fields: dict[str, Spec],
                flat: bool) -> None:
    for key, value in values.items():
        full = _join(prefix, key if flat else f"{section}.{key}")
        spec = fields.get(key)
        if spec is None:
            _unknown(res, full, key, value)
            continue
        check_one(res, full, key, value, spec)


def _need_sections(res: Result, prefix: str,
                      data: dict[str, dict[str, str]],
                      schema: dict[str, dict[str, Spec]],
                      flat: bool) -> None:
    for section, fields in schema.items():
        values = data.get(section, {})
        for key, spec in fields.items():
            if spec.required and key not in values:
                full = _join(prefix, key if flat else f"{section}.{key}")
                res.fail(spec.rule, full, CONFIG_E_SCHEMA, "", "present",
                         f"缺少必填键 {section}.{key}")


def check_flat(res: Result, prefix: str, rows: list[tuple[str, str]],
               schema: dict[str, Spec]) -> None:
    """校验 KEY=VALUE 宽表（devstation/charset）。"""
    seen: dict[str, str] = {}
    for key, value in rows:
        full = _join(prefix, key)
        spec = schema.get(key)
        if spec is None:
            _unknown(res, full, key, value)
            continue
        seen[key] = value
        check_one(res, full, key, value, spec)
    for key, spec in schema.items():
        if spec.required and key not in seen:
            res.fail(spec.rule, _join(prefix, key), CONFIG_E_SCHEMA, "",
                     "present", f"缺少必填键 {key}")


def _join(prefix: str, key: str) -> str:
    return f"{prefix}.{key}" if prefix else key


def _unknown(res: Result, full: str, key: str, value: str) -> None:
    if key in DEPRECATED:
        res.fail("OS-OPS-110", full, CONFIG_E_DEPRECATED, value, "",
                 f"废弃键 {key}")
        return
    res.fail("OS-OPS-110", full, CONFIG_E_SCHEMA, value, "",
             f"未知配置键 {key}")


def check_one(res: Result, full: str, key: str, value: str,
              spec: Spec) -> None:
    """校验单个取值：类型 → 枚举/精确值 → 范围。"""
    if spec.kind == INT:
        got = _int_of(res, full, key, value, spec)
        if got is None:
            return
        _check_int(res, full, key, value, got, spec)
        return
    if spec.kind == BOOL:
        if parse_bool(value) is None:
            res.fail(spec.rule, full, CONFIG_E_TYPE, value, "bool",
                     f"{key}={value}")
        return
    if spec.kind == SIZE:
        sz = parse_size(value)
        if sz is None or sz[0] != "bytes":
            res.fail(spec.rule, full, CONFIG_E_TYPE, value, "size",
                     f"{key}={value}")
            return
        if spec.low is not None and sz[1] < spec.low:
            res.fail(spec.rule, full, CONFIG_E_RANGE, value,
                     f">={spec.low}", f"{key}={value}")
        return
    _check_str(res, full, key, value, spec)


def _int_of(res: Result, full: str, key: str, value: str,
            spec: Spec) -> int | None:
    try:
        return int(value.strip(), 10)
    except ValueError:
        res.fail(spec.rule, full, CONFIG_E_TYPE, value, "int",
                 f"{key}={value}")
        return None


def _check_int(res: Result, full: str, key: str, value: str, got: int,
               spec: Spec) -> None:
    code = spec.code or CONFIG_E_RANGE
    if spec.exact is not None and str(got) != spec.exact:
        res.fail(spec.rule, full, code, value, spec.exact,
                 f"{key}={value}")
        return
    if spec.enum and str(got) not in spec.enum:
        res.fail(spec.rule, full, code, value, "|".join(spec.enum),
                 f"{key}={value}")
        return
    if spec.low is not None and got < spec.low:
        res.fail(spec.rule, full, CONFIG_E_RANGE, value,
                 f">={spec.low}", f"{key}={value}")
        return
    if spec.high is not None and got > spec.high:
        res.fail(spec.rule, full, CONFIG_E_RANGE, value,
                 f"<={spec.high}", f"{key}={value}")


def _check_str(res: Result, full: str, key: str, value: str,
               spec: Spec) -> None:
    if not value.strip():
        res.fail(spec.rule, full, CONFIG_E_SCHEMA, value, "non-empty",
                 f"{key} 不能为空")
        return
    if spec.exact is not None and value != spec.exact:
        res.fail(spec.rule, full, CONFIG_E_RANGE, value, spec.exact,
                 f"{key}={value}")
        return
    if spec.enum and value not in spec.enum:
        res.fail(spec.rule, full, CONFIG_E_RANGE, value,
                 "|".join(spec.enum), f"{key}={value}")
        return
    if spec.path and not value.startswith("/"):
        res.fail(spec.rule, full, CONFIG_E_SCHEMA, value, "/path",
                 f"{key} 必须是绝对路径")
