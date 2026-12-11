// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// V-03 中文输入语料回归（QG-09）
//
// 词典来源：crate 内的 data/words.tsv（64,867 词条，已登记在
// tui/assets.ledger）。守护进程只认离线编译出来的 AIRYIME1，故测试先用
// 发行构建同一条路径上的 dict-build 把 TSV 编译到临时目录，再把它交给
// 守护进程；直接传 TSV 会落到 ime=no-dict，量到的是空词典的读数。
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
//   · 单次按键的候选刷新 p99 ≤ 50 ms（SPEC §5 的 slow 阈值）；
//   · 崩溃 0：整轮跑完时守护进程仍存活、标准错误无 panic 与拒绝记录。
//
// 「崩溃 0」由进程判据兑现：起真实守护进程、走真实套接字，跑完后先查
// `try_wait()` 仍为空，再查标准错误没有 `panicked at` 与 `reject reason=`，
// 最后 `kill` 并以九号信号回收——前一步证明它活着，后一步证明杀的是活的
// 进程而不是早退后留下的僵尸。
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
use std::fs::File;
use std::io::{BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use boot_ime::ipc::{Frame, Msg};
use boot_ime::reply::{self, Outcome};
use boot_ime::LIMIT;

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

/// 等守护进程建好套接字的上限。
const READY: Duration = Duration::from_secs(10);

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

/// 被测词典必须可被逐行解析：列数、词频与词条规模都在这里判负，避免守护
/// 进程启动失败时只留下一条连接超时。
#[test]
fn the_tree_dictionary_is_well_formed() {
    let mut entries = 0usize;
    for (index, line) in WORDS.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split('\t');
        let (Some(_), Some(text), Some(freq), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            panic!("words.tsv 第 {} 行不是三列", index + 1);
        };
        assert!(!text.is_empty(), "words.tsv 第 {} 行词条为空", index + 1);
        freq.parse::<u16>()
            .unwrap_or_else(|_| panic!("words.tsv 第 {} 行词频不合法", index + 1));
        entries += 1;
    }
    assert!(entries >= 10_000, "树内词典规模不符：{entries} 条");
    println!("树内词典 {entries} 条");
}

