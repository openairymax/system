// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 两个 socket 客户端共用的连接骨架（C3-03／C3-05）
//
// IME 与语音连的是不同守护、帧不同、序号起点也不同，但「惰性连接、读写超时、
// 按行收发、失败分档」是同一件事。这一段只放两者逐字相同的部分：阈值与连接
// 口径各写一份，改数字时必然漏改一处，质量门禁也把重复窗口判红。
// ===========================================================================

//! 连接骨架：建连、读写超时、按行收发与失败分档。

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 内核把读超时量化到时钟节拍：`CONFIG_HZ` 最低 100，一拍 10ms，实际等待
/// 会按节拍边界返回，比请求值早至多一拍。超时类断言按这个容差定下限。
#[cfg(test)]
pub(crate) const TICK: Duration = Duration::from_millis(10);

/// 建连与收发的失败分档；各客户端再映射到自己的状态枚举。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Trouble {
    /// socket 不存在、无人监听或无权连接。
    Missing,
    /// 对端无应答、应答超限或读写失败。
    Slow,
}

/// 一条已建立的连接；读写共用同一个 socket，应答按行缓冲。
pub(crate) struct Link {
    pub(crate) stream: UnixStream,
    pub(crate) reader: BufReader<UnixStream>,
}

/// 连上并设好读写超时；不握手，握手归各自的协议。
pub(crate) fn connect(path: &Path, wait: Duration) -> Result<Link, Trouble> {
    let stream = UnixStream::connect(path).map_err(decide)?;
    stream
        .set_read_timeout(Some(wait))
        .map_err(|_| Trouble::Slow)?;
    stream
        .set_write_timeout(Some(wait))
        .map_err(|_| Trouble::Slow)?;
    let reader = BufReader::new(stream.try_clone().map_err(|_| Trouble::Slow)?);
    Ok(Link { stream, reader })
}

impl Link {
    /// 单独放宽或收紧读超时；长请求（语音的 `stop`）要覆盖采集窗口。
    pub(crate) fn wait(&self, wait: Duration) -> Result<(), Trouble> {
        self.stream
            .set_read_timeout(Some(wait))
            .map_err(|_| Trouble::Slow)
    }

    /// 写一段已编码的帧；换行由调用方补，帧尾语义各协议不同。
    pub(crate) fn send(&mut self, line: &str) -> Result<(), Trouble> {
        self.stream
            .write_all(line.as_bytes())
            .and_then(|()| self.stream.flush())
            .map_err(|_| Trouble::Slow)
    }

    /// 读一行；超过帧上限即判超时，不截断后继续。
    pub(crate) fn take(&mut self, max: usize) -> Result<String, Trouble> {
        let mut bytes = Vec::new();
        Read::take(&mut self.reader, max as u64 + 2)
            .read_until(b'\n', &mut bytes)
            .map_err(|_| Trouble::Slow)?;
        if bytes.is_empty() || bytes.len() > max + 1 {
            return Err(Trouble::Slow);
        }
        core::str::from_utf8(&bytes)
            .map(str::to_owned)
            .map_err(|_| Trouble::Slow)
    }
}

/// 客户端骨架：地址、会话名、序号、连接与状态；两个通道共用这一份字段。
pub(crate) struct Client<S> {
    pub(crate) path: PathBuf,
    pub(crate) session: String,
    pub(crate) seq: u64,
    pub(crate) link: Option<Link>,
    state: S,
}

impl<S: Copy> Client<S> {
    /// 只记下地址、会话名与初始状态，不做任何 I/O。
    pub(crate) fn new(path: impl Into<PathBuf>, session: impl Into<String>, idle: S) -> Self {
        Self {
            path: path.into(),
            session: session.into(),
            seq: 0,
            link: None,
            state: idle,
        }
    }

    /// 当前状态；未探测过时为构造时给的初值。
    pub(crate) fn state(&self) -> S {
        self.state
    }

    /// 惰性探测：已连接直接回报；否则跑一次握手，成功落到 `ready`。
    ///
    /// 握手内容各协议不同，由调用方以闭包给出；两个客户端的「已连接就不再
    /// 探测」与「失败落在握手给出的状态」必须一致，因此共用这一段。
    pub(crate) fn probe<F>(&mut self, ready: S, handshake: F) -> S
    where
        F: FnOnce(&mut Self) -> Result<(), S>,
    {
        if self.link.is_some() {
            return self.state;
        }
        let state = match handshake(self) {
            Ok(()) => ready,
            Err(state) => {
                // 握手失败留下的半开连接不可再用：留着它，下一次 `probe`
                // 会因为 `link.is_some()` 直接回报旧状态，守护恢复后再也
                // 接不回来。丢连接让下一次探测重新建连。
                self.cut();
                state
            }
        };
        self.mark(state)
    }

    /// 落状态并返回，便于 `Err(self.mark(s))` 的写法。
    pub(crate) fn mark(&mut self, state: S) -> S {
        self.state = state;
        state
    }

    /// 连上并挂到骨架；握手由各协议自己完成。
    pub(crate) fn attach(&mut self, wait: Duration) -> Result<(), Trouble> {
        self.link = Some(connect(&self.path, wait)?);
        Ok(())
    }

    /// 取连接；未连接时为 `None`。
    pub(crate) fn link(&mut self) -> Option<&mut Link> {
        self.link.as_mut()
    }

    /// 序号前移一格并返回；两个协议都要求严格递增。
    pub(crate) fn next(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    /// 应答确认后落定序号。
    pub(crate) fn settle(&mut self, seq: u64) {
        self.seq = seq;
    }

    /// 丢连接；状态由调用方决定。
    pub(crate) fn cut(&mut self) {
        self.link = None;
    }

    /// 重置为未探测：断连、序号归零、状态回到给定初值。
    pub(crate) fn reset(&mut self, idle: S) {
        self.link = None;
        self.seq = 0;
        self.state = idle;
    }
}

/// 连接失败的分档：没有 socket／没人监听算缺失，其余等待类算超时。
fn decide(error: std::io::Error) -> Trouble {
    match error.kind() {
        ErrorKind::NotFound | ErrorKind::ConnectionRefused | ErrorKind::PermissionDenied => {
            Trouble::Missing
        }
        _ => Trouble::Slow,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(1);

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Probe {
        Idle,
        Ready,
        Slow,
    }

    /// 连上之后握手失败：半开连接必须丢掉，下一次探测才有机会重连。
    #[test]
    fn a_failed_handshake_leaves_nothing_to_reuse() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "boot-tui-link-{}-{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let _listener = UnixListener::bind(&path).expect("可监听");
        let mut client = Client::new(&path, "s-0", Probe::Idle);
        let state = client.probe(Probe::Ready, |core| {
            core.attach(Duration::from_millis(10))
                .map_err(|_| Probe::Slow)?;
            Err(Probe::Slow)
        });
        assert_eq!(state, Probe::Slow);
        assert!(client.link().is_none(), "握手失败不得留下可复用连接");
        let _ = std::fs::remove_file(&path);
    }
}
