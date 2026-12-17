// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 帧缓冲直写后端
//
// Linux VT 的字形表上限 512 个字形，且宽字符只画一格宽再加空格，中文
// 在控制台上只能是方块或错位。引导期 TUI 要在 tty1 上显示中文与输入法
// 候选，就在 Linux VT 上把控制台切到图形态，自己把字形画进 /dev/fb0：
// 每字形一张 32x32 1 位图，随二进制内嵌；写侧按文本行带 seek + write，
// 不映射内存。
//
// 字形图集由 Noto Sans Mono CJK SC Regular（SIL OFL 1.1）以 28px 光栅
// 化而成，覆盖 ASCII、拉丁、常用标点符号、假名、CJK 基本区与全角区，
// 并用源码与词典里出现的字符补齐；许可与来源见 data 目录。
//
// 帧缓冲不在、几何不是 16/32bpp、切图形态被拒时不接管显示，回到 ANSI
// 路径。Drop 切回文本态并把屏幕清成黑底，退出后不留残影。
// SSoT: 0.0.5 方案 §14.4 修订（帧缓冲直写）。
// ===========================================================================

//! `/dev/fb0` 直写与内嵌位图字形的绘制。

use std::cmp::Ordering;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::io::AsRawFd;

use crate::screen::{Attr, Cell, CellGrid, Color, Style};

/// 字形图集随二进制内嵌。
const ATLAS: &[u8] = include_bytes!("../data/cjk-glyphs.bin");

/// 图集魔数与版本。
const MAGIC: &[u8; 8] = b"AGLY0001";

/// 图集头部字节数：魔数 8 字节加字形数 4 字节。
const HEAD: usize = 12;

/// 一个字形记录的码点字节数。
const CP_BYTES: usize = 4;

/// 一个字形记录的位图字节数：32 行 × 4 字节。
const GLYPH_BYTES: usize = 128;

/// 一个字形记录的整条字节数。
const REC_BYTES: usize = CP_BYTES + GLYPH_BYTES;

/// 半宽单元的像素宽。
const CELL_W: u32 = 16;

/// 单元的像素高。
const CELL_H: u32 = 32;

/// 宽字符的像素宽。
const WIDE_W: u32 = 32;

/// 默认前景色：浅灰，与内核控制台观感一致。
const DEFAULT_FG: u32 = 0x00E6_E6E6;

/// 默认背景色。
const DEFAULT_BG: u32 = 0x0000_0000;

/// 帧缓冲节点。
const FB_DEV: &str = "/dev/fb0";

/// 帧缓冲 sysfs 目录。
const SYSFS: &str = "/sys/class/graphics/fb0";

/// 16 个基础色，xterm 索引 0–15。
const BASIC: [u32; 16] = [
    0x000000, 0x800000, 0x008000, 0x808000, 0x000080, 0x800080, 0x008080, 0xC0C0C0, 0x808080,
    0xFF0000, 0x00FF00, 0xFFFF00, 0x0000FF, 0xFF00FF, 0x00FFFF, 0xFFFFFF,
];

/// 256 色立方体的 6 级分量。
const CUBE: [u32; 6] = [0, 95, 135, 175, 215, 255];

/// 一个帧缓冲显示面：几何、行带与上一帧网格。
pub struct Screen {
    fb: File,
    tty: i32,
    width: u32,
    height: u32,
    stride: u32,
    bpp: u32,
    cols: u16,
    rows: u16,
    band: Vec<u8>,
    front: CellGrid,
    full: bool,
}

impl Screen {
    /// 在 `tty` 对应的 Linux VT 上接管帧缓冲；条件不满足返回 `None`。
    pub fn open(tty: &File) -> Option<Self> {
        let (width, height, stride, bpp, cols, rows) = geometry()?;
        let fb = File::options().write(true).open(FB_DEV).ok()?;
        if !vt_mode::set_mode(tty.as_raw_fd(), true) {
            return None;
        }
        let band = vec![0u8; (stride as usize).checked_mul(CELL_H as usize)?];
        let mut screen = Self {
            fb,
            tty: tty.as_raw_fd(),
            width,
            height,
            stride,
            bpp,
            cols,
            rows,
            band,
            front: CellGrid::new(cols, rows),
            full: true,
        };
        screen.blank();
        Some(screen)
    }

