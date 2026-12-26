#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
# SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
# ===========================================================================
# firstboot.sh — AirymaxOS 首启初始化
#
# 依据 docs-linux/100-operations/01-deployment.md §7.1，在 default.target
# 就绪前完成不可绕过的初始化关卡：
#   1. 生成并校验 /etc/machine-id；
#   2. 应用 /etc/sysctl.d 中的内核参数；
#   3. 运行 airymaxos-config-check 校验系统配置（OS-OPS-114）；
#   4. 确认 Airy LSM 与 capability 子系统就绪；
#   5. 载荷在位时触发 agentrt.target 拉起 12 个 daemon；
#   6. 写入完成标记，后续启动立即返回。
#
# 第 4 步以 airyctl 为载荷判据（与 airy-incident@.service 的
# ConditionPathExists 同一个路径）：0.0.4 只交付单元与运行时脚本，12 个
# /usr/sbin/*_d 随 0.1.x 的 airymaxos-services 交付。载荷不在位时启动
# target 的后果是 13 个单元各记一条 216/GROUP 或 203/EXEC，target 连带
# 失败，`systemctl --failed` 从此不再为零——而这台机器实际上什么都没坏，
# 只是那一层还没装。因此缺载荷时按 note 报 target=absent 并照常落完成
# 标记，由载荷包自己负责拉起 target，不以桩二进制冒充在位。
#
# 对外每次开机固定两行：起点行与结论行。本脚本是九阶段契约第 2 阶段
# 「首启判定」的唯一实现，两条路径都从 ui_begin 起算——已完成时结论行是
# done=1 的 note，未完成时是带分步键值的 ok 或 FAIL。缺起点行时屏幕上
# 只有一条孤立结论，卡在标记检查前后的两种形态无法区分。
#
# 幂等语义：完成标记存在即视为已完成，重复执行不产生副作用。
# capability 令牌由内核 airy_cap_derive.c 在 LSM 内部派生，无用户态
# 加载文件，因此 LSM 步骤以 /proc/sys/agentrt/present 作为就绪判据
# （OS-IFACE-007）。配置校验失败（退出码非 0/1）阻断启动并已由
# airymaxos-config-check 发告警；退出码 1 仅告警（本地漂移）不阻断。
#
# 退出码：
#   0 初始化完成或此前已完成
#   1 machine-id 生成或校验失败
#   2 sysctl 参数应用失败
#   3 Airy LSM 未就绪（ENOTSUP）
#   4 agentrt.target 无法拉起（载荷在位但启动事务失败）
#   5 完成标记写入失败
#   6 打印契约库 ui.sh 缺失
#   7 配置校验失败（airymaxos-config-check 返回 0/1 之外）
#
# 载荷不在位不是失败：第 4 步以 target=absent 上报后继续落标记并退 0。
#
# 环境变量：
#   AIRY_FIRSTBOOT_ROOT       根前缀，默认 /（离线镜像校验用）
#   AIRY_FIRSTBOOT_SYSCTL     sysctl 命令，默认 sysctl
#   AIRY_FIRSTBOOT_MODPROBE   modprobe 命令，默认 modprobe
#   AIRY_FIRSTBOOT_SYSTEMCTL  systemctl 命令，默认 systemctl
#   AIRY_FIRSTBOOT_MIDSETUP   systemd-machine-id-setup 命令
#   AIRY_FIRSTBOOT_CONFIGCHECK airymaxos-config-check 命令
#   AIRY_FIRSTBOOT_UUID       UUID 源文件，默认 /proc/sys/kernel/random/uuid
# ===========================================================================

set -euo pipefail

readonly UI_LIB="${AIRY_FIRSTBOOT_UI:-${0%/*}/ui.sh}"
if [ ! -r "${UI_LIB}" ]; then
    printf '[首启] 打印契约库缺失：%s\n' "${UI_LIB}" >&2
    exit 6
fi
# shellcheck source=ui.sh
. "${UI_LIB}"

readonly BASE="${AIRY_FIRSTBOOT_ROOT:-/}"
readonly ROOT="${BASE%/}"
readonly SYSCTL="${AIRY_FIRSTBOOT_SYSCTL:-sysctl}"
readonly MODPROBE="${AIRY_FIRSTBOOT_MODPROBE:-modprobe}"
readonly SYSTEMCTL="${AIRY_FIRSTBOOT_SYSTEMCTL:-systemctl}"
readonly MIDSETUP="${AIRY_FIRSTBOOT_MIDSETUP:-systemd-machine-id-setup}"
readonly CONFIGCHECK="${AIRY_FIRSTBOOT_CONFIGCHECK:-airymaxos-config-check}"
readonly UUID="${AIRY_FIRSTBOOT_UUID:-${ROOT}/proc/sys/kernel/random/uuid}"
readonly STATE="${ROOT}/var/lib/airymaxos"
readonly MARKER="${STATE}/.firstboot-done"
readonly MID="${ROOT}/etc/machine-id"
readonly PROBE="${ROOT}/proc/sys/agentrt/present"
readonly PAYLOAD="${ROOT}/usr/sbin/airyctl"
readonly MID_RE='^[0-9a-f]{32}$'
SYSCTL_ERR=''
CONFIG_ERR=''

MID_SRC=""
CFG_SRC=""
LSM_SRC=""
STACK_SRC=""

valid_mid()
{
    local id
    [ -f "$MID" ] || return 1
    read -r id <"$MID" || return 1
    [[ $id =~ $MID_RE ]]
}

