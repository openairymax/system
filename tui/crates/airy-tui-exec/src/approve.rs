// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 审批链（root 预置批准文件）
//
// 高危动作执行前必须命中一条 root 投放的批准文件，否则拒绝。批准以
// 「argv 数组按 NUL 连接的 SHA-256」为准，不用命令行字符串：同一序列只有
// 一种解释，与 shell 的引号与展开规则无关。
//
// 目录与文件都视为不可信输入。任一文件属主不是约定属主、或 group/other
// 持有写位、或是符号链接、或解析不出来，整条链判不可信并拒绝——宁可误
// 拒，也不能把「被改过的文件」当成合法批准。
//
// 本版不做模式匹配（如 `dnf install *`），一条命令一个批准；交互式审批与
// 一次性凭据依赖 logind 会话，顺延到 dock 侧。
//
// SSoT: 0.0.5 §14.9；30-interfaces/11-input-ingress.md §5.1。
// ===========================================================================

//! 批准文件校验：目录扫描、属主与写位、摘要匹配与有效期。

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
use std::os::unix::fs::PermissionsExt;

/// 批准文件目录；由安装脚本或 root 手工投放。
pub const DIR: &str = "/etc/airymaxos/system/tui/approvals.d";

/// 校验参数：约定属主与当前时刻。生产固定为 root 与系统时钟，用例可替换。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rule {
    /// 批准文件与目录必须归属的 uid。
    pub owner: u32,
    /// 当前 Unix 时刻，用于判定 `expires`。
    pub now: u64,
}

impl Rule {
    /// 生产口径：属主为 root，时刻取系统时钟。
    pub fn root() -> Self {
        Self {
            owner: 0,
            now: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |age| age.as_secs()),
        }
    }
}

/// 命中一条批准文件的结果；文件名进审计行。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Permit {
    /// 命中的批准文件名，形如 `<action>.conf`。
    pub file: String,
}

/// 拒绝原因；三种都映射到 `approval-required` 与 `-EACCES`，审计行按需区分。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// 没有对应动作的批准文件，或摘要不匹配。
    Missing,
    /// `expires` 已过。
    Expired,
    /// 目录或文件不可信：属主、写位、类型或内容任一不满足。
    Insecure,
}

impl Refusal {
    /// 审计行里的拒绝原因，取值与 §14.9 一致。
    pub fn reason(self) -> &'static str {
        match self {
            Self::Missing => "no_approval",
            Self::Expired => "approval_expired",
            Self::Insecure => "approval_insecure",
        }
    }
}

/// 以给定目录与参数校验；生产固定传 [`DIR`] 与 [`Rule::root`]，用例可替换。
pub fn check_in(dir: &Path, rule: &Rule, action: &str, digest: &str) -> Result<Permit, Refusal> {
    let entry = scan(dir, rule, action)?.ok_or(Refusal::Missing)?;
    if entry.digest != digest {
        return Err(Refusal::Missing);
    }
    if entry.expires.is_some_and(|end| end < rule.now) {
        return Err(Refusal::Expired);
    }
    Ok(Permit {
        file: format!("{action}.conf"),
    })
}

/// 一条批准文件解析后的内容。
#[derive(Default)]
struct Entry {
    digest: String,
    expires: Option<u64>,
}

/// 扫描目录并校验整条链，返回目标动作的条目（不存在则 `None`）。
fn scan(dir: &Path, rule: &Rule, action: &str) -> Result<Option<Entry>, Refusal> {
    if !dir_ok(dir, rule)? {
        return Ok(None);
    }
    walk(dir, rule, action)
}

/// 逐个条目校验并收下命中目标动作的条目。
fn walk(dir: &Path, rule: &Rule, action: &str) -> Result<Option<Entry>, Refusal> {
    let mut found = None;
    for item in entries(dir)? {
        visit(&entry_path(item)?, rule, action, &mut found)?;
    }
    Ok(found)
}

/// 打开批准目录；读不了即不可信。
fn entries(dir: &Path) -> Result<fs::ReadDir, Refusal> {
    fs::read_dir(dir).map_err(|_| Refusal::Insecure)
}

/// 取单个条目的路径；目录读取中途失败同样判不可信。
fn entry_path(item: io::Result<fs::DirEntry>) -> Result<PathBuf, Refusal> {
    item.map_err(|_| Refusal::Insecure)
        .map(|entry| entry.path())
}

/// 校验单个条目，并在名字对上动作时解析出条目内容。
fn visit(path: &Path, rule: &Rule, action: &str, found: &mut Option<Entry>) -> Result<(), Refusal> {
    let name = checked_name(path, rule)?;
    if name == format!("{action}.conf") {
        *found = Some(load(path)?);
    }
    Ok(())
}

