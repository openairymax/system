// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// asr-gateway 守护进程入口
//
// 与 boot-ime 同一套约定：套接字路径已存在时直接失败，不接管别人的
// 监听；系统单元用 RuntimeDirectory 管理 /run/airy。模型缺失不是启动
// 失败——网关照常监听，门禁是 `unavailable`，客户端能收到显式降级。
//
// SSoT: 0.0.5 方案 §17.16.2 C3-04；本 crate 的 SPEC.md §1、§6。
// ===========================================================================

//! 守护进程入口：选项解析与启动。

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use asr_gateway::daemon::{Daemon, DEVICE, MODEL_DIR, PCM, SECONDS};
use asr_gateway::SOCKET;

/// 用法；`-h` 与参数错误时打印。
const USAGE: &str =
    "用法: asr-gateway [--socket PATH] [--model-dir PATH] [--pcm NAME] [--device PATH] [--seconds N]";

/// 命令行选项；未出现的项取默认值。
struct Options {
    socket: PathBuf,
    model_dir: PathBuf,
    pcm: String,
    device: PathBuf,
    seconds: u32,
    help: bool,
}

impl Options {
    /// 逐项解析；只接受长选项与 `-h`，未知参数直接报错。
    fn parse<I: Iterator<Item = String>>(args: I) -> Result<Self, String> {
        let mut options = Self {
            socket: PathBuf::from(SOCKET),
            model_dir: PathBuf::from(MODEL_DIR),
            pcm: PCM.to_owned(),
            device: PathBuf::from(DEVICE),
            seconds: SECONDS,
            help: false,
        };
        let mut args = args;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--socket" => options.socket = PathBuf::from(value(&mut args, "--socket")?),
                "--model-dir" => {
                    options.model_dir = PathBuf::from(value(&mut args, "--model-dir")?)
                }
                "--pcm" => options.pcm = value(&mut args, "--pcm")?,
                "--device" => options.device = PathBuf::from(value(&mut args, "--device")?),
                "--seconds" => options.seconds = parse_seconds(&value(&mut args, "--seconds")?)?,
                "-h" | "--help" => options.help = true,
                other => return Err(format!("未知参数: {other}")),
            }
        }
        Ok(options)
    }
}

/// 取选项值；缺值时报错。
fn value<I: Iterator<Item = String>>(args: &mut I, name: &str) -> Result<String, String> {
    args.next().ok_or_else(|| format!("{name} 缺少取值"))
}

/// 采集秒数；只接受 1–60。
fn parse_seconds(text: &str) -> Result<u32, String> {
    let seconds: u32 = text
        .parse()
        .map_err(|_| format!("--seconds 不是整数: {text}"))?;
    if (1..=60).contains(&seconds) {
        Ok(seconds)
    } else {
        Err(format!("--seconds 超出范围 1–60: {seconds}"))
    }
}

fn main() -> ExitCode {
    let options = match Options::parse(env::args().skip(1)) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("asr-gateway: {error}");
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    if options.help {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let daemon = match Daemon::bind(
        &options.socket,
        &options.model_dir,
        &options.pcm,
        &options.device,
        options.seconds,
    ) {
        Ok(daemon) => daemon,
        Err(error) => {
            eprintln!(
                "AIRYMAX-ASR bind={} error={error}",
                options.socket.display()
            );
            return ExitCode::from(1);
        }
    };
    eprintln!(
        "AIRYMAX-ASR ok socket={} model={} gate={}",
        options.socket.display(),
        options.model_dir.display(),
        daemon.gate().status()
    );
    match daemon.serve() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("AIRYMAX-ASR accept error={error}");
            ExitCode::from(1)
        }
    }
}
