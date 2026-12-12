# 可观测性总体设计

> **子仓**：`system/`
> **范围**：monitoring + obs（token / mem / perf / ebpf）
> **设计文档**：`docs/docs-linux/10-architecture/07-directory-structure.md` §4.7

Copyright (c) 2025-2026 SPHARX Ltd. All Rights Reserved.

License: GPL-2.0-only

---

## 1. 设计目标

system 子仓的可观测性分两层：内核把计量与故障发布成只读节点，用户态
工具按节点取数、渲染与编排。两层之间只有节点名这一份契约。

| 入口 | 源码 | 数据源 |
|------|------|--------|
| `airy-token` | `obs/token/airy_token.c` | `/proc/airy/agents/<id>/token_stats`、`/dev/airy_token` |
| `airy-mem` | `obs/mem/airy_mem.c` | `/proc/airy/agents/<id>/memory_stats`、`/dev/airy_mem` |
| `airy-perf` | `obs/perf/airy_perf.c` | 上游 `perf` 的 stat/record/report |
| `airy-probe` | `obs/ebpf/airy_probe.c` | eBPF 十程序：四边界入口/返回与两个追踪点 |
| `airymaxmon` | `monitoring/airymaxmon.c` | `/proc/airy/fault_log`、`/sys/airy/ipc/stats`、`/sys/airy/sched/stats` |

`obs/common/obs_view.c` 承担「键: 值」逐行文本的解析与 JSON 渲染：字段
集合按内核顺序透出，工具侧不再各抄一份。

## 2. 内核观测面

| 节点 | 内容 | 权限 |
|------|------|------|
| `/proc/airy/fault_log` | 首行 `pending`/`lost`，其后每行 `序号 Agent 故障码 时间戳` | 0444 |
| `/proc/airy/agents/<id>/token_stats` | token 计量快照 | 0444 |
| `/proc/airy/agents/<id>/memory_stats` | 内存计量快照 | 0444 |
| `/sys/airy/ipc/stats` | 快慢路径命中、`error`、`backpressure`、`fast_ratio_pct` | 0444 |
| `/sys/airy/sched/stats` | `total` 与按策略分派计数 | 0444 |
| `/sys/airy/{sec,superv,daemons,events,log,version}` | 安全、监督、守护、事件、日志与版本 | 0444 |

内核从未发布 `/proc/airy/status`。0.0.5 之前本文件与 `airymaxmon`、`agentctl`
按该名编写，现按上表的真实节点订正。

## 3. 数据流

```
┌──────────────────────────────────────────────┐
│ 内核 kernel/kernel/obs/                       │
│   fault_log、agents/<id>/{token,memory}_stats │
│   sys/airy/{ipc,sched,sec,superv,...}         │
└───────────────────┬──────────────────────────┘
                    │ 只读节点
                    ▼
┌──────────────────────────────────────────────┐
│ 用户态取数                                    │
│   airy-token  airy-mem  airy-perf  airy-probe │
│   airymaxmon                                  │
└───────────────────┬──────────────────────────┘
                    │
                    ▼
        终端输出 / JSON 行 / CSV
```

## 4. 关键指标定义

| 指标 | 类型 | 来源 | 说明 |
|------|------|------|------|
| `fault_pending` | gauge | `/proc/airy/fault_log` 首行 | 待 `macro_d` 消费的故障事件数 |
| `fault_lost` | counter | 同上 | A-UEF 环丢弃的事件数，非零即 CRITICAL |
| `ipc_error` | counter | `/sys/airy/ipc/stats` | 快慢路径失败次数 |
| `ipc_backpressure` | counter | 同上 | 邮箱满导致的背压次数 |
| `ipc_fast_pct` | gauge | 同上 | 快路径命中占全部命中的百分比 |
| `sched_total` | counter | `/sys/airy/sched/stats` | 调度分派总数，另附按策略计数 |
| token / memory 计量 | per-Agent | `/proc/airy/agents/<id>/*` | 由 `airy-token`、`airy-mem` 读取 |

## 5. [SC] 依赖

| [SC] 头文件 | 用途 |
|-------------|------|
| `error.h` | 故障码常量（AIRY_FAULT_*） |
| `token.h` | token 计量与预算 ioctl |
| `memory_types.h` | 内存层级（AIRY_MEM_*） |
| `ipc.h` | A-IPC 消息头与 magic |

## 6. IRON-9 同源关系

| 层级 | 实体 | 说明 |
|------|------|------|
| `[SC]` | 故障码 / IPC magic / 计量头 | 与 agentrt 共享 |
| `[IND]` | token、mem、perf、ebpf、airymaxmon 实现 | agent-linux 专属 |

## 7. 当前实现状态

下列五个入口在本仓内都有源码与 CMake 目标：

- `airy-token`：token 快照读取、预算与报告写入
- `airy-mem`：内存计量快照读取
- `airy-perf`：`perf` 的 stat/record/report 编排，stat 落 CSV
- `airy-probe`：eBPF 十程序加载，事件按 JSON 行输出
- `airymaxmon`：每秒一行汇总故障环、IPC 与调度

尚未交付、仓库内也没有对应目录：Prometheus 导出、OTLP 上报、结构化
JSON 日志、心跳检查、现场快照。它们属后续版本，本文件不再写成已有
组件。

## 8. 变更历史

| 版本 | 日期 | 变更 |
|------|------|------|
| 0.1.1 | 2026-07-20 | 初始设计文档；airymaxmon 最小可编译实现 |
| 0.1.1 | 2026-12-12 | 按真实节点重写：去掉未发布的 `/proc/airy/status` 与不存在的组件目录 |
