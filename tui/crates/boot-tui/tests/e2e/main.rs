// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// V-02 会话选择与运行期切换的端到端取证
//
// 这里启动的是 CARGO_BIN_EXE_* 指向的真实二进制，而不是把 switch.rs 的
// 编排在测试里重写一遍——重写只能证明测试自己会演戏，证明不了产品路径。
// 「写 desired → 停旧确认 inactive → 起新 → 等就绪 → 写 mode → 落 journal
// → 失败回滚」这套次序必须由真实进程跑一遍。
//
// 真实二进制通过唯一的 AIRY_SESSION_ROOT 接缝（见 src/root.rs）把
// systemctl／journalctl／chvt／loginctl／fgconsole／ps、会话状态目录、
// /dev/tty1 与 /proc/cmdline 指向临时根；根里放的是会记录状态的假命令。
// 断言只读假命令留下的调用记录、单元状态与 journal，不读被测进程的
// 内部状态。
//
// 覆盖 AC-A10：冷启动两侧选择、命令行旁路、记住上次选择、双向切换、注销回落、
// 忙碌拒绝（单元状态与事务凭据）、陈旧凭据回收、失败回滚、幂等；全程不重启机器。
//
// 另覆盖 AC-V2：追踪号属于单条意图而不是会话（30-interfaces/11-input-ingress
// §2.1），链路从意图进入会话开始。用例用真实意图入口与真执行守护把
// 「输入→确认选择→执行回执」串起来，三处取出的追踪号必须逐字相同；重开
// 会话后必须换成新号。引导选择与退出两步没有请求边界，没有可读回的追踪号。
// ===========================================================================

//! 会话选择与运行期切换的端到端判据。

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use airy_tui_exec::daemon;
use boot_tui::exec_link::{ExecLink, ExecReply};
use boot_tui::frame::App;
use boot_tui::input::{
    Api, InputSource, KeyAction, KeyEvent, Mods, MonoTime, RawBody, RawEvent, SourceKind, TraceId,
    Trust, KEY_ENTER, KEY_Q,
};

/// 被测的运行期切换入口。
const MODE: &str = env!("CARGO_BIN_EXE_airy-session-mode");
/// 被测的引导期选择入口。
const PICK: &str = env!("CARGO_BIN_EXE_airy-session-pick");
/// 临时根内会话状态目录的相对位置。
const SESSION: &str = "run/airymaxos/session";

static SEQ: AtomicU64 = AtomicU64::new(0);

/// 每个用例独占的临时根；析构时整棵删掉，断言失败也不留垃圾。
struct Root {
    dir: PathBuf,
}

impl Root {
    fn new(tag: &str) -> Self {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "airy-e2e-{tag}-{}-{seq}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("建临时根");
        let root = Self { dir };
        root.prepare();
        root
    }

    /// 铺好假命令、命令行、tty1 与假命令的初始状态。
    fn prepare(&self) {
        self.write("proc/cmdline", "\n");
        self.write("dev/tty1", "");
        self.write("fake/journal.log", "");
        self.write("fake/fg", "tty1\n");
        self.write("fake/mainpid", "4242\n");
        self.write("fake/tpgid", "4242\n");
        self.write("fake/system-state", "running\n");
        for (name, body) in FAKES {
            self.install(name, body);
        }
    }

    fn at(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.at(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("建目录");
        }
        fs::write(&path, text).expect("写文件");
    }

    /// 假命令必须是可执行的：真实二进制用 Command 直接拉起它们。
    fn install(&self, name: &str, body: &str) {
        let rel = format!("usr/bin/{name}");
        self.write(&rel, body);
        fs::set_permissions(self.at(&rel), fs::Permissions::from_mode(0o755)).expect("赋可执行位");
    }

    fn text(&self, rel: &str) -> String {
        fs::read_to_string(self.at(rel)).unwrap_or_default()
    }

    /// 读状态目录里的一页（mode／desired）。
    fn page(&self, name: &str) -> String {
        self.text(&format!("{SESSION}/{name}"))
    }

    /// 预置状态页，模拟上一次开机留下的实际态。
    fn seed_page(&self, name: &str, word: &str) {
        self.write(&format!("{SESSION}/{name}"), &format!("{word}\n"));
    }

    /// 预置单元状态，让「停旧」真的有东西可停。
    fn unit(&self, name: &str, state: &str) {
        self.write(&format!("fake/units/{name}"), &format!("{state}\n"));
    }

