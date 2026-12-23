# SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
# SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
#
# airymaxos-config-check 命令行
#
# 契约见 docs-linux/100-operations/02-configuration.md §8/§10/§12.3：
# 四种模式（--all/--sysctl/--agentrt/--units）与 --user、--dry-run、
# --json。失败经 airy-alert 告警，--dry-run 只判定不发告警。

"""Command line for AirymaxOS configuration validation."""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

from airylib.cli import boot
from airylib.err import EXIT_OK, EXIT_POLICY

from . import alert, checks
from .model import (
    CONFIG_FAIL,
    CONFIG_OK,
    CONFIG_WARN,
    LAYER_SYSTEM,
    LAYER_USER,
    Result,
)

_PROG = "airymaxos-config-check"
_MODES = ("sysctl", "agentrt", "units")


def build(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(prog=_PROG)
    parser.add_argument("--all", action="store_true")
    parser.add_argument("--sysctl", action="store_true")
    parser.add_argument("--agentrt", action="store_true")
    parser.add_argument("--units", action="store_true")
    parser.add_argument("--user", action="store_true")
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--json", action="store_true")
    parser.add_argument("--root", default="/")
    parser.add_argument(
        "--user-dir", default=str(Path.home() / ".config" / "agentrt"))
    parser.add_argument("--alert-cmd", default=None)
    parser.set_defaults(func=run)
    return parser.parse_args(argv)


def _modes(args: argparse.Namespace) -> list[str]:
    picked = [name for name in _MODES if getattr(args, name)]
    if args.all or not picked and not args.user:
        picked = list(_MODES)
    if args.user:
        picked.append("user")
    return picked


def _run_one(mode: str, root: Path, user_dir: Path) -> Result:
    if mode == "sysctl":
        return checks.check_sysctl(root)
    if mode == "agentrt":
        return checks.check_agentrt(root)
    if mode == "units":
        return checks.check_units(root)
    return checks.check_user(user_dir)


def _merge(results: list[Result], root: Path, modes: list[str]) -> Result:
    merged = Result()
    for item in results:
        merged.entries.extend(item.entries)
        merged.forced_override_attempted |= item.forced_override_attempted
        if not merged.forced_override_key:
            merged.forced_override_key = item.forced_override_key
    merged.checked_layer = LAYER_USER if modes == ["user"] else LAYER_SYSTEM
    merged.checked_path = (
        results[0].checked_path if len(results) == 1 else str(root))
    _merge_alert(merged, results)
    return merged


def _merge_alert(merged: Result, results: list[Result]) -> None:
    failed = next((r for r in results if r.has_fail), None)
    if failed is not None:
        merged.has_fail = True
        merged.alert_code = failed.alert_code
        merged.alert_rule = failed.alert_rule
        return
    coded = next((r for r in results if r.alert_code), None)
    if coded is not None:
        merged.alert_code = coded.alert_code
        merged.alert_rule = coded.alert_rule
        return
    merged.alert_rule = next(
        (r.alert_rule for r in results if r.alert_rule), "")


def _notify(merged: Result, mode: str, cmd: str | None) -> None:
    severity = "CRITICAL" if merged.overall == CONFIG_FAIL else "WARNING"
    first = next(
        (e for e in merged.entries if e.status != CONFIG_OK), None)
    message = first.diagnostic if first is not None else "config check failed"
    rule = merged.alert_rule or (first.rule_id if first else "CONFIG")
    ok = alert.send(message, severity, merged.alert_code, rule, mode, cmd)
    if not ok:
        print(f"{_PROG}: 告警发送失败", file=sys.stderr)


def _exit_code(overall: int) -> int:
    if overall == CONFIG_FAIL:
        return EXIT_POLICY
    if overall == CONFIG_WARN:
        return CONFIG_WARN
    return EXIT_OK


def run(args: argparse.Namespace) -> int:
    root = Path(args.root)
    user_dir = Path(args.user_dir)
    modes = _modes(args)
    results = [_run_one(mode, root, user_dir) for mode in modes]
    merged = _merge(results, root, modes)
    overall = merged.overall
    label = modes[0] if len(modes) == 1 else "all"
    if overall != CONFIG_OK and not args.dry_run:
        _notify(merged, label, args.alert_cmd)
    if args.json:
        print(json.dumps(merged.to_dict(), ensure_ascii=False, sort_keys=True))
    else:
        for item in merged.entries:
            if item.status == CONFIG_OK:
                continue
            state = "FAIL" if item.status == CONFIG_FAIL else "WARN"
            print(f"{_PROG}: {state} {item.rule_id} {item.config_key}: "
                  f"{item.diagnostic}", file=sys.stderr)
        word = {CONFIG_OK: "ok", CONFIG_WARN: "warn",
                CONFIG_FAIL: "fail"}[overall]
        print(f"AIRYMAX-CONFIG-CHECK {word} mode={label} "
              f"entries={len(merged.entries)} fail={merged.fail_count} "
              f"warn={merged.warn_count}")
    return _exit_code(overall)


def main(argv: list[str] | None = None) -> int:
    return boot(_PROG, argv, build)
