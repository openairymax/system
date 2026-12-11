// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// /run/airy/asr.sock 的线上用例
//
// 四条性质在真实套接字上证明，进程内单测覆盖不了：
//   1. 活实例占用：第二个网关在同一路径上 bind 必须失败，而不是静默接管；
//   2. 残留死文件：进程停止后留下的套接字文件必须被回收，重启后能再绑定；
//   3. 设备租约被占：网关照常监听，open 与 start 回显式 busy，而不是连接被拒；
//   4. 模型缺失：网关照常监听，open 与 start 回显式 unavailable，close 正常收尾。
//
// 另有一条协议负例：首帧不是 open 的连接被直接关掉，且不影响后续连接。
//
// 不跑采集：arecord 与声卡不在门禁面上，采集失败路径由 busy/unavailable
// 两条显式失败代表。采集成功路另有一条进程级用例：PATH 上的 `arecord` 换成
// 写恒幅 WAV 的替身，网关的绑定、会话、解码、识别与音频引用都走真实代码，
// 只有「声卡」这一层被替身顶掉。
//
// SSoT: 0.0.5 方案 §17.16.2 C3-10；本 crate 的 SPEC.md §5、§6、§9。
// ===========================================================================

//! 语音网关的监听、降级与协议负例。

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::Duration;

use asr_gateway::daemon::{PCM, SECONDS};
use asr_gateway::{Answer, Availability, Daemon, Frame, Lease, Reply, Request, MANIFEST, MODEL};

/// 独立临时目录；测试之间不共享套接字、模型与租约。
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("airy-asr-e2e-{}-{name}", process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("建临时目录");
    dir
}

/// 每次用不同的套接字名，避免并行测试互相抢地址。
fn socket_in(dir: &Path, name: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("asr-{id}-{name}.sock"))
}

/// 空的租约文件；独占由 flock 保证，与真实设备节点同形。
fn lease_in(dir: &Path) -> PathBuf {
    let device = dir.join("pcm");
    fs::write(&device, b"").expect("建租约文件");
    device
}

/// 按 SPEC §7 写一份最小模型与匹配清单；容器版本、维数取契约值。
fn model(dir: &Path) {
    const CONTAINER_VERSION: u16 = 1;
    const SHAPE: u16 = 16;
    let mut body = Vec::new();
    body.extend_from_slice(b"AIRYASR1");
    body.extend_from_slice(&CONTAINER_VERSION.to_le_bytes());
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&(12u16).to_le_bytes());
    body.extend_from_slice("打开终端".as_bytes());
    body.extend_from_slice(&SHAPE.to_le_bytes());
    body.extend_from_slice(&[255u8; SHAPE as usize]);
    fs::write(dir.join(MODEL), &body).expect("写模型");
    let manifest = format!(
        r#"{{"name":"e2e","version":"1","sha256":"{}","bytes":{}}}"#,
        intent::sha256::hex(&body),
        body.len()
    );
    fs::write(dir.join(MANIFEST), manifest).expect("写清单");
}

/// 绑定并开始服务；返回启动时固定的门禁取值。
fn serve(socket: &Path, model_dir: &Path, device: &Path) -> Availability {
    let daemon = Daemon::bind(socket, model_dir, PCM, device, SECONDS).expect("可绑定");
    let gate = daemon.gate();
    thread::spawn(move || {
        if let Err(error) = daemon.serve() {
            panic!("网关提前退出: {error}");
        }
    });
    gate
}

/// 一条客户端连接；读端单独包一层，避免把后续应答吞进缓存。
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

    /// 发一条契约内的帧。
    fn send(&mut self, frame: &Frame) {
        let line = frame.encode().expect("可编码");
        self.writer.write_all(line.as_bytes()).expect("可写");
        self.writer.write_all(b"\n").expect("可写");
        self.writer.flush().expect("可刷新");
    }

    fn answer(&mut self) -> Answer {
        let mut line = String::new();
        self.reader.read_line(&mut line).expect("读应答");
        Answer::parse(line.trim_end()).expect("解析应答")
    }

    /// 对端已关闭时为真；读超时会直接 panic，避免用例挂死。
    fn closed(&mut self) -> bool {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => true,
            Ok(_) => panic!("期望对端关闭，得到应答 {line}"),
            Err(error) => panic!("期望对端关闭，得到 {error}"),
        }
    }
}

/// 一条 `session` 会话、从 1 起单调递增的请求。
fn frame(session: &str, seq: u64, request: Request) -> Frame {
    Frame::new(session, seq, request)
}

