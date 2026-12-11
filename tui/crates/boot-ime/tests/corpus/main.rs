// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// V-03 中文输入语料回归（QG-09）
//
// 词典来源：crate 内的 data/words.tsv（64,867 词条，已登记在
// tui/assets.ledger）。测试用 include_str! 读入这份真实词表，就地构建并
// 加载成 AIRYIME1 词典，不再另造一份只为语料服务的小词表。
//
// 语料独立：sentences.tsv 是独立冻结语料，不参与词典构建，词典也不为
// 语料裁剪。它由 3 个时间前缀、20 个主语与 50 个谓语（动词 + 宾语）交叉
// 生成，共 3,000 句、12,000 个词；生成规则固定，冻结之后只允许追加行、
// 不允许修改既有行，生成器不入库。审计时按规则重算应逐字节一致。
//
// 判据（QG-09 / AC-B6）：
//   · 语料 3,000 句，每句 4 词，结构完整且整句不重复；
//   · 主判据：逐词输入全拼后，首屏 LIMIT 条候选命中期望词的比例 ≥ 95%；
//   · 首选字准确率作为读数输出，并以基线 ≥ 84% 断言不倒退；
//   · 单次按键的候选刷新 p99 ≤ 50 ms（SPEC §5 的 slow 阈值），会话拒绝 0。
//
// 「首屏候选命中率」按词计：每个词是一次完整的拼音输入，词间取消残留的
// 组合，用户不翻页就能在首屏看到目标词。首选准确率同样按词计，只提交默认
// 首选；它衡量排序的最坏情况，与命中率一起看才能区分「排在后面」和「压根
// 没有」。
//
// SSoT: 0.0.5 方案 QG-09、F-06、AC-B6；boot-ime/SPEC.md §4、§5。
// ===========================================================================

//! 3,000 句独立语料的首屏候选命中率、首选准确率与按键延迟回归。

use std::collections::HashSet;
use std::time::{Duration, Instant};

use boot_ime::{build, Dictionary, Effect, Entry, Frame, Msg, Session, LIMIT};

/// 词典源：crate 内的真实词表，与发行构建用的是同一份。
const WORDS: &str = include_str!("../../data/words.tsv");
/// 冻结语料；独立于词典，只由句法规则生成。
const SENTENCES: &str = include_str!("sentences.tsv");

/// 会话标识；整轮语料共用一个会话，与真实连续输入一致。
const SESSION: &str = "v-03";

/// 冻结口径的句数；语料增删必须同时改这里并说明原因。
const EXPECTED: usize = 3000;

/// 首屏候选命中率下限（QG-09 主判据）。
const HIT_FLOOR: f64 = 0.95;

/// 首选准确率基线；只防倒退，不作为本轮的通过线。
const FIRST_FLOOR: f64 = 0.84;

/// 单次按键的候选刷新预算（SPEC §5：超过即 `ime=slow`）。
const BUDGET: Duration = Duration::from_millis(50);

/// 一句语料：全拼序列、期望词序列、期望整句。
struct Case {
    pinyin: Vec<&'static str>,
    words: Vec<&'static str>,
    text: &'static str,
}

/// 冻结语料必须完整、不重复；只查结构，不查词表——语料与词典各自独立，
/// 词典缺词正是命中率要度量的现实，而不是语料需要迁就的对象。
#[test]
fn corpus_is_frozen_at_three_thousand_sentences() {
    let cases = cases();
    assert_eq!(cases.len(), EXPECTED, "语料句数与冻结口径不符");

    let mut seen = HashSet::new();
    for case in &cases {
        assert_eq!(case.pinyin.len(), 4, "句子按「前缀 主语 动词 宾语」组织");
        assert_eq!(case.words.len(), case.pinyin.len(), "全拼与词数不符");
        assert!(seen.insert(case.text), "语料不得重复：{}", case.text);
    }
}

