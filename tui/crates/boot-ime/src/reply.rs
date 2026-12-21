// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// boot-ime 的应答帧
//
// 请求只有六种消息（见 ipc.rs），应答也只有四种结果：idle、composing、
// commit、closed。它们与 session.rs 的 Effect 一一对应，区别只在候选：
// 状态机里是 Candidate（带拼音与词频），线上只传文本——界面要画的是字，
// 不是排序依据；把拼音与词频发过去只会让两端的字段表各长一截。
//
// 应答与请求共用 session 与 seq：客户端按 seq 把应答对回请求，重放帧的
// 应答沿用原序号。这样一次断连重连之后，客户端不需要自己维护一张
// 「哪些按键已确认」的表，序号就是那张表。
//
// 与请求一样受 64 KiB 单行边界约束：候选最多 LIMIT 条，单条文本来自词典
// 的 255 字节上限，正常组合远小于边界；超过边界一律判错，不截断。
//
// SSoT: 0.0.5 方案 §14.6；本 crate 的 SPEC.md §5.2。
// ===========================================================================

//! 守护应答的帧模型与编解码。

use core::fmt;
use std::io::{BufRead, Write};

use crate::ipc::{read_line, IpcError, MAX_FRAME};
use crate::session::{Effect, LIMIT};

/// 一条应答；`session` 与 `seq` 原样取自触发它的请求。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reply {
    /// 会话标识，不得为空。
    pub session: String,
    /// 对应的请求序号；重放帧的应答沿用原序号。
    pub seq: u64,
    /// 状态推进结果。
    pub outcome: Outcome,
}

/// 状态推进结果；与 [`Effect`] 一一对应，候选只保留文本。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// 重放、空提交或状态未变。
    Idle,
    /// 组合串与当前候选。
    Composing {
        /// 当前全拼串。
        keys: String,
        /// 候选文本，最多 [`LIMIT`] 条。
        candidates: Vec<String>,
        /// 选中项下标。
        picked: usize,
    },
    /// 已提交的文本。
    Commit(String),
    /// 会话已关闭。
    Closed,
}

impl Reply {
    /// 由会话标识、序号与结果构造。
    pub fn new(session: impl Into<String>, seq: u64, outcome: Outcome) -> Self {
        Self {
            session: session.into(),
            seq,
            outcome,
        }
    }

    /// 把状态机的一次推进结果转成应答。
    pub fn of(session: &str, seq: u64, effect: &Effect) -> Self {
        let outcome = match effect {
            Effect::Idle => Outcome::Idle,
            Effect::Composing {
                keys,
                candidates,
                picked,
            } => Outcome::Composing {
                keys: keys.clone(),
                candidates: candidates
                    .iter()
                    .map(|candidate| candidate.text.clone())
                    .collect(),
                picked: *picked,
            },
            Effect::Commit(text) => Outcome::Commit(text.clone()),
            Effect::Closed => Outcome::Closed,
        };
        Self::new(session, seq, outcome)
    }

    /// 解析一行；超长、空会话与未知结果都拒绝。
    pub fn parse(line: &str) -> Result<Self, IpcError> {
        let text = line.trim_end();
        if text.len() > MAX_FRAME {
            return Err(IpcError::Long);
        }
        let wire: Wire = serde_json::from_str(text).map_err(|_| IpcError::Json)?;
        wire.into_reply()
    }

    /// 序列化为单行 JSON；超过上限或字段不自洽时拒绝。
    pub fn encode(&self) -> Result<String, IpcError> {
        if self.session.is_empty() {
            return Err(IpcError::Empty);
        }
        let wire = Wire::of(self)?;
        let line = serde_json::to_string(&wire).map_err(|_| IpcError::Json)?;
        if line.len() > MAX_FRAME {
            Err(IpcError::Long)
        } else {
            Ok(line)
        }
    }
}

