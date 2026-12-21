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
    /// 默认值；与单元里的路径一一对应。
    fn defaults() -> Self {
        Self {
            socket: PathBuf::from(SOCKET),
            model_dir: PathBuf::from(MODEL_DIR),
            pcm: PCM.to_owned(),
            device: PathBuf::from(DEVICE),
            seconds: SECONDS,
            help: false,
        }
    }

    /// 逐项解析；只接受长选项与 `-h`，未知参数直接报错。
    fn parse<I: Iterator<Item = String>>(args: I) -> Result<Self, String> {
        let mut options = Self::defaults();
        let mut args = args;
        while let Some(arg) = args.next() {
            options.apply(&arg, &mut args)?;
        }
        Ok(options)
    }

    /// 落一个参数；取值缺失或越界都由被调用的解析器报错。
    fn apply<I: Iterator<Item = String>>(&mut self, arg: &str, args: &mut I) -> Result<(), String> {
        if self.apply_option(arg, args)? || self.apply_value(arg, args)? {
            return Ok(());
        }
        Err(format!("未知参数: {arg}"))
    }

    /// 数值与设备型参数；`false` 表示不是这两项之一。
    fn apply_value<I: Iterator<Item = String>>(
        &mut self,
        arg: &str,
        args: &mut I,
    ) -> Result<bool, String> {
        if !matches!(arg, "--seconds" | "--pcm") {
            return Ok(false);
        }
        let text = value(args, arg)?;
        if arg == "--seconds" {
            self.seconds = parse_seconds(&text)?;
        } else {
            self.pcm = text;
        }
        Ok(true)
    }

    /// 帮助开关与路径型参数，`false` 表示不是这四项之一。
    fn apply_option<I: Iterator<Item = String>>(
        &mut self,
        arg: &str,
        args: &mut I,
    ) -> Result<bool, String> {
        if matches!(arg, "-h" | "--help") {
            self.help = true;
            return Ok(true);
        }
        let slot = [
            ("--socket", &mut self.socket),
            ("--model-dir", &mut self.model_dir),
            ("--device", &mut self.device),
        ]
        .into_iter()
        .find_map(|(flag, slot)| (flag == arg).then_some(slot));
        let Some(slot) = slot else {
            return Ok(false);
        };
        *slot = PathBuf::from(value(args, arg)?);
        Ok(true)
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

/// 启动失败的出口：用法错误一律退 2，运行期失败退 1。
enum Failure {
    Usage(String),
    Runtime(String),
}

impl Failure {
    /// 先报错再退回；两条路径的退出码不同，便于单元与人工区分。
    fn exit(self) -> ExitCode {
        match self {
            Self::Usage(error) => {
                eprintln!("asr-gateway: {error}");
                eprintln!("{USAGE}");
                ExitCode::from(2)
            }
            Self::Runtime(error) => {
                eprintln!("AIRYMAX-ASR {error}");
                ExitCode::from(1)
            }
        }
    }
}

fn main() -> ExitCode {
    match run(env::args().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => failure.exit(),
    }
}

/// 解析选项、绑定套接字并把监听交给 daemon；任何一步失败都映射成 [`Failure`]。
fn run<I: Iterator<Item = String>>(args: I) -> Result<(), Failure> {
    let options = Options::parse(args).map_err(Failure::Usage)?;
    if options.help {
        println!("{USAGE}");
        return Ok(());
    }
    let daemon = bind(&options)?;
    eprintln!(
        "AIRYMAX-ASR ok socket={} model={} gate={}",
        options.socket.display(),
        options.model_dir.display(),
        daemon.gate().status()
    );
    daemon
        .serve()
        .map_err(|error| Failure::Runtime(format!("accept error={error}")))
}

/// 绑定监听；失败信息带上请求的路径，现场可直接对照单元配置。
fn bind(options: &Options) -> Result<Daemon, Failure> {
    Daemon::bind(
        &options.socket,
        &options.model_dir,
        &options.pcm,
        &options.device,
        options.seconds,
    )
    .map_err(|error| Failure::Runtime(format!("bind={} error={error}", options.socket.display())))
}
