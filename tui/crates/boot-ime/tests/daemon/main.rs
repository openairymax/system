// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// /run/airy/ime.sock 的线上用例
//
// 三类帧损坏与恢复必须证明的是「拒绝一帧」与「守护不可用」是两件事：
//   1. 未知消息：当前连接断开，新连接照常建会话；
//   2. 超长帧：当前连接断开，新连接照常建会话；
//   3. 断连重连：未提交按键按 seq 重放，组合串与候选恢复到断连前。
//
// 另外两条覆盖词典资产的两端：缺失时进程照常服务并留下 ime=no-dict，
// 正常词典下同一前缀在两次会话里取出同一组候选。
//
// 用真实套接字而不是在进程内直调状态机：线程、accept、读写与断开都是被测
// 对象；只测 apply 证明不了「坏帧不会带走守护进程」。
//
// SSoT: 0.0.5 方案 §14.6、§17.16.2；本 crate 的 SPEC.md §5.2。
// ===========================================================================

//! 守护进程的拒绝与恢复用例。

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use boot_ime::daemon::Daemon;
use boot_ime::dict::{build, Dictionary, Entry};
use boot_ime::ipc::{Frame, IpcError, Msg, MAX_FRAME};
use boot_ime::reply::{self, Outcome, Reply};

/// 起一个守护进程，返回套接字路径；线程随测试进程结束。
fn start(name: &str, dict: Dictionary) -> PathBuf {
    let path = socket(name);
    let daemon = Daemon::at(&path).expect("可监听");
    thread::spawn(move || {
        if let Err(error) = daemon.serve(Arc::new(dict)) {
            panic!("守护进程提前退出: {error}");
        }
    });
    path
}

/// 每次用不同的套接字名，避免并行测试互相抢地址。
fn socket(name: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let file = format!("boot-ime-{}-{id}-{name}.sock", process::id());
    std::env::temp_dir().join(file)
}

/// 词典：覆盖单字母前缀与一条更长的同前缀词，排序由词频决定。
fn dictionary() -> Dictionary {
    let entries = vec![
        Entry::new("zhong", "中", 900),
        Entry::new("zhong", "钟", 400),
        Entry::new("zhongguo", "中国", 950),
        Entry::new("ni", "你", 800),
    ];
    Dictionary::load(&build(&entries).expect("可构建")).expect("可加载")
}

/// 一条客户端连接；读端单独包一层，避免逐行读时把后续应答吞进缓存。
struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Client {
    fn open(path: &Path) -> Self {
        let writer = UnixStream::connect(path).expect("可连接");
        writer
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("可设读超时");
        let reader = BufReader::new(writer.try_clone().expect("可克隆"));
        Self { reader, writer }
    }

    /// 尽力发一条原始行；对端在收帧过程中主动断开时写操作可能失败。
    /// 整行连换行一次写入，不给「载荷写完、换行撞上对端关闭」留出竞态窗口。
    fn try_send(&mut self, line: &str) -> io::Result<()> {
        let mut bytes = Vec::with_capacity(line.len() + 1);
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        self.writer.write_all(&bytes)?;
        self.writer.flush()
    }

    /// 发一条原始行；用于构造合法编码之外的畸形帧。
    fn send(&mut self, line: &str) {
        self.try_send(line).expect("可写");
    }

    /// 发一条契约内的帧。
    fn send_frame(&mut self, frame: &Frame) {
        let line = frame.encode().expect("可编码");
        self.send(&line);
    }

    fn reply(&mut self) -> Reply {
        reply::read(&mut self.reader).expect("可读应答")
    }

    /// 对端已关闭时为真；读超时会直接 panic，避免用例挂死。
    fn closed(&mut self) -> bool {
        match reply::read(&mut self.reader) {
            Err(IpcError::Eof) => true,
            Err(error) => panic!("期望对端关闭，得到 {error}"),
            Ok(reply) => panic!("期望对端关闭，得到应答 {reply:?}"),
        }
    }
}

/// 收尾：监听套接字由守护线程持有，测试进程退出即释放。
fn cleanup(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(boot_ime::daemon::dict_state(path));
}

