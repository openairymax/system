# SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
# SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
#
# AirymaxOS 配置校验（airymaxos-config-check）
#
# sysctl、/etc/agentrt、systemd drop-in 与用户级配置共用一套错误码与结果
# 结构；四模式与三时机（首启、升级、手动）走同一个入口，避免判定各写一套。

"""AirymaxOS configuration validation (CA-046)."""

__all__ = ["cli"]
