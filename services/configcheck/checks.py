# SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
# SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
#
# 四类配置校验：sysctl 分层、/etc/agentrt、systemd drop-in、用户覆盖
#
# 规则编号与判定口径取自 docs-linux/100-operations/02-configuration.md
# §8/§10/§12.3 与附录 A。每个函数只返回 Result，不打印也不发告警，便于
# firstboot、dnf %post 与手动调用共用同一套判定。

"""Validation checks for the four configuration layers."""

from __future__ import annotations

import codecs
import grp
import pwd
import re
from collections.abc import Iterable
from pathlib import Path

from .model import (
    CONFIG_E_DEPRECATED,
    CONFIG_E_DROPIN_DIFF,
    CONFIG_E_DUPLICATE,
    CONFIG_E_FILE_PERM,
    CONFIG_E_FORCED_OVERRIDE,
    CONFIG_E_PARSE,
    CONFIG_E_RANGE,
    CONFIG_E_SCHEMA,
    CONFIG_E_TYPE,
    FORCED,
    LAYER_USER,
    MAX_MAP_MIN,
    MSGMNI_MIN,
    Result,
)
from .parse import (
    is_secret,
    parse_ini,
    parse_kv,
    parse_size,
    parse_sysctl,
    parse_unit,
)
from .schema import (
    AGENTRT,
    AIRY_IPC,
    CHARSET,
    DEVSTATION,
    LOGGER,
    SUPERV,
    check_conf,
    check_flat,
)

SYSCTL_FILES = (
    "00-system-default.conf",
    "50-kernel-tuning.conf",
    "99-airymaxos-microcorert.conf",
)
SYSCTL_NAME = re.compile(r"^\d{2}-[A-Za-z0-9._-]+\.conf$")
SYSCTL_DEAD = frozenset({
    "kernel.sched_latency_ns",
    "kernel.sched_min_granularity_ns",
})
SYSCTL_TUNING = {
    "kernel.panic": "10",
    "kernel.sysrq": "1",
    "kernel.hardlockup_panic": "1",
    "kernel.softlockup_panic": "1",
    "kernel.nmi_watchdog": "1",
}
SYSCTL_MICRO = {
    "kernel.sched_rt_runtime_us": "950000",
    "vm.swappiness": "10",
    "vm.max_map_count": "262144",
    "vm.watermark_scale_factor": "150",
    "vm.overcommit_memory": "1",
    "kernel.msgmax": "8192",
    "kernel.msgmni": "32768",
    "kernel.shmmax": "68719476736",
    "net.core.somaxconn": "4096",
    "net.ipv4.tcp_max_syn_backlog": "8192",
    "fs.file-max": "1048576",
    "fs.inotify.max_user_watches": "524288",
}
SYSCTL_DEFAULTS = {**SYSCTL_TUNING, **SYSCTL_MICRO}

AGENTRT_FILES = (
    "agentrt.conf",
    "logger.conf",
    "macro-superv.conf",
    "devstation.conf",
    "charset.conf",
    "airy_ipc.conf",
)
AGENTRT_GROUPS = frozenset({"airy", "agentrt"})
DROPIN_NAME = re.compile(r"^\d{2}-[A-Za-z0-9._-]+\.conf$")
LIMIT_KEYS = ("MemoryMax", "TasksMax")
CHARSET_MAX = 16


def file_perm(path: Path) -> tuple[int, str, str]:
    """返回 (权限位, 属主名, 属组名)；uid/gid 无名称时保留数字。"""
    info = path.stat()
    try:
        user = pwd.getpwuid(info.st_uid).pw_name
    except KeyError:
        user = str(info.st_uid)
    try:
        group = grp.getgrgid(info.st_gid).gr_name
    except KeyError:
        group = str(info.st_gid)
    return info.st_mode & 0o7777, user, group


def _text_of(path: Path, res: Result, rule: str) -> str | None:
    try:
        return path.read_text(encoding="utf-8")
    except OSError as exc:
        res.fail(rule, str(path), CONFIG_E_PARSE, "", "readable",
                 f"无法读取 {path}: {exc}")
        return None


def check_sysctl(root: Path) -> Result:
    """校验 /etc/sysctl.d 的分层文件、键重复、废弃键与阈值。"""
    base = root / "etc" / "sysctl.d"
    res = Result(checked_path=str(base))
    if not base.is_dir():
        res.fail("OS-OPS-105", str(base), CONFIG_E_SCHEMA, "", "dir",
                 f"sysctl 配置目录缺失 {base}")
        return res
    seen: dict[str, tuple[str, str]] = {}
    by_file: dict[str, set[str]] = {}
    for path in sorted(base.glob("*.conf")):
        _sysctl_file(res, path, seen, by_file)
    _sysctl_files(res, base, by_file)
    _sysctl_limits(res, seen)
    _sysctl_drift(res, seen)
    return res