/// 条目必须是 `.conf` 且整条链可信。
fn checked_name(path: &Path, rule: &Rule) -> Result<String, Refusal> {
    let name = file_name(path)?;
    if !name.ends_with(".conf") || !file_ok(path, rule)? {
        return Err(Refusal::Insecure);
    }
    Ok(name)
}

/// 目录必须存在且可信；不存在返回 `Ok(false)`（尚无批准）。
fn dir_ok(dir: &Path, rule: &Rule) -> Result<bool, Refusal> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(err) => return missing_or(&err),
    };
    if meta.is_dir() && owned(&meta, rule) {
        Ok(true)
    } else {
        Err(Refusal::Insecure)
    }
}

/// 元数据取不到：不存在视为尚无批准，其余都判不可信。
fn missing_or(err: &io::Error) -> Result<bool, Refusal> {
    if err.kind() == io::ErrorKind::NotFound {
        Ok(false)
    } else {
        Err(Refusal::Insecure)
    }
}

/// 单个条目必须是普通文件、约定属主、且 group/other 无写位。
fn file_ok(path: &Path, rule: &Rule) -> Result<bool, Refusal> {
    let meta = fs::symlink_metadata(path).map_err(|_| Refusal::Insecure)?;
    Ok(meta.is_file() && owned(&meta, rule))
}

/// 属主与写位判定；目录与文件共用同一口径。
fn owned(meta: &fs::Metadata, rule: &Rule) -> bool {
    meta.uid() == rule.owner && meta.mode() & 0o022 == 0
}

/// 取文件名的 UTF-8 形式；非 UTF-8 名字无法与动作对上，按不可信处理。
fn file_name(path: &Path) -> Result<String, Refusal> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .ok_or(Refusal::Insecure)
}

/// 解析批准文件；任何未知键、缺字段或格式错误都返回不可信。
fn load(path: &Path) -> Result<Entry, Refusal> {
    let text = fs::read_to_string(path).map_err(|_| Refusal::Insecure)?;
    let mut entry = Entry::default();
    for line in text.lines().map(str::trim).filter(|line| meaningful(line)) {
        fill(&mut entry, line)?;
    }
    if entry.digest.is_empty() {
        return Err(Refusal::Insecure);
    }
    Ok(entry)
}

/// 空行与 `#` 注释不参与解析。
fn meaningful(line: &str) -> bool {
    !line.is_empty() && !line.starts_with('#')
}

/// 解析一行 `键 = 值`；未知键即不可信。
fn fill(entry: &mut Entry, line: &str) -> Result<(), Refusal> {
    let (key, value) = line.split_once('=').ok_or(Refusal::Insecure)?;
    let value = value.trim();
    match key.trim() {
        "match" => set_digest(entry, value),
        "expires" => set_expiry(entry, value),
        _ => Err(Refusal::Insecure),
    }
}

/// 写入摘要字段。
fn set_digest(entry: &mut Entry, value: &str) -> Result<(), Refusal> {
    entry.digest = match_of(value)?;
    Ok(())
}

/// 写入过期时刻字段。
fn set_expiry(entry: &mut Entry, value: &str) -> Result<(), Refusal> {
    entry.expires = Some(value.parse().map_err(|_| Refusal::Insecure)?);
    Ok(())
}

/// 取 `sha256:<hex>` 里的摘要；长度或字符不合规即不可信。
fn match_of(value: &str) -> Result<String, Refusal> {
    let text = value.trim_matches('"');
    let hex = text.strip_prefix("sha256:").ok_or(Refusal::Insecure)?;
    let shaped = hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit());
    if !shaped {
        return Err(Refusal::Insecure);
    }
    Ok(hex.to_ascii_lowercase())
}

