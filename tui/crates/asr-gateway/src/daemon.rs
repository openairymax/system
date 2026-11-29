// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// asr-gateway 守护进程
//
// 启动时只做三件判定：模型能不能用、录音设备能不能独占、模板库能不能
// 装载。三者任一不成立，网关仍然监听并应答，只是门禁取值变成
// `unavailable` 或 `busy`——客户端必须能收到显式失败，而不是撞上
// 「连接被拒绝」。判定一次、整个进程生命周期内固定；资产或权限变化后
// 由单元重启网关（模型缺失不触发 Restart，故须显式重启）。
//
// 采集沿用 ALSA 的 arecord，argv 直传不经 shell；样本写成 /run/airy 下
// 的 WAV，路径与摘要一起回给客户端。arecord 缺失或设备打不开都归为
// `Io`，映射到 `asr=unavailable`。
//
// SSoT: 0.0.5 方案 §17.16.2 C3-04；本 crate 的 SPEC.md §5、§7、§8。
// ===========================================================================

//! 守护进程：绑定、门禁、会话与采集。

use std::fs;
use std::io::BufReader;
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
use crate::{AsrError, AudioRef, Availability, Lease, Transcript};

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
    gate: Availability,
    shared: Option<Arc<Shared>>,
}

impl Daemon {
    /// 装载模型、认领设备并绑定套接字。
    ///
    /// 模型或模板库不可用时仍然绑定，门禁取 `unavailable`；设备被占用
    /// 时取 `busy`。只有套接字绑不上才返回错误。
    pub fn bind(
        socket: &Path,
        model_dir: &Path,
        pcm: &str,
        device: &Path,
        seconds: u32,
    ) -> Result<Self, AsrError> {
        let (gate, lease, shared) = prepare(model_dir, pcm, device, seconds, socket);
        let listener = UnixListener::bind(socket).map_err(|_| AsrError::Io)?;
        Ok(Self {
            listener,
            _lease: lease,
            gate,
            shared,
        })
    }

    /// 启动时固定的门禁取值。
    pub fn gate(&self) -> Availability {
        self.gate
    }

    /// 接受连接直到进程被停止；每条连接一个线程、一个会话。
    pub fn serve(self) -> Result<(), AsrError> {
        loop {
            let stream = self.listener.accept().map_err(|_| AsrError::Io)?.0;
            let gate = self.gate;
            let shared = self.shared.clone();
            thread::spawn(move || handle(stream, gate, shared));
        }
    }
}

/// 三条判定合成门禁；模型可用且门禁为 `ready` 时才产出采集上下文。
fn prepare(
    model_dir: &Path,
    pcm: &str,
    device: &Path,
    seconds: u32,
    socket: &Path,
) -> (Availability, Option<Lease>, Option<Arc<Shared>>) {
    let model = Model::open(&model_dir.join(MANIFEST), &model_dir.join(MODEL));
    let bank = match &model {
        Ok(model) => fs::read(model.path())
            .ok()
            .and_then(|raw| Bank::load(&raw).ok()),
        Err(_) => None,
    };
    let bank = match bank {
        Some(bank) => bank,
        None => return (Availability::Unavailable, None, None),
    };
    let lease = match Lease::claim(device) {
        Ok(lease) => lease,
        Err(AsrError::Busy) => return (Availability::Busy, None, None),
        Err(_) => return (Availability::Unavailable, None, None),
    };
    let audio_dir = socket
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let shared = Shared {
        bank,
        pcm: pcm.to_owned(),
        seconds,
        audio_dir,
        serial: AtomicU64::new(0),
    };
    (Availability::Ready, Some(lease), Some(Arc::new(shared)))
}