    /// `--dir` 要的是绝对路径，这里换成字符串交给命令行。
    fn session(&self) -> String {
        self.at(SESSION).to_string_lossy().into_owned()
    }

    fn calls(&self) -> String {
        self.text("fake/calls.log")
    }

    fn called(&self, needle: &str) -> bool {
        self.calls().lines().any(|line| line.contains(needle))
    }

    fn mode(&self, args: &[&str]) -> Output {
        self.spawn(MODE, args)
    }

    fn pick(&self, args: &[&str]) -> Output {
        self.spawn(PICK, args)
    }

    fn spawn(&self, exe: &str, args: &[&str]) -> Output {
        Command::new(exe)
            .args(args)
            .env("AIRY_SESSION_ROOT", &self.dir)
            .output()
            .expect("启动被测二进制")
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn code(out: &Output) -> i32 {
    out.status.code().unwrap_or(-1)
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn expect_code(out: &Output, want: i32, what: &str) {
    let got = code(out);
    assert_eq!(
        got,
        want,
        "{what}：期望退出码 {want}，实际 {got}；stderr={}",
        stderr(out)
    );
}

/// 状态页按词比较：写盘实现总是带一个换行。
fn expect_page(root: &Root, name: &str, want: &str) {
    let got = root.page(name);
    assert_eq!(got.trim(), want, "期望 {name}={want}，实际 {got:?}");
}

fn expect_no_start(root: &Root) {
    assert!(
        !root.called("start"),
        "不应发生任何单元启动，实际调用：{}",
        root.calls()
    );
}

#[test]
fn 冷启动默认进桌面() {
    let root = Root::new("pick-gui");
    let dir = root.session();
    let out = root.pick(&["--dir", &dir, "--timeout", "0", "--default", "gui"]);
    expect_code(&out, 0, "冷启动默认 GUI");
    expect_page(&root, "desired", "gui");
    expect_no_start(&root);
}

#[test]
fn 结论同时写到控制台() {
    let root = Root::new("pick-con");
    root.write("dev/console", "");
    let dir = root.session();
    let out = root.pick(&["--dir", &dir, "--timeout", "0", "--default", "gui"]);
    expect_code(&out, 0, "冷启动默认 GUI");
    let con = std::fs::read_to_string(root.at("dev/console")).expect("读控制台");
    assert!(
        con.contains("AIRYMAX-SESSION choice=gui reason=timeout timeout=0 repeat=5"),
        "控制台行必须带结论、依据与两个窗口，实际 {con:?}"
    );
}

#[test]
fn 冷启动选择终端界面() {
    let root = Root::new("pick-tui");
    let dir = root.session();
    let out = root.pick(&["--dir", &dir, "--timeout", "0", "--default", "tui"]);
    expect_code(&out, 0, "冷启动选择 TUI");
    expect_page(&root, "desired", "tui");
    assert!(
        root.called("systemctl --no-block start boot-tui.service"),
        "TUI 分支必须显式拉起 boot-tui，实际调用：{}",
        root.calls()
    );
}

#[test]
fn 命令行旁路强制桌面() {
    let root = Root::new("pick-off");
    root.write("proc/cmdline", "ro quiet airymax.session=off\n");
    let dir = root.session();
    let out = root.pick(&["--dir", &dir, "--timeout", "0", "--default", "tui"]);
    expect_code(&out, 0, "命令行旁路");
    expect_page(&root, "desired", "gui");
    assert!(
        stderr(&out).contains("reason=cmdline"),
        "期望 journal 记 reason=cmdline，实际 stderr={}",
        stderr(&out)
    );
    expect_no_start(&root);
}

#[test]
fn 无键盘直接进桌面() {
    let root = Root::new("pick-nokbd");
    root.write("sys/class/input/input0/capabilities/key", "0\n");
    let dir = root.session();
    let out = root.pick(&["--dir", &dir, "--timeout", "120", "--default", "tui"]);
    expect_code(&out, 0, "无键盘直接进桌面");
    expect_page(&root, "desired", "gui");
    assert!(
        stderr(&out).contains("reason=no-keyboard"),
        "期望 journal 记 reason=no-keyboard，实际 stderr={}",
        stderr(&out)
    );
    expect_no_start(&root);
}

#[test]
fn 键盘在位不跳过选择() {
    let root = Root::new("pick-kbd");
    root.write("sys/class/input/input0/capabilities/key", "40000000\n");
    let dir = root.session();
    let out = root.pick(&["--dir", &dir, "--timeout", "0", "--default", "tui"]);
    expect_code(&out, 0, "键盘在位");
    expect_page(&root, "desired", "tui");
    assert!(
        !stderr(&out).contains("no-keyboard"),
        "有键盘时不得走跳过分支，实际 stderr={}",
        stderr(&out)
    );
}

#[test]
fn 记住的选择成为下次的超时落点() {
    let root = Root::new("pick-remembered");
    root.write("var/lib/airymaxos/session/preferred", "tui\n");
    let dir = root.session();
    let out = root.pick(&[
        "--dir",
        &dir,
        "--timeout",
        "120",
        "--default",
        "gui",
        "--repeat-timeout",
        "0",
    ]);
    expect_code(&out, 0, "记住上次选择");
    expect_page(&root, "desired", "tui");
}

#[test]
fn 命令行旁路不改写记住的选择() {
    let root = Root::new("pick-keep");
    root.write("var/lib/airymaxos/session/preferred", "tui\n");
    root.write("proc/cmdline", "ro quiet airymax.session=off\n");
    let dir = root.session();
    let out = root.pick(&["--dir", &dir, "--timeout", "0", "--default", "gui"]);
    expect_code(&out, 0, "命令行旁路");
    expect_page(&root, "desired", "gui");
    assert_eq!(
        root.text("var/lib/airymaxos/session/preferred").trim(),
        "tui",
        "设备事实不得覆盖用户选择"
    );
}

#[test]
fn 终端切到桌面成功() {
    let root = Root::new("to-gui");
    root.seed_page("mode", "tui");
    root.seed_page("desired", "tui");
    root.unit("boot-tui.service", "active");
    let out = root.mode(&["--switch", "gui"]);
    expect_code(&out, 0, "TUI→GUI");
    expect_page(&root, "mode", "gui");
    expect_page(&root, "desired", "gui");
    assert!(
        root.called("systemctl stop boot-tui.service"),
        "必须停掉 TUI，实际调用：{}",
        root.calls()
    );
    assert!(
        root.called("start airymax-desktop-ready.service lightdm.service"),
        "必须拉起探针与座位，实际调用：{}",
        root.calls()
    );
    assert!(
        root.called("chvt 7"),
        "前台未自动切换时必须兜底 chvt 7，实际调用：{}",
        root.calls()
    );
    assert!(
        stderr(&out).contains("AIRYMAX-SESSION-MODE from=tui to=gui reason=switch"),
        "期望 journal 成功行，实际 stderr={}",
        stderr(&out)
    );
}

#[test]
fn 桌面切到终端成功() {
    let root = Root::new("to-tui");
    root.seed_page("mode", "gui");
    root.seed_page("desired", "gui");
    root.unit("lightdm.service", "active");
    let out = root.mode(&["--switch", "tui"]);
    expect_code(&out, 0, "GUI→TUI");
    expect_page(&root, "mode", "tui");
    expect_page(&root, "desired", "tui");
    assert!(
        root.called("systemctl stop lightdm.service"),
        "必须停掉桌面，实际调用：{}",
        root.calls()
    );
    assert!(
        root.called("start boot-tui.service"),
        "必须拉起 TUI，实际调用：{}",
        root.calls()
    );
    assert!(
        root.called("chvt 1"),
        "就绪后必须把 tty1 切到前台，实际调用：{}",
        root.calls()
    );
    assert!(
        stderr(&out).contains("AIRYMAX-SESSION-MODE from=gui to=tui reason=switch"),
        "期望 journal 成功行，实际 stderr={}",
        stderr(&out)
    );
}

#[test]
fn 注销回落记录原因() {
    let root = Root::new("logout");
    root.seed_page("mode", "gui");
    root.seed_page("desired", "gui");
    root.write("run/airymaxos/session/switch-reason", "logout\n");
    let out = root.mode(&["--switch", "gui"]);
    expect_code(&out, 0, "注销回落");
    expect_page(&root, "mode", "gui");
    assert!(
        stderr(&out).contains("reason=logout"),
        "期望 journal 记 reason=logout，实际 stderr={}",
        stderr(&out)
    );
}

#[test]
fn 注销请求由事务消费() {
    let root = Root::new("logout-req");
    root.seed_page("mode", "gui");
    root.seed_page("desired", "gui");
    root.write("run/airymaxos/session/switch-reason", "logout\n");
    root.write("run/airymaxos/session/logout-request", "");
    let out = root.mode(&["--switch", "tui"]);
    expect_code(&out, 0, "注销请求");
    expect_page(&root, "mode", "tui");
    assert!(
        !root.at("run/airymaxos/session/logout-request").exists(),
        "事务必须消费请求文件，否则 path 单元不会再触发"
    );
    assert!(
        stderr(&out).contains("reason=logout"),
        "期望 journal 记 reason=logout，实际 stderr={}",
        stderr(&out)
    );
}

#[test]
fn 系统忙时拒绝切换() {
    let root = Root::new("busy");
    root.seed_page("mode", "gui");
    root.seed_page("desired", "gui");
    root.write("fake/system-state", "starting\n");
    let out = root.mode(&["tui"]);
    expect_code(&out, 4, "系统忙时拒绝切换");
    expect_page(&root, "mode", "gui");
    expect_page(&root, "desired", "gui");
    expect_no_start(&root);
}

#[test]
fn 切换凭据在途时两侧都拒绝() {
    let root = Root::new("locked");
    root.seed_page("mode", "gui");
    root.seed_page("desired", "gui");
    let lock = format!("{SESSION}/.switching");
    root.write(&lock, &format!("{}\n", std::process::id()));
    let user: &[&str] = &["tui"];
    let worker: &[&str] = &["--switch", "tui"];
    for args in [user, worker] {
        let out = root.mode(args);
        expect_code(&out, 3, "事务凭据被占用时拒绝");
        assert!(
            stderr(&out).contains("state=busy"),
            "期望 journal 记 state=busy，实际 stderr={}",
            stderr(&out)
        );
    }
    expect_page(&root, "mode", "gui");
    expect_page(&root, "desired", "gui");
    expect_no_start(&root);
    assert!(root.at(&lock).exists(), "非持锁方不得删除他人凭据");
}

#[test]
fn 陈旧凭据可被接管() {
    let root = Root::new("stale");
    root.seed_page("mode", "gui");
    root.seed_page("desired", "gui");
    root.unit("lightdm.service", "active");
    let mut probe = Command::new("true").spawn().expect("起短命子进程");
    let pid = probe.id();
    probe.wait().expect("等短命子进程退出");
    let lock = format!("{SESSION}/.switching");
    root.write(&lock, &format!("{pid}\n"));
    let out = root.mode(&["--switch", "tui"]);
    expect_code(&out, 0, "陈旧凭据接管后完成切换");
    expect_page(&root, "mode", "tui");
    assert!(!root.at(&lock).exists(), "事务结束必须释放凭据");
}

#[test]
fn 停旧失败时回滚() {
    let root = Root::new("rollback");
    root.seed_page("mode", "gui");
    root.seed_page("desired", "gui");
    root.unit("lightdm.service", "active");
    root.write("fake/stop-blocked", "");
    let out = root.mode(&["--switch", "tui"]);
    expect_code(&out, 1, "停旧失败");
    expect_page(&root, "mode", "gui");
    expect_page(&root, "desired", "gui");
    assert!(
        stderr(&out).contains("AIRYMAX-SESSION-SWITCH to=tui switch=failed:still-active"),
        "期望 journal 记失败判据，实际 stderr={}",
        stderr(&out)
    );
    assert!(
        !root.called("start boot-tui.service"),
        "停旧未确认前不得拉起新会话，实际调用：{}",
        root.calls()
    );
}

#[test]
fn 目标模式相同则幂等() {
    let root = Root::new("same");
    root.seed_page("mode", "gui");
    root.seed_page("desired", "gui");
    let out = root.mode(&["gui"]);
    expect_code(&out, 0, "目标模式相同");
    assert!(
        stdout(&out).contains("mode=gui state=unchanged"),
        "期望幂等标记，实际 stdout={}",
        stdout(&out)
    );
    expect_no_start(&root);
}

/// 六个假命令的脚本正文；状态与留痕都落在临时根的 fake/ 下。
const FAKES: [(&str, &str); 6] = [
    ("systemctl", SYSTEMCTL),
    ("journalctl", JOURNALCTL),
    ("chvt", CHVT),
    ("loginctl", LOGINCTL),
    ("fgconsole", FGCONSOLE),
    ("ps", PS),
];

const SYSTEMCTL: &str = r#"#!/bin/sh
# 假 systemctl：单元状态机、调用留痕与就绪标记。
R="${AIRY_SESSION_ROOT:-/}"
F="$R/fake"
mkdir -p "$F/units"
printf 'systemctl %s\n' "$*" >>"$F/calls.log"
put() { printf '%s\n' "$2" >"$F/units/$1"; }
get() { cat "$F/units/$1" 2>/dev/null || printf 'inactive\n'; }
cmd=""
while [ $# -gt 0 ]; do
    case "$1" in
    -*) shift ;;
    *)
        cmd="$1"
        shift
        break
        ;;
    esac
done
case "$cmd" in
is-system-running)
    cat "$F/system-state" 2>/dev/null || printf 'running\n'
    ;;
is-active)
    get "$1"
    ;;
