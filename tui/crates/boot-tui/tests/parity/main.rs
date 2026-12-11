// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 四路同语义输入的真驱动比对（AC-B5、KD-15）
//
// 四条通路各自驱动自己的实现，不再把同一份 `format!` 模板复制四遍：
//   * 键盘：终端字节经按键解码器定键，同一组字母送进输入法会话并提交；
//   * 语音：识别结果经 `Reply::heard` 转成文本、置信度与音频引用；
//   * 外接 API：Unix socket 上的一行，经适配器受理后取出结构化事件；
//   * 批处理：逐行读取器上的一行，经适配器解析后取出原始行。
//
// §17.19.11 把通道属性与语义分开：source、trust、principal、trace_id、ts
// 与 session.id 随通道而不同，逐路断言各自应有的取值；payload、
// constraints 与 session.mode 属于语义，归一后必须逐字段相等。键盘与语音
// 只产出文本，其余语义按契约模型的缺省值补齐——缺省值取自 `intent` 的
// 文档模型本身，不在测试里另写一份字段表。
//
// SSoT: 0.0.5 方案 §17.19.11；30-interfaces/11-input-ingress.md §2.1、§4.1、§9。
// ===========================================================================

//! 四路同语义输入的真驱动比对。

use std::io::{Cursor, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use asr_gateway::{AudioRef as GatewayAudio, Transcript};
use boot_ime::{build, Dictionary, Effect, Entry, Frame as ImeFrame, Msg, Session as Ime};
use boot_tui::input::{
    key_byte_of, trust_ok, Api, Batch, Decoder, InputSource, RawBody, RawEvent, Reject, SourceKind,
    TraceId, Trust, VoiceAsk, VoiceReply,
};
use intent::{CheckError, Constraints, Intent, Payload, PayloadKind, SessionMode};

/// 四路共用的那句话；键盘由输入法提交、语音由识别结果交回，其余两路直接载入。
const UTTERANCE: &str = "中";

/// 键盘的全拼串；解码器把它定成一串字母键。
const PINYIN: &str = "zhong";

/// 键盘通道的会话标识；输入法会话以它开户。
const KEY_SESSION: &str = "s-kbd";

const KEY_TRACE: &str = "9f2c1b7e4d6a4c0e8b3f5a1d2c7e9b40";
const VOICE_TRACE: &str = "0a1b2c3d4e5f60718293a4b5c6d7e8f9";
const API_TRACE: &str = "1c2d3e4f5061728394a5b6c7d8e9f001";
const BATCH_TRACE: &str = "2d3e4f5061728394a5b6c7d8e9f00112";

/// 通道属性：逐路不同，但取值都必须落在该通道的契约上。
struct Meta {
    kind: &'static str,
    level: &'static str,
    principal: &'static str,
    mode: &'static str,
    session: &'static str,
    trace: &'static str,
}

const API_META: Meta = Meta {
    kind: "api",
    level: "T1",
    principal: "uid:1000",
    mode: "tui",
    session: "s-api",
    trace: API_TRACE,
};

const BATCH_META: Meta = Meta {
    kind: "batch",
    level: "T3",
    principal: "svc:batch",
    mode: "tui",
    session: "s-batch",
    trace: BATCH_TRACE,
};

/// 归一后的语义三字段：`payload`、`constraints` 与 `session.mode`。
#[derive(Debug, Eq, PartialEq)]
struct Semantic {
    kind: PayloadKind,
    text: Option<String>,
    lang: String,
    action: Option<String>,
    deadline_ms: Option<u32>,
    allow: Option<Vec<String>>,
    deny: Vec<String>,
    mode: SessionMode,
}

impl Semantic {
    /// 从一条已解析的意图里取语义字段。
    fn of(intent: &Intent) -> Self {
        Self {
            kind: intent.payload.kind,
            text: intent.payload.text.clone(),
            lang: intent.payload.lang.clone(),
            action: intent
                .payload
                .structured
                .as_ref()
                .map(|call| call.action.clone()),
            deadline_ms: intent.constraints.deadline_ms,
            allow: intent.constraints.allow.clone(),
            deny: intent.constraints.deny.clone(),
            mode: intent.session.mode,
        }
    }

    /// 键盘与语音只产出文本；其余语义按契约模型的缺省值补齐。
    fn from_text(text: &str) -> Self {
        let payload: Payload =
            serde_json::from_value(serde_json::json!({"kind": "text", "text": text}))
                .expect("文本载荷必须可解析");
        let constraints = Constraints::default();
        Self {
            kind: payload.kind,
            text: payload.text,
            lang: payload.lang,
            action: None,
            deadline_ms: constraints.deadline_ms,
            allow: constraints.allow,
            deny: constraints.deny,
            mode: SessionMode::Tui,
        }
    }
}

/// 一路通道的产出：通道属性逐路核对，语义三字段四路相等。
struct Route {
    source: SourceKind,
    trust: Trust,
    trace: TraceId,
    session: String,
    semantic: Semantic,
}

/// 判据：四路各自驱动真实实现后产出同一份「中」，归一后的 `payload`、
/// `constraints` 与 `session.mode` 逐字段相等。
#[test]
fn all_four_channels_carry_the_same_text_payload() {
    let keyboard = keyboard_text();
    assert_eq!(keyboard, UTTERANCE, "输入法提交的文本");
    let voice = voice_text();
    assert_eq!(voice, UTTERANCE, "识别结果交回的文本");

    let routes = [
        Route {
            source: SourceKind::Key,
            trust: Trust::T0,
            trace: trace(KEY_TRACE),
            session: KEY_SESSION.to_owned(),
            semantic: Semantic::from_text(&keyboard),
        },
        Route {
            source: SourceKind::Voice,
            trust: Trust::T0,
            trace: trace(VOICE_TRACE),
            session: "s-voice".to_owned(),
            semantic: Semantic::from_text(&voice),
        },
        api_route(&envelope(&API_META, &text_payload())),
        batch_route(&envelope(&BATCH_META, &text_payload())),
    ];

    assert_eq!(
        routes
            .iter()
            .map(|route| route.source)
            .collect::<Vec<SourceKind>>(),
        [
            SourceKind::Key,
            SourceKind::Voice,
            SourceKind::Api,
            SourceKind::Batch
        ],
        "四路各是各的来源"
    );
    for route in &routes {
        assert_eq!(route.trust, route.source.need(), "级别取该通道的应有值");
        assert!(
            trust_ok(route.source, route.trust).is_ok(),
            "来源与级别必须配对"
        );
        let hex = route.trace.to_hex();
        assert_eq!(hex.len(), TraceId::HEX_LEN, "追踪号是 32 位十六进制");
        assert!(
            hex.bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()),
            "追踪号只含小写十六进制字符"
        );
        assert!(!route.session.is_empty(), "会话标识不得为空");
    }
    for (at, route) in routes.iter().enumerate() {
        for other in &routes[at + 1..] {
            assert_ne!(route.trace, other.trace, "通道属性里的追踪号必须互异");
            assert_ne!(route.session, other.session, "通道属性里的会话标识必须互异");
        }
    }

    let expected = Semantic::from_text(UTTERANCE);
    assert_eq!(expected.kind, PayloadKind::Text);
    assert_eq!(expected.text.as_deref(), Some(UTTERANCE));
    assert_eq!(expected.lang, "zh-CN", "语言标记取契约缺省");
    assert_eq!(expected.mode, SessionMode::Tui);
    assert_eq!(expected.deadline_ms, None, "四路都不注入预算");
    assert_eq!(expected.deny, Vec::<String>::new(), "四路都不注入黑名单");
    for route in &routes {
        assert_eq!(route.semantic, expected, "归一后必须逐字段相等");
    }
}

