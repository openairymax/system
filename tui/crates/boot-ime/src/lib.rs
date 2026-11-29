// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// AirymaxOS 输入法引擎（boot-ime）
//
// 承载拼音切分、候选生成与排序，以及 AIRYIME1 词典的加载与校验。
// N-03 落地词典、检索、排序、JSON Lines 协议与会话状态机五块；C3-01 补上
// 守护入口与应答帧，使 `/run/airy/ime.sock` 上有一条可独立重启的会话。
// 词典字节格式与线上契约的权威说明在本 crate 的 SPEC.md；重放的发起方
// 仍是 boot-tui，本 crate 只负责解析、排序、状态推进与按连接建会话。
// ===========================================================================

//! 引导期 TUI 输入法引擎的公共接口。

pub mod daemon;
pub mod dict;
pub mod ipc;
pub mod lookup;
pub mod rank;
pub mod reply;
pub mod session;

pub use daemon::{Daemon, SOCKET};
pub use dict::{build, crc32, Dictionary, Entry, LoadError, MAGIC, VERSION};
pub use ipc::{Frame, IpcError, Msg, MAX_FRAME, RECOVER_MS, REPLAY, SLOW_MS};
pub use lookup::search;
pub use rank::{rank, Candidate};
pub use reply::{Outcome, Reply};
pub use session::{Effect, SessError, Session, LIMIT};