/// 用例目录：每次以进程号与名字区分，避免互踩。
#[cfg(test)]
fn stage(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("airy-approval-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("建用例目录");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("目录权限");
    dir
}

#[cfg(test)]
fn put(dir: &Path, name: &str, text: &str, mode: u32) {
    let path = dir.join(name);
    fs::write(&path, text).expect("写批准文件");
    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("文件权限");
}

#[cfg(test)]
fn rule(now: u64) -> Rule {
    Rule {
        owner: rustix::process::getuid().as_raw(),
        now,
    }
}

#[cfg(test)]
const GOOD: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_digest_grants_the_action() {
        let dir = stage("grant");
        put(
            &dir,
            "disk.grow.conf",
            &format!("match = \"sha256:{GOOD}\""),
            0o644,
        );
        let permit = check_in(&dir, &rule(100), "disk.grow", GOOD).expect("应命中");
        assert_eq!(permit.file, "disk.grow.conf");
        fs::remove_dir_all(&dir).expect("清理");
    }

    #[test]
    fn absent_or_different_digest_is_refused() {
        let dir = stage("missing");
        put(
            &dir,
            "disk.grow.conf",
            &format!("match = \"sha256:{GOOD}\""),
            0o644,
        );
        assert_eq!(
            check_in(&dir, &rule(100), "disk.resize", GOOD).err(),
            Some(Refusal::Missing),
            "没有对应动作的批准文件"
        );
        let other = "f".repeat(64);
        assert_eq!(
            check_in(&dir, &rule(100), "disk.grow", &other).err(),
            Some(Refusal::Missing),
            "摘要不匹配视同没有批准"
        );
        fs::remove_dir_all(&dir).expect("清理");
    }

    #[test]
    fn expired_approval_is_refused() {
        let dir = stage("expired");
        put(
            &dir,
            "disk.grow.conf",
            &format!("match = \"sha256:{GOOD}\"\nexpires = 500\n"),
            0o644,
        );
        assert!(
            check_in(&dir, &rule(500), "disk.grow", GOOD).is_ok(),
            "未过期"
        );
        assert_eq!(
            check_in(&dir, &rule(501), "disk.grow", GOOD).err(),
            Some(Refusal::Expired)
        );
        fs::remove_dir_all(&dir).expect("清理");
    }

    #[test]
    fn writable_or_foreign_files_poison_the_chain() {
        let dir = stage("insecure");
        put(
            &dir,
            "disk.grow.conf",
            &format!("match = \"sha256:{GOOD}\""),
            0o664,
        );
        assert_eq!(
            check_in(&dir, &rule(100), "disk.grow", GOOD).err(),
            Some(Refusal::Insecure),
            "group 写位即不可信"
        );
        fs::set_permissions(
            dir.join("disk.grow.conf"),
            fs::Permissions::from_mode(0o644),
        )
        .expect("恢复权限");
        let stranger = Rule {
            owner: rule(100).owner.wrapping_add(1),
            now: 100,
        };
        assert_eq!(
            check_in(&dir, &stranger, "disk.grow", GOOD).err(),
            Some(Refusal::Insecure),
            "属主不是约定用户即不可信"
        );
        fs::remove_dir_all(&dir).expect("清理");
    }

    #[test]
    fn broken_entries_are_insecure() {
        let dir = stage("broken");
        put(&dir, "disk.grow.conf", "digest = 1\n", 0o644);
        assert_eq!(
            check_in(&dir, &rule(100), "disk.grow", GOOD).err(),
            Some(Refusal::Insecure),
            "未知键"
        );
        put(&dir, "disk.grow.conf", "match = \"sha256:abc\"\n", 0o644);
        assert_eq!(
            check_in(&dir, &rule(100), "disk.grow", GOOD).err(),
            Some(Refusal::Insecure),
            "摘要长度不足"
        );
        put(&dir, "notes.txt", "", 0o644);
        fs::remove_file(dir.join("disk.grow.conf")).expect("删除");
        assert_eq!(
            check_in(&dir, &rule(100), "disk.grow", GOOD).err(),
            Some(Refusal::Insecure),
            "目录里出现非批准文件"
        );
        fs::remove_dir_all(&dir).expect("清理");
    }

    #[test]
    fn missing_directory_is_no_approval() {
        let dir = std::env::temp_dir().join(format!("airy-approval-{}-absent", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(
            check_in(&dir, &rule(100), "disk.grow", GOOD).err(),
            Some(Refusal::Missing)
        );
    }

    #[test]
    fn reasons_match_the_audit_vocabulary() {
        assert_eq!(Refusal::Missing.reason(), "no_approval");
        assert_eq!(Refusal::Expired.reason(), "approval_expired");
        assert_eq!(Refusal::Insecure.reason(), "approval_insecure");
    }

    #[test]
    fn a_readonly_approval_rejects_rewrites_from_unprivileged_callers() {
        if rustix::process::getuid().as_raw() == 0 {
            return; // root 不受 0444 约束，本用例只在非特权下有意义
        }
        let dir = stage("readonly");
        put(
            &dir,
            "disk.grow.conf",
            &format!("match = \"sha256:{GOOD}\""),
            0o444,
        );
        let err = fs::OpenOptions::new()
            .write(true)
            .open(dir.join("disk.grow.conf"))
            .expect_err("只读批准文件不应可写");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        fs::remove_dir_all(&dir).expect("清理");
    }

    #[test]
    fn removing_the_approval_returns_the_action_to_missing() {
        let dir = stage("removed");
        put(
            &dir,
            "disk.grow.conf",
            &format!("match = \"sha256:{GOOD}\""),
            0o644,
        );
        assert!(check_in(&dir, &rule(100), "disk.grow", GOOD).is_ok());
        fs::remove_file(dir.join("disk.grow.conf")).expect("删除批准文件");
        assert_eq!(
            check_in(&dir, &rule(100), "disk.grow", GOOD).err(),
            Some(Refusal::Missing),
            "删掉批准后同一条命令回到「没有批准」"
        );
        fs::remove_dir_all(&dir).expect("清理");
    }
}