/// 判据：键盘通道把级别抬到 T1 时必须被预检拒绝，且拒绝落在
/// `trust.level` 上，而不是别的字段。
#[test]
fn a_keyboard_intent_lifted_to_t1_is_denied_on_trust_level() {
    let text = keyboard_text();
    let honest = keyboard_envelope(&text, SourceKind::Key.need().label());
    honest.check().expect("T0 的键盘意图必须通过预检");

    let lifted = keyboard_envelope(&text, Trust::T1.label());
    let err = lifted.check().expect_err("键盘不得升到 T1");
    assert_eq!(err, CheckError::Denied("trust.level"));
    assert_eq!(err.status(), "denied");
    assert_eq!(err.errno(), -13);
    assert_eq!(err.field(), "trust.level");
}

/// 判据：外接 API 收到 `kind:"keyboard"` 的行时按 `source.kind` 拒绝，
/// 不产出事件，并保留该行的追踪号。
#[test]
fn an_api_line_declaring_another_source_is_refused_on_source_kind() {
    let line = envelope(
        &Meta {
            kind: "keyboard",
            ..API_META
        },
        &text_payload(),
    );
    let endpoint = Endpoint::new("source");
    let mut api = Api::at(endpoint.path()).expect("可打开入口");
    let mut client = UnixStream::connect(endpoint.path()).expect("可连接");
    write_line(&mut client, &line);

    let (events, rejects) = wait(&mut api, 1);
    assert!(events.is_empty(), "来源不符不得产出事件");
    assert_eq!(rejects.len(), 1, "一行只记一条拒绝");
    let refusal = rejects[0].refusal();
    assert_eq!(rejects[0].trace(), trace(API_TRACE));
    assert_eq!(refusal.status(), "invalid");
    assert_eq!(refusal.detail(), "source.kind");
    assert_eq!(refusal.errno(), -22);
    assert!(!refusal.advice().is_empty());
    api.close().expect("可关闭");
}