#[test]
fn unknown_message_closes_only_that_connection() {
    let path = start("unknown", dictionary());
    let mut client = Client::open(&path);
    client.send_frame(&Frame::new("s-1", 0, Msg::Open));
    assert_eq!(client.reply().outcome, Outcome::Idle);

    client.send(r#"{"session":"s-1","seq":1,"msg":"paste"}"#);
    assert!(client.closed(), "未知消息必须断开当前连接");

    let mut again = Client::open(&path);
    again.send_frame(&Frame::new("s-2", 0, Msg::Open));
    again.send_frame(&Frame::key("s-2", 1, "n"));
    assert_eq!(again.reply().outcome, Outcome::Idle);
    assert_eq!(
        again.reply().outcome,
        Outcome::Composing {
            keys: "n".to_string(),
            candidates: vec!["你".to_string()],
            picked: 0,
        },
        "新连接必须能重新建会话"
    );
    cleanup(&path);
}

#[test]
fn overlong_frame_closes_only_that_connection() {
    let path = start("long", dictionary());
    let mut client = Client::open(&path);
    client.send_frame(&Frame::new("s-1", 0, Msg::Open));
    assert_eq!(client.reply().outcome, Outcome::Idle);

    // 对端读满上限即断开，整行写入可能撞上已关闭的连接；写失败本身不是
    // 夹具故障，判错与断开由 closed() 与新连接断言覆盖。
    let _ = client.try_send(&"x".repeat(MAX_FRAME + 2));
    assert!(client.closed(), "超过 64 KiB 的帧必须判错并断开");

    let mut again = Client::open(&path);
    again.send_frame(&Frame::new("s-1", 0, Msg::Open));
    assert_eq!(again.reply().outcome, Outcome::Idle);
    cleanup(&path);
}

#[test]
fn reconnect_replays_uncommitted_keys() {
    let path = start("recover", dictionary());
    let mut first = Client::open(&path);
    first.send_frame(&Frame::new("s-r", 0, Msg::Open));
    assert_eq!(first.reply().outcome, Outcome::Idle);
    for (offset, ch) in "zhong".chars().enumerate() {
        let seq = offset as u64 + 1;
        first.send_frame(&Frame::key("s-r", seq, ch.to_string()));
        let _ = first.reply();
    }
    drop(first);

    let mut second = Client::open(&path);
    second.send_frame(&Frame::new("s-r", 0, Msg::Open));
    assert_eq!(second.reply().outcome, Outcome::Idle);
    let mut last = None;
    for (offset, ch) in "zhong".chars().enumerate() {
        let seq = offset as u64 + 1;
        second.send_frame(&Frame::key("s-r", seq, ch.to_string()));
        last = Some(second.reply().outcome);
    }
    assert_eq!(
        last,
        Some(Outcome::Composing {
            keys: "zhong".to_string(),
            candidates: vec!["中国".to_string(), "中".to_string(), "钟".to_string()],
            picked: 0,
        }),
        "重放必须把组合串与候选恢复到断连前"
    );

    second.send_frame(&Frame::select("s-r", 6, 0));
    let _ = second.reply();
    second.send_frame(&Frame::new("s-r", 7, Msg::Commit));
    assert_eq!(
        second.reply().outcome,
        Outcome::Commit("中国".to_string()),
        "恢复后的选择与提交必须落到同一条组合上"
    );
    cleanup(&path);
}

#[test]
fn missing_dictionary_logs_no_dict_and_serves() {
    let path = socket("nodict");
    let missing = socket("missing");
    let mut child = Command::new(env!("CARGO_BIN_EXE_boot-ime"))
        .arg("--socket")
        .arg(&path)
        .arg("--dict")
        .arg(&missing)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("可启动守护");
    let mut lines = BufReader::new(child.stderr.take().expect("有 stderr")).lines();
    let first = lines.next().expect("必有首行").expect("可读首行");
    assert!(
        first.starts_with("ime=no-dict "),
        "缺词典必须留下可判定的状态行，得到 {first}"
    );
    let second = lines.next().expect("必有次行").expect("可读次行");
    assert!(
        second.contains("words=0"),
        "空词典仍须完成监听，得到 {second}"
    );

    let mut client = Client::open(&path);
    client.send_frame(&Frame::new("s-n", 0, Msg::Open));
    assert_eq!(client.reply().outcome, Outcome::Idle);
    assert_eq!(
        std::fs::read_to_string(boot_ime::daemon::dict_state(&path)).expect("必有词典状态"),
        "no-dict\n",
        "状态栏要的是套接字旁的一行字，而不是 journal"
    );
    client.send_frame(&Frame::key("s-n", 1, "n"));
    assert_eq!(
        client.reply().outcome,
        Outcome::Composing {
            keys: "n".to_string(),
            candidates: Vec::new(),
            picked: 0,
        },
        "无词典时组合照常推进，候选为空"
    );
    client.send_frame(&Frame::new("s-n", 2, Msg::Commit));
    assert_eq!(
        client.reply().outcome,
        Outcome::Idle,
        "ime=no-dict 时提交不得回填字母"
    );
    client.send_frame(&Frame::new("s-n", 3, Msg::Reset));
    assert_eq!(
        client.reply().outcome,
        Outcome::Composing {
            keys: String::new(),
            candidates: Vec::new(),
            picked: 0,
        },
        "被阻塞的组合须原样保留到重置"
    );
    drop(client);
    let _ = child.kill();
    let _ = child.wait();
    cleanup(&path);
}

#[test]
fn a_sound_dictionary_announces_ready() {
    let path = socket("ready");
    let daemon = Daemon::at(&path).expect("可监听");
    daemon.announce(&dictionary()).expect("写词典状态");
    assert_eq!(
        std::fs::read_to_string(boot_ime::daemon::dict_state(&path)).expect("必有词典状态"),
        "ready\n",
        "词典可用时不能留旧状态，否则状态栏会误报 no-dict"
    );
    cleanup(&path);
}

/// 在一条新会话里敲完 `zhong`，返回最后一次组合的候选。
fn type_zhong(path: &Path, session: &str) -> Vec<String> {
    let mut client = Client::open(path);
    client.send_frame(&Frame::new(session, 0, Msg::Open));
    assert_eq!(client.reply().outcome, Outcome::Idle);
    let mut last = Vec::new();
    for (offset, ch) in "zhong".chars().enumerate() {
        let seq = offset as u64 + 1;
        client.send_frame(&Frame::key(session, seq, ch.to_string()));
        match client.reply().outcome {
            Outcome::Composing { candidates, .. } => last = candidates,
            other => panic!("期望组合，得到 {other:?}"),
        }
    }
    last
}

#[test]
fn first_candidate_is_stable_across_sessions() {
    let path = start("stable", dictionary());
    let expected = vec!["中国".to_string(), "中".to_string(), "钟".to_string()];
    assert_eq!(type_zhong(&path, "s-a"), expected);
    assert_eq!(
        type_zhong(&path, "s-b"),
        expected,
        "同一前缀在两次会话里必须取出同一组候选"
    );
    cleanup(&path);
}
