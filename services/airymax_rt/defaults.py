# SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
# SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
#
# 新建 cgroup 的实时带宽默认值
#
# 285H 现场：四个 slice 都已写入 190000 us，`airy-rt-cap status` 报 ok，
# 但交付账户里 `chrt -r 10 true` 仍然 EPERM。三个门禁各自独立，缺任一条
# 都表现为同一个 EPERM，只看其中一个必然误判：
#
#   1. 全局 kernel.sched_rt_runtime_us 为 0 或不可读——实时带宽整体关闭；
#   2. 任务**直属** cgroup 的 cpu.rt_runtime_us 为 0——内核只看直属组，
#      父组有预算不会继承下来；
#   3. RLIMIT_RTPRIO 为 0 且进程没有 CAP_SYS_NICE——与 cgroup 无关，
#      root 因能力通过、普通账户被拒（本机 `ulimit -r` 为 0 时可复现）。
#
# 内核侧另有两条事实必须如实报出而不是「尽量修」：
#
#   * alloc_rt_sched_group() 用 init_rt_bandwidth(..., 0) 初始化，新建
#     task_group 的预算固定为 0，不继承父组；systemd 管理的单元是否补写
#     取决于版本与 CPUAccounting，285H 的会话组实测未开记账，因此没有
#     补写。这一条登记在 KRN-01，distro 层改不了。
#   * 全局预算有限时给组写 -1 会被 tg_rt_schedulable() 以 EINVAL 拒绝，
#     因为 RUNTIME_INF 的带宽上限超过全局；只有全局本身是 -1 才允许。
#     而全局 -1 会让 start_rt_bandwidth() 与 update_curr_rt() 全部不记账，
#     X-01 的 per-slice 预算随之失效。所以补齐只能写有限值，取父组同额。
#
# 0.0.4 的内核关闭了 CONFIG_RT_GROUP_SCHED，上述按组记账整条路径都不存在：
# 实时任务只受全局预算限流，任何组都不需要补写。因此「有 cpu 控制器但
# 没有预算文件」判为可启动（全局预算已覆盖），只有 cpu 控制器缺失才算
# 阻塞；把前者判成 blocked 会让正常装机在开机阶段降级。
#
# 因此本模块做两件事：defaults 只读判读三道门禁并给出阻塞项；seed 对
# 新建组逐组补写有限预算，绝不写 -1。两者共用 cgroup 布局识别，判定
# 口径与 status/apply 一致。
#
# 设计依据：docs-linux/170-performance/07-rt-matrix.md §4.1、
# docs-linux/100-operations/02-configuration.md §2.2。

"""AirymaxOS RT bandwidth defaults and seeding (RT-01)."""

from __future__ import annotations

import os
from dataclasses import dataclass
from pathlib import Path

from . import cgroup, sysctl
from .cgroup import Kind, Layout
from .policy import Policy

__all__ = [
    "ABSENT",
    "BLOCKED",
    "BUDGETED",
    "DEFAULT_LIMITS",
    "GLOBAL_READ",
    "GLOBAL_ZERO",
    "GROUP_ABSENT",
    "GROUP_ZERO",
    "KEPT",
    "NEW_GROUP_ZERO",
    "NO_ACCOUNT",
    "NO_CGROUP",
    "RTPRIO_ZERO",
    "SEEDED",
    "UNKNOWN",
    "UNLIMITED",
    "Defaults",
    "Seed",
    "advice",
    "inspect",
    "rlimit",
    "seed",
    "seed_subtree",
]

DEFAULT_LIMITS = "/proc/self/limits"

RTPRIO_KEY = "Max realtime priority"

UNLIMITED = "unlimited"

BUDGETED = "budgeted"

BLOCKED = "blocked"

UNKNOWN = "unknown"

GLOBAL_READ = "global-unreadable"

GLOBAL_ZERO = "global-zero"

NO_CGROUP = "no-cgroup"

NO_ACCOUNT = "no-accounting"

GROUP_ABSENT = "group-absent"

GROUP_ZERO = "group-zero"

NEW_GROUP_ZERO = "new-group-zero"

RTPRIO_ZERO = "rtprio-zero"

SEEDED = "seeded"

KEPT = "kept"

ABSENT = "absent"

ADVICE = {
    UNLIMITED: "内核不限实时带宽，无需切分",
    BUDGETED: "本组已有有限预算，实时任务可启动",
    BLOCKED: "预算或 RLIMIT_RTPRIO 为 0：先 seed --group 补写，再提权",
    UNKNOWN: "接口不可读或记账树缺失：确认挂载与内核 RT 组调度",
}


@dataclass(frozen=True, slots=True)
class Defaults:
    """一次默认值判读；``blocked`` 列出真正挡住启动的门禁。"""

    kind: Kind | None
    total: int | None
    period: int | None
    enabled: bool
    root: str | None
    group: str
    fresh: str | None
    rtprio: int | None
    privileged: bool
    blocked: tuple[str, ...]
    verdict: str

    @property
    def usable(self) -> bool:
        """本方判定为可启动实时任务。"""
        return self.verdict in (UNLIMITED, BUDGETED)

    def dump(self) -> dict[str, object]:
        """命令行 --json 的唯一输出形状。"""
        return {
            "kind": self.kind.value if self.kind else "",
            "total": self.total,
            "period": self.period,
            "enabled": self.enabled,
            "root": self.root,
            "group": self.group,
            "fresh": self.fresh,
            "rtprio": self.rtprio,
            "privileged": self.privileged,
            "blocked": list(self.blocked),
            "verdict": self.verdict,
        }


