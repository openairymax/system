// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 运行目录套接字（run-sock）
//
// boot-ime、asr-gateway 与 airy-tui-exec 三个守护共用 RuntimeDirectory=airy，
// 并靠 RuntimeDirectoryPreserve=yes 让 /run/airy 跨停止保留：任何一条单元
// 停止时都不该替另两条删目录。代价是崩溃或被杀之后套接字文件留在原地，
// 重启时 bind 撞上 EADDRINUSE；若照旧直接失败，Restart 几次后被启动限流
// 打进 failed，守护再也起不来。
//
// 判据不是「路径存在」，而是「有没有人在听」：先 connect 探测，被拒即上次
// 进程留下的死文件，删掉后由调用方重绑；连得上也不能立即定罪——内核对刚
// 关闭的监听者有一段延迟释放，窗口内 connect 照样成功，因此连上后让步再
// 重探，始终连得上才判活实例，保持 AddrInUse 让新实例启动失败。非套接字
// 文件一律不删——误放的普通文件不该被当成残留清理掉。
//
// 这段逻辑若在三个守护里各写一遍，就成了三份必须同步修改的复制品；因此
// 收在一个库 crate 里，单元测试也只在这里维护。
//
// SSoT: 0.0.5 方案 §17.16.2 C3-09、C3-10。
// ===========================================================================

//! 运行目录套接字：带残留回收的绑定。

use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::thread;
use std::time::Duration;

/// 探测轮数：连上后让步重探的次数上限，始终连得上才判活实例。
const PROBE_ROUNDS: usize = 3;

/// 两个探测轮次之间的让步间隔；给内核留出释放已关闭监听者的时间。
const PROBE_LINGER_MS: u64 = 25;

/// 绑定 `path`，撞上 `EADDRINUSE` 时先判定占用者再决定回收还是拒绝。
///
/// 绑定成功后把套接字收到 `0660`（属主与属组可读写）。共用运行时目录的
/// 几个守护以不同用户运行：套接字若沿用调用方的 `UMask=0077` 会只剩属主
/// 可读写，同组客户端（`amuser`）连接即 `EACCES`。属组由单元的 `Group=`
/// 决定，因此这里只放行属组，不放开其他用户。
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    let listener = bind_or_reclaim(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o660))?;
    Ok(listener)
}

fn bind_or_reclaim(path: &Path) -> io::Result<UnixListener> {
    match UnixListener::bind(path) {
        Ok(listener) => Ok(listener),
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
            reclaim(path)?;
            UnixListener::bind(path)
        }
        Err(error) => Err(error),
    }
}

/// 回收上次异常退出留下的套接字。
///
/// 返回 `Ok(())` 表示路径已空出，可以重绑：路径不存在，或死套接字已被
/// 删除。`AddrInUse` 表示另一个实例在监听；`AlreadyExists` 表示路径被非
/// 套接字文件占用。后两种都不动文件。
///
/// 「连上」不等于「有人」：内核对刚关闭的监听者有一段延迟释放，窗口内
/// connect 仍会成功，单次探测会把残留死文件误判成活实例、让守护起不来。
/// 因此连上后让步一轮再探；死文件会在其中一轮变成「连接被拒」，始终连
/// 得上才是真正的活实例。
fn reclaim(path: &Path) -> io::Result<()> {
    for round in 0..PROBE_ROUNDS {
        if round > 0 {
            thread::sleep(Duration::from_millis(PROBE_LINGER_MS));
        }
        if probe(path)? {
            return Ok(());
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrInUse,
        format!("{} 已有实例在监听", path.display()),
    ))
}

/// 单轮探测：连上返回 `false`（可能活、也可能还没放干净），路径已空出返回
/// `true`。连接被拒不区分「死套接字」与「误放的普通文件」——后者交由
/// [`clear`] 判定并拒绝。
fn probe(path: &Path) -> io::Result<bool> {
    match UnixStream::connect(path) {
        Ok(_) => Ok(false),
        Err(error) => probe_err(path, error),
    }
}

fn probe_err(path: &Path, error: io::Error) -> io::Result<bool> {
    match error.kind() {
        io::ErrorKind::ConnectionRefused => {
            clear(path)?;
            Ok(true)
        }
        io::ErrorKind::NotFound => Ok(true),
        _ => Err(error),
    }
}

/// 把连不上的路径清给下一次绑定；非套接字文件一律不动。
fn clear(path: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(path)?.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} 已存在且不是套接字", path.display()),
        ));
    }
    fs::remove_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// 独立临时目录；并行用例之间不共享套接字。
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("airy-run-sock-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[test]
    fn missing_path_binds() {
        let dir = scratch("fresh");
        let path = dir.join("fresh.sock");
        let listener = bind(&path).expect("空路径应能绑定");
        assert!(UnixStream::connect(&path).is_ok(), "新监听者应能连上");
        drop(listener);
        fs::remove_dir_all(&dir).expect("清理");
    }

    #[test]
    fn bound_socket_is_group_writable() {
        let dir = scratch("mode");
        let path = dir.join("mode.sock");
        let listener = bind(&path).expect("空路径应能绑定");
        let mode = fs::metadata(&path).expect("取元数据").permissions().mode();
        assert_eq!(mode & 0o777, 0o660, "属主与属组可读写，其他用户无权限");
        drop(listener);
        fs::remove_dir_all(&dir).expect("清理");
    }

    #[test]
    fn stale_socket_is_reclaimed() {
        let dir = scratch("stale");
        let path = dir.join("stale.sock");
        drop(UnixListener::bind(&path).expect("先留下残留套接字"));
        let listener = bind(&path).expect("残留套接字应被回收后重绑");
        assert!(UnixStream::connect(&path).is_ok(), "重绑后应指向新监听者");
        drop(listener);
        fs::remove_dir_all(&dir).expect("清理");
    }

    /// 直接压在延迟释放的窗口上：close 后不做任何等待立即重绑。窗口内
    /// connect 仍会成功，单次探测会把死文件误判成活实例。
    #[test]
    fn rebinding_right_after_close_still_reclaims() {
        let dir = scratch("linger");
        let path = dir.join("linger.sock");
        for _ in 0..5 {
            drop(bind(&path).expect("先占住路径"));
            let listener = bind(&path).expect("关闭后立即重绑仍应回收成功");
            assert!(UnixStream::connect(&path).is_ok(), "重绑后应指向新监听者");
            drop(listener);
        }
        fs::remove_dir_all(&dir).expect("清理");
    }

    #[test]
    fn live_socket_is_refused() {
        let dir = scratch("live");
        let path = dir.join("live.sock");
        let _live = UnixListener::bind(&path).expect("先占位");
        let error = bind(&path).expect_err("另一实例在监听时必须拒绝");
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        fs::remove_dir_all(&dir).expect("清理");
    }

    #[test]
    fn regular_file_is_not_removed() {
        let dir = scratch("file");
        let path = dir.join("file.sock");
        fs::write(&path, b"not a socket").expect("放一个普通文件");
        let error = bind(&path).expect_err("普通文件不能被当成残留套接字");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).expect("文件仍在"), b"not a socket");
        fs::remove_dir_all(&dir).expect("清理");
    }
}