def _sysctl_file(res: Result, path: Path,
                 seen: dict[str, tuple[str, str]],
                 by_file: dict[str, set[str]]) -> None:
    name = path.name
    if not SYSCTL_NAME.match(name):
        res.fail("OS-OPS-124", name, CONFIG_E_SCHEMA, name,
                 "NN-name.conf", f"文件名必须为 NN-name.conf: {name}")
    text = _text_of(path, res, "OS-OPS-124")
    if text is None:
        return
    rows, bad = parse_sysctl(text)
    for item in bad:
        res.fail("OS-OPS-124", name, CONFIG_E_PARSE, "", "key=value",
                 f"{name}: {item}")
    keys = by_file.setdefault(name, set())
    for key, value in rows:
        keys.add(key)
        if key in SYSCTL_DEAD:
            res.fail("OS-OPS-138", key, CONFIG_E_DEPRECATED, value, "removed",
                     f"{key} 在 Linux 6.6 已移除")
        old = seen.get(key)
        if old is not None and old[0] != name:
            res.fail("OS-OPS-125", key, CONFIG_E_DUPLICATE, value, old[1],
                     f"{key} 在 {old[0]} 与 {name} 重复声明")
            continue
        if old is None:
            seen[key] = (name, value)


def _sysctl_files(res: Result, base: Path,
                  by_file: dict[str, set[str]]) -> None:
    for name in SYSCTL_FILES:
        if not (base / name).is_file():
            res.fail("OS-OPS-105", name, CONFIG_E_SCHEMA, "", "file",
                     f"缺少契约文件 {name}")
    for key, want in SYSCTL_DEFAULTS.items():
        if key not in {k for keys in by_file.values() for k in keys}:
            res.fail("OS-OPS-105", key, CONFIG_E_SCHEMA, "", want,
                     f"缺少契约键 {key}")
    micro = by_file.get("99-airymaxos-microcorert.conf")
    if micro is not None:
        for key in SYSCTL_MICRO:
            if key not in micro:
                res.fail("OS-OPS-138", key, CONFIG_E_SCHEMA, "",
                         SYSCTL_MICRO[key],
                         f"99 文件缺少 MicroCoreRT 键 {key}")


def _sysctl_limits(res: Result, seen: dict[str, tuple[str, str]]) -> None:
    rules = (
        ("vm.max_map_count", "OS-OPS-103", MAX_MAP_MIN),
        ("kernel.msgmni", "OS-OPS-104", MSGMNI_MIN),
    )
    for key, rule, low in rules:
        if key not in seen:
            continue
        _, value = seen[key]
        try:
            got = int(value, 10)
        except ValueError:
            res.fail(rule, key, CONFIG_E_TYPE, value, "int", f"{key}={value}")
            continue
        if got < low:
            res.fail(rule, key, CONFIG_E_RANGE, value, f">={low}",
                     f"{key}={value}")


def _sysctl_drift(res: Result, seen: dict[str, tuple[str, str]]) -> None:
    for key, want in SYSCTL_DEFAULTS.items():
        item = seen.get(key)
        if item is None or item[1] == want:
            continue
        res.warn("OS-OPS-105", key, item[1], want,
                 f"{key}={item[1]} 偏离包默认值 {want}")


def check_agentrt(root: Path) -> Result:
    """校验 /etc/agentrt 下的必填文件、权限、语法与取值。"""
    base = root / "etc" / "agentrt"
    res = Result(checked_path=str(base))
    if not base.is_dir():
        res.fail("OS-OPS-114", str(base), CONFIG_E_PARSE, "", "dir",
                 f"配置目录缺失 {base}")
        return res
    for name in AGENTRT_FILES:
        path = base / name
        if not path.is_file():
            res.fail("OS-OPS-114", name, CONFIG_E_SCHEMA, "", "file",
                     f"缺少必填配置 {name}")
            continue
        _check_perm(res, path, name)
        _agentrt_one(res, path, name)
    _dropins(res, base)
    return res


def _check_perm(res: Result, path: Path, name: str) -> None:
    try:
        mode, user, group = file_perm(path)
    except OSError as exc:
        res.fail("OS-OPS-107", name, CONFIG_E_FILE_PERM, "", "0640 root:airy",
                 f"{name} 无法读取权限: {exc}")
        return
    if mode != 0o640 or user != "root" or group not in AGENTRT_GROUPS:
        res.fail("OS-OPS-107", name, CONFIG_E_FILE_PERM,
                 f"{mode:04o} {user}:{group}", "0640 root:airy",
                 f"{name} 权限为 {mode:04o} {user}:{group}")


