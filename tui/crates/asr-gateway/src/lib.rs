// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// AirymaxOS 语音识别网关（asr-gateway）
//
// 承载模型可用性探测、识别会话与「模型缺失即显式 unavailable」的降级
// 语义。N-04 分四层落地：模型清单决定通道是否可用，设备租约决定能不能
// 独占采集，识别结果决定能否进入可编辑缓冲区，socket 协议把两者接到
// boot-tui 的 VoiceSource 上。C3-04 补齐守护入口与离线识别核心：门禁在
// 启动时一次判定，采集经 arecord 落 WAV，识别按模型内的模板取最近邻。
// ===========================================================================

//! 引导期 TUI 语音通路的公共接口。

mod asr;
mod capture;
pub mod daemon;
mod ipc;
mod lease;
mod recognize;
mod wav;

use core::fmt;

pub use asr::{AudioRef, Availability, Transcript};
pub use capture::{Manifest, Model, MANIFEST, MODEL};
pub use daemon::Daemon;
pub use ipc::{
    read_frame, write_answer, Answer, Failure, Frame, IpcError, Phase, Reply, Request, Session,
    Step, MAX_FRAME, SOCKET,
};
pub use lease::Lease;

/// 网关错误；每一种都对应状态栏上的确定取值。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AsrError {
    /// 清单或模型文件读不出来；表现为 `asr=unavailable`。
    Io,
    /// 清单不是合法 JSON 或缺字段。
    Json,
    /// 字段存在但取值不合法。
    Field,
    /// 实物字节数与清单不符。
    Size,
    /// 实物摘要与清单不符。
    Digest,
    /// 识别结果为空；表现为 `asr=empty`。
    Empty,
    /// 模型不可用（缺失或未通过校验）；表现为 `asr=unavailable`。
    NoModel,
    /// 录音设备打不开或不能加锁；表现为 `asr=unavailable`。
    Device,
    /// 采集或落盘失败；表现为 `asr=unavailable`。
    Capture,
    /// 本地套接字绑不上或接受连接失败；表现为 `asr=unavailable`。
    Socket,
    /// 录音设备被占用；表现为 `asr=busy`。
    Busy,
}

impl AsrError {
    /// 状态栏取值；降级状态的唯一来源，各处不得自造字符串。
    pub fn availability(&self) -> Availability {
        match self {
            Self::Empty => Availability::Empty,
            Self::Busy => Availability::Busy,
            _ => Availability::Unavailable,
        }
    }
}

impl fmt::Display for AsrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Io => "清单或模型不可读",
            Self::Json => "清单不是合法 JSON",
            Self::Field => "清单字段取值非法",
            Self::Size => "模型字节数与清单不符",
            Self::Digest => "模型摘要与清单不符",
            Self::Empty => "识别结果为空",
            Self::NoModel => "模型不可用",
            Self::Device => "录音设备不可用",
            Self::Capture => "语音采集失败",
            Self::Socket => "本地套接字不可用",
            Self::Busy => "录音设备忙",
        };
        f.write_str(text)
    }
}

impl std::error::Error for AsrError {}