/// 判据：批处理收到 `level:"T2"` 的行时按 denied 拒绝，附加字段写的是
/// 该通道所需的 T3。
#[test]
fn a_batch_line_declaring_t2_is_denied_because_batch_is_t3() {
    let line = envelope(
        &Meta {
            level: "T2",
            ..BATCH_META
        },
        &text_payload(),
    );
    let mut batch = batch(&[line.as_str()]);
    let (events, rejects) = read_batch(&mut batch);
    assert!(events.is_empty(), "级别不符的行不得产出事件");
    assert_eq!(rejects.len(), 1, "一行只记一条拒绝");
    let refusal = rejects[0].refusal();
    assert_eq!(rejects[0].trace(), trace(BATCH_TRACE));
    assert_eq!(refusal.status(), "denied");
    assert_eq!(refusal.detail(), Trust::T3.label(), "附加字段写所需级别");
    assert_eq!(refusal.errno(), -13);
    let summary = batch.summary();
    assert_eq!((summary.total(), summary.ok(), summary.failed()), (1, 0, 1));
    assert_eq!(summary.exit_code(), 1);
}

/// 判据：外接 API 与批处理收到同一份结构化动作后，归一结果逐字段相等。
#[test]
fn api_and_batch_agree_on_a_structured_action() {
    let payload = r#"{"kind":"structured","structured":{"action":"disk.status"}}"#;
    let api = api_route(&envelope(&API_META, payload));
    let batch = batch_route(&envelope(&BATCH_META, payload));

    assert_eq!(api.semantic.kind, PayloadKind::Structured);
    assert_eq!(api.semantic.action.as_deref(), Some("disk.status"));
    assert_eq!(api.semantic.text, None, "结构化载荷不带文本");
    assert_eq!(api.semantic, batch.semantic, "结构化动作必须逐字段一致");
    assert_ne!(api.source, batch.source, "通道属性仍各自不同");
    assert_ne!(api.trust, batch.trust);
    assert_ne!(api.trace, batch.trace);
    assert_ne!(api.session, batch.session);
}

/// 键盘：解码器定的字母键送进输入法会话，提交结果就是文本载荷。
fn keyboard_text() -> String {
    let dict = dictionary();
    let mut ime = Ime::open(&dict, KEY_SESSION).expect("可开会话");
    let mut seq = 0;
    for byte in decoded(PINYIN) {
        seq += 1;
        ime.apply(&ImeFrame::key(
            KEY_SESSION,
            seq,
            char::from(byte).to_string(),
        ))
        .expect("字母可按键");
    }
    seq += 1;
    match ime
        .apply(&ImeFrame::new(KEY_SESSION, seq, Msg::Commit))
        .expect("可提交")
    {
        Effect::Commit(text) => text,
        other => panic!("期望提交文本，实得 {other:?}"),
    }
}

