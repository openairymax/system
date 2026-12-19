// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// 离线识别核心（v0）
//
// 本版只要求「有模型时能给出可编辑文本、无模型时显式不可用」，不承诺
// 识别质量（§14.7、U-02）。因此识别核心做成可判定、可复跑的最邻近模板：
// 音频按等长分段取平均幅度，归一化成 16 维形状，与模型内的模板逐个比
// 距离，取最近且落在阈值内的一条。
//
// 模板库即模型容器 `model.bin`（见 SPEC.md §7）：魔数、版本、条目数，
// 每条含文本与 16 维形状。容器损坏一律报 `Field`，由调用方降级成
// `unavailable`，不带着半个模型继续跑。
//
// SSoT: 本 crate 的 SPEC.md §7。
// ===========================================================================

//! 模板库与形状特征。

use crate::AsrError;

/// 模型容器魔数。
pub const MAGIC: &[u8; 8] = b"AIRYASR1";

/// 容器版本；不兼容的版本直接判非法。
pub const VERSION: u16 = 1;

/// 形状维度；采集与模板必须一致。
pub const SHAPE: usize = 16;

/// 允许的最大平均距离；超过即认为没有可用的匹配，表现为 `empty`。
pub const MAX_DISTANCE: f32 = 0.35;

/// 一条模板。
#[derive(Clone, Debug, Eq, PartialEq)]
struct Entry {
    text: String,
    shape: [u8; SHAPE],
}

/// 已装载的模板库。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Bank {
    entries: Vec<Entry>,
}

impl Bank {
    /// 按容器格式装载；任何结构问题都报 `Field`。
    pub fn load(raw: &[u8]) -> Result<Self, AsrError> {
        let mut reader = Reader::new(raw);
        let count = read_header(&mut reader)?;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            entries.push(read_entry(&mut reader)?);
        }
        if reader.at != raw.len() {
            return Err(AsrError::Field);
        }
        Ok(Self { entries })
    }

    /// 模板条数；只在用例里核对容器装载是否完整。
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 识别一段样本；返回文本与置信度。
    pub fn recognize(&self, samples: &[i16]) -> Result<(String, f32), AsrError> {
        let shape = shape_of(samples)?;
        let (entry, distance) = nearest(&self.entries, &shape).ok_or(AsrError::Empty)?;
        if distance > MAX_DISTANCE {
            return Err(AsrError::Empty);
        }
        Ok((entry.text.clone(), (1.0 - distance).clamp(0.0, 1.0)))
    }
}

/// 取距离最近的模板；空库返回 `None`。
fn nearest<'a>(entries: &'a [Entry], shape: &[u8; SHAPE]) -> Option<(&'a Entry, f32)> {
    let mut best: Option<(&Entry, f32)> = None;
    for entry in entries {
        let distance = distance(shape, &entry.shape);
        let closer = match best {
            Some((_, closest)) => distance < closest,
            None => true,
        };
        if closer {
            best = Some((entry, distance));
        }
    }
    best
}

/// 把样本压成 16 维形状；静音与过短样本报 `Empty`。
pub fn shape_of(samples: &[i16]) -> Result<[u8; SHAPE], AsrError> {
    if samples.len() < SHAPE {
        return Err(AsrError::Empty);
    }
    let width = samples.len() / SHAPE;
    let mut levels = [0f32; SHAPE];
    for (index, level) in levels.iter_mut().enumerate() {
        let segment = &samples[index * width..(index + 1) * width];
        let total: i64 = segment
            .iter()
            .map(|sample| i64::from(i32::from(*sample).abs()))
            .sum();
        *level = (total as f64 / width as f64) as f32;
    }
    let peak = levels.iter().copied().fold(0f32, f32::max);
    if peak <= 0.0 {
        return Err(AsrError::Empty);
    }
    let mut shape = [0u8; SHAPE];
    for (index, level) in levels.iter().enumerate() {
        shape[index] = ((level / peak) * 255.0).round() as u8;
    }
    Ok(shape)
}

/// 两个形状的平均绝对距离，归一化到 0–1。
fn distance(left: &[u8; SHAPE], right: &[u8; SHAPE]) -> f32 {
    let total: u32 = left
        .iter()
        .zip(right.iter())
        .map(|(a, b)| u32::from(a.abs_diff(*b)))
        .sum();
    total as f32 / (SHAPE as f32 * 255.0)
}

/// 校验并读出魔数、版本与条目数；空库判非法。
fn read_header(reader: &mut Reader<'_>) -> Result<usize, AsrError> {
    if reader.take(8)? != MAGIC {
        return Err(AsrError::Field);
    }
    if reader.u16()? != VERSION {
        return Err(AsrError::Field);
    }
    count_of(reader)
}

