#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
# SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
# ===========================================================================
# boot_watch.sh — 启动卡点的自证报告
#
# 卡住时为什么查不出来：九阶段打印只覆盖本项目自己的单元，而它们都排在
# 某个 target 之前或之后。一旦上游的某个启动作业不返回（登录管理器等
# dbus 名称、plymouth 的等待单元、文件系统检查），systemd 就不再写新行，
# 屏幕停在最后一条 Starting，graphical.target 与 multi-user.target 双双
# 达不到；第九阶段挂在目标之后，于是永远不会运行，串口里没有一行可归因
# 的事实，现场只知道「没起来」。
#
# 本脚本不参与启动排序，由 airy-boot-watch.timer 在开机 60 秒拉起，目标
# 达不成也照样执行。定时器与服务的 DefaultDependencies 都必须关掉：两类
# 单元的缺省依赖都自带 Requires/After=sysinit.target，只看显式那一行而
# 留着缺省，看门狗仍然排在目标之后，在唯一需要它的场景里永远拿不到执行
# 机会（285H 2026-11-09 的看门狗 journal 为空，正是这个形状）。
#
# 判定只认观测：取默认目标，在观测窗口内反复采样作业表，窗口结束时目标
# 仍未激活就一次性打印卡点证据——目标与首个未完成作业的单元事实、未完成
# 作业、失败单元数、控制台归属、内核命令行——最后给出下一步命令。目标已
# 达成且登录管理器在跑则静默，健康路径不留一行。
#
# 卡住的单元在阻塞前通常已经写下最后一句（等 D-Bus 名、等设备、重试超时）。
# 报告附 journal 末尾若干行，并整条命令限时：journald 不可用或自身阻塞时
# 跳过该段，观测者不得成为新的卡点。
#
# 九阶段行只覆盖本项目自己的单元，卡住的常常不是它们：桌面停在最后一条
# Starting，九行阶段行里看不出停在第几步之后。报告因此另取一段事实——本次
# 开机 airymax-boot 的最后一条阶段行落在第几步、结论是 ok 还是 wait，以及
# 一共出现过几步。一行都没有同样要报（seen=0 即「还没走到第一阶段」，
# initramfs 或根切换就停了），这比只看 journal 末尾更能钉住卡在哪一层。
#
# 作业表在变不再判为健康：登录管理器反复重启、会话刚拉起就崩溃时，作业
# 表每轮都在变，目标是永远达不到的，而按「在变即推进」处理会一句话都不留
# （run 41839320731 的冷启动就停在这种形态上）。推进与停滞的区分改由
# churn 字段承载：0 表示窗口内作业表逐字未变、1 表示反复变化，两者都是
# 「开机后 100 秒仍未到默认目标」这一事实，都值得报出来。
#
# 有界等待不是卡死：会话选择器在 tty1 上等人最多 120 秒（单元
# TimeoutStartSec=150），这期间默认目标当然达不到、作业表也当然逐字不变。
# 0.0.5 的验收镜像就停在这里：开机 100 秒的报告写着目标未达成、唯一挂起
# 的作业是 session-choice 的 start 且仍在 running，而它的窗口还有 20 秒——
# 看门狗抢在合法等待前面判了负，这一行又进了判定集，三条腿一起失败。
# 故判定改读单元事实：挂起作业的单元处于 activating 且 TimeoutStartUSec
# 有限，说明 systemd 保证会在界内收尾，是等待而非停滞；这一轮只记一行
# WAIT，不推进停滞计数。界到期后 systemd 自己会失败或完成该单元，作业表
# 随之改变，停滞判定自然恢复。界不可判定（infinity、读数缺失）时不放行
# ——对无界阻塞保持沉默比误判更糟。
#
# 目标达成同样不等于有会话：graphical.target 只要求登录管理器的启动作业
# 结束，管理器退出、被禁用、fail 掉之后目标照样激活，tty1 留着 getty 的
# 登录提示。此时作业表是空的、目标是绿的，前两种判据都无从触发，串口只剩
# 一行 login: ——正是「装完盘、能登录、但桌面从没起来」的形态。故目标激活
# 后再验一次登录管理器：graphical 目标下没有任何 display-manager 在跑，
# 就以 reason=nodm 报出同一条卡点事实。
#
# 退出码恒为 0：本单元是观测者，卡住的是别的单元。以非零退出会在
# systemctl --failed 里多出一条由观测者造成的失败，掩盖真正的失败者，
# 也让「装机后失败单元为 0」的交付判据失去意义。
#
# stderr 并入 stdout：诊断行落进 journal 的 err 桶会让
# `journalctl -p err -b` 非空，而它同样是交付判据。
#
# 每条事实同时写 stdout（journal）与串口设备节点：/dev/console 只归内核
# 命令行里最后一个 console=，本项目的命令行是
# console=<串口> console=tty0（串口名随架构，见 con.sh），落点是本地屏，
# 写进去的每一行都停在 tty0 上，只有串口的现场读不到（run 41925092075 的
# 冷启动就是这样：探针判负并打印了，串口里却一条卡点事实都没有）。通道
# 判据与九阶段打印共用 con.sh：串口优先、/dev/console 次之，两者同源时
# 只写一份。
#
# 部署：airy-boot-watch.service，由 airy-boot-watch.timer 触发。
# ===========================================================================
set -euo pipefail
# 早于任何输出：本脚本的 stderr 不得进入 journal 的 err 桶。
exec 2>&1