stop)
    [ -e "$F/stop-blocked" ] || put "$1" inactive
    ;;
start)
    for u in "$@"; do
        case "$u" in
        -*) continue ;;
        esac
        if [ -e "$F/no-start-$u" ]; then
            put "$u" failed
        else
            put "$u" active
        fi
        [ "$u" = airymax-desktop-ready.service ] &&
            printf 'AIRYMAX-DESKTOP-READY\n' >>"$F/journal.log"
    done
    ;;
show)
    cat "$F/mainpid" 2>/dev/null || printf '4242\n'
    ;;
esac
exit 0
"#;

const JOURNALCTL: &str = r#"#!/bin/sh
# 假 journalctl：只回放本次切换写入的就绪标记。
R="${AIRY_SESSION_ROOT:-/}"
printf 'journalctl %s\n' "$*" >>"$R/fake/calls.log"
cat "$R/fake/journal.log" 2>/dev/null
exit 0
"#;

const CHVT: &str = r#"#!/bin/sh
# 假 chvt：记录调用并把当前控制台改成目标 VT。
R="${AIRY_SESSION_ROOT:-/}"
printf 'chvt %s\n' "$*" >>"$R/fake/calls.log"
case "$1" in
tty*) printf '%s\n' "$1" >"$R/fake/fg" ;;
*) printf 'tty%s\n' "$1" >"$R/fake/fg" ;;
esac
exit 0
"#;

