# SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
# SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
#
# 配置文件解析与取值归一
#
# 四类文件只在这里解析：INI（agentrt/logger/macro-superv/airy_ipc/unit）、
# KEY=VALUE（charset/agentrt.env）、devstation.* 与 sysctl 的 key=value。
# 解析只判语法，语义与取值范围交给 schema 与 checks。

"""Parsers and value normalisers for AirymaxOS config files."""

from __future__ import annotations

import re

KEY_RE = re.compile(r"^[A-Za-z0-9_.\-]+$")
SEC_RE = re.compile(r"^\[([A-Za-z0-9_.\-]+)\]$")
SIZE_RE = re.compile(r"^(\d+)([KMGT]?)$")
SIZE_MUL = {"": 1, "K": 1 << 10, "M": 1 << 20, "G": 1 << 30, "T": 1 << 40}
SECRET_WORDS = ("password", "secret", "token", "api_key", "private_key")
TRUE_SET = {"true", "yes", "on", "1"}
FALSE_SET = {"false", "no", "off", "0"}


def strip_note(line: str) -> str:
    """去掉行内注释：仅把行首或空白后的 # / ; 当注释起点。"""
    for idx, char in enumerate(line):
        if char in "#;" and (idx == 0 or line[idx - 1].isspace()):
            return line[:idx]
    return line


def _lines(text: str):
    for num, raw in enumerate(text.splitlines(), 1):
        line = strip_note(raw).strip()
        if line:
            yield num, line


def _pair(line: str, num: int, bad: list[str]) -> tuple[str, str] | None:
    if "=" not in line:
        bad.append(f"第 {num} 行缺少等号: {line}")
        return None
    key, value = line.split("=", 1)
    key = key.strip()
    if not KEY_RE.match(key):
        bad.append(f"第 {num} 行键名非法: {key!r}")
        return None
    return key, value.strip()


def _sections(text: str,
              strict: bool) -> tuple[dict[str, dict[str, str]], list[str]]:
    data: dict[str, dict[str, str]] = {}
    bad: list[str] = []
    current: dict[str, str] | None = None
    for num, line in _lines(text):
        head = SEC_RE.match(line)
        if head:
            name = head.group(1)
            if strict and name in data:
                bad.append(f"第 {num} 行重复分组: [{name}]")
            current = data.setdefault(name, {})
            continue
        if current is None:
            bad.append(f"第 {num} 行缺少分组")
            continue
        pair = _pair(line, num, bad)
        if pair is None:
            continue
        key, value = pair
        if strict and key in current:
            bad.append(f"第 {num} 行重复键: {key}")
            continue
        current[key] = value
    return data, bad


def parse_ini(text: str) -> tuple[dict[str, dict[str, str]], list[str]]:
    """解析严格 INI；无分组、重复键与坏行都记入错误列表。"""
    return _sections(text, True)


def parse_kv(text: str) -> tuple[list[tuple[str, str]], list[str]]:
    """解析 KEY=VALUE 宽表，保持出现顺序。"""
    rows: list[tuple[str, str]] = []
    bad: list[str] = []
    seen: set[str] = set()
    for num, line in _lines(text):
        pair = _pair(line, num, bad)
        if pair is None:
            continue
        key, value = pair
        if key in seen:
            bad.append(f"第 {num} 行重复键: {key}")
            continue
        seen.add(key)
        rows.append((key, value.strip('"')))
    return rows, bad


def parse_sysctl(text: str) -> tuple[list[tuple[str, str]], list[str]]:
    """解析 sysctl 文件；值与键都按文本保留，范围判定交给 checks。"""
    rows, bad = parse_kv(text)
    out: list[tuple[str, str]] = []
    for key, value in rows:
        if value == "":
            bad.append(f"sysctl 值为空: {key}")
            continue
        out.append((key, value))
    return out, bad


def parse_unit(text: str) -> tuple[dict[str, dict[str, str]], list[str]]:
    """解析 systemd 单元与 drop-in；同名指令可重复，后值覆盖前值。"""
    return _sections(text, False)


def parse_bool(text: str) -> bool | None:
    got = text.strip().lower()
    if got in TRUE_SET:
        return True
    if got in FALSE_SET:
        return False
    return None


def parse_size(text: str) -> tuple[str, int] | None:
    """把 systemd 尺寸归一为 (类型, 数值)：bytes / pct / inf。"""
    got = text.strip()
    if got.lower() in ("infinity", "inf"):
        return ("inf", 0)
    if got.endswith("%") and got[:-1].isdigit():
        return ("pct", int(got[:-1]))
    head = SIZE_RE.match(got.upper())
    if not head:
        return None
    return ("bytes", int(head.group(1)) * SIZE_MUL[head.group(2)])


def is_secret(key: str) -> bool:
    """判断键是否可能承载明文密钥；以 _file/_path 结尾视为引用。"""
    flat = key.lower()
    base = flat.rsplit(".", 1)[-1]
    if base.endswith(("_file", "_path")):
        return False
    return any(word in base for word in SECRET_WORDS)
