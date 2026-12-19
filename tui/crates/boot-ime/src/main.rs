// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// boot-ime 守护进程入口
//
// 只做三件事：读选项、装载词典、把监听交给 daemon 模块。词典读不到或校验
// 不过时按 §14.6 打一次 `ime=no-dict`，用空词典继续服务——按键仍可组合，
// 候选为空，提交为空操作且不回填字母；「是否放行输入」由界面决定，不在这里
// 假装词典可用。启动后再把同一结论写到套接字旁的词典状态文件，状态栏才
// 有据可认，不必去读 journal。
//
// 套接字路径已存在时直接失败，不接管别人的监听。系统单元用
// RuntimeDirectory 管理 /run/airy，正常停止会把残留套接字一起清掉。
//
// SSoT: 0.0.5 方案 §14.6；本 crate 的 SPEC.md §5.2。
// ===========================================================================

//! 守护进程入口：选项解析、词典装载与启动。

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use boot_ime::daemon::{Daemon, SOCKET};
use boot_ime::dict::Dictionary;

/// 默认词典；与 C3-02 的资产落点一致。
const DICT: &str = "/usr/share/airymaxos/ime/base.dict";

/// 用法；`-h` 与参数错误时打印。
const USAGE: &str = "用法: boot-ime [--socket PATH] [--dict PATH]";

/// 命令行选项；未出现的项取默认值。
struct Options {
    socket: PathBuf,
    dict: PathBuf,
    help: bool,
}

impl Options {
    /// 逐项解析；只接受长选项与 `-h`，未知参数直接报错。
    fn parse<I: Iterator<Item = String>>(args: I) -> Result<Self, String> {
        let mut options = Self {
            socket: PathBuf::from(SOCKET),
            dict: PathBuf::from(DICT),
            help: false,
        };
        let mut args = args;
        while let Some(arg) = args.next() {
            options.absorb(&arg, &mut args)?;
        }
        Ok(options)
    }

    /// 应用一项参数；取路径型选项的值时缺失即报错。
    fn absorb<I: Iterator<Item = String>>(
        &mut self,
        arg: &str,
        args: &mut I,
    ) -> Result<(), String> {
        let slot = match arg {
            "--socket" => &mut self.socket,
            "--dict" => &mut self.dict,
            "-h" | "--help" => {
                self.help = true;
                return Ok(());
            }
            other => return Err(format!("未知参数: {other}")),
        };
        *slot = path(args, arg)?;
        Ok(())
    }
}

/// 取选项后紧跟的路径；缺失时报出对应选项名。
fn path<I: Iterator<Item = String>>(args: &mut I, flag: &str) -> Result<PathBuf, String> {
    args.next()
        .map(PathBuf::from)
        .ok_or_else(|| format!("{flag} 缺少路径"))
}

fn main() -> ExitCode {
    let options = match Options::parse(env::args().skip(1)) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("boot-ime: {error}");
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    if options.help {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let dict = load(&options.dict);
    serve(&options, dict)
}

/// 绑定套接字、宣告词典状态并进入服务循环；失败按阶段打点返回非零。
fn serve(options: &Options, dict: Dictionary) -> ExitCode {
    let daemon = match Daemon::at(&options.socket) {
        Ok(daemon) => daemon,
        Err(error) => {
            eprintln!(
                "AIRYMAX-IME bind={} error={error}",
                options.socket.display()
            );
            return ExitCode::from(1);
        }
    };
    eprintln!(
        "AIRYMAX-IME ok socket={} words={}",
        options.socket.display(),
        dict.len()
    );
    if let Err(error) = daemon.announce(&dict) {
        eprintln!("AIRYMAX-IME status error={error}");
    }
    match daemon.serve(Arc::new(dict)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("AIRYMAX-IME accept error={error}");
            ExitCode::from(1)
        }
    }
}

/// 装载词典；任何失败都降级为空词典并留下 `ime=no-dict`。
fn load(path: &Path) -> Dictionary {
    let reason = match fs::read(path) {
        Ok(bytes) => match Dictionary::load(&bytes) {
            Ok(dict) => return dict,
            Err(error) => error.to_string(),
        },
        Err(error) => error.to_string(),
    };
    eprintln!("ime=no-dict path={} reason={reason}", path.display());
    Dictionary::empty()
}