const LOGINCTL: &str = r#"#!/bin/sh
# 假 loginctl：座位里固定有一个 tty7 会话。
R="${AIRY_SESSION_ROOT:-/}"
printf 'loginctl %s\n' "$*" >>"$R/fake/calls.log"
printf '1 1000 airy seat0 tty7\n'
exit 0
"#;

const FGCONSOLE: &str = r#"#!/bin/sh
# 假 fgconsole：回放当前控制台。
R="${AIRY_SESSION_ROOT:-/}"
printf 'fgconsole\n' >>"$R/fake/calls.log"
cat "$R/fake/fg" 2>/dev/null || printf 'tty1\n'
exit 0
"#;

const PS: &str = r#"#!/bin/sh
# 假 ps：只实现 tpgid 探针，返回预置的进程组。
R="${AIRY_SESSION_ROOT:-/}"
printf 'ps %s\n' "$*" >>"$R/fake/calls.log"
cat "$R/fake/tpgid" 2>/dev/null || printf '%s\n' "${4:-0}"
exit 0
"#;

// === AC-V2：会话全程同一追踪号 ===
//
// 引导选择与运行期切换没有请求边界，追踪号属于单条意图，链路从意图进入
// 会话时开始。这里用真实意图入口与真执行守护把「输入→确认选择→执行回执」
// 串起来：三处取出的值必须逐字相同。启动步只有首帧、退出步只落 state/note，
// 两步都没有可读回的追踪号，缺口由用例注释写明，不用测试自建的常量顶替。

