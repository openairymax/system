// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// L2 组合层：按键到文本的唯一出口
//
// 输入行有两种显式形态：输入法组合行（F2）与 ASCII 直通行（Ctrl-\）。
// 两者都不把按键直接当文本——输入法侧只有 commit 应答里的文本才上屏，
// 直通侧只有 Enter 才把缓冲区交给会话。关闭输入法后键入中文键码不产
// 字母（AC-B1），靠的就是这条「不提交不出字」的边界。
//
// 组合状态只由守护应答推进，本模块不做任何 I/O：帧循环把应答送进
// apply，状态机按 Idle／Composing／Commit／Closed 四个结果收敛。这样
// 组合逻辑可以脱离 socket 单测，也保证帧时不被一次往返拖住。
//
// SSoT: 0.0.5 方案 §14.5；接口册 §10.1、§10.3。
// ===========================================================================

//! 组合区状态机与输入法工作线程的请求／应答类型。

use boot_ime::reply::Outcome;

/// 输入行的三种形态。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    /// 未打开，按键照常归会话动作。
    Closed,
    /// 输入法组合行；按键经工作线程送进 `boot-ime`。
    Ime,
    /// 显式 ASCII 直通行；按键进本地缓冲区，Enter 才成文本。
    Ascii,
}

/// 工作线程收到的请求。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ask {
    /// 一个可打印字节。
    Key(u8),
    /// 选中第几号候选。
    Select(u8),
    /// 提交当前组合。
    Commit,
    /// 清空组合。
    Reset,
}

/// 工作线程回给帧循环的一条结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reply {
    /// 输入法状态词；就绪为 `None`。
    pub status: Option<&'static str>,
    /// 本次请求的组合结果；探测帧不带结果。
    pub outcome: Option<Outcome>,
}

/// 组合区的全部状态。
pub struct Composition {
    mode: Mode,
    preedit: String,
    candidates: Vec<String>,
    picked: usize,
    typed: String,
}

impl Composition {
    /// 空组合区。
    pub fn new() -> Self {
        Self {
            mode: Mode::Closed,
            preedit: String::new(),
            candidates: Vec::new(),
            picked: 0,
            typed: String::new(),
        }
    }

    /// 当前形态。
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// 输入行是否打开。
    pub fn is_open(&self) -> bool {
        self.mode != Mode::Closed
    }

    /// 当前全拼串。
    pub fn preedit(&self) -> &str {
        &self.preedit
    }

    /// 当前候选。
    pub fn candidates(&self) -> &[String] {
        &self.candidates
    }

    /// 当前选中项下标。
    pub fn picked(&self) -> usize {
        self.picked
    }

    /// 直通缓冲区。
    pub fn typed(&self) -> &str {
        &self.typed
    }

    /// 打开、切换或关闭输入行，返回切换前的形态。
    ///
    /// 同一形态再按一次即关闭；两种形态互斥，切换时两侧状态都清空，
    /// 避免输入法的 preedit 混进直通缓冲区。
    pub fn toggle(&mut self, mode: Mode) -> Mode {
        let before = self.mode;
        self.clear();
        self.mode = if before == mode { Mode::Closed } else { mode };
        before
    }

    /// 关闭输入行并清空两侧状态。
    pub fn close(&mut self) {
        self.clear();
        self.mode = Mode::Closed;
    }

    /// 清空组合与直通缓冲，保留形态。
    pub fn clear(&mut self) {
        self.preedit.clear();
        self.candidates.clear();
        self.picked = 0;
        self.typed.clear();
    }

    /// 收下一条守护应答；`Commit` 返回待上屏文本。
    ///
    /// `Idle` 是空操作：无候选时的提交不得回填字母，组合原样保留。
    pub fn apply(&mut self, outcome: &Outcome) -> Option<String> {
        match outcome {
            Outcome::Idle => None,
            Outcome::Composing {
                keys,
                candidates,
                picked,
            } => {
                self.preedit.clone_from(keys);
                self.candidates.clone_from(candidates);
                self.picked = *picked;
                None
            }
            Outcome::Commit(text) => {
                self.clear();
                Some(text.clone())
            }
            Outcome::Closed => {
                self.close();
                None
            }
        }
    }

    /// 直通模式收一个可打印字节；非打印字节忽略。
    pub fn feed(&mut self, byte: u8) -> bool {
        if self.mode != Mode::Ascii {
            return false;
        }
        if !(byte.is_ascii_graphic() || byte == b' ') {
            return false;
        }
        self.typed.push(char::from(byte));
        true
    }

    /// 直通模式删一个字符；空缓冲时无动作。
    pub fn backspace(&mut self) -> bool {
        self.mode == Mode::Ascii && self.typed.pop().is_some()
    }

    /// 直通模式提交缓冲区；空白文本不提交。
    pub fn submit(&mut self) -> Option<String> {
        let text = self.typed.trim().to_owned();
        if text.is_empty() {
            return None;
        }
        self.typed.clear();
        Some(text)
    }
}

impl Default for Composition {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn composing(keys: &str, candidates: &[&str], picked: usize) -> Outcome {
        Outcome::Composing {
            keys: keys.to_owned(),
            candidates: candidates.iter().map(|text| (*text).to_owned()).collect(),
            picked,
        }
    }

    #[test]
    fn a_commit_reply_becomes_text_and_clears() {
        let mut edit = Composition::new();
        edit.toggle(Mode::Ime);
        edit.apply(&composing("zhong", &["中", "钟"], 0));
        assert_eq!(edit.preedit(), "zhong");
        assert_eq!(
            edit.apply(&Outcome::Commit("中".to_owned())),
            Some("中".to_owned())
        );
        assert_eq!(edit.preedit(), "");
        assert!(edit.candidates().is_empty());
    }

    #[test]
    fn an_idle_commit_keeps_the_composition() {
        let mut edit = Composition::new();
        edit.toggle(Mode::Ime);
        edit.apply(&composing("xyz", &[], 0));
        assert_eq!(edit.apply(&Outcome::Idle), None);
        assert_eq!(edit.preedit(), "xyz");
    }

    #[test]
    fn closing_the_line_clears_both_modes() {
        let mut edit = Composition::new();
        edit.toggle(Mode::Ascii);
        assert!(edit.feed(b'h'));
        edit.toggle(Mode::Ime);
        assert_eq!(edit.typed(), "");
        assert_eq!(edit.mode(), Mode::Ime);
        edit.toggle(Mode::Ime);
        assert_eq!(edit.mode(), Mode::Closed);
    }

    #[test]
    fn ascii_passthrough_only_submits_on_enter() {
        let mut edit = Composition::new();
        edit.toggle(Mode::Ascii);
        for byte in b"disk status" {
            assert!(edit.feed(*byte));
        }
        assert_eq!(edit.typed(), "disk status");
        assert_eq!(edit.submit(), Some("disk status".to_owned()));
        assert_eq!(edit.submit(), None);
    }

    #[test]
    fn backspace_edits_only_the_ascii_buffer() {
        let mut edit = Composition::new();
        edit.toggle(Mode::Ime);
        assert!(!edit.backspace());
        edit.toggle(Mode::Ascii);
        edit.feed(b'a');
        edit.feed(b'b');
        assert!(edit.backspace());
        assert_eq!(edit.typed(), "a");
    }

    #[test]
    fn a_closed_reply_closes_the_line() {
        let mut edit = Composition::new();
        edit.toggle(Mode::Ime);
        assert_eq!(edit.apply(&Outcome::Closed), None);
        assert!(!edit.is_open());
    }
}
