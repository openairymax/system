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
// 进程留下的死文件，删掉后由调用方重绑；连得上说明另一个实例在服务，保持
// AddrInUse 让新实例启动失败。非套接字文件一律不删——误放的普通文件不该
// 被当成残留清理掉。
//
// 这段逻辑若在三个守护里各写一遍，就成了三份必须同步修改的复制品；因此
// 收在一个库 crate 里，单元测试也只在这里维护。
//
// SSoT: 0.0.5 方案 §17.16.2 C3-09。
// ===========================================================================

//! 运行目录套接字：带残留回收的绑定。

use std::fs;
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

/// 绑定 `path`，撞上 `EADDRINUSE` 时先判定占用者再决定回收还是拒绝。
///
/// 返回的监听者已在 `path` 上；调用方若需要收紧权限，在此之后设置。
pub fn bind(path: &Path) -> io::Result<UnixListener> {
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
fn reclaim(path: &Path) -> io::Result<()> {
    match UnixStream::connect(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("{} 已有实例在监听", path.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
            if !fs::symlink_metadata(path)?.file_type().is_socket() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} 已存在且不是套接字", path.display()),
                ));
            }
            fs::remove_file(path)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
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
    fn stale_socket_is_reclaimed() {
        let dir = scratch("stale");
        let path = dir.join("stale.sock");
        drop(UnixListener::bind(&path).expect("先留下残留套接字"));
        let listener = bind(&path).expect("残留套接字应被回收后重绑");
        assert!(UnixStream::connect(&path).is_ok(), "重绑后应指向新监听者");
        drop(listener);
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