@dataclass(frozen=True, slots=True)
class Seed:
    """单个组的补写结果；``want`` 为 0 表示没有可写的有限值。"""

    group: str
    want: int
    have: int | None
    state: str
    note: str = ""

    def dump(self) -> dict[str, object]:
        return {
            "group": self.group,
            "want": self.want,
            "have": self.have,
            "state": self.state,
            "note": self.note,
        }


def advice(verdict: str) -> str:
    """判读结论对应的处置建议。"""
    return ADVICE.get(verdict, ADVICE[UNKNOWN])


def rlimit(path: str = DEFAULT_LIMITS) -> int | None:
    """读 RLIMIT_RTPRIO；``unlimited`` 与不可读都返回 None。

    两个 None 的后果不同，但都意味着「这一道门禁不拦本次判定」：文件读不到
    时无法断言被拦，如实标为不可读而不是报 0；``unlimited`` 本身就是放行。
    """
    try:
        text = Path(path).read_text(encoding="ascii", errors="replace")
    except OSError:
        return None
    for line in text.splitlines():
        if not line.startswith(RTPRIO_KEY):
            continue
        try:
            return int(line.split()[-1], 10)
        except (IndexError, ValueError):
            return None
    return None


def inspect(
    policy: Policy,
    group: str = "",
    limits: str = DEFAULT_LIMITS,
    privileged: bool | None = None,
) -> Defaults:
    """只读判读三道门禁，不写任何接口。

    ``group`` 为空时判读「新建组」：内核不继承父组预算，可记账的布局上
    新建组固定是 0。这里不伪造读取结果，而是用 ``new-group-zero`` 单独
    标出这一条，交由 KRN-01 追踪；指定 ``--group`` 时读该组的真实值。
    """
    found = sysctl.budget(policy)
    layout = cgroup.detect(policy.cgroup_root)
    rtprio = rlimit(limits)
    if privileged is None:
        privileged = os.geteuid() == 0
    total, period = _budget(found)
    gates = _gates(found is None, total, layout, group, rtprio, privileged)
    fresh = _fresh(layout, group, found, gates)
    return Defaults(
        kind=_kind(layout),
        total=total,
        period=period,
        enabled=layout is not None and layout.routed,
        root=_root(layout),
        group=group,
        fresh=fresh,
        rtprio=rtprio,
        privileged=privileged,
        blocked=tuple(dict.fromkeys(gates)),
        verdict=_verdict(found is None, total, layout, gates),
    )


def _budget(found: sysctl.Budget | None) -> tuple[int | None, int | None]:
    """两个预算字段一起取；接口不可读时都缺席，不拿 0 冒充读数。"""
    if found is None:
        return None, None
    return found.total, found.period


def _kind(layout: Layout | None) -> Kind | None:
    """识别到的记账布局种类；没有记账树时为 None。"""
    return layout.kind if layout is not None else None


def _root(layout: Layout | None) -> str | None:
    """记账根的原始 budgets 内容；只作诊断，不参与判据。"""
    return cgroup.read_raw(layout, "") if layout is not None else None


def _fresh(
    layout: Layout | None,
    group: str,
    found: sysctl.Budget | None,
    gates: list[str],
) -> str | None:
    """指定组的真实预算，命中缺失或为 0 时把对应门禁记进 ``gates``。

    判读的是「任务直属组」：父组有预算不会继承下来，所以这里必须读被点名
    的那一组，而不是它的上级。没有按组记账或全局没有可切分的预算时，
    组内数值对启动没有意义，返回 None 而不去读一个不存在的边界。
    """
    if not _grouped(layout, group, found):
        return None
    fresh = cgroup.read_raw(layout, group)
    if fresh is None:
        gates.append(GROUP_ABSENT)
    elif _zero(fresh):
        gates.append(GROUP_ZERO)
    return fresh


def _grouped(
    layout: Layout | None,
    group: str,
    found: sysctl.Budget | None,
) -> bool:
    """读组预算的前提：按组记账、点名了组、全局确实切了预算。"""
    if layout is None or not layout.supported or not group:
        return False
    return found is not None and found.total > 0


def _acct(layout: Layout | None, group: str) -> list[str]:
    """记账类门禁：没有记账树、未启用记账或未点名任务组。"""
    if layout is None:
        return [NO_CGROUP]
    if not layout.routed:
        return [NO_ACCOUNT]
    if layout.supported and not group:
        return [NEW_GROUP_ZERO]
    return []


def _neg_total(total: int | None) -> bool:
    return total is not None and total < 0