/// 一条连接：首帧必须是 `open`，其后按会话状态机应答。
fn handle(mut stream: UnixStream, gate: Availability, shared: Option<Arc<Shared>>) {
    let reader = match stream.try_clone() {
        Ok(clone) => clone,
        Err(error) => {
            eprintln!("AIRYMAX-ASR stream error={error}");
            return;
        }
    };
    let mut reader = BufReader::new(reader);
    let mut session: Option<Session> = None;
    loop {
        let frame = match read_frame(&mut reader) {
            Ok(frame) => frame,
            Err(IpcError::Eof) => return,
            Err(error) => {
                eprintln!("AIRYMAX-ASR proto error={error}");
                return;
            }
        };
        if session.is_none() {
            if frame.request() != Request::Open {
                eprintln!("AIRYMAX-ASR proto error=首帧必须是 open");
                return;
            }
            match Session::open(frame.session(), gate) {
                Ok(open) => session = Some(open),
                Err(error) => {
                    eprintln!("AIRYMAX-ASR proto error={error}");
                    return;
                }
            }
        }
        let live = match session.as_mut() {
            Some(live) => live,
            None => return,
        };
        let answer = match live.apply(&frame) {
            Ok(Step::Reply(reply)) => Answer::new(frame.session(), frame.seq(), reply),
            Ok(Step::Capture) => {
                let heard = match &shared {
                    Some(shared) => shared.record(),
                    None => Err(AsrError::NoModel),
                };
                match live.submit(frame.seq(), heard) {
                    Ok(reply) => Answer::new(frame.session(), frame.seq(), reply),
                    Err(error) => {
                        eprintln!("AIRYMAX-ASR proto error={error}");
                        return;
                    }
                }
            }
            Err(error) => {
                eprintln!("AIRYMAX-ASR proto error={error}");
                return;
            }
        };
        let closed = matches!(answer.reply(), Reply::Closed);
        if write_answer(&mut stream, &answer).is_err() {
            return;
        }
        if closed {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
    }
}

impl Shared {
    /// 采集一段并识别；任何一步失败都交回对应的降级状态。
    fn record(&self) -> Result<Transcript, AsrError> {
        let serial = self.serial.fetch_add(1, Ordering::Relaxed);
        let path = self
            .audio_dir
            .join(format!("asr-{}-{serial}.wav", std::process::id()));
        let seconds = self.seconds.to_string();
        let file = fs::File::create(&path).map_err(|_| AsrError::Io)?;
        let status = Command::new("arecord")
            .args([
                "-q", "-t", "wav", "-f", "S16_LE", "-r", "16000", "-c", "1", "-d", &seconds, "-D",
                &self.pcm,
            ])
            .stdin(Stdio::null())
            .stdout(file)
            .stderr(Stdio::null())
            .status()
            .map_err(|_| AsrError::Io)?;
        if !status.success() {
            let _ = fs::remove_file(&path);
            return Err(AsrError::Io);
        }
        let bytes = fs::read(&path).map_err(|_| AsrError::Io)?;
        let pulse = wav::decode(&bytes)?;
        let (text, confidence) = self.bank.recognize(&pulse.samples)?;
        let digest = format!("sha256:{}", intent::sha256::hex(&bytes));
        let audio = AudioRef::new(path.display().to_string(), digest, pulse.duration_ms())?;
        Transcript::new(text, confidence, audio)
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
    fn unavailable_session_answers_start_with_fail() {
        let dir = scratch("protocol");
        let socket = dir.join("asr.sock");
        let daemon = Daemon::bind(&socket, &dir, PCM, &dir.join("pcm"), SECONDS).expect("可绑定");
        thread::spawn(move || {
            let _ = daemon.serve();
        });
        let mut client = UnixStream::connect(&socket).expect("可连接");
        let mut reader = BufReader::new(client.try_clone().expect("可克隆"));
        send(&mut client, &Frame::new("s1", 1, Request::Open));
        assert_eq!(read(&mut reader).reply(), &Reply::Ready);
        send(&mut client, &Frame::new("s1", 2, Request::Start));
        match read(&mut reader).reply() {
            Reply::Fail(failure) => assert_eq!(failure.status(), Availability::Unavailable),
            other => panic!("期望显式失败，实际 {other:?}"),
        }
        send(&mut client, &Frame::new("s1", 3, Request::Close));
        assert_eq!(read(&mut reader).reply(), &Reply::Closed);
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