/// 用按键解码器解出每个字节对应的键，再按 US 布局反查回字母。
fn decoded(text: &str) -> Vec<u8> {
    let mut decoder = Decoder::new();
    let mut keys = Vec::new();
    decoder.feed(text.as_bytes(), &mut keys);
    keys.iter()
        .map(|key| key_byte_of(key).expect("字母必须可反查"))
        .collect()
}

/// 一条输入法的词典：全拼 `zhong` 的首选是「中」。
fn dictionary() -> Dictionary {
    let entries = [
        Entry::new("zhong", UTTERANCE, 900),
        Entry::new("zhong", "钟", 400),
    ];
    Dictionary::load(&build(&entries).expect("可构建")).expect("可加载")
}

/// 语音：识别结果经 `Reply::heard` 转成草稿文本。
fn voice_text() -> String {
    let heard = Transcript::new(UTTERANCE, 0.93, audio()).expect("可构造");
    let reply = VoiceReply::new(VoiceAsk::Stop, None, Some(heard));
    let (text, confidence, reference) = reply.heard().expect("识别结果可转文本");
    assert!((0.0..=1.0).contains(&confidence), "置信度必须落在 0–1");
    assert!(reference.digest.starts_with("sha256:"), "音频引用要带摘要");
    text
}

/// 音频引用：路径与摘要都按 §3.2 的格式给出。
fn audio() -> GatewayAudio {
    GatewayAudio::new(
        "/var/lib/airy/asr/parity.wav",
        format!("sha256:{}", "b".repeat(64)),
        2100,
    )
    .expect("可构造")
}

/// 外接 API：真 socket 上的一行，受理后取出结构化事件并解析成意图。
fn api_route(line: &str) -> Route {
    let endpoint = Endpoint::new("api");
    let mut api = Api::at(endpoint.path()).expect("可打开入口");
    let mut client = UnixStream::connect(endpoint.path()).expect("可连接");
    write_line(&mut client, line);

    let (events, rejects) = wait(&mut api, 1);
    assert!(rejects.is_empty(), "合法请求不得被拒");
    assert_eq!(events.len(), 1, "一行只产出一条事件");
    let event = &events[0];
    let RawBody::Structured(value) = &event.body else {
        panic!("外接 API 必须交出结构化载荷，实得 {:?}", event.body);
    };
    let intent = parse(value);
    api.close().expect("可关闭");
    Route {
        source: event.source,
        trust: event.trust,
        trace: event.trace_id,
        session: intent.session.id.clone(),
        semantic: Semantic::of(&intent),
    }
}

/// 批处理：逐行读取器上的一行，解析成意图。
fn batch_route(line: &str) -> Route {
    let mut batch = batch(&[line]);
    let (events, rejects) = read_batch(&mut batch);
    assert!(rejects.is_empty(), "合法行不得被拒");
    assert_eq!(events.len(), 1, "一行只产出一条事件");
    let event = &events[0];
    let RawBody::Line(text) = &event.body else {
        panic!("批处理必须保留原始行，实得 {:?}", event.body);
    };
    let intent = parse_line(text);
    Route {
        source: event.source,
        trust: event.trust,
        trace: event.trace_id,
        session: intent.session.id.clone(),
        semantic: Semantic::of(&intent),
    }
}

/// 键盘通道的一行：除级别外都取该通道的应有值。
fn keyboard_envelope(text: &str, level: &str) -> Intent {
    let value = serde_json::json!({
        "schema": intent::SCHEMA,
        "trace_id": KEY_TRACE,
        "ts": "2026-11-19T10:00:00+08:00",
        "source": {"kind": "keyboard", "device": "tty1"},
        "trust": {"level": level, "principal": "console"},
        "session": {"mode": "tui", "id": KEY_SESSION},
        "payload": {"kind": "text", "text": text},
    });
    serde_json::from_value(value).expect("键盘意图必须可解析")
}