def _gates(
    unreadable: bool,
    total: int | None,
    layout: Layout | None,
    group: str,
    rtprio: int | None,
    privileged: bool,
) -> list[str]:
    """逐个列出挡住启动的门禁；不限全局预算时记账类门禁不算阻塞。"""
    prio = _prio(rtprio, privileged)
    if unreadable:
        return [GLOBAL_READ] + prio
    if total == 0:
        return [GLOBAL_ZERO] + prio
    if _neg_total(total):
        return prio
    return _acct(layout, group) + prio


def _prio(rtprio: int | None, privileged: bool) -> list[str]:
    """RLIMIT_RTPRIO 门禁：root 有 CAP_SYS_NICE，不受该限制。"""
    if not privileged and rtprio == 0:
        return [RTPRIO_ZERO]
    return []


def _zero(token: str) -> bool:
    """``0`` 是禁止；``-1`` 与 ``max`` 是不限，不算零预算。"""
    try:
        return int(token, 10) <= 0
    except ValueError:
        return False


def _gated(gates: list[str], fallback: str) -> str:
    return BLOCKED if gates else fallback


def _neg(gates: list[str]) -> str:
    return BLOCKED if RTPRIO_ZERO in gates else UNLIMITED


def _total_v(
    total: int,
    layout: Layout | None,
    gates: list[str],
) -> str:
    if total < 0:
        return _neg(gates)
    if total == 0:
        return BLOCKED
    if layout is None:
        return UNKNOWN
    return _gated(gates, BUDGETED)


def _verdict(
    unreadable: bool,
    total: int | None,
    layout: Layout | None,
    gates: list[str],
) -> str:
    """全局不限时实时可用；全局有限时任一门禁命中即 blocked。"""
    if unreadable or total is None:
        return UNKNOWN
    return _total_v(total, layout, gates)


def _blank(groups: tuple[str, ...], state: str, note: str,
           layout: Layout | None = None) -> tuple[Seed, ...]:
    """整批同结论；没有记账树时现值留空，有布局时逐组回读。"""
    return tuple(
        Seed(name, 0,
             None if layout is None else cgroup.read(layout, name),
             state, note)
        for name in groups
    )


def _empty(found, layout) -> bool:
    return found is None or layout is None


def _gate(
    groups: tuple[str, ...],
    found,
    layout,
) -> tuple[Seed, ...] | None:
    if _empty(found, layout):
        return _blank(groups, ABSENT, _absence(found is None))
    if not layout.supported:
        return _blank(groups, KEPT, "内核按全局预算统一限流，无需按组补写",
                      layout)
    if found.total < 0:
        return _blank(groups, KEPT, "内核不限预算", layout)
    if found.total == 0:
        return _blank(groups, BLOCKED, "全局预算为 0", layout)
    return None


def seed(
    policy: Policy,
    groups: tuple[str, ...],
) -> tuple[Seed, ...]:
    """给新建组补写有限预算；已非 0 的组一律跳过。

    补写值取父组同额：层级预算要求子组之和不超过父组，同额对单个子组
    必然合法，也不改变父组已经切好的份额。顶层 slice 的父组是记账根，
    按策略份数取 ``policy.share(total)``，正好留出未列出的那 1 份余量。
    绝不写 ``-1``：全局有限时内核会以 EINVAL 拒绝，见模块头部说明。
    """
    found = sysctl.budget(policy)
    layout = cgroup.detect(policy.cgroup_root)
    early = _gate(groups, found, layout)
    if early is not None:
        return early
    assert found is not None and layout is not None
    return tuple(
        _seed_one(policy, layout, found.total, found.period, name)
        for name in groups
    )


def seed_subtree(
    policy: Policy,
    name: str,
    depth: int = 1,
) -> tuple[Seed, ...]:
    """补写某个 slice 下已存在的子树；记账树缺失时如实报 absent。"""
    layout = cgroup.detect(policy.cgroup_root)
    if layout is None:
        return seed(policy, (name,))
    return seed(policy, cgroup.subgroups(layout, name, depth))


def _seed_one(
    policy: Policy,
    layout: Layout,
    total: int,
    period: int,
    name: str,
) -> Seed:
    have = cgroup.read(layout, name)
    if have is not None and have > 0:
        return Seed(name, have, have, KEPT)
    wants = _want(policy, layout, total, name)
    if wants <= 0:
        return Seed(name, 0, have, BLOCKED, "父组没有可分配的有限预算")
    if not cgroup.write(layout, name, wants, period):
        note = "写入未生效：父组剩余预算不足或目录不可写"
        return Seed(name, wants, cgroup.read(layout, name), BLOCKED, note)
    return Seed(name, wants, cgroup.read(layout, name), SEEDED)


def _want(policy: Policy, layout: Layout, total: int, name: str) -> int:
    """补写目标：嵌套组取父组同额，顶层取策略份额。"""
    if "/" not in name:
        return policy.share(total)
    parent = cgroup.read(layout, name.rsplit("/", 1)[0])
    if parent is None or parent <= 0:
        return policy.share(total)
    return parent


def _absence(unreadable: bool) -> str:
    """记账树缺失的两种原因；可按组记账的布局不会走到这里。"""
    if unreadable:
        return "总预算接口不可读"
    return "未找到 cgroup cpu 记账树"