readonly POLL="${AIRY_WATCH_POLL:-10}"
readonly WIN="${AIRY_WATCH_WIN:-40}"
readonly JTOT="${AIRY_WATCH_JOBS:-8}"
readonly TAIL="${AIRY_WATCH_TAIL:-8}"
readonly JTIMEOUT="${AIRY_WATCH_JTIME:-5}"
# 显示管理器的现场。桌面起不来有四种收场：lightdm 自己退出、X 没起来、
# greeter 崩、会话脚本卡住。四者的证据分别落在 lightdm.log、x-0.log、
# seat0-greeter.log 与封装脚本的状态文件里，都不上串口；判定成立时各取
# 尾部若干行按标签带出。路径可重定向，回归用例才能在没有这些文件的机器
# 上验证接线，而不是靠现场碰运气。
readonly DMBIN="${AIRY_WATCH_DMBIN:-/usr/sbin/lightdm}"
readonly DMLOG="${AIRY_WATCH_DMLOG:-/var/log/lightdm}"
readonly DMRUN="${AIRY_WATCH_DMRUN:-/run/airymaxos}"
readonly DMTAIL="${AIRY_WATCH_DMTAIL:-20}"
# 崩溃栈的临时落点。取 core 到磁盘而不是 /run：core 与进程地址空间同量级，
# tmpfs 会直接吃掉内存，取证不该把失败现场推向 OOM。
readonly DMCORE="${AIRY_WATCH_DMCORE:-/var/tmp/airymax-core}"
# 观测者的硬上限。判定阈值仍是 WIN：作业表与 journal 游标都不动才叫停滞。
# 上限只保证本进程有终点，因此必须容得下「一直在推进、但目标达成得慢」的
# 整段启动（aarch64 TCG 上图形目标在 407 秒达成），600 秒是实测值的余量；
# 它与 airy-boot-watch.service 的 TimeoutStartSec 成对改动。
readonly MAX="${AIRY_WATCH_MAX:-600}"
readonly CONSOLE="${UI_CONSOLE:-/dev/console}"
# 串口名不在这里派生：缺省（空串）交给 con.sh 按架构决定（ttyS0/ttyAMA0），
# 显式给出时以调用方为准。保留变量只为让 AIRY_WATCH_SERIAL 这个历史名字
# 继续有效，转名在下面 source 处一次完成。
readonly SERIAL="${AIRY_WATCH_SERIAL:-}"
readonly ACTIVE="${AIRY_WATCH_ACTIVE:-/sys/class/tty/console/active}"
readonly SELF=airy-boot-watch

IDLE=0
CHURN=0
WATCH_RC=0
HELD=''
STEP=0
PREV=''
PREVC=''
BW_UNIT=''
BW_CAP=''