/// 起一个真执行守护；线程活到进程结束。
fn serve_exec(path: &Path) {
    let listener = daemon::bind(path).expect("守护可绑定");
    thread::spawn(move || {
        let _ = daemon::serve(listener);
    });
}

/// 跑一次会话，返回输入步取到的追踪号。
fn one_session(input: &Path, exec: &Path, tag: u64) -> String {
    let mut api = Api::at(input).expect("入口可建");
    let mut app = App::new(100, 30);

    // 启动：首帧上屏；此时还没有请求，追踪号随意图进入。
    app.draw();
    assert!(!app.bytes().is_empty(), "启动后首帧必须可观测");

    // 输入：真实入口把意图里的 trace_id 原样产出为事件。
    let sent = fresh_trace(tag);
    let got = intake(&mut api, input, &[&intent_line(&sent)]);
    assert_eq!(got.len(), 1, "入口必须产出一条事件");
    let incoming = got[0].trace_id.to_hex();
    assert_eq!(incoming, sent, "入口必须原样取用意图里的追踪号");
    assert_eq!(
        incoming.len(),
        TraceId::HEX_LEN,
        "追踪号必须是 32 位十六进制"
    );
    assert_ne!(
        "0".repeat(TraceId::HEX_LEN),
        incoming,
        "追踪号不得是全零占位"
    );
    app.step(&got);

    app.draw();
    let seen = screen(&app);
    assert!(seen.contains("确认执行"), "确认框应上屏：{seen}");

    // 选择：Enter 确认，待执行请求必须沿用输入事件的追踪号。
    app.step(&[key_event(KEY_ENTER)]);
    let asks = app.take_asks();
    assert_eq!(asks.len(), 1, "确认后应有且只有一条待执行请求");
    let (action, chosen) = &asks[0];
    assert_eq!(action, "disk.status");
    assert!(!chosen.is_empty(), "确认选择的追踪号不得为空");
    assert_eq!(chosen, &incoming, "确认选择必须沿用输入事件的追踪号");

    // 执行：真守护的回执必须带回同一个追踪号。
    let mut link = ExecLink::new(exec);
    let answered = link.ask(action, chosen).expect("守护必有应答");
    assert_eq!(answered.trace, *chosen, "执行回执必须带回同一追踪号");
    assert!(!answered.trace.is_empty(), "回执追踪号不得为空");
    app.exec_reply(ExecReply {
        action: action.clone(),
        outcome: Ok(answered),
    });
    app.draw();
    let seen = screen(&app);
    let mark = format!("已提交（追踪 {}…）", &chosen[..8]);
    assert!(seen.contains(&mark), "屏面必须显示同一追踪号：{seen}");

    // 退出：会话结束；会话状态文件只存 state/note，没有可读回的追踪号。
    app.step(&[key_event(KEY_Q)]);
    assert!(app.done(), "q 必须结束会话");
    incoming
}

