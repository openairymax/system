// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 四路同语义输入的契约形状（AC-B5、KD-15）
//
// 本文件只做契约侧的形状检查，不再把同一份 `format!` 模板复制四遍再去
// 做等值循环——那只能证明模板等于模板：
//   1. 四条 `airy.intent/1` 都必须可解析、通过接入侧预检，且载着同一份
//      文本载荷、同一会话模式与同一组约束；
//   2. 允许逐路不同的键恰好是 §17.19.11 列出的六个通道属性（source、
//      trust、principal、trace_id、ts、session.id）；去掉它们之后只剩
//      schema、payload、constraints 与 session.mode。
//
// 真正驱动四条通道（Decoder + 输入法、Reply::heard、真 socket、逐行读取
// 器）并逐字段比较语义三字段的用例在 boot-tui 的 parity 测试里：本 crate
// 不认识适配器，也不应为比对而反向依赖它们。
//
// SSoT: 0.0.5 方案 §17.19.11；30-interfaces/11-input-ingress.md §2.1、§4.1、§9。
// ===========================================================================

//! 四路同语义输入的契约形状检查。

use intent::{Intent, PayloadKind, SessionMode, SourceKind, TraceId, SCHEMA};
use serde_json::Value;

/// 契约 §17.19.11 的通道属性：四路可以各自不同。判据写六个名字，落到线
/// 上恰好是五条路径——`principal` 在契约里位于 `trust` 之下，随整块豁免。
const EXEMPT: [&str; 5] = ["source", "trust", "trace_id", "ts", "session.id"];

/// `trust` 之下的 `principal` 与 `level` 同属通道自身，单独钉住防止漏掉。
const NESTED: &str = "trust.principal";

/// 一条通道的元数据；六项取值逐路不同。
struct Route {
    trace: &'static str,
    ts: &'static str,
    kind: &'static str,
    level: &'static str,
    principal: &'static str,
    session: &'static str,
}

const ROUTES: [Route; 4] = [
    Route {
        trace: "9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b40",
        ts: "2026-11-19T10:00:00+08:00",
        kind: "keyboard",
        level: "T0",
        principal: "console",
        session: "s-key",
    },
    Route {
        trace: "9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b41",
        ts: "2026-11-19T10:00:01+08:00",
        kind: "voice",
        level: "T0",
        principal: "console",
        session: "s-voice",
    },
    Route {
        trace: "9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b42",
        ts: "2026-11-19T10:00:02+08:00",
        kind: "api",
        level: "T1",
        principal: "uid:1000",
        session: "s-api",
    },
    Route {
        trace: "9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b43",
        ts: "2026-11-19T10:00:03+08:00",
        kind: "batch",
        level: "T3",
        principal: "svc:batch",
        session: "s-batch",
    },
];

/// 四路共用的文本载荷；也是同一句话归一后应有的值。
const UTTERANCE: &str = "查看磁盘使用情况";

/// 构造一行 `airy.intent/1`；载荷与约束四条路完全一致。
fn line(route: &Route) -> String {
    format!(
        concat!(
            r#"{{"schema":"airy.intent/1","trace_id":"{trace}","ts":"{ts}","#,
            r#""source":{{"kind":"{kind}","device":"local"}},"#,
            r#""trust":{{"level":"{level}","principal":"{principal}"}},"#,
            r#""session":{{"mode":"tui","id":"{id}"}},"#,
            r#""payload":{{"kind":"text","text":"{text}","lang":"zh-CN"}},"#,
            r#""constraints":{{"deadline_ms":5000,"deny":["disk.format"]}}}}"#,
        ),
        trace = route.trace,
        ts = route.ts,
        kind = route.kind,
        level = route.level,
        principal = route.principal,
        id = route.session,
        text = UTTERANCE,
    )
}

/// 按点分路径取字段；豁免清单里的每条路径都必须能在契约文本里找到。
fn find<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(value, |at, part| at.get(part))
}

/// 去掉通道属性，只留契约要求在四路之间保持一致的字段。
fn strip(mut value: Value) -> Value {
    for key in EXEMPT {
        let mut parts = key.split('.');
        let head = parts.next().expect("键名非空");
        match parts.next() {
            None => {
                if let Some(map) = value.as_object_mut() {
                    map.remove(head);
                }
            }
            Some(tail) => {
                if let Some(map) = value.get_mut(head).and_then(Value::as_object_mut) {
                    map.remove(tail);
                }
            }
        }
    }
    value
}

/// 判据：四条通道的行都可解析、都通过预检，且载着同一份文本载荷、
/// 同一会话模式与同一组约束。
#[test]
fn four_envelopes_parse_and_pass_the_gate() {
    let mut kinds = Vec::new();
    let mut traces = Vec::new();
    for route in &ROUTES {
        let intent: Intent = serde_json::from_str(&line(route)).expect("四路都必须可解析");
        intent.check().expect("四路都必须通过预检");
        assert_eq!(intent.schema, SCHEMA, "契约标识必须是 airy.intent/1");
        assert_eq!(intent.payload.kind, PayloadKind::Text);
        assert_eq!(intent.payload.text.as_deref(), Some(UTTERANCE));
        assert_eq!(intent.payload.lang, "zh-CN");
        assert_eq!(intent.session.mode, SessionMode::Tui);
        assert_eq!(intent.constraints.deadline_ms, Some(5000));
        assert_eq!(intent.constraints.deny, ["disk.format"]);
        assert!(intent.constraints.allow.is_none(), "缺省不设白名单");
        assert_eq!(intent.trace_id.to_hex().len(), TraceId::HEX_LEN);
        kinds.push(intent.source.kind);
        traces.push(intent.trace_id);
    }
    assert_eq!(
        kinds,
        [
            SourceKind::Key,
            SourceKind::Voice,
            SourceKind::Api,
            SourceKind::Batch
        ],
        "四路各是各的来源"
    );
    for (at, trace) in traces.iter().enumerate() {
        for other in &traces[at + 1..] {
            assert_ne!(trace, other, "追踪号必须互异");
        }
    }
}

/// 判据：豁免集合恰好是这六个通道属性——判据里的六个名字、线上五条路径
/// 逐字钉住，`trust.principal` 也在其中；移除后只剩 schema、payload、
/// constraints 与 session.mode。
#[test]
fn the_exemption_is_exactly_the_six_channel_attributes() {
    assert_eq!(
        EXEMPT,
        ["source", "trust", "trace_id", "ts", "session.id"],
        "多一条或少一条路径都会改变四路的比对范围"
    );
    let raw: Value = serde_json::from_str(&line(&ROUTES[0])).expect("必须是合法 JSON");
    for key in EXEMPT {
        assert!(find(&raw, key).is_some(), "{key} 必须真实存在于契约里");
    }
    assert!(
        find(&raw, NESTED).is_some(),
        "principal 必须在 trust 之下，否则豁免口径落空"
    );
    let left = strip(raw);
    let object = left.as_object().expect("意图必须是对象");
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["constraints", "payload", "schema", "session"]);
    let session: Vec<&str> = left["session"]
        .as_object()
        .expect("会话必须是对象")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(session, ["mode"], "session.id 在豁免之列，mode 不在");
}