# 通道判据的唯一实现见 con.sh；历史变量名在此转名，回归与现场口径不变。
# shellcheck source-path=SCRIPTDIR source=con.sh
AIRY_CON_SERIAL="${SERIAL}" AIRY_CON_ACTIVE="${ACTIVE}" AIRY_CON_UI="${CONSOLE}" \
    . "${BASH_SOURCE[0]%/*}/con.sh"
con_init

put() {
    con_put "$@"
}

# 一段多行证据按统一前缀逐行落盘。证据段（日志尾部、崩溃栈、journal）
# 都是「读一段文本、逐行加标签」，四处各写一遍同样的 while 与空行判据，
# 只会在改动其中一处时漂移；抽取后标签是唯一变量，空行判据只有一份。
puts() {
    local line

    while IFS= read -r line; do
        [ -n "${line}" ] || continue
        put "$1 ${line}"
    done
}

show() {
    local v

    v="$(systemctl show -p "$2" --value "$1" 2>/dev/null)" || v=''
    printf '%s' "${v:-unknown}"
}

def_tgt() {
    local t

    t="$(systemctl get-default 2>/dev/null)" || t=''
    printf '%s' "${t:-graphical.target}"
}

is_done() {
    systemctl is-active --quiet "$1" 2>/dev/null
}

# 开机秒数：所有时限都以它为准，墙钟（NTP 校时、时区）不参与判定。
now() {
    local s=''

    s="$(cut -d. -f1 /proc/uptime 2>/dev/null)" || s=''
    printf '%s' "${s:-0}"
}

# systemd 的时间读数（TimeoutStartUSec）形如 "1min 30s"、"500ms"、
# "infinity"。只把可换算成有限秒数的值当作界：infinity、unknown、空值
# 一律为 0，界不可判定时不得按有界等待放行。
#
# 单位查表而不是逐个后缀分支：每多支持一个单位就多一层 else-if，复杂度
# 随单位表线性上涨，而这里只需要「数字前缀 + 后缀倍率」一次换算。后缀
# 精确匹配也顺带解决了 "ms" 被当成 "s"、"month" 被当成 "h" 的歧义。
tsec() {
    printf '%s\n' "${1:-}" | awk '
    $0 == "infinity" { print 0; exit }
    {
        mult["us"] = 0.000001; mult["ms"] = 0.001; mult["s"] = 1
        mult["min"] = 60; mult["h"] = 3600; mult["d"] = 86400
        mult["w"] = 604800; mult["month"] = 2592000
        mult["y"] = 31536000
        n = 0
        for (i = 1; i <= NF; i++) {
            if (match($i, /^[0-9]+(\.[0-9]+)?/)) {
                v = substr($i, 1, RLENGTH)
                u = substr($i, RLENGTH + 1)
            } else {
                n = 0; break
            }
            if (!(u in mult)) { n = 0; break }
            n += v * mult[u]
        }
        printf "%d", n
    }'
}

# 作业表里是否有「尚未到期的有界启动」。ActiveState=activating 且
# TimeoutStartUSec 有限，说明 systemd 保证会在界内收尾该单元，此时目标
# 达不到是设计中的等待，不是作业表停滞。返回 0 时 BW_UNIT/BW_CAP 给出
# 正在等待的单元与它的界，供 WAIT 行落盘。
bwait() {
    local job unit typ st act cap secs

    while read -r job unit typ st; do
        [ -n "${unit:-}" ] || continue
        act="$(show "${unit}" ActiveState)"
        [ "${act}" = activating ] || continue
        cap="$(show "${unit}" TimeoutStartUSec)"
        secs="$(tsec "${cap}")"
        [ "${secs:-0}" -gt 0 ] || continue
        BW_UNIT="${unit}"
        BW_CAP="${cap}"
        return 0
    done <<<"$1"
    return 1
}

# 未完成作业表：本单元自己的那条作业排除在外，它每轮都在，会把「作业表
# 逐字不变」永远否定掉。排序后比较，systemd 的输出顺序不参与判定。
pend() {
    local raw=''

    raw="$(systemctl list-jobs --no-legend --plain --no-pager 2>/dev/null)" ||
        raw=''
    printf '%s\n' "${raw}" |
        awk -v self="${SELF}" 'NF && index($0, self) == 0' |
        LC_ALL=C sort
}

