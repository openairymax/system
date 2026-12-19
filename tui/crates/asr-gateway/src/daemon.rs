// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// asr-gateway 守护进程
//
// 启动时只做三件判定：模型能不能用、录音设备能不能独占、模板库能不能
// 装载。三者任一不成立，网关仍然监听并应答，只是门禁取值变成
// `unavailable` 或 `busy`，并保留具体原因供拒绝说明使用——客户端必须
// 能收到显式失败，而不是撞上「连接被拒绝」。判定一次、整个进程生命
// 周期内固定；资产或权限变化后由单元重启网关（模型缺失不触发 Restart，
// 故须显式重启）。
//
// 采集沿用 ALSA 的 arecord，argv 直传不经 shell；样本写成 /run/airy 下
// 的 WAV，路径与摘要一起回给客户端。arecord 缺失或采集失败归为
// `Capture`，映射到 `asr=unavailable`。
//
// 绑定套接字前先分辨「残留」与「在服务」：bind 撞上 EADDRINUSE 时用一次
// connect 探测，被拒即上次进程留下的死文件，删掉重绑；连得上说明另一个
// 实例在跑，拒绝启动。单元用 RuntimeDirectoryPreserve=yes 跨停止保留
// /run/airy，这条回收路径是重启后能起来的前提。非套接字文件不删。
//
// SSoT: 0.0.5 方案 §17.16.2 C3-04、C3-09；本 crate 的 SPEC.md §5、§7、§8。
// ===========================================================================

//! 守护进程：绑定、门禁、会话与采集。

use std::fs;
use std::io::{BufRead, BufReader};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;

use crate::capture::{Model, MANIFEST, MODEL};
use crate::ipc::{read_frame, write_answer, Answer, IpcError, Reply, Request, Session, Step};
use crate::recognize::Bank;
use crate::wav;
use crate::{AsrError, AudioRef, Availability, Frame, Lease, Transcript};

/// 模型目录默认值；资产包 `airy-asr-model` 落到这里。
pub const MODEL_DIR: &str = "/usr/share/airymaxos/asr";

/// 采集设备默认值；与租约的默认节点对应同一路 PCM。
pub const PCM: &str = "plughw:0,0";

/// 租约默认节点；独占由 `flock` 保证。
pub const DEVICE: &str = "/dev/snd/pcmC0D0c";

/// 单次采集的最长秒数。
pub const SECONDS: u32 = 5;

/// 每条连接共享的采集上下文；仅门禁为 `ready` 时存在。
struct Shared {
    bank: Bank,
    pcm: String,
    seconds: u32,
    audio_dir: PathBuf,
    serial: AtomicU64,
}

/// 已绑定、尚未开始接受连接的网关。
pub struct Daemon {
    listener: UnixListener,
    /// 设备租约随进程存活；不随连接释放。
    _lease: Option<Lease>,
    /// 启动时固定的拒绝原因；`None` 即可采集。
    refusal: Option<AsrError>,
    shared: Option<Arc<Shared>>,
}

impl Daemon {
    /// 装载模型、认领设备并绑定套接字。
    ///
    /// 模型或模板库不可用时仍然绑定，门禁取 `unavailable`；设备被占用
    /// 时取 `busy`。只有套接字绑不上才返回错误；残留死套接字会先被
    /// 回收，活实例占用时仍按错误处理。
    pub fn bind(
        socket: &Path,
        model_dir: &Path,
        pcm: &str,
        device: &Path,
        seconds: u32,
    ) -> Result<Self, AsrError> {
        let (refusal, lease, shared) = prepare(model_dir, pcm, device, seconds, socket);
        let listener = run_sock::bind(socket).map_err(|_| AsrError::Socket)?;
        Ok(Self {
            listener,
            _lease: lease,
            refusal,
            shared,
        })
    }

    /// 启动时固定的门禁取值。
    pub fn gate(&self) -> Availability {
        self.refusal
            .map_or(Availability::Ready, |error| error.availability())
    }

    /// 接受连接直到进程被停止；每条连接一个线程、一个会话。
    pub fn serve(self) -> Result<(), AsrError> {
        loop {
            let stream = self.listener.accept().map_err(|_| AsrError::Socket)?.0;
            let refusal = self.refusal;
            let shared = self.shared.clone();
            thread::spawn(move || handle(stream, refusal, shared));
        }
    }
}