/// 一次会话的标准开场：open 并等到 ready。
fn ready_session(client: &mut Client, session: &str) {
    client.send(&frame(session, 1, Request::Open));
    assert_eq!(client.answer().reply(), &Reply::Ready);
}

/// 门禁不可用时的开场：open 即回显式失败，start 重复同一原因。
fn blocked_session(client: &mut Client, session: &str, want: Availability) -> String {
    client.send(&frame(session, 1, Request::Open));
    let (status, detail) = failure_of(client);
    assert_eq!(status, want);
    client.send(&frame(session, 2, Request::Start));
    let (again, repeat) = failure_of(client);
    assert_eq!(again, want);
    assert_eq!(repeat, detail, "同一会话的原因不得漂移");
    detail
}

/// 取一条显式失败应答的状态与说明。
fn failure_of(client: &mut Client) -> (Availability, String) {
    let answer = client.answer();
    let Reply::Fail(failure) = answer.reply() else {
        panic!("期望显式失败，实际得到 {answer:?}");
    };
    (failure.status(), failure.detail().to_owned())
}

/// 收尾：监听套接字由守护线程持有，测试进程退出即释放。
fn cleanup(socket: &Path) {
    let _ = fs::remove_file(socket);
}

#[test]
fn live_instance_refuses_second_bind() {
    let dir = scratch("live");
    let socket = socket_in(&dir, "live");
    let device = lease_in(&dir);
    model(&dir);
    let first = Daemon::bind(&socket, &dir, PCM, &device, SECONDS).expect("首个实例可绑定");
    assert_eq!(
        first.gate(),
        Availability::Ready,
        "模型与设备齐备时为 ready"
    );
    thread::spawn(move || {
        let _ = first.serve();
    });

    let second = Daemon::bind(&socket, &dir, PCM, &device, SECONDS);
    assert!(
        second.is_err(),
        "活实例占用时第二个 bind 必须失败，不得静默接管"
    );

    let mut client = Client::open(&socket);
    ready_session(&mut client, "s-a");
    cleanup(&socket);
}

#[test]
fn dead_socket_is_reclaimed_on_restart() {
    let dir = scratch("reclaim");
    let socket = socket_in(&dir, "reclaim");
    let device = lease_in(&dir);
    let stopped = Daemon::bind(&socket, &dir, PCM, &device, SECONDS).expect("可绑定");
    assert_eq!(
        stopped.gate(),
        Availability::Unavailable,
        "无模型为 unavailable"
    );
    drop(stopped);
    assert!(
        socket.exists(),
        "进程停止后套接字文件必须还在，模拟保留的运行目录"
    );

    let restarted = Daemon::bind(&socket, &dir, PCM, &device, SECONDS)
        .expect("死文件必须被回收，重启后可再绑定");
    assert_eq!(restarted.gate(), Availability::Unavailable);
    drop(restarted);
    cleanup(&socket);
}

#[test]
fn busy_gate_is_explicit_at_open() {
    let dir = scratch("busy");
    let socket = socket_in(&dir, "busy");
    let device = lease_in(&dir);
    model(&dir);
    let held = Lease::claim(&device).expect("第三方先占租约");
    let gate = serve(&socket, &dir, &device);
    assert_eq!(
        gate,
        Availability::Busy,
        "租约被占时网关仍监听，门禁为 busy"
    );

    let mut client = Client::open(&socket);
    let detail = blocked_session(&mut client, "s-b", Availability::Busy);
    assert!(detail.contains("设备忙"), "{detail}");

    client.send(&frame("s-b", 3, Request::Close));
    assert_eq!(client.answer().reply(), &Reply::Closed);
    drop(client);
    drop(held);
    cleanup(&socket);
}

#[test]
fn unavailable_gate_is_explicit_at_open() {
    let dir = scratch("nomodel");
    let socket = socket_in(&dir, "nomodel");
    let gate = serve(&socket, &dir, &dir.join("pcm"));
    assert_eq!(gate, Availability::Unavailable, "无模型为 unavailable");

    let mut client = Client::open(&socket);
    let detail = blocked_session(&mut client, "s-c", Availability::Unavailable);
    assert_eq!(detail, "清单或模型不可读");

    client.send(&frame("s-c", 3, Request::Close));
    assert_eq!(client.answer().reply(), &Reply::Closed);
    assert!(client.closed(), "close 的应答之后守护侧必须关掉连接");
    cleanup(&socket);
}

