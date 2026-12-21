#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
# SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
# ===========================================================================
# boot_set.sh — 按启用清单启用开机单元
#
# 读 /usr/lib/airymaxos/boot-set（随 airymaxos-system 落盘），逐项启用。
# 三个消费者共用这一份实现：装机（kickstart %post，离线 --root 语义）、
# 升级（本包 %posttrans，活体总线）、以及人工补启用。清单只有一份，动作
# 也只有一份——两处各写一份循环时，新增一项治理只在其中一处落地是必然
# 发生的漂移，症状是某台机器治理静默缺席，从任何服务状态都看不出来。
#
# 用法：
#   boot_set.sh --root=/        装机：systemctl --root 离线启用并回读状态
#   boot_set.sh                 升级：enable --now --no-block，立即生效
#   boot_set.sh --no-start      只下启用位，不启动
#   boot_set.sh --file=PATH     换一份清单（测试与排查用）
#
# 用法要点：
#   - 单元不在位上不算失败，只记 state=absent。清单跨剖面共用，最小安装
#     没有 lightdm，把它当成缺陷会让每个剖面各自维护一份排除表。
#   - 状态不是 enabled 即失败（masked 的单元 enable 无效，管理员有意关闭
#     时应当 mask，此时这里的失败是正确结论，不是误报）。
#   - 每项一行 unit=<名> state=<态>，装机段把整行打到串口，卡住即可归因。
#   - 清单第二列可写 enable，表示只下启用位、不立即启动。占用会话终端的
#     单元必须这样标：升级发生在已经跑着会话的机器上，立即启动会重置并挂断
#     tty1，把正在显示的会话打掉。启动属于开机流程或显式切换事务，不属于
#     升级重放——用运行期条件判断去拦截是「先查后做」，与启动作业并发时
#     并不可靠。
#
# 退出码：0 全部落位；1 有单元未落位；2 用法错误。
# ===========================================================================

set -euo pipefail

readonly DEFAULT_LIST=/usr/lib/airymaxos/boot-set

file="${DEFAULT_LIST}"
root=
start=1

usage() {
    printf 'usage: boot_set.sh [--file=PATH] [--root=PATH] [--no-start]\n' >&2
    exit 2
}

while [ "$#" -gt 0 ]; do
    case "$1" in
    --file=*) file="${1#*=}" ;;
    --root=*) root="${1#*=}" ;;
    --no-start) start=0 ;;
    *) usage ;;
    esac
    shift
done

[ -s "${file}" ] || {
    printf 'boot_set: no list at %s\n' "${file}" >&2
    exit 1
}

sysctl_cmd() {
    if [ -n "${root}" ]; then
        systemctl --root="${root}" "$@"
    else
        systemctl "$@"
    fi
}

boot_now() {
    [ -z "${root}" ] && [ "${start}" -ne 0 ] && [ "$1" != enable ]
}

boot_arm() {
    local unit="$1" mode="$2"

    if boot_now "${mode}"; then
        sysctl_cmd enable --now --no-block "${unit}" >/dev/null 2>&1 || :
        return 0
    fi
    sysctl_cmd enable "${unit}" >/dev/null 2>&1 || :
}

enable_one() {
    local unit="$1" mode="$2" state=

    boot_arm "${unit}" "${mode}"
    state=$(sysctl_cmd is-enabled "${unit}" 2>/dev/null || true)
    printf 'unit=%s state=%s\n' "${unit}" "${state:-absent}"
    [ -z "${state}" ] && return 0
    [ "${state}" = enabled ]
}

rc=0
while read -r unit mode _ || [ -n "${unit}" ]; do
    case "${unit}" in ''|'#'*) continue ;; esac
    enable_one "${unit}" "${mode:-now}" || rc=1
done <"${file}"

exit "${rc}"