/// 读条目数；零条目不是合法模板库。
fn count_of(reader: &mut Reader<'_>) -> Result<usize, AsrError> {
    let count = usize::from(reader.u16()?);
    if count == 0 {
        Err(AsrError::Field)
    } else {
        Ok(count)
    }
}

/// 读一条模板：长度、UTF-8 文本、维度与形状字节。
fn read_entry(reader: &mut Reader<'_>) -> Result<Entry, AsrError> {
    let text = read_text(reader)?;
    let shape = read_shape(reader)?;
    Ok(Entry { text, shape })
}

/// 读模板文本；长度为零或不是合法 UTF-8 都判非法。
fn read_text(reader: &mut Reader<'_>) -> Result<String, AsrError> {
    let length = usize::from(reader.u16()?);
    if length == 0 {
        return Err(AsrError::Field);
    }
    let text = std::str::from_utf8(reader.take(length)?).map_err(|_| AsrError::Field)?;
    Ok(text.to_owned())
}

/// 读模板形状；维度必须与采集侧一致。
fn read_shape(reader: &mut Reader<'_>) -> Result<[u8; SHAPE], AsrError> {
    if usize::from(reader.u16()?) != SHAPE {
        return Err(AsrError::Field);
    }
    let mut shape = [0u8; SHAPE];
    shape.copy_from_slice(reader.take(SHAPE)?);
    Ok(shape)
}

/// 只向前的字节读取器；越界即 `Field`。
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8], AsrError> {
        let end = self.at.checked_add(count).ok_or(AsrError::Field)?;
        let slice = self.bytes.get(self.at..end).ok_or(AsrError::Field)?;
        self.at = end;
        Ok(slice)
    }

    fn u16(&mut self) -> Result<u16, AsrError> {
        let pair = self.take(2)?;
        Ok(u16::from_le_bytes([pair[0], pair[1]]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 按容器格式编码一组模板。
    fn encode(entries: &[(&str, [u8; SHAPE])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for (text, shape) in entries {
            out.extend_from_slice(&(text.len() as u16).to_le_bytes());
            out.extend_from_slice(text.as_bytes());
            out.extend_from_slice(&(SHAPE as u16).to_le_bytes());
            out.extend_from_slice(shape);
        }
        out
    }

    /// 生成一段幅度递增的样本，形状稳定且非静音。
    fn samples(level: i16, count: usize) -> Vec<i16> {
        (0..count).map(|index| level + (index % 7) as i16).collect()
    }

    #[test]
    fn loads_and_matches_the_nearest_template() {
        let bank = Bank::load(&encode(&[
            ("打开终端", [255; SHAPE]),
            ("关闭窗口", [128; SHAPE]),
        ]))
        .expect("合法容器");
        assert_eq!(bank.len(), 2);
        let (text, confidence) = bank.recognize(&samples(10, 160)).expect("可识别");
        assert_eq!(text, "打开终端");
        assert!(confidence > 0.65, "置信度 {confidence}");
    }

    #[test]
    fn rejects_malformed_containers() {
        assert_eq!(Bank::load(b"short").unwrap_err(), AsrError::Field);
        assert_eq!(
            Bank::load(b"AIRYASR1\x01\x00\x00\x00").unwrap_err(),
            AsrError::Field
        );
        let mut version = encode(&[("a", [0; SHAPE])]);
        version[8] = 9;
        assert_eq!(Bank::load(&version).unwrap_err(), AsrError::Field);
        let mut trailing = encode(&[("a", [0; SHAPE])]);
        trailing.push(0);
        assert_eq!(Bank::load(&trailing).unwrap_err(), AsrError::Field);
        let mut truncated = encode(&[("a", [0; SHAPE])]);
        truncated.pop();
        assert_eq!(Bank::load(&truncated).unwrap_err(), AsrError::Field);
    }

    #[test]
    fn silent_and_short_samples_are_empty() {
        assert_eq!(shape_of(&[0; 8]).unwrap_err(), AsrError::Empty);
        assert_eq!(shape_of(&[0; 160]).unwrap_err(), AsrError::Empty);
        let bank = Bank::load(&encode(&[("a", [0; SHAPE])])).expect("合法容器");
        assert_eq!(bank.recognize(&[0; 160]).unwrap_err(), AsrError::Empty);
    }

    #[test]
    fn distant_shapes_are_empty() {
        let bank = Bank::load(&encode(&[("a", [0; SHAPE])])).expect("合法容器");
        // 单调下降的样本把能量集中在首段，与全零模板距离超过阈值。
        let samples: Vec<i16> = (0..160).map(|index| (160 - index) as i16).collect();
        let shape = shape_of(&samples).expect("非静音");
        assert!(distance(&shape, &[0; SHAPE]) > MAX_DISTANCE);
        assert_eq!(bank.recognize(&samples).unwrap_err(), AsrError::Empty);
    }
}