#[test]
fn non_open_first_frame_ends_the_connection() {
    let dir = scratch("first");
    let socket = socket_in(&dir, "first");
    let gate = serve(&socket, &dir, &dir.join("pcm"));
    assert_eq!(gate, Availability::Unavailable);

    let mut client = Client::open(&socket);
    client.send(&frame("s-d", 1, Request::Start));
    assert!(
        client.closed(),
        "首帧不是 open 的连接必须被直接关掉，不带应答"
    );

    let mut later = Client::open(&socket);
    later.send(&frame("s-e", 1, Request::Open));
    let answer = later.answer();
    assert!(
        matches!(answer.reply(), Reply::Fail(fail) if fail.status() == Availability::Unavailable),
        "后续连接必须照常建会话并回显式失败"
    );
    cleanup(&socket);
}

/// 0.5 秒的恒幅 WAV；采样形状与 `model()` 的模板逐维相同。
fn pulse() -> Vec<u8> {
    const RATE: u32 = 16000;
    const LEVEL: i16 = 8000;
    let samples = vec![LEVEL; (RATE / 2) as usize];
    let data = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data.to_le_bytes());
    for sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

/// 采集工具的替身：把预置样本原样写到标准输出，其余参数一概不看。
struct StandIn {
    bin: PathBuf,
    wav: PathBuf,
}

impl StandIn {
    /// 建一个可执行的假 `arecord` 与它要吐出的样本。
    fn new(dir: &Path) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let bin = dir.join("bin");
        fs::create_dir_all(&bin).expect("建替身目录");
        let tool = bin.join("arecord");
        fs::write(&tool, "#!/bin/sh\nexec cat \"$AIRYMAX_WAV\"\n").expect("写替身");
        let mut mode = fs::metadata(&tool).expect("读替身属性").permissions();
        mode.set_mode(0o755);
        fs::set_permissions(&tool, mode).expect("设替身可执行");
        let wav = dir.join("pulse.wav");
        fs::write(&wav, pulse()).expect("写样本");
        Self { bin, wav }
    }
}

/// 子进程收尾：断言失败也要把网关停掉，不留监听。
struct Running(process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// 起一份真实网关进程；只有 `arecord` 由替身顶替，其余代码都是产品代码。
fn gateway(socket: &Path, dir: &Path, device: &Path, stand: &StandIn) -> Running {
    let inherited = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{inherited}", stand.bin.display());
    let child = process::Command::new(env!("CARGO_BIN_EXE_asr-gateway"))
        .arg("--socket")
        .arg(socket)
        .arg("--model-dir")
        .arg(dir)
        .arg("--pcm")
        .arg(PCM)
        .arg("--device")
        .arg(device)
        .arg("--seconds")
        .arg(SECONDS.to_string())
        .env("PATH", path)
        .env("AIRYMAX_WAV", &stand.wav)
        .stdin(process::Stdio::null())
        .stdout(process::Stdio::null())
        .stderr(process::Stdio::null())
        .spawn()
        .expect("可启动网关进程");
    Running(child)
}

/// 等监听文件出现；绑定完成才有文件，最多等 3 秒。
fn wait_socket(socket: &Path) {
    for _ in 0..60 {
        if socket.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("网关进程未在 3 秒内监听");
}

#[test]
fn recorded_audio_reaches_a_transcript() {
    let dir = scratch("capture");
    let socket = socket_in(&dir, "capture");
    let device = lease_in(&dir);
    model(&dir);
    let stand = StandIn::new(&dir);
    let child = gateway(&socket, &dir, &device, &stand);
    wait_socket(&socket);

    let mut client = Client::open(&socket);
    ready_session(&mut client, "s-cap");
    client.send(&frame("s-cap", 2, Request::Start));
    assert_eq!(client.answer().reply(), &Reply::Ready);

    client.send(&frame("s-cap", 3, Request::Stop));
    let answer = client.answer();
    let Reply::Result(heard) = answer.reply() else {
        panic!("期望识别结果，实际得到 {answer:?}");
    };
    assert_eq!(heard.text(), "打开终端", "恒幅样本应落在模板上");
    assert!(
        heard.confidence() > 0.9,
        "完全贴合模板时置信度应接近 1：{}",
        heard.confidence()
    );
    assert_eq!(heard.audio().duration_ms(), 500, "半秒样本的时长");
    assert!(
        heard.audio().digest().starts_with("sha256:"),
        "音频引用必须带摘要：{}",
        heard.audio().digest()
    );
    assert!(
        Path::new(heard.audio().path()).is_file(),
        "音频引用必须指向留存文件：{}",
        heard.audio().path()
    );

    client.send(&frame("s-cap", 4, Request::Close));
    assert_eq!(client.answer().reply(), &Reply::Closed);
    drop(child);
    cleanup(&socket);
}