/// 从字节流读一行并解析；EOF 返回 [`IpcError::Eof`]。
pub fn read<R: BufRead>(source: &mut R) -> Result<Reply, IpcError> {
    Reply::parse(&read_line(source)?)
}

/// 写一行 JSON；写完立即刷新。
pub fn write<W: Write>(sink: &mut W, reply: &Reply) -> Result<(), IpcError> {
    let line = reply.encode()?;
    sink.write_all(line.as_bytes()).map_err(IpcError::Io)?;
    sink.write_all(b"\n").map_err(IpcError::Io)?;
    sink.flush().map_err(IpcError::Io)
}

impl fmt::Display for Outcome {
    /// 供日志使用：只给结果名，不带候选内容。
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Idle => "idle",
            Self::Composing { .. } => "composing",
            Self::Commit(_) => "commit",
            Self::Closed => "closed",
        };
        out.write_str(name)
    }
}

/// 线格式；`reply` 是结果判别名，其余字段按结果出现。
#[derive(serde::Deserialize, serde::Serialize)]
struct Wire {
    session: String,
    seq: u64,
    reply: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    keys: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    candidates: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    picked: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
}

impl Wire {
    /// 由应答生成线格式，并在序列化前校验字段自洽。
    fn of(reply: &Reply) -> Result<Self, IpcError> {
        let mut wire = Self {
            session: reply.session.clone(),
            seq: reply.seq,
            reply: reply.outcome.to_string(),
            keys: None,
            candidates: None,
            picked: None,
            text: None,
        };
        match &reply.outcome {
            Outcome::Idle | Outcome::Closed => {}
            Outcome::Composing {
                keys,
                candidates,
                picked,
            } => wire.compose(keys, candidates, *picked)?,
            Outcome::Commit(text) => wire.text = Some(text.clone()),
        }
        Ok(wire)
    }

    /// 填组合态载荷；候选条数与选中下标越界即拒绝。
    fn compose(
        &mut self,
        keys: &str,
        candidates: &[String],
        picked: usize,
    ) -> Result<(), IpcError> {
        if candidates.len() > LIMIT || !in_range(picked, candidates.len()) {
            return Err(IpcError::Json);
        }
        self.keys = Some(keys.to_string());
        self.candidates = Some(candidates.to_vec());
        self.picked = Some(u8::try_from(picked).map_err(|_| IpcError::Json)?);
        Ok(())
    }

    /// 校验判别名与附加字段后转成应答。
    fn into_reply(self) -> Result<Reply, IpcError> {
        if self.session.is_empty() {
            return Err(IpcError::Empty);
        }
        let outcome = self.outcome()?;
        Ok(Reply {
            session: self.session,
            seq: self.seq,
            outcome,
        })
    }

    /// 按判别名分派；`idle` 与 `closed` 要求无载荷，其余交给对应校验。
    fn outcome(&self) -> Result<Outcome, IpcError> {
        HANDLERS
            .iter()
            .find_map(|&(name, act)| (name == self.reply.as_str()).then_some(act))
            .map_or(Err(IpcError::Json), |act| act(self))
    }

    /// `idle` 结果不得带任何载荷。
    fn idle(&self) -> Result<Outcome, IpcError> {
        plain(self).then_some(Outcome::Idle).ok_or(IpcError::Json)
    }

    /// `closed` 结果不得带任何载荷。
    fn closed(&self) -> Result<Outcome, IpcError> {
        plain(self).then_some(Outcome::Closed).ok_or(IpcError::Json)
    }

    /// `composing` 必须同时给出组合串、候选与下标，且不得带 `text`。
    fn composing(&self) -> Result<Outcome, IpcError> {
        let (Some(keys), Some(candidates), Some(picked)) = (
            self.keys.as_ref(),
            self.candidates.as_ref(),
            self.picked.as_ref(),
        ) else {
            return Err(IpcError::Json);
        };
        if self.text.is_some()
            || candidates.len() > LIMIT
            || !in_range(usize::from(*picked), candidates.len())
        {
            return Err(IpcError::Json);
        }
        Ok(Outcome::Composing {
            keys: keys.clone(),
            candidates: candidates.clone(),
            picked: usize::from(*picked),
        })
    }