    /// 帧缓冲网格的列数与行数。
    pub fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    /// 画出脏行并返回写出的行数；与上一帧同内容的行不重复写。
    pub fn paint(&mut self, back: &mut CellGrid) -> usize {
        if back.cols() != self.cols || back.rows() != self.rows {
            return 0;
        }
        let force = back.take_force();
        let mut painted = 0;
        for y in 0..self.rows {
            match self.paint_row(back, y, force) {
                Some(done) => painted += usize::from(done),
                None => return painted,
            }
        }
        self.full = false;
        painted
    }

    /// 处理一行：未脏或与上一帧相同则跳过，写出失败返回 `None`。
    fn paint_row(&mut self, back: &mut CellGrid, y: u16, force: bool) -> Option<bool> {
        if !back.dirty(y) {
            return Some(false);
        }
        if !self.stale_row(back, y, force) {
            back.clean(y);
            return Some(false);
        }
        if self.draw_row(back, y).is_err() {
            return None;
        }
        self.front.sync_row(y, back.row(y));
        back.clean(y);
        Some(true)
    }

    /// 该行是否需要重画：整屏刷新、强制刷新或内容与上一帧不同。
    fn stale_row(&self, back: &CellGrid, y: u16, force: bool) -> bool {
        self.full || force || back.row(y) != self.front.row(y)
    }

    /// 把一行字符网格画进行带并写到对应的帧缓冲行。
    fn draw_row(&mut self, back: &CellGrid, y: u16) -> std::io::Result<()> {
        let (width, stride, bpp) = (self.width, self.stride, self.bpp);
        {
            let mut raster = Raster {
                band: &mut self.band,
                stride,
                bpp,
            };
            raster.fill_rect(0, width, DEFAULT_BG);
            for (col, cell) in back.row(y).iter().enumerate() {
                if cell.is_tail() {
                    continue;
                }
                raster.draw_cell(col as u32 * CELL_W, *cell);
            }
        }
        let offset = u64::from(y) * u64::from(CELL_H) * u64::from(stride);
        self.fb.seek(SeekFrom::Start(offset))?;
        self.fb.write_all(&self.band)?;
        self.fb.flush()
    }

    /// 把整个屏幕清成黑底。
    fn blank(&mut self) {
        self.band.fill(0);
        let total = u64::from(self.height) * u64::from(self.stride);
        let mut at = 0u64;
        while at < total {
            let chunk = (total - at).min(self.band.len() as u64) as usize;
            if self.fb.seek(SeekFrom::Start(at)).is_err() {
                return;
            }
            if self.fb.write_all(&self.band[..chunk]).is_err() {
                return;
            }
            at += chunk as u64;
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.blank();
        let _ = vt_mode::set_mode(self.tty, false);
    }
}

/// 一条行带的像素写入口。
struct Raster<'a> {
    band: &'a mut [u8],
    stride: u32,
    bpp: u32,
}