/// 四路共用的文本载荷；`lang` 不写，交由模型的缺省值补齐。
fn text_payload() -> String {
    format!(r#"{{"kind":"text","text":"{UTTERANCE}"}}"#)
}

/// 按通道元数据拼出一行 `airy.intent/1`；语义由 `payload` 单独给出。
fn envelope(meta: &Meta, payload: &str) -> String {
    format!(
        concat!(
            r#"{{"schema":"airy.intent/1","trace_id":"{trace}","ts":"2026-11-19T10:00:00+08:00","#,
            r#""source":{{"kind":"{kind}","device":"local"}},"#,
            r#""trust":{{"level":"{level}","principal":"{principal}"}},"#,
            r#""session":{{"mode":"{mode}","id":"{session}"}},"#,
            r#""payload":{payload}}}"#,
        ),
        trace = meta.trace,
        kind = meta.kind,
        level = meta.level,
        principal = meta.principal,
        mode = meta.mode,
        session = meta.session,
        payload = payload,
    )
}

/// 把事件载荷解析成意图；接入侧预检必须通过。
fn parse(value: &serde_json::Value) -> Intent {
    let intent: Intent = serde_json::from_value(value.clone()).expect("载荷必须可解析为意图");
    intent.check().expect("合法意图必须通过预检");
    intent
}

/// 把一行 JSON 解析成意图。
fn parse_line(text: &str) -> Intent {
    let value: serde_json::Value = serde_json::from_str(text).expect("行必须是合法 JSON");
    parse(&value)
}

/// 追踪号：32 位十六进制文本。
fn trace(hex: &str) -> TraceId {
    TraceId::parse(hex).expect("追踪号必须是 32 位十六进制")
}

/// 写一行并立刻刷新，模拟对端按行投递。
fn write_line(client: &mut UnixStream, line: &str) {
    client.write_all(line.as_bytes()).expect("可写入");
    client.write_all(b"\n").expect("可写入行尾");
    client.flush().expect("可刷新");
}

/// 轮询入口直到攒够 `want` 条结果；socket 是非阻塞的。
fn wait(api: &mut Api, want: usize) -> (Vec<RawEvent>, Vec<Reject>) {
    let mut events = Vec::new();
    let mut rejects = Vec::new();
    for _ in 0..200 {
        events.extend(api.drain(8).expect("读取不得失败"));
        while let Some(reject) = api.next_reject() {
            rejects.push(reject);
        }
        if events.len() + rejects.len() >= want {
            return (events, rejects);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("入口在预算内没有攒够 {want} 条结果");
}

/// 从逐行文本构造批处理源。
fn batch(lines: &[&str]) -> Batch {
    let mut text = String::new();
    for line in lines {
        text.push_str(line);
        text.push('\n');
    }
    Batch::new(Box::new(Cursor::new(text)))
}

/// 读完整批并收走全部拒绝记录。
fn read_batch(batch: &mut Batch) -> (Vec<RawEvent>, Vec<Reject>) {
    let mut events = Vec::new();
    let mut rejects = Vec::new();
    while !batch.is_done() {
        events.extend(batch.drain(8).expect("批处理读取不得失败"));
        while let Some(reject) = batch.next_reject() {
            rejects.push(reject);
        }
    }
    (events, rejects)
}

/// 每个用例独占一个 socket 路径，退出时连同文件一起清掉。
struct Endpoint(PathBuf);

/// 同一进程内的端点序号；同一毫秒内多次开户也不会撞名。
static ORDINAL: AtomicU64 = AtomicU64::new(0);

impl Endpoint {
    fn new(tag: &str) -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or_default();
        let ordinal = ORDINAL.fetch_add(1, Ordering::Relaxed);
        let name = format!(
            "airy-parity-{tag}-{}-{seed}-{ordinal}.sock",
            std::process::id()
        );
        Self(std::env::temp_dir().join(name))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