/// 读模型字节并装载模板库；读盘失败映射为 I/O 错。
fn open_bank(model: &Model) -> Result<Bank, AsrError> {
    let raw = fs::read(model.path()).map_err(|_| AsrError::Io)?;
    Bank::load(&raw)
}

/// 三条判定合成门禁；失败时保留具体原因，就绪时不带原因。
///
/// 原因只在这里产生一次，会话与 `gate()` 都从它派生。状态栏只需要
/// `unavailable`/`busy`，但拒绝说明必须指向真正失败的那一件——把设备
/// 错误压成「模型不可用」会让用户去修错东西。
fn prepare(
    model_dir: &Path,
    pcm: &str,
    device: &Path,
    seconds: u32,
    socket: &Path,
) -> (Option<AsrError>, Option<Lease>, Option<Arc<Shared>>) {
    match acquire(model_dir, device) {
        Ok((bank, lease)) => {
            let shared = Shared {
                bank,
                pcm: pcm.to_owned(),
                seconds,
                audio_dir: audio_dir(socket),
                serial: AtomicU64::new(0),
            };
            (None, Some(lease), Some(Arc::new(shared)))
        }
        Err(error) => (Some(error), None, None),
    }
}

/// 依次校验模型、模板库与设备租约；任一失败即止并保留原因。
fn acquire(model_dir: &Path, device: &Path) -> Result<(Bank, Lease), AsrError> {
    let model = Model::open(&model_dir.join(MANIFEST), &model_dir.join(MODEL))?;
    let bank = open_bank(&model)?;
    let lease = Lease::claim(device)?;
    Ok((bank, lease))
}