def _agentrt_one(res: Result, path: Path, name: str) -> None:
    text = _text_of(path, res, "OS-OPS-114")
    if text is None:
        return
    if name in ("agentrt.conf", "airy_ipc.conf", "logger.conf",
                "macro-superv.conf"):
        data, bad = parse_ini(text)
        _parse_bad(res, name, bad)
        _agentrt_ini(res, name, data)
        _secret_scan(res, name, ((k, v) for s in data.values()
                                 for k, v in s.items()))
        return
    rows, bad = parse_kv(text)
    _parse_bad(res, name, bad)
    _secret_scan(res, name, rows)
    if name == "devstation.conf":
        check_flat(res, "", rows, DEVSTATION)
        return
    _charset(res, rows)


def _parse_bad(res: Result, name: str, bad: list[str]) -> None:
    for item in bad:
        res.fail("OS-OPS-114", name, CONFIG_E_PARSE, "", "syntax",
                 f"{name}: {item}")


def _agentrt_ini(res: Result, name: str,
                 data: dict[str, dict[str, str]]) -> None:
    if name == "agentrt.conf":
        check_conf(res, "", data, AGENTRT)
        return
    if name == "airy_ipc.conf":
        check_conf(res, "airy_ipc", data, AIRY_IPC, flat=True)
        return
    if name == "logger.conf":
        check_conf(res, "", data, LOGGER)
        return
    check_conf(res, "", data, SUPERV)


def _secret_scan(res: Result, name: str,
                 rows: Iterable[tuple[str, str]]) -> None:
    for key, value in rows:
        if not is_secret(key) or not value or value.startswith("/"):
            continue
        res.fail("OS-OPS-122", key, CONFIG_E_SCHEMA, value, "/path",
                 f"{name}: {key} 禁止明文密钥，必须引用文件")


def _charset(res: Result, rows: list[tuple[str, str]]) -> None:
    fixed = []
    for key, value in rows:
        if key == "CHARSET_ENC":
            value = "UTF-8" if value.upper() == "UTF-8" else value
        fixed.append((key, value))
    check_flat(res, "", fixed, CHARSET)
    got = dict(fixed)
    if got.get("CHARSET_SOURCES"):
        _charset_src(res, got["CHARSET_SOURCES"])


def _charset_src(res: Result, raw: str) -> None:
    items = [part.strip() for part in raw.split(",") if part.strip()]
    if not items:
        res.fail("OS-OPS-114", "CHARSET_SOURCES", CONFIG_E_SCHEMA, raw,
                 "non-empty", "CHARSET_SOURCES 不能为空")
        return
    if len(items) > CHARSET_MAX:
        res.fail("OS-OPS-114", "CHARSET_SOURCES", CONFIG_E_RANGE,
                 str(len(items)), f"<={CHARSET_MAX}",
                 f"外源编码超过 {CHARSET_MAX} 项")
    lower = [item.lower() for item in items]
    if len(set(lower)) != len(lower):
        res.fail("OS-OPS-114", "CHARSET_SOURCES", CONFIG_E_SCHEMA, raw,
                 "unique", "CHARSET_SOURCES 存在重复编码")
    if "gb18030" not in lower:
        res.fail("OS-OPS-114", "CHARSET_SOURCES", CONFIG_E_SCHEMA, raw,
                 "GB18030", "CHARSET_SOURCES 必须包含 GB18030")
    for item in items:
        try:
            codecs.lookup(item)
        except LookupError:
            res.fail("OS-OPS-114", "CHARSET_SOURCES", CONFIG_E_SCHEMA, item,
                     "known codec", f"未知编码 {item}")


def _dropins(res: Result, base: Path) -> None:
    extra = base / "conf.d"
    if not extra.is_dir():
        return
    for path in sorted(extra.iterdir()):
        if path.is_dir():
            res.fail("OS-OPS-128", path.name, CONFIG_E_SCHEMA, path.name,
                     "NN-name.conf", f"conf.d 不允许子目录 {path.name}")
            continue
        if not DROPIN_NAME.match(path.name):
            res.fail("OS-OPS-128", path.name, CONFIG_E_SCHEMA, path.name,
                     "NN-name.conf",
                     f"drop-in 文件名必须为 NN-name.conf: {path.name}")
            continue
        _check_perm(res, path, f"conf.d/{path.name}")
        text = _text_of(path, res, "OS-OPS-114")
        if text is None:
            continue
        data, bad = parse_ini(text)
        for item in bad:
            res.fail("OS-OPS-114", path.name, CONFIG_E_PARSE, "", "syntax",
                     f"conf.d/{path.name}: {item}")
        check_conf(res, "conf.d", data, AGENTRT, need=False)
        _secret_scan(res, path.name,
                     ((k, v) for s in data.values() for k, v in s.items()))