# journal 游标：作业表逐字不变不等于没有推进。aarch64 TCG 上 333 秒与
# 373 秒的作业表完全相同（graphical.target 的作业在队列里等），系统仍在
# 持续写日志，图形目标 407 秒达成。只看作业表会把这种「慢而有序」判成
# 卡死。取最近一条记录的定位（-n 1 而非 -n 0）：零条输出时游标的取值
# 随 systemd 版本而异，读不到就只能退回只看作业表；一条记录保证定位来自
# 真实条目。游标读不到时返回空串，判定退回只看作业表，保持 fail-closed。
jcur() {
    timeout "${JTIMEOUT}" journalctl -b -n 1 --no-pager -q \
        --show-cursor 2>&1 | sed -n 's/^-- cursor: //p'
}

# 有界启动的 WAIT 行只在等待单元切换时落一行：同一单元持续等待时每轮都写
# 会把串口刷成一片重复行，反而盖住别的证据。
wait_row() {
    [ "${BW_UNIT}" = "${HELD}" ] && return 0
    put "AIRYMAX-BOOT-WAIT unit=${BW_UNIT}" "cap=${BW_CAP} reason=bounded"
    HELD="${BW_UNIT}"
}

# 本轮作业表或 journal 游标是否前移。作业表为空的轮次不算推进（见下面
# watch 的说明），此时只看游标没有意义，故先按空表否决。
moved() {
    [ -n "$1" ] || return 1
    [ "$1" = "$3" ] || return 0
    [ -n "$2" ] && [ "$2" != "$4" ]
}

# 窗口结束后的判定：目标已达成 1；走满窗口 0；未走满（撞上 MAX）2。
verdict() {
    is_done "$1" && return 1
    [ "$2" -ge "${WIN}" ] && return 0
    return 2
}

# 一轮观测：目标已达成返回 1；其余更新 CHURN 与停滞计数后返回 0。
# 作业表的变化只记进 CHURN，不再作为「健康」的判据：反复重启的单元同样
# 让作业表每轮不同，按变化提前收工等于对最需要证据的那类卡点失明。
# 作业表为空同样算没在推进：目标未达成却没有任何作业，说明 systemd 已停
# 在别处（救援目标、isolate），这比继续等更值得报出来。
#
# 有界启动不计入停滞计数：会话选择器等输入时作业表逐字不变，按「窗口内
# 没变即卡死」会在合法等待进行中判负。每轮先问 bwait，有界启动挂着就只
# 记一行 WAIT 并等下一轮；界到期后 systemd 收尾该单元，下一轮自然回到
# 停滞判定。MAX 只封住观测者自身的时长，不改变 WIN 这个判定阈值。
advance() {
    local cur="$1" c

    c="$(jcur)"
    if [ "${STEP}" -gt 0 ] && [ "${cur}" != "${PREV}" ]; then
        CHURN=1
    fi
    if moved "${cur}" "${c}" "${PREV}" "${PREVC}"; then
        STEP=0
    fi
    PREV="${cur}"
    PREVC="${c}"
    sleep "${POLL}"
    STEP=$((STEP + POLL))
}

round() {
    local tgt="$1" cur

    is_done "${tgt}" && return 1
    cur="$(pend)"
    if bwait "${cur}"; then
        wait_row
        sleep "${POLL}"
        return 0
    fi
    advance "${cur}"
    return 0
}

# 0 窗口结束时目标仍未达成；1 目标已达成。
# 窗口走满才是停滞（0）。走到 MAX 仍在推进的启动只是慢，不能按卡死
# 判负——aarch64 TCG 的图形目标 407 秒才达成，而它在 333→373 秒之间
# 的作业表逐字不变。慢启动单独报一行，判定权交给开机腿自己的等待上限。
watch() {
    local tgt="$1" hard

    hard=$(( $(now) + MAX ))
    while [ "${STEP}" -lt "${WIN}" ] && [ "$(now)" -lt "${hard}" ]; do
        round "${tgt}" || return 1
    done
    IDLE="${STEP}"
    verdict "${tgt}" "${STEP}"
}