/// 采集产物与套接字同目录；套接字没有父目录时落到当前目录。
fn audio_dir(socket: &Path) -> PathBuf {
    socket
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

/// 一条连接：首帧必须是 `open`，其后按会话状态机应答。
fn handle(mut stream: UnixStream, refusal: Option<AsrError>, shared: Option<Arc<Shared>>) {
    let Some(mut reader) = reader_for(&stream) else {
        return;
    };
    let Some((mut session, opening)) = first_session(&mut reader, refusal) else {
        return;
    };
    if !answer(&mut stream, &mut session, &opening, shared.as_deref()) {
        return;
    }
    loop {
        let Some(frame) = next_frame(&mut reader) else {
            return;
        };
        if !answer(&mut stream, &mut session, &frame, shared.as_deref()) {
            return;
        }
    }
}

/// 处置一帧并回写；`false` 表示连接结束。
fn answer(
    stream: &mut UnixStream,
    session: &mut Session,
    frame: &Frame,
    shared: Option<&Shared>,
) -> bool {
    match respond(session, frame, shared) {
        Some(reply) => deliver(stream, &reply),
        None => false,
    }
}

/// 复制一份读取句柄；失败只影响本条连接。
fn reader_for(stream: &UnixStream) -> Option<BufReader<UnixStream>> {
    match stream.try_clone() {
        Ok(clone) => Some(BufReader::new(clone)),
        Err(error) => {
            eprintln!("AIRYMAX-ASR stream error={error}");
            None
        }
    }
}

/// 读首帧并开会话；首帧不是 `open` 直接拒绝。首帧本身也要应答，
/// 否则客户端会等一条永远不会来的 `ready`。
fn first_session(reader: &mut impl BufRead, refusal: Option<AsrError>) -> Option<(Session, Frame)> {
    let frame = next_frame(reader)?;
    if frame.request() != Request::Open {
        eprintln!("AIRYMAX-ASR proto error=首帧必须是 open");
        return None;
    }
    match Session::open(frame.session(), refusal) {
        Ok(session) => Some((session, frame)),
        Err(error) => {
            eprintln!("AIRYMAX-ASR proto error={error}");
            None
        }
    }
}

/// 读一帧；正常结束不报错，协议错误留一行。
fn next_frame(reader: &mut impl BufRead) -> Option<Frame> {
    match read_frame(reader) {
        Ok(frame) => Some(frame),
        Err(IpcError::Eof) => None,
        Err(error) => {
            eprintln!("AIRYMAX-ASR proto error={error}");
            None
        }
    }
}

/// 把一帧交给会话；采集请求在这里真正调用录音与识别。
fn respond(session: &mut Session, frame: &Frame, shared: Option<&Shared>) -> Option<Answer> {
    match session.apply(frame) {
        Ok(Step::Reply(reply)) => Some(Answer::new(frame.session(), frame.seq(), reply)),
        Ok(Step::Capture) => captured(session, frame, shared),
        Err(error) => proto_fail(error),
    }
}

/// 采集、识别并把结果交回会话；门禁不就绪时直接按模型缺失回答。
fn captured(session: &mut Session, frame: &Frame, shared: Option<&Shared>) -> Option<Answer> {
    let heard = shared.map_or(Err(AsrError::NoModel), Shared::record);
    match session.submit(frame.seq(), heard) {
        Ok(reply) => Some(Answer::new(frame.session(), frame.seq(), reply)),
        Err(error) => proto_fail(error),
    }
}

/// 协议错误留一行并结束本条连接。
fn proto_fail(error: IpcError) -> Option<Answer> {
    eprintln!("AIRYMAX-ASR proto error={error}");
    None
}

/// 回写一帧；`closed` 之后主动断开，`false` 表示连接结束。
fn deliver(stream: &mut UnixStream, answer: &Answer) -> bool {
    if write_answer(stream, answer).is_err() {
        return false;
    }
    if matches!(answer.reply(), Reply::Closed) {
        let _ = stream.shutdown(Shutdown::Both);
        return false;
    }
    true
}

impl Shared {
    /// 采集一段并识别；任何一步失败都交回对应的降级状态。
    fn record(&self) -> Result<Transcript, AsrError> {
        let serial = self.serial.fetch_add(1, Ordering::Relaxed);
        let path = self
            .audio_dir
            .join(format!("asr-{}-{serial}.wav", std::process::id()));
        let bytes = self.capture(&path)?;
        // 采集产物解不开属于采集路径的失败：报「语音采集失败」，不能沿用
        // 模型容器的字段文案，否则用户会去查一份本来没有问题的清单。
        let pulse = wav::decode(&bytes).map_err(|_| AsrError::Capture)?;
        let (text, confidence) = self.bank.recognize(&pulse.samples)?;
        let digest = format!("sha256:{}", intent::sha256::hex(&bytes));
        let audio = AudioRef::new(path.display().to_string(), digest, pulse.duration_ms())?;
        Transcript::new(text, confidence, audio)
    }

    /// 调用 arecord 采一段并读回字节；采集失败时清掉残留文件。
    fn capture(&self, path: &Path) -> Result<Vec<u8>, AsrError> {
        let seconds = self.seconds.to_string();
        let file = fs::File::create(path).map_err(|_| AsrError::Capture)?;
        let status = Command::new("arecord")
            .args([
                "-q", "-t", "wav", "-f", "S16_LE", "-r", "16000", "-c", "1", "-d", &seconds, "-D",
                &self.pcm,
            ])
            .stdin(Stdio::null())
            .stdout(file)
            .stderr(Stdio::null())
            .status()
            .map_err(|_| AsrError::Capture)?;
        if !status.success() {
            let _ = fs::remove_file(path);
            return Err(AsrError::Capture);
        }
        fs::read(path).map_err(|_| AsrError::Capture)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::Frame;
    use crate::recognize::{SHAPE, VERSION};
    use std::io::{BufRead, Write};

    /// 独立临时目录；测试之间不共享套接字与模型。
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("airy-asr-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    /// 写一份最小模型与清单；清单摘要与实物一致。
    fn model(dir: &Path) {
        let mut body = Vec::new();
        body.extend_from_slice(b"AIRYASR1");
        body.extend_from_slice(&VERSION.to_le_bytes());
        body.extend_from_slice(&1u16.to_le_bytes());
        body.extend_from_slice(&(12u16).to_le_bytes());
        body.extend_from_slice("打开终端".as_bytes());
        body.extend_from_slice(&(SHAPE as u16).to_le_bytes());
        body.extend_from_slice(&[255u8; SHAPE]);
        fs::write(dir.join(MODEL), &body).expect("写模型");
        let manifest = format!(
            r#"{{"name":"test","version":"1","sha256":"{}","bytes":{}}}"#,
            intent::sha256::hex(&body),
            body.len()
        );
        fs::write(dir.join(MANIFEST), manifest).expect("写清单");
    }

    #[test]
    fn missing_model_keeps_serving_as_unavailable() {
        let dir = scratch("no-model");
        let socket = dir.join("asr.sock");
        let daemon = Daemon::bind(&socket, &dir, PCM, &dir.join("pcm"), SECONDS).expect("可绑定");
        assert_eq!(daemon.gate(), Availability::Unavailable);
        drop(daemon);
        fs::remove_dir_all(&dir).expect("清理");
    }

    #[test]
    fn model_with_free_device_is_ready() {
        let dir = scratch("ready");
        model(&dir);
        let device = dir.join("pcm");
        fs::write(&device, b"").expect("建租约文件");
        let daemon =
            Daemon::bind(&dir.join("asr.sock"), &dir, PCM, &device, SECONDS).expect("可绑定");
        assert_eq!(daemon.gate(), Availability::Ready);
        drop(daemon);
        fs::remove_dir_all(&dir).expect("清理");
    }

    #[test]
    fn held_device_reports_busy() {
        let dir = scratch("busy");
        model(&dir);
        let device = dir.join("pcm");
        fs::write(&device, b"").expect("建租约文件");
        let held = Lease::claim(&device).expect("先占租约");
        let daemon =
            Daemon::bind(&dir.join("asr.sock"), &dir, PCM, &device, SECONDS).expect("可绑定");
        assert_eq!(daemon.gate(), Availability::Busy);
        drop(daemon);
        drop(held);
        fs::remove_dir_all(&dir).expect("清理");
    }

    #[test]
    fn unavailable_gate_fails_open() {
        let dir = scratch("protocol");
        let socket = dir.join("asr.sock");
        let daemon = Daemon::bind(&socket, &dir, PCM, &dir.join("pcm"), SECONDS).expect("可绑定");
        thread::spawn(move || {
            let _ = daemon.serve();
        });
        let mut client = UnixStream::connect(&socket).expect("可连接");
        let mut reader = BufReader::new(client.try_clone().expect("可克隆"));
        send(&mut client, &Frame::new("s1", 1, Request::Open));
        match read(&mut reader).reply() {
            Reply::Fail(failure) => {
                assert_eq!(failure.status(), Availability::Unavailable);
                assert_eq!(failure.detail(), "清单或模型不可读");
            }
            other => panic!("期望显式失败，实际 {other:?}"),
        }
        send(&mut client, &Frame::new("s1", 2, Request::Close));
        assert_eq!(read(&mut reader).reply(), &Reply::Closed);
        fs::remove_dir_all(&dir).expect("清理");
    }

    /// 设备打不开时状态与模型缺失相同，但说明必须指向设备。
    #[test]
    fn a_missing_device_keeps_its_own_detail() {
        let dir = scratch("no-device");
        model(&dir);
        let socket = dir.join("asr.sock");
        let device = dir.join("absent");
        let daemon = Daemon::bind(&socket, &dir, PCM, &device, SECONDS).expect("可绑定");
        assert_eq!(daemon.gate(), Availability::Unavailable);
        thread::spawn(move || {
            let _ = daemon.serve();
        });
        let mut client = UnixStream::connect(&socket).expect("可连接");
        let mut reader = BufReader::new(client.try_clone().expect("可克隆"));
        send(&mut client, &Frame::new("s1", 1, Request::Open));
        match read(&mut reader).reply() {
            Reply::Fail(failure) => {
                assert_eq!(failure.status(), Availability::Unavailable);
                assert_eq!(failure.detail(), "录音设备不可用");
            }
            other => panic!("期望显式失败，实际 {other:?}"),
        }
        fs::remove_dir_all(&dir).expect("清理");
    }

    /// 发一帧请求。
    fn send(stream: &mut UnixStream, frame: &Frame) {
        let line = frame.encode().expect("编码请求");
        writeln!(stream, "{line}").expect("写请求");
    }

    /// 收一条应答。
    fn read(reader: &mut BufReader<UnixStream>) -> Answer {
        let mut line = String::new();
        reader.read_line(&mut line).expect("读应答");
        Answer::parse(line.trim_end()).expect("解析应答")
    }
}