/// 首屏命中率、首选准确率与按键延迟；三者在同一遍语料上取样，避免结论
/// 来自不同的运行。
#[test]
fn first_screen_hit_rate_and_latency_hold() {
    let socket = temp("corpus.sock");
    let log = temp("corpus.log");
    let dict = dictionary();
    let mut daemon = spawn(&socket, &log, &dict);
    let mut client = Client::open(&socket, &log);
    client.hello();
    let cases = cases();
    let (mut seq, mut total, mut hits, mut correct, mut whole, mut errors) =
        (0u64, 0usize, 0usize, 0usize, 0usize, 0usize);
    let mut samples: Vec<Duration> = Vec::new();
    let mut misses: Vec<String> = Vec::new();

    for case in &cases {
        let mut text = String::new();
        for (pinyin, want) in case.pinyin.iter().zip(&case.words) {
            let (hit, got) = type_word(
                &mut client,
                &mut seq,
                pinyin,
                want,
                &mut samples,
                &mut errors,
            );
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

    daemon_survived(&mut daemon, &log, &socket);
    cleanup(&socket, &log, &dict);
}

/// 把一行全拼逐键送进守护进程，记录首屏候选是否命中期望词，再按默认首选
/// 提交。
///
/// 返回（首屏是否命中、提交文本）；命中在提交前取样，因为提交会清空候选。
/// 前缀未命中时提交是空操作、组合会保留，而应答是 `idle`——看不出组合还在，
/// 所以按提交结果显式取消：不取消，残词会并进下一个词，之后每个词都从更长的
/// 串上取候选，组合一路长到应答越过单帧上限、会话被断开。每个词都必须从空
/// 组合开始，按键应答也要逐键核对组合串只含本词的全拼前缀，污染在第一个词
/// 就露出。按键耗时含一次套接字往返；会话拒绝只计数不中断，让整轮语料能跑完
/// 并给出完整读数。
fn type_word(
    client: &mut Client,
    seq: &mut u64,
    pinyin: &str,
    want: &str,
    samples: &mut Vec<Duration>,
    errors: &mut usize,
) -> (bool, String) {
    let mut typed = String::new();
    for ch in pinyin.chars() {
        typed.push(ch);
        *seq += 1;
        let start = Instant::now();
        let outcome = client.ask(&Frame::key(SESSION, *seq, ch.to_string()));
        samples.push(start.elapsed());
        match &outcome {
            Outcome::Composing { keys, .. } => {
                assert_eq!(keys, &typed, "组合串应只含本词的全拼前缀");
            }
            _ => *errors += 1,
        }
    }
    let hit = match client.peek() {
        Outcome::Composing { candidates, .. } => candidates.iter().any(|cand| cand == want),
        _ => {
            *errors += 1;
            false
        }
    };
    *seq += 1;
    let (got, cleared) = match client.ask(&Frame::new(SESSION, *seq, Msg::Commit)) {
        Outcome::Commit(text) => (text, true),
        Outcome::Idle => (String::new(), false),
        _ => {
            *errors += 1;
            (String::new(), false)
        }
    };
    if !cleared {
        *seq += 1;
        client.ask(&Frame::new(SESSION, *seq, Msg::Reset));
    }
    (hit, got)
}

/// 一条客户端连接；读端单独包一层，避免逐行读时把后续应答吞进缓存。
struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    last: Outcome,
    log: PathBuf,
}

impl Client {
    /// 连上套接字；守护进程尚未建好时重试，超时即判负。
    fn open(path: &Path, log: &Path) -> Self {
        let started = Instant::now();
        loop {
            match UnixStream::connect(path) {
                Ok(writer) => {
                    writer.set_read_timeout(Some(READY)).expect("可设读超时");
                    let reader = BufReader::new(writer.try_clone().expect("可克隆"));
                    return Self {
                        reader,
                        writer,
                        last: Outcome::Idle,
                        log: log.to_path_buf(),
                    };
                }
                Err(_) if started.elapsed() < READY => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("{} 秒内连不上守护进程: {error}", READY.as_secs()),
            }
        }
    }

    /// 首帧必须是 open；应答记在 `last` 里供后续读取。
    fn hello(&mut self) {
        self.last = self.ask(&Frame::new(SESSION, 0, Msg::Open));
        assert_eq!(self.last, Outcome::Idle, "建会话应答应为 idle");
    }

    /// 发一帧并读回应答。
    fn ask(&mut self, frame: &Frame) -> Outcome {
        let line = frame.encode().expect("可编码");
        self.writer.write_all(line.as_bytes()).expect("可写");
        self.writer.write_all(b"\n").expect("可写");
        self.writer.flush().expect("可刷新");
        match reply::read(&mut self.reader) {
            Ok(reply) => {
                self.last = reply.outcome.clone();
                reply.outcome
            }
            Err(error) => self.die(frame, &error),
        }
    }

    /// 收不到应答就把守护进程的标准错误一起抛出来。
    ///
    /// 拒绝原因与线程 panic 都只落在标准错误里；不带上它，用例只能报
    /// 「对端已关闭」，没法定位是坏帧、panic，还是别的。
    fn die(&self, frame: &Frame, error: &boot_ime::ipc::IpcError) -> ! {
        let tail = std::fs::read_to_string(&self.log).unwrap_or_default();
        let keep: String = tail
            .chars()
            .rev()
            .take(2048)
            .collect::<Vec<char>>()
            .into_iter()
            .rev()
            .collect();
        panic!(
            "读应答失败（{} seq={}）：{error}\n守护进程标准错误尾部：\n{keep}",
            frame.msg.name(),
            frame.seq
        );
    }

    /// 最近一次应答；不产生新帧。
    fn peek(&self) -> Outcome {
        self.last.clone()
    }
}

/// 把树内 TSV 编译成 AIRYIME1；守护进程只接受编译后的词典。
///
/// 走 dict-build 而不是在测试里重写一遍解析：发行包里的 base.dict 就是
/// 它产出的，语料与发行用的是同一条编译路径。
fn dictionary() -> PathBuf {
    let path = temp("words.dict");
    let status = Command::new(env!("CARGO_BIN_EXE_dict-build"))
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/data/words.tsv"))
        .arg(&path)
        .stdout(Stdio::null())
        .status()
        .expect("可运行 dict-build");
    assert!(status.success(), "dict-build 退出码 {:?}", status.code());
    path
}

/// 起真实守护进程：词典是树内词表编译出来的那一份，标准输出丢弃，
/// 标准错误落文件。
fn spawn(socket: &Path, log: &Path, dict: &Path) -> Child {
    let stderr = File::create(log).expect("可建日志");
    Command::new(env!("CARGO_BIN_EXE_boot-ime"))
        .arg("--socket")
        .arg(socket)
        .arg("--dict")
        .arg(dict)
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .expect("可起守护进程")
}

/// 崩溃 0：跑完仍存活，标准错误没有 panic 与拒绝，`kill` 能以九号信号回收。
fn daemon_survived(daemon: &mut Child, log: &Path, socket: &Path) {
    assert!(
        daemon.try_wait().expect("可查询状态").is_none(),
        "守护进程在语料跑完前退出"
    );
    let stderr = std::fs::read_to_string(log).unwrap_or_default();
    assert!(
        !stderr.contains("ime=no-dict"),
        "语料必须跑在真实词典上，降级读数不算数：{stderr}"
    );
    assert!(
        !stderr.contains("panicked at"),
        "守护进程发生 panic：{stderr}"
    );
    assert!(
        !stderr.contains("reject reason="),
        "守护进程拒绝了契约内的帧：{stderr}"
    );
    assert!(
        stderr.len() < 4096,
        "标准错误累计 {} 字节，超出噪声预算",
        stderr.len()
    );
    daemon.kill().expect("可终止");
    let status = daemon.wait().expect("可回收");
    assert_eq!(status.signal(), Some(9), "应死于终止信号而不是自行退出");
    assert!(socket.exists(), "回收前套接字必须还在");
}

/// 收尾：删套接字、词典状态文件、编译出的词典与日志。
fn cleanup(socket: &Path, log: &Path, dict: &Path) {
    let _ = std::fs::remove_file(socket);
    let _ = std::fs::remove_file(boot_ime::daemon::dict_state(socket));
    let _ = std::fs::remove_file(dict);
    let _ = std::fs::remove_file(log);
}

/// 每次用不同的文件名，避免并行测试互相抢地址。
fn temp(name: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "boot-ime-corpus-{}-{id}-{name}",
        std::process::id()
    ))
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