rep_tgt() {
    local tgt="$1" reason="$2" act sub up

    act="$(show "${tgt}" ActiveState)"
    sub="$(show "${tgt}" SubState)"
    up="$(now)"
    put "AIRYMAX-BOOT-STUCK target=${tgt} active=${act}" \
        "sub=${sub} uptime=${up}s idle=${IDLE}s churn=${CHURN}" \
        "reason=${reason}"
}

rep_slow() {
    local tgt="$1" act sub up n

    act="$(show "${tgt}" ActiveState)"
    sub="$(show "${tgt}" SubState)"
    up="$(now)"
    n="$(pend | wc -l)"
    put "AIRYMAX-BOOT-SLOW target=${tgt} active=${act}" \
        "sub=${sub} uptime=${up}s idle=${IDLE}s jobs=${n}" \
        "reason=cap cap=${MAX}s"
}

rep_jobs() {
    local lines=() i=0 job unit typ st

    mapfile -t lines < <(pend)
    put "AIRYMAX-BOOT-JOBS n=${#lines[@]}"
    while [ "${i}" -lt "${#lines[@]}" ] && [ "${i}" -lt "${JTOT}" ]; do
        read -r job unit typ st <<<"${lines[i]}"
        put "AIRYMAX-BOOT-JOB unit=${unit} type=${typ} state=${st}" \
            "job=${job}"
        i=$((i + 1))
    done
}

rep_unit() {
    local u="$1" act sub pid res

    act="$(show "${u}" ActiveState)"
    sub="$(show "${u}" SubState)"
    pid="$(show "${u}" MainPID)"
    res="$(show "${u}" Result)"
    put "AIRYMAX-BOOT-UNIT unit=${u} active=${act}" \
        "sub=${sub} pid=${pid} result=${res}"
}

# 单个证据文件的尾部。读不到就跳过：证据段允许缺省，观测者不能因为
# 取证变成新的卡点。
dm_tail() {
    local tag="$1" path="$2" out=''

    [ -r "${path}" ] || return 0
    out="$(timeout "${JTIMEOUT}" tail -n "${DMTAIL}" "${path}" 2>/dev/null)" ||
        out=''
    puts "AIRYMAX-BOOT-DM ${tag}" <<<"${out}"
}

# 最近一次崩溃的登记。解析需要 libelf；缺它时 coredumpctl 仍给出进程、
# 信号与时间，足以判断是同一处反复崩还是每次不同。没有 coredumpctl 的
# 系统直接跳过。
dm_core() {
    local out=''

    command -v coredumpctl >/dev/null 2>&1 || return 0
    out="$(timeout "${JTIMEOUT}" coredumpctl info -n 1 lightdm 2>/dev/null)" ||
        out=''
    puts "AIRYMAX-BOOT-DM core" <<<"${out}"
}

# 崩溃栈的符号化。openEuler 的 systemd-coredump 编译时未带 libelf，
# coredumpctl info 只余寄存器快照，串口上反复出现 "elfutils disabled"，
# 装 elfutils 包也解不出函数名。镜像里同一套 elfutils 提供 eu-stack，它
# 自己读 core，不经过 coredumpctl 的解析路径；取最近一次 lightdm 的 core
# 交给它，帧名与模块偏移才是可定位的那份证据。导出与解栈各自限时，解不出
# 就整段跳过：取证不得变成新的卡点。
dm_dump() {
    command -v eu-stack >/dev/null 2>&1 || return 1
    command -v coredumpctl >/dev/null 2>&1 || return 1
    timeout "${JTIMEOUT}" coredumpctl dump -n 1 lightdm \
        --output="${DMCORE}" >/dev/null 2>&1 || :
    [ -s "${DMCORE}" ]
}

dm_sym() {
    timeout "${JTIMEOUT}" eu-stack -e "${DMBIN}" -c "${DMCORE}" 2>&1 || :
}