impl Raster<'_> {
    /// 写一个像素；超出行带的请求静默丢弃。
    fn put(&mut self, x: u32, row: u32, rgb: u32) {
        let off = (row * self.stride + x * (self.bpp / 8)) as usize;
        if self.bpp == 32 {
            if let Some(px) = self.band.get_mut(off..off + 4) {
                px[0] = (rgb & 0xFF) as u8;
                px[1] = ((rgb >> 8) & 0xFF) as u8;
                px[2] = ((rgb >> 16) & 0xFF) as u8;
                px[3] = 0;
            }
            return;
        }
        let packed =
            (((rgb >> 19) & 0x1F) << 11) | (((rgb >> 10) & 0x3F) << 5) | ((rgb >> 3) & 0x1F);
        if let Some(px) = self.band.get_mut(off..off + 2) {
            px.copy_from_slice(&(packed as u16).to_le_bytes());
        }
    }

    /// 填一块单元高的矩形。
    fn fill_rect(&mut self, x0: u32, span: u32, rgb: u32) {
        for row in 0..CELL_H {
            for dx in 0..span {
                self.put(x0 + dx, row, rgb);
            }
        }
    }

    /// 画一个单元：底色、字形、加粗、下划线。
    fn draw_cell(&mut self, x0: u32, cell: Cell) {
        let style = cell.style();
        let (fg, bg) = colors(style);
        let span = cell_span(cell.width());
        self.fill_rect(x0, span, bg);
        let Some(bits) = glyph_of(cell.ch()).or_else(|| glyph_of('?')) else {
            return;
        };
        let bold = style.attr.has(Attr::BOLD);
        self.draw_bits(x0, span, bits, fg, bold);
        if style.attr.has(Attr::UNDER) {
            self.draw_under(x0, span, fg);
        }
    }

    /// 逐行点亮字形位图；加粗时右侧补一列。
    fn draw_bits(&mut self, x0: u32, span: u32, bits: &[u8], fg: u32, bold: bool) {
        for row in 0..CELL_H {
            let base = (row as usize) * 4;
            for col in 0..span {
                if bit_at(bits, base, col) {
                    self.put(x0 + col, row, fg);
                    self.put_pair(x0, col, span, row, fg, bold);
                }
            }
        }
    }

    /// 加粗的右邻像素，仅当同一单元内还有下一列。
    fn put_pair(&mut self, x0: u32, col: u32, span: u32, row: u32, fg: u32, bold: bool) {
        if bold && col + 1 < span {
            self.put(x0 + col + 1, row, fg);
        }
    }

    /// 下划线占倒数第二行。
    fn draw_under(&mut self, x0: u32, span: u32, fg: u32) {
        let row = CELL_H - 2;
        for col in 0..span {
            self.put(x0 + col, row, fg);
        }
    }
}

/// 单元宽度：双宽字形占两格。
fn cell_span(width: u8) -> u32 {
    if width == 2 {
        WIDE_W
    } else {
        CELL_W
    }
}

/// 字形位图在第 col 列的墨点。
fn bit_at(bits: &[u8], base: usize, col: u32) -> bool {
    let byte = bits[base + (col as usize >> 3)];
    byte & (0x80 >> (col & 7)) != 0
}

/// 样式到像素色：反显交换前景背景，加粗提亮，减淡压暗。
fn colors(style: Style) -> (u32, u32) {
    let mut fg = ink(style.fg, DEFAULT_FG);
    let mut bg = ink(style.bg, DEFAULT_BG);
    if style.attr.has(Attr::REV) {
        std::mem::swap(&mut fg, &mut bg);
    }
    if style.attr.has(Attr::BOLD) {
        fg = brighten(fg);
    }
    if style.attr.has(Attr::DIM) {
        fg = dim(fg);
    }
    (fg, bg)
}

/// 把屏幕色折成 RGB；默认色用给定的回退值。
fn ink(color: Color, fallback: u32) -> u32 {
    match color {
        Color::Default => fallback,
        Color::Idx(index) => idx_color(index),
    }
}

/// xterm 256 色索引到 RGB。
fn idx_color(index: u8) -> u32 {
    if index < 16 {
        return BASIC[usize::from(index)];
    }
    if index < 232 {
        let n = u32::from(index - 16);
        return (CUBE[(n / 36) as usize] << 16)
            | (CUBE[((n / 6) % 6) as usize] << 8)
            | CUBE[(n % 6) as usize];
    }
    let level = 8 + u32::from(index - 232) * 10;
    (level << 16) | (level << 8) | level
}

/// 每个通道加一档，封顶 255。
fn brighten(rgb: u32) -> u32 {
    let add = |shift: u32| {
        let v = ((rgb >> shift) & 0xFF).saturating_add(0x28).min(0xFF);
        v << shift
    };
    add(16) | add(8) | add(0)
}

/// 每个通道取三分之二。
fn dim(rgb: u32) -> u32 {
    let scale = |shift: u32| (((rgb >> shift) & 0xFF) * 2 / 3) << shift;
    scale(16) | scale(8) | scale(0)
}

/// 按码点在排序图集里二分找字形位图。
fn glyph_of(ch: char) -> Option<&'static [u8]> {
    let count = glyph_count()?;
    seek(ch as u32, count)
}

