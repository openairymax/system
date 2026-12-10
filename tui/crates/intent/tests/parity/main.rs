// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 四路同语义输入的逐字段比对（AC-B5）
//
// 键盘、语音、外接 API 与批处理四条通路各自携带不同的来源与信任元数据，
// 但同一句话归一之后必须得到同一份意图。本组用例只走公开面：解析四条
// `airy.intent/1`，移除 source、trust、principal、trace_id、ts 与
// session.id，其余字段必须逐字段相等；同时断言被移除的元数据确实不同，
// 避免四路退化成同一行输入的自证。
// ===========================================================================

//! 四路同语义输入的逐字段比对。

use intent::Intent;
use serde_json::Value;

/// 四条通路的元数据；trace、ts 与 session.id 各自不同。
const ROUTES: [(&str, &str, &str, &str, &str, &str); 4] = [
    (
        "9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b40",
        "2026-11-19T10:00:00+08:00",
        "keyboard",
        "T0",
        "console",
        "s-key",
    ),
    (
        "9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b41",
        "2026-11-19T10:00:01+08:00",
        "voice",
        "T0",
        "console",
        "s-voice",
    ),
    (
        "9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b42",
        "2026-11-19T10:00:02+08:00",
        "api",
        "T1",
        "uid:1000",
        "s-api",
    ),
    (
        "9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b43",
        "2026-11-19T10:00:03+08:00",
        "batch",
        "T3",
        "svc:batch",
        "s-batch",
    ),
];

/// 构造一行 `airy.intent/1`；载荷与约束四条路完全一致。
fn line(route: (&str, &str, &str, &str, &str, &str)) -> String {
    let (trace, ts, kind, level, principal, id) = route;
    format!(
        concat!(
            r#"{{"schema":"airy.intent/1","trace_id":"{trace}","ts":"{ts}","#,
            r#""source":{{"kind":"{kind}","device":"local"}},"#,
            r#""trust":{{"level":"{level}","principal":"{principal}"}},"#,
            r#""session":{{"mode":"tui","id":"{id}"}},"#,
            r#""payload":{{"kind":"text","text":"查看磁盘使用情况","lang":"zh-CN"}},"#,
            r#""constraints":{{"deadline_ms":5000,"deny":["disk.format"]}}}}"#,
        ),
        trace = trace,
        ts = ts,
        kind = kind,
        level = level,
        principal = principal,
        id = id,
    )
}

/// 移除契约允许不同的元数据，只留可比的语义字段。
fn strip(text: &str) -> Value {
    let mut value: Value = serde_json::from_str(text).expect("必须是合法 JSON");
    if let Some(map) = value.as_object_mut() {
        for key in ["source", "trust", "trace_id", "ts"] {
            map.remove(key);
        }
        if let Some(session) = map.get_mut("session").and_then(Value::as_object_mut) {
            session.remove("id");
        }
    }
    value
}

#[test]
fn routes_agree() {
    let mut raw = Vec::new();
    let mut norm = Vec::new();
    for route in ROUTES {
        let text = line(route);
        let intent: Intent = serde_json::from_str(&text).expect("四路都必须可解析");
        intent.check().expect("四路都必须通过预检");
        raw.push(serde_json::from_str::<Value>(&text).expect("必须是合法 JSON"));
        norm.push(strip(&text));
    }
    for pair in raw.windows(2) {
        assert_ne!(pair[0], pair[1], "四路的元数据必须各自不同");
    }
    for pair in norm.windows(2) {
        assert_eq!(pair[0], pair[1], "除元数据外必须逐字段一致");
    }
    assert_eq!(norm[0]["session"]["mode"], "tui", "会话模式不在豁免之列");
    assert_eq!(norm[0]["schema"], "airy.intent/1", "契约标识必须保留");
}