/// 首屏命中率、首选准确率与按键延迟；三者在同一遍语料上取样，避免结论
/// 来自不同的运行。
#[test]
fn first_screen_hit_rate_and_latency_hold() {
    let dict = dictionary();
    let mut ime = Session::open(&dict, SESSION).expect("可开会话");
    let cases = cases();
    let (mut seq, mut total, mut hits, mut correct, mut whole, mut errors) =
        (0u64, 0usize, 0usize, 0usize, 0usize, 0usize);
    let mut samples: Vec<Duration> = Vec::new();
    let mut misses: Vec<String> = Vec::new();

    for case in &cases {
        let mut text = String::new();
        for (pinyin, want) in case.pinyin.iter().zip(&case.words) {
            let (hit, got) = type_word(&mut ime, &mut seq, pinyin, want, &mut samples, &mut errors);
            total += 1;
            if hit {
                hits += 1;
            }
            if got == *want {
                correct += 1;
            } else if misses.len() < 10 {
                misses.push(format!("{pinyin} 期望「{want}」实得「{got}」"));
            }
            text.push_str(&got);
        }
        if text == case.text {
            whole += 1;
        }
    }

    let hit_rate = hits as f64 / total as f64;
    let accuracy = correct as f64 / total as f64;
    samples.sort_unstable();
    let p99 = samples[(samples.len() * 99) / 100];
    println!(
        "语料 {} 句 / {} 词：首屏 {} 候选命中 {:.2}%（{}/{}），首选 {:.2}%（{}/{}），整句 {:.2}%（{}/{}），拒绝 {}，p99 {:.3} ms，最大 {:.3} ms",
        cases.len(),
        total,
        LIMIT,
        hit_rate * 100.0,
        hits,
        total,
        accuracy * 100.0,
        correct,
        total,
        whole as f64 / cases.len() as f64 * 100.0,
        whole,
        cases.len(),
        errors,
        p99.as_secs_f64() * 1e3,
        samples.last().map_or(0.0, |max| max.as_secs_f64() * 1e3),
    );

    assert!(
        hit_rate >= HIT_FLOOR,
        "首屏 {LIMIT} 候选命中率 {:.2}% 低于 {:.0}%",
        hit_rate * 100.0,
        HIT_FLOOR * 100.0
    );
    assert!(
        accuracy >= FIRST_FLOOR,
        "首选准确率 {:.2}% 低于基线 {:.0}%：{:?}",
        accuracy * 100.0,
        FIRST_FLOOR * 100.0,
        misses
    );
    assert_eq!(errors, 0, "会话拒绝了合法帧 {} 次", errors);
    assert!(
        p99 <= BUDGET,
        "按键 p99 {:.3} ms 超过 {} ms",
        p99.as_secs_f64() * 1e3,
        BUDGET.as_millis()
    );
}

/// 把一行全拼逐键送进会话，记录首屏候选是否命中期望词，再按默认首选提交。
///
/// 返回（首屏是否命中、提交文本）；命中在提交前取样，因为提交会清空候选。
/// 前缀未命中时提交是空操作、组合会保留，此时取消组合再进下一个词：每个
/// 词都是一次独立的拼音输入，残词不得污染后一词的候选。按键耗时逐次采样；
/// 会话拒绝（`apply` 返回错误）只计数不中断，让整轮语料能跑完并给出完整
/// 读数，而不是在第一个坏样本上 panic。
fn type_word(
    ime: &mut Session<'_>,
    seq: &mut u64,
    pinyin: &str,
    want: &str,
    samples: &mut Vec<Duration>,
    errors: &mut usize,
) -> (bool, String) {
    for ch in pinyin.chars() {
        *seq += 1;
        let start = Instant::now();
        let effect = ime.apply(&Frame::key(SESSION, *seq, ch.to_string()));
        samples.push(start.elapsed());
        if !matches!(effect, Ok(Effect::Composing { .. })) {
            *errors += 1;
        }
    }
    let hit = ime.candidates().iter().any(|cand| cand.text == *want);
    *seq += 1;
    let got = match ime.apply(&Frame::new(SESSION, *seq, Msg::Commit)) {
        Ok(Effect::Commit(text)) => text,
        Ok(Effect::Idle) => String::new(),
        _ => {
            *errors += 1;
            String::new()
        }
    };
    if !ime.composing().is_empty() {
        *seq += 1;
        if ime.apply(&Frame::new(SESSION, *seq, Msg::Reset)).is_err() {
            *errors += 1;
        }
    }
    (hit, got)
}

/// 解析冻结语料；三列以制表符分隔，空行与 `#` 注释跳过。
fn cases() -> Vec<Case> {
    let mut out = Vec::new();
    for (index, line) in SENTENCES.lines().enumerate() {
        let line = line.trim_end();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split('\t');
        let (Some(pinyin), Some(words), Some(text), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            panic!("sentences.tsv 第 {} 行不是三列", index + 1);
        };
        out.push(Case {
            pinyin: pinyin.split(' ').collect(),
            words: words.split(' ').collect(),
            text,
        });
    }
    out
}

/// 由真实词表（data/words.tsv）构建词典；任何一行不合法都让整份语料不可测。
fn dictionary() -> Dictionary {
    let mut entries = Vec::new();
    for (index, line) in WORDS.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split('\t');
        let (Some(pinyin), Some(text), Some(freq), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            panic!("words.tsv 第 {} 行不是三列", index + 1);
        };
        let freq = freq
            .parse::<u16>()
            .unwrap_or_else(|_| panic!("words.tsv 第 {} 行词频不合法", index + 1));
        entries.push(Entry::new(pinyin, text, freq));
    }
    Dictionary::load(&build(&entries).expect("词表可构建")).expect("词表可加载")
}