    /// `commit` 只带 `text`；候选相关字段一个都不许出现。
    fn commit(&self) -> Result<Outcome, IpcError> {
        let Some(text) = self.text.as_ref() else {
            return Err(IpcError::Json);
        };
        if self.keys.is_some() || self.candidates.is_some() || self.picked.is_some() {
            return Err(IpcError::Json);
        }
        Ok(Outcome::Commit(text.clone()))
    }
}

type OutcomeStep = fn(&Wire) -> Result<Outcome, IpcError>;

const HANDLERS: [(&str, OutcomeStep); 4] = [
    ("idle", Wire::idle),
    ("closed", Wire::closed),
    ("composing", Wire::composing),
    ("commit", Wire::commit),
];

/// 无附加字段的结果：`idle` 与 `closed` 不得带任何载荷。
fn plain(wire: &Wire) -> bool {
    wire.keys.is_none() && wire.candidates.is_none() && wire.picked.is_none() && wire.text.is_none()
}

/// 选中下标必须落在候选范围内；空候选只有 0 合法。
fn in_range(picked: usize, len: usize) -> bool {
    if len == 0 {
        picked == 0
    } else {
        picked < len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rank::Candidate;
    use crate::session::Effect;

    fn composing() -> Effect {
        Effect::Composing {
            keys: "zh".to_string(),
            candidates: vec![
                Candidate {
                    text: "中".to_string(),
                    pinyin: "zhong".to_string(),
                    freq: 900,
                },
                Candidate {
                    text: "钟".to_string(),
                    pinyin: "zhong".to_string(),
                    freq: 400,
                },
            ],
            picked: 1,
        }
    }

    #[test]
    fn outcomes_roundtrip() {
        for effect in [
            Effect::Idle,
            composing(),
            Effect::Commit("中".to_string()),
            Effect::Closed,
        ] {
            let reply = Reply::of("s-1", 7, &effect);
            let line = reply.encode().expect("可编码");
            assert_eq!(Reply::parse(&line).expect("可解析"), reply);
        }
    }

    #[test]
    fn composing_carries_text_only() {
        let reply = Reply::of("s-1", 2, &composing());
        let line = reply.encode().expect("可编码");
        assert!(line.contains("\"candidates\":[\"中\",\"钟\"]"));
        assert!(!line.contains("zhong"));
        assert!(!line.contains("freq"));
    }

    #[test]
    fn empty_session_is_rejected() {
        let reply = Reply::new("", 1, Outcome::Idle);
        assert!(matches!(reply.encode(), Err(IpcError::Empty)));
    }

    #[test]
    fn unknown_outcome_is_rejected() {
        let line = r#"{"session":"s-1","seq":1,"reply":"preedit"}"#;
        assert!(matches!(Reply::parse(line), Err(IpcError::Json)));
    }

    #[test]
    fn missing_candidates_is_rejected() {
        let line = r#"{"session":"s-1","seq":1,"reply":"composing","keys":"zh","picked":0}"#;
        assert!(matches!(Reply::parse(line), Err(IpcError::Json)));
    }

    #[test]
    fn picked_out_of_range_is_rejected() {
        let line = r#"{"session":"s-1","seq":1,"reply":"composing","keys":"z","candidates":["中"],"picked":1}"#;
        assert!(matches!(Reply::parse(line), Err(IpcError::Json)));
    }

    #[test]
    fn idle_with_payload_is_rejected() {
        let line = r#"{"session":"s-1","seq":1,"reply":"idle","text":"中"}"#;
        assert!(matches!(Reply::parse(line), Err(IpcError::Json)));
    }

    #[test]
    fn overlong_line_is_rejected() {
        let line = "x".repeat(MAX_FRAME + 1);
        assert!(matches!(Reply::parse(&line), Err(IpcError::Long)));
    }
}
