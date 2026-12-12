# airymaxmon — 实时监控守护进程

> **子仓**：`system/`
> **组件**：`monitoring/`
> **可编译入口**：`monitoring/airymaxmon.c` → `airymaxmon`
> **[SC] 依赖**：`kernel/include/uapi/linux/airymax/error.h`
> **设计文档**：`docs/docs-linux/10-architecture/07-directory-structure.md` §4.7

Copyright (c) 2025-2026 SPHARX Ltd. All Rights Reserved.

License: GPL-2.0-only

---

## 1. 设计目标

airymaxmon 是 AirymaxOS 的实时监控守护进程，提供：

- 每秒读取三个真实观测面：故障环 `/proc/airy/fault_log` 的
  `pending` 与 `lost`、`/sys/airy/ipc/stats` 的 `error`、
  `backpressure` 与 `fast_ratio_pct`、`/sys/airy/sched/stats` 的 `total`
- Agent 数按 `/proc/airy/agents` 下的条目计（目录由 token 计量在首个
  真实事件发生时创建）
- 健康度评估（HEALTHY / DEGRADED / CRITICAL / UNKNOWN）
- 故障码参考提示（基于 [SC] `error.h`）
- SIGINT / SIGTERM 优雅退出

## 2. 命令行接口

```
用法: airymaxmon [-h] [-v]

每秒汇总故障环、IPC 与调度观测面并打印一行状态。

选项:
  -h, --help     显示本帮助
  -v, --version  显示版本
```

## 3. 输出示例

```
airymaxmon v0.1.1 启动 — 间隔=1s 故障环=/proc/airy/fault_log
  IPC=/sys/airy/ipc/stats 调度=/sys/airy/sched/stats
[1784562248.123456789] iter=1 health=HEALTHY agents=3 fault_pending=0
  fault_lost=0 ipc_error=0 ipc_backpressure=0 ipc_fast_pct=97
  sched_total=1024
[1784562249.123456789] iter=2 health=DEGRADED agents=3 fault_pending=5
  fault_lost=0 ipc_error=0 ipc_backpressure=2 ipc_fast_pct=95
  sched_total=2048
  ↳ 故障参考: CAP_FORGED=0x1001 CAP_LEAK=0x1002 RING_CORRUPT=0x1003
  TIMEOUT=0x1004
```

（上例为排版折行，实际每次迭代输出一行。）如果 AirymaxOS 内核模块
未加载（`/proc/airy/fault_log` 不存在），每秒会输出错误信息但不退出：

```
[1784562248.123456789] airymaxmon: 读取 /proc/airy/fault_log 失败:
  No such file or directory
```

IPC 与调度两个观测面读不到时只把对应列置 -1，不打断主循环：任一
面缺失都说明内核模块状态异常，此时故障环的读数仍然有价值。

## 4. 健康度评估策略

| 条件 | 健康度 |
|------|--------|
| 故障环不可读（`pending < 0`） | UNKNOWN |
| `lost > 0`（A-UEF 环已丢事件） | CRITICAL |
| `pending > 0`（事件待取） | DEGRADED |
| `pending == 0` 且 `lost == 0` | HEALTHY |

丢事件比待取事件更严重：待取的还能被 `macro_d` 消费，丢掉的不再有
任何补取途径，因此 `lost` 优先判 CRITICAL。

## 5. 信号处理

| 信号 | 行为 |
|------|------|
| `SIGINT` (Ctrl+C) | 设置 `g_stop_flag`，主循环检测后退出 |
| `SIGTERM` | 同上 |
| `SIGPIPE` | 忽略（写入已关闭管道不中断） |

信号处理函数仅设置 `volatile sig_atomic_t` 标志，符合异步信号安全要求。

## 6. 构建与安装

### 6.1 构建

```bash
cd system
mkdir build && cd build
cmake ..
make
```

产物：`monitoring/airymaxmon`

### 6.2 安装

```bash
sudo make install
# 默认安装到 /usr/local/bin/airymaxmon
```

### 6.3 运行

```bash
# 前台运行
airymaxmon

# 后台运行（systemd unit 由 1.0.1 提供）
airymaxmon > /var/log/airy/airymaxmon.log 2>&1 &
```

## 7. IRON-9 同源关系

| 层级 | 实体 | 说明 |
|------|------|------|
| `[SC]` | `AIRY_FAULT_*` 故障码 | 与 agentrt 共享 |
| `[SC]` | `struct airy_task_sec` | Agent 安全上下文（参考） |
| `[IND]` | airymaxmon 实现本身 | agent-linux 专属 |

agentrt 用户态有对应的 `airyobservability` 工具（ecosystem/airyobservability），
两者通过 [SC] 共享故障码，但实现完全独立。

## 8. 后续路线

| 版本 | 计划 |
|------|------|
| 0.1.1 | 当前实现：每秒读取 + 健康度评估 + 信号退出 |
| 1.0.1 | 增加 Prometheus 指标导出（HTTP :9100/metrics） |
| 1.0.1 | 增加 OpenTelemetry 追踪上报 |
| 1.0.1 | 增加 systemd unit 与配置文件 |
| 1.0.1 | 增加 JSON / structured logging 输出模式 |

## 9. 变更历史

| 版本 | 日期 | 变更 |
|------|------|------|
| 0.1.1 | 2026-07-20 | 初始最小可编译实现：每秒读取 + 信号处理 + 健康度评估 |
| 0.1.1 | 2026-12-12 | 改读故障环、IPC 与调度三个真实节点；`/proc/airy/status` 内核从未发布 |