/// AC-V2：输入、确认选择与执行回执携带同一个追踪号，重开会话后不得沿用。
#[test]
fn 会话全程同一追踪号() {
    let root = Root::new("trace");
    let input = root.at("input.sock");
    let exec = root.at("exec.sock");
    serve_exec(&exec);
    let first = one_session(&input, &exec, 1);
    let second = one_session(&input, &exec, 2);
    assert_ne!(first, second, "重开会话不得沿用上一次请求的追踪号");
}

/// 运行期生成一个 32 位十六进制追踪号；每个会话各取一个新号。
fn fresh_trace(tag: u64) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!("{:016x}{:016x}", (nanos >> 64) as u64, (nanos as u64) ^ tag)
}

/// 一条执行类意图；追踪号按真实客户端口径写进 JSON。
fn intent_line(trace: &str) -> String {
    format!(
        r#"{{"schema":"airy.intent/1","trace_id":"{trace}","ts":"2026-11-17T10:02:11+08:00","source":{{"kind":"api","device":"sock"}},"trust":{{"level":"T1","principal":"uid:1000"}},"session":{{"mode":"tui","id":"s-1"}},"payload":{{"kind":"structured","structured":{{"action":"disk.status"}}}}}}"#
    )
}

/// 一枚按下键。
fn key_event(code: u16) -> RawEvent {
    RawEvent {
        trace_id: TraceId([0; 16]),
        source: SourceKind::Key,
        trust: Trust::T1,
        at: MonoTime(0),
        body: RawBody::Key(KeyEvent {
            code,
            mods: Mods::default(),
            action: KeyAction::Press,
        }),
    }
}

/// 整屏文本。
fn screen(app: &App) -> String {
    String::from_utf8_lossy(app.bytes()).into_owned()
}

/// 把几行意图写进入口并等事件浮出；超时按已收到的继续。
fn intake(api: &mut Api, path: &Path, lines: &[&str]) -> Vec<RawEvent> {
    let mut stream = UnixStream::connect(path).expect("客户端可连入口");
    for line in lines {
        writeln!(stream, "{line}").expect("可写");
    }
    stream.flush().expect("可冲刷");
    let mut got = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(500);
    while got.len() < lines.len() && Instant::now() < deadline {
        got.extend(api.drain(8).expect("入口恒可读"));
        if got.len() < lines.len() {
            thread::sleep(Duration::from_millis(10));
        }
    }
    got
}