dm_stack() {
    local out=''

    dm_dump || return 0
    out="$(dm_sym)"
    rm -f "${DMCORE}" 2>/dev/null || :
    puts "AIRYMAX-BOOT-DM frame" <<<"$(printf '%s\n' "${out}" |
        head -n "${DMTAIL}")"
}

# lightdm 的单元状态与四份落盘证据。二进制缺席（最小安装、TUI 剖面）时
# 整段静默：此时「没有显示管理器」是已知事实，不必逐文件报缺失。
rep_dm() {
    local u=lightdm.service

    [ -e "${DMBIN}" ] || return 0
    put "AIRYMAX-BOOT-DM unit=${u} active=$(show "${u}" ActiveState)" \
        "sub=$(show "${u}" SubState) result=$(show "${u}" Result)" \
        "restarts=$(show "${u}" NRestarts)"
    dm_tail lightdm "${DMLOG}/lightdm.log"
    dm_tail greeter "${DMLOG}/seat0-greeter.log"
    dm_tail xserver "${DMLOG}/x-0.log"
    dm_tail xwrap "${DMRUN}/xserver.log"
    dm_core
    dm_stack
}

# journal 末尾若干行：阻塞前的最后一句往往就是卡点所在。整条命令限时，
# 读不到（无权限、journald 未起、超时）即跳过——证据段可缺省，观测者
# 不能因为取证而变成新的卡点。
rep_last() {
    local out=''

    out="$(timeout "${JTIMEOUT}" journalctl -b -n "${TAIL}" --no-pager \
        -o short-monotonic 2>/dev/null)" || out=''
    puts "AIRYMAX-BOOT-LAST" <<<"${out}"
}

# 九阶段走到第几步。取中文行（logger -t airymax-boot）而不是各单元的 stdout
# 行：两者的序号、token 与关键值逐字相同，而中文行恰好每阶段每开机一条，
# 不会被单元的 stdout 重复计入。阶段行的形状是 `[ 5/9 ] 名称  token ...`，
# 前三个字段是界符，名称与 token 依次落在第四、第五个字段。
#
# 一行都没有同样是事实：seen=0 说明开机在第一个阶段之前就停了。命令本身
# 失败（无权限、journald 未起）则整段跳过，观测者不得因取证而制造新的失败。
#
# 停在最后一步多久，要与「现在」同源才读得出来：起始行与心跳行自带
# up=<开机秒数>，本段把最后一个 up= 原样带出，并按同一个开机时钟算出
# stall=<离最后一行的秒数>。两个读数都不经过墙钟，NTP 校时不会把停滞时长
# 算成负数或天文数字。结论行（ok/FAIL）不带 up=，此时 stall= 是「结论之后
# 再没有阶段行」的时长，与 wait 行的小 stall 合起来正好区分「还在跑」与
# 「已经不出声」。
#
# 求和与停滞分开：行扫描只认阶段行本身，读数与算术各归一处。两件事混在
# 一段里时判定点叠成十一层，改动任何一侧都要重读整段 awk。
_stage_sum() {
    awk '
    $1 == "[" && $2 ~ /^[0-9]+\/[0-9]+$/ && NF >= 5 {
        split($2, seq, "/")
        seen[seq[1]] = 1
        total = seq[2]
        last = seq[1]
        tok = $5
    }
    END {
        n = 0
        for (id in seen) n++
        if (n == 0) {
            print "seen=0 last=0 token=none"
            exit
        }
        printf "seen=%d/%s last=%s token=%s\n", n, total, last, tok
    }'
}

# 停滞时长：取全部阶段行里最后一个 up=<秒>，原样带出并按开机时钟算出停滞
# 秒数；时钟读不到时只留 up=，早于起始时刻的差值按 0 处理，不拿负数或 0
# 冒充「刚刚还在推进」。
stall_hit() {
    printf '%s\n' "$1" | grep -o 'up=[0-9][0-9]*s' | tail -n 1
}

stall_now() {
    local s=''

    s="$(cut -d. -f1 /proc/uptime 2>/dev/null)" || s=''
    printf '%s' "${s}"
}

stall_gap() {
    local gap=$(($1 - $2))

    [ "${gap}" -ge 0 ] || gap=0
    printf '%s' "${gap}"
}