/// 在已排序的字形记录里二分码点。
fn seek(cp: u32, count: usize) -> Option<&'static [u8]> {
    let (mut lo, mut hi) = (0usize, count);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let start = HEAD + mid * REC_BYTES;
        let key = key_at(start)?;
        match key.cmp(&cp) {
            Ordering::Equal => return Some(&ATLAS[start + CP_BYTES..start + REC_BYTES]),
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
        }
    }
    None
}

/// 图集头校验与字形数。
fn glyph_count() -> Option<usize> {
    if ATLAS.len() < HEAD || &ATLAS[..8] != MAGIC {
        return None;
    }
    Some(u32::from_le_bytes([ATLAS[8], ATLAS[9], ATLAS[10], ATLAS[11]]) as usize)
}

/// 读一条字形记录的码点；记录越界即失败。
fn key_at(start: usize) -> Option<u32> {
    let record = ATLAS.get(start..start + REC_BYTES)?;
    Some(u32::from_le_bytes([
        record[0], record[1], record[2], record[3],
    ]))
}

/// 像素格式与行跨度是否相互吻合。
fn geom_ok(width: u32, stride: u32, bpp: u32) -> bool {
    if !matches!(bpp, 16 | 32) {
        return false;
    }
    width.checked_mul(bpp / 8).is_some_and(|row| stride >= row)
}

/// 可见像素尺寸换算成字符网格。
fn grid_of(width: u32, height: u32) -> Option<(u16, u16)> {
    let cols = u16::try_from(width / CELL_W).ok()?;
    let rows = u16::try_from(height / CELL_H).ok()?;
    (cols > 0 && rows > 0).then_some((cols, rows))
}

/// 校验 sysfs 可见几何并换算成网格尺寸。
fn geometry() -> Option<(u32, u32, u32, u32, u16, u16)> {
    let (width, height) = fb_size()?;
    let stride = read_u32("stride")?;
    let bpp = read_u32("bits_per_pixel")?;
    if !geom_ok(width, stride, bpp) {
        return None;
    }
    let (cols, rows) = grid_of(width, height)?;
    Some((width, height, stride, bpp, cols, rows))
}

/// 读 sysfs 里的可见几何。
fn fb_size() -> Option<(u32, u32)> {
    let text = std::fs::read_to_string(format!("{SYSFS}/virtual_size")).ok()?;
    let (x, y) = text.trim().split_once(',')?;
    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
}

/// 读一个十进制 sysfs 数值。
fn read_u32(name: &str) -> Option<u32> {
    let text = std::fs::read_to_string(format!("{SYSFS}/{name}")).ok()?;
    text.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_atlas_is_sorted_and_carries_han_and_ascii() {
        let data = ATLAS;
        assert_eq!(&data[..8], MAGIC);
        assert!(glyph_of('A').is_some());
        assert!(glyph_of('极').is_some());
        assert!(glyph_of('，').is_some());
        assert!(glyph_of('\u{10FFFF}').is_none());
    }

    #[test]
    fn the_xterm_cube_and_gray_ramp_match_their_steps() {
        assert_eq!(idx_color(1), 0x800000);
        assert_eq!(idx_color(196), 0xFF0000);
        assert_eq!(idx_color(232), 0x080808);
        assert_eq!(idx_color(255), 0xEEEEEE);
    }

    #[test]
    fn reverse_swaps_foreground_and_background() {
        let style = Style {
            fg: Color::Idx(1),
            bg: Color::Idx(2),
            attr: Attr::REV,
        };
        assert_eq!(colors(style), (0x008000, 0x800000));
    }

    #[test]
    fn a_wide_glyph_lights_pixels_in_a_thirty_two_pixel_span() {
        let stride = WIDE_W * 4;
        let mut band = vec![0u8; (stride * CELL_H) as usize];
        let cell = Cell::new(
            '极',
            Style {
                fg: Color::Idx(15),
                ..Style::DEFAULT
            },
            2,
        );
        {
            let mut raster = Raster {
                band: &mut band,
                stride,
                bpp: 32,
            };
            raster.draw_cell(0, cell);
        }
        assert!(band
            .chunks_exact(4)
            .any(|px| px[0] == 0xFF && px[1] == 0xFF));
        assert!(band[..4].iter().all(|b| *b == 0));
    }
}