def check_units(root: Path) -> Result:
    """校验 /etc/systemd/system 下 drop-in 的 MemoryMax/TasksMax 下界。"""
    base = root / "etc" / "systemd" / "system"
    res = Result(checked_path=str(base))
    if not base.is_dir():
        return res
    for slot in sorted(base.glob("*.d")):
        if not slot.is_dir():
            continue
        unit = slot.name[:-2]
        default = _unit_default(root, unit)
        for path in sorted(slot.glob("*.conf")):
            _unit_one(res, path, unit, default)
    return res


def _unit_default(root: Path, unit: str) -> dict[str, str] | None:
    for base in (root / "usr/lib/systemd/system",
                 root / "lib/systemd/system"):
        path = base / unit
        if not path.is_file():
            continue
        try:
            data, _ = parse_unit(path.read_text(encoding="utf-8"))
        except OSError:
            return None
        return data.get("Service")
    return None


def _unit_one(res: Result, path: Path, unit: str,
              default: dict[str, str] | None) -> None:
    text = _text_of(path, res, "OS-OPS-109")
    if text is None:
        return
    data, bad = parse_unit(text)
    for item in bad:
        res.fail("OS-OPS-109", path.name, CONFIG_E_PARSE, "", "syntax",
                 f"{path.name}: {item}")
    if default is None:
        return
    service = data.get("Service", {})
    for key in LIMIT_KEYS:
        if key not in service or key not in default:
            continue
        _limit_cmp(res, service[key], default[key], unit, key)


def _limit_cmp(res: Result, drop: str, base: str, unit: str,
               key: str) -> None:
    got = parse_size(drop)
    want = parse_size(base)
    if got is None or want is None:
        res.fail("OS-OPS-109", f"{unit} {key}", CONFIG_E_DROPIN_DIFF,
                 drop, base, f"{unit} {key}={drop} 无法解析")
        return
    if got[0] != "bytes" or want[0] != "bytes":
        return
    if got[1] < want[1]:
        res.fail("OS-OPS-109", f"{unit} {key}", CONFIG_E_DROPIN_DIFF,
                 drop, base,
                 f"{unit} {key}={drop} 低于包默认值 {base}")


def check_user(user_dir: Path) -> Result:
    """校验用户级与 Agent 级配置：失败只告警，不阻断启动。"""
    res = Result(checked_path=str(user_dir), checked_layer=LAYER_USER)
    if not user_dir.is_dir():
        return res
    for path in sorted(user_dir.rglob("*.conf")):
        if not path.is_file():
            continue
        _user_one(res, path)
    return res


def _user_one(res: Result, path: Path) -> None:
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as exc:
        res.warn("OS-OPS-137", path.name, "", "readable",
                 f"无法读取 {path}: {exc}")
        return
    data, bad = parse_ini(text)
    for item in bad:
        res.warn("OS-OPS-137", path.name, "", "syntax",
                 f"{path.name}: {item}")
    for section, values in data.items():
        for key, value in values.items():
            full = f"{section}.{key}"
            _user_forced(res, full, key, value)
            if is_secret(key) and value and not value.startswith("/"):
                res.warn("OS-OPS-122", full, value, "/path",
                         f"{path.name}: {key} 禁止明文密钥，必须引用文件")


def _user_forced(res: Result, full: str, key: str, value: str) -> None:
    forced = _forced_key(full, key)
    if forced is None:
        return
    res.forced_override_attempted = True
    if not res.forced_override_key:
        res.forced_override_key = forced
    res.warn("OS-OPS-119", full, value, FORCED[forced],
             f"用户层不得覆盖系统强制参数 {forced}",
             code=CONFIG_E_FORCED_OVERRIDE)


def _forced_key(full: str, key: str) -> str | None:
    flat = full.lower()
    base = key.lower()
    if base == "header_size":
        return "airy_ipc.header_size"
    if base == "probe" and ("microcorert" in flat
                            or "micro_corert" in flat):
        return "microcorert.probe"
    if base == "selinux":
        return "selinux"
    if base == "gpgcheck":
        return "gpgcheck"
    if base == "max_map_count":
        return "vm.max_map_count"
    return None