_stall() {
    local hit='' now='' at=''

    hit="$(stall_hit "$1")" || return 0
    [ -n "${hit}" ] || return 0
    now="$(stall_now)"
    printf ' %s' "${hit}"
    [ -n "${now}" ] || return 0
    at="${hit#up=}"
    at="${at%s}"
    printf ' stall=%ds' "$(stall_gap "${now}" "${at}")"
}

rep_stage() {
    local out='' sum='' st=''

    out="$(timeout "${JTIMEOUT}" journalctl -b -t airymax-boot --no-pager \
        -o cat 2>/dev/null)" || return 0
    sum="$(printf '%s\n' "${out}" | _stage_sum)"
    [ -n "${sum}" ] || return 0
    st="$(_stall "${out}")"
    put "AIRYMAX-BOOT-STAGE ${sum}${st}"
    return 0
}

rep_fail() {
    local n=''

    n="$(systemctl list-units --failed --no-legend --plain --no-pager \
        2>/dev/null | awk 'NF { c++ } END { print c + 0 }')" || n=0
    put "AIRYMAX-BOOT-FAILED n=${n:-0}"
}

rep_console() {
    local act=''

    act="$(tr ' ' ',' <"${ACTIVE}" 2>/dev/null)" || act=''
    put "AIRYMAX-BOOT-CONSOLE active=${act:-unknown}"
}

rep_cmd() {
    local cmd=''

    cmd="$(< /proc/cmdline)" || cmd=''
    put "AIRYMAX-BOOT-CMDLINE argv=\"${cmd:-unknown}\""
}

# 登录管理器是否在跑。display-manager.service 是 enable 之后得到的别名，
# 别名缺失（管理器只是被手工拉起过）时退回具体单元名，两者任一在跑即算。
dm_live() {
    is_done display-manager.service || is_done lightdm.service
}

# 0.0.4 起的命令行不再带 rhgb，plymouth 单元也不参与启动：阶段行与卡点
# 报告写进 /dev/console 即直落 VT，屏幕上是逐行的「哪一步、等了多久、哪条
# 作业还挂着」。本函数只为仍带着旧参数的升级机器保留：那里启动画面会盖住
# 控制台输出，判定卡点后先收起画面，已写下的事实才看得见。plymouth 缺席
# （无图形剖面、最小安装）或未运行（已被 plymouth.enable=0 关掉）时无事
# 可做。
unveil() {
    command -v plymouth >/dev/null 2>&1 && plymouth --ping 2>/dev/null ||
        return 0
    plymouth --hide-splash >/dev/null 2>&1 || :
}

# 观测结果到卡点原因的映射：空串表示健康（目标达成且会话面在跑）。
reason_of() {
    local tgt="$1" rc="$2"

    if [ "${rc}" -eq 2 ]; then
        printf cap
    elif [ "${rc}" -ne 1 ]; then
        printf unreached
    elif [ "${tgt}" = graphical.target ] && ! dm_live; then
        printf nodm
    fi
}

run_watch() {
    watch "$1" && WATCH_RC=0 || WATCH_RC=$?
}

report_rc() {
    local tgt="$1" rc="$2" reason="$3" first="$4"

    unveil
    if [ "${rc}" -eq 2 ]; then
        rep_slow "${tgt}"
    else
        rep_tgt "${tgt}" "${reason}"
    fi
    rep_jobs
    if [ -n "${first}" ]; then
        rep_unit "${first}"
    fi
    rep_unit "${tgt}"
    rep_dm
    rep_stage
    rep_last
    rep_fail
    rep_console
    rep_cmd
    put "AIRYMAX-BOOT-HINT cmd=\"systemctl list-jobs;" \
        "systemctl status ${first:-${tgt}}\""
}

main() {
    local tgt reason first

    tgt="$(def_tgt)"
    run_watch "${tgt}"
    reason="$(reason_of "${tgt}" "${WATCH_RC}")"
    [ -n "${reason}" ] || return 0
    first="$(pend | awk 'NR == 1 { print $2 }')"
    report_rc "${tgt}" "${WATCH_RC}" "${reason}" "${first}"
}

main "$@"
