// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// AirymaxOS 结构化意图模型（intent）
//
// 把键盘、语音与外接 API 三条通道的输入统一成同一种意图类型，使执行面
// 只面对一种输入。本 crate 是库，不产出可执行文件。公开面在 A-01 起
// 逐片填入：先立契约标识符与信任配对，再补载荷模型、校验与路由。
// ===========================================================================

//! 结构化意图模型的公共接口。

mod cancel;
mod refuse;
pub mod route;
mod schema;
mod session;
pub mod sha256;
mod status;
mod timeout;
mod trust;

pub use cancel::{Cancel, Cause};
pub use refuse::Refusal;
pub use route::{decide, Reason, Verdict};
pub use schema::{
    Approval, AudioRef, CheckError, Constraints, Expect, Intent, Payload, PayloadKind, Session,
    SessionMode, Source, Structured, TraceId, TraceIdError, TrustTag, SCHEMA,
};
pub use session::{Ledger, Refuse, SessionState, Unmatched, SEEN};
pub use status::FailKind;
pub use timeout::{Answer, Budget, Deadline};
pub use trust::{SourceKind, Trust};