write_mid()
{
    local id="$1" tmp="${MID}.tmp.$$"
    if ! printf '%s\n' "$id" >"$tmp"; then
        rm -f "$tmp"
        return 1
    fi
    if ! chmod 0444 "$tmp" || ! mv -f "$tmp" "$MID"; then
        rm -f "$tmp"
        return 1
    fi
}

mid_from_uuid()
{
    local raw id=""

    if [ ! -r "$UUID" ]; then
        printf '[首启] machine-id 生成失败：%s 不可读\n' "$UUID" >&2
        return 1
    fi
    read -r raw <"$UUID" || return 1
    id="${raw//-/}"
    if [[ ! $id =~ $MID_RE ]] || ! write_mid "$id"; then
        printf '[首启] machine-id 生成失败：%s 不是有效 UUID\n' "$UUID" >&2
        return 1
    fi
    return 0
}

ensure_mid()
{
    if valid_mid; then
        MID_SRC="present"
        return 0
    fi
    if "$MIDSETUP" --root="$ROOT" >/dev/null 2>&1 && valid_mid; then
        MID_SRC="setup"
        return 0
    fi
    mid_from_uuid || return $?
    MID_SRC="uuid"
}

apply_sysctl()
{
    local out=''
    if ! out=$("$SYSCTL" --system --quiet 2>&1); then
        SYSCTL_ERR="${out##*$'\n'}"
        printf '[首启] sysctl 参数应用失败: %s\n' "${SYSCTL_ERR:-no output}" >&2
        return 2
    fi
}

_config_log()
{
    local line=''

    while IFS= read -r line; do
        [ -n "$line" ] || continue
        printf '[首启] 配置校验: %s\n' "$line" >&2
        case "$line" in
        *': FAIL '*)
            [ -n "${CONFIG_DETAIL}" ] || CONFIG_DETAIL="${line#*: FAIL }"
            ;;
        esac
    done <<<"$1"
}

check_config()
{
    local rc=0 out=''

    CONFIG_DETAIL=''
    out=$("$CONFIGCHECK" --all --root "$ROOT" 2>&1) || rc=$?
    if [ "$rc" -eq 0 ]; then
        CFG_SRC="ok"
        return 0
    fi
    _config_log "$out"
    if [ "$rc" -eq 1 ]; then
        CFG_SRC="warn"
        return 0
    fi
    CONFIG_ERR="${CONFIG_DETAIL:-${out##*$'\n'}}"
    printf '[首启] 配置校验失败(rc=%s): %s\n' "$rc" "${CONFIG_ERR:-no output}" >&2
    return 7
}

read_probe()
{
    local raw=""
    [ -r "$PROBE" ] || return 1
    read -r raw <"$PROBE" || return 1
    [ "$raw" = "1" ]
}

load_lsm()
{
    if read_probe; then
        LSM_SRC="present"
        return 0
    fi
    "$MODPROBE" airy_lsm >/dev/null 2>&1 || true
    if read_probe; then
        LSM_SRC="modprobe"
        return 0
    fi
    printf '[首启] Airy LSM 未就绪：%s 不为 1（ENOTSUP）\n' "$PROBE" >&2
    return 3
}

start_stack()
{
    if [ ! -x "$PAYLOAD" ]; then
        STACK_SRC="absent"
        return 0
    fi
    if ! "$SYSTEMCTL" start --no-block agentrt.target; then
        printf '[首启] agentrt.target 拉起失败\n' >&2
        return 4
    fi
    STACK_SRC="queued"
}

mark_done()
{
    local tmp="${MARKER}.tmp.$$"
    mkdir -p "$STATE" || return 5
    if ! printf 'firstboot %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" >"$tmp"; then
        rm -f "$tmp"
        return 5
    fi
    if ! mv -f "$tmp" "$MARKER"; then
        rm -f "$tmp"
        return 5
    fi
}

# 每一步失败都把「哪一步、退出码」写进同一行，屏幕停住时现场不必再读
# journal 才能归因。成功的键值只填真实分支的结果，不写固定文案。
#
# 失败分支用 `cmd || { rc=$?; ... }`：`if ! cmd` 的 $? 是取反后的状态，
# 会把 1 记成 0，归因行里的 rc 就不是命令真实退出码。
fail_step()
{
    local line="step=$1 rc=$2"

    [ -n "${3:-}" ] && line="${line} err=$3"
    ui_fail 首启判定 "${line}"
}

step_setup()
{
    local rc=0

    ensure_mid || { rc=$?; fail_step machine-id "${rc}"; return "${rc}"; }
    apply_sysctl || { rc=$?; fail_step sysctl "${rc}" "${SYSCTL_ERR// /_}"; return "${rc}"; }
    check_config || {
        rc=$?
        fail_step config "${rc}" "${CONFIG_ERR// /_}"
        return "${rc}"
    }
}

step_stack()
{
    local rc=0

    load_lsm || { rc=$?; fail_step lsm "${rc}"; return "${rc}"; }
    start_stack || { rc=$?; fail_step target "${rc}"; return "${rc}"; }
    mark_done || { fail_step mark 5; return 5; }
}

main()
{
    ui_begin 首启判定
    if [ -e "$MARKER" ]; then
        ui_note 首启判定 done=1
        return 0
    fi
    step_setup || return $?
    step_stack || return $?
    ui_ok 首启判定 "mid=${MID_SRC} sysctl=ok cfg=${CFG_SRC} lsm=${LSM_SRC} target=${STACK_SRC}"
    return 0
}

main "$@"
