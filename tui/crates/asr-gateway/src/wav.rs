// SPDX-License-Identifier: AGPL-3.0-or-later OR Apache-2.0
// SPDX-FileCopyrightText: 2025-2026 SPHARX Ltd.
// ===========================================================================
// WAV 解码
//
// 采集工具（arecord）写出的是一段 16 位单声道 PCM 的 RIFF/WAVE 文件；
// 网关只需要样本与采样率，其余块一律跳过。解析按块长度推进，未知块不
// 会被误当成样本，扩展块（如 LIST）也不会让识别从半个头开始。
//
// 只接受工程实际产出的形态：format=1（PCM）、单声道、16 位。其他形态
// 报 `Field` 而不是猜一个近似解——把双声道当成单声道会让识别静默错位。
//
// SSoT: 本 crate 的 SPEC.md §7。
// ===========================================================================

//! 16 位单声道 WAV 的最小解码。

use crate::AsrError;

/// 一段可用样本；采样率用于换算时长。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Pulse {
    /// 交错前的单声道样本。
    pub samples: Vec<i16>,
    /// 采样率，赫兹。
    pub rate: u32,
}

impl Pulse {
    /// 时长，毫秒；不足一毫秒按一毫秒计，与 [`AudioRef`] 的非零约束一致。
    ///
    /// [`AudioRef`]: crate::AudioRef
    pub fn duration_ms(&self) -> u32 {
        let millis = self.samples.len() as u64 * 1000 / u64::from(self.rate.max(1));
        u32::try_from(millis.max(1)).unwrap_or(u32::MAX)
    }
}

/// 解码 RIFF/WAVE；只认 PCM、单声道、16 位。
pub fn decode(raw: &[u8]) -> Result<Pulse, AsrError> {
    check_riff(raw)?;
    let chunks = scan_chunks(raw)?;
    let (rate, data) = layout(&chunks)?;
    Ok(Pulse {
        samples: samples_of(data)?,
        rate,
    })
}

/// 校验格式块并取出采样率与 `data`；缺失或不支持都判非法。
fn layout<'a>(chunks: &Chunks<'a>) -> Result<(u32, &'a [u8]), AsrError> {
    let format = chunks.format.ok_or(AsrError::Field)?;
    if !valid_format(format) {
        return Err(AsrError::Field);
    }
    let data = chunks.data.ok_or(AsrError::Field)?;
    Ok((format.2, data))
}

/// 只认工程产出的 16 位单声道 PCM 格式。
fn valid_format(fmt: (u16, u16, u32, u16)) -> bool {
    fmt.0 == 1 && fmt.1 == 1 && fmt.3 == 16 && fmt.2 != 0
}

/// 文件头必须是 RIFF/WAVE，且长度足以容纳一个块头。
fn check_riff(raw: &[u8]) -> Result<(), AsrError> {
    if raw.len() < 12 || &raw[0..4] != b"RIFF" || &raw[8..12] != b"WAVE" {
        return Err(AsrError::Field);
    }
    Ok(())
}

/// 按块长度推进，收集 `fmt ` 与 `data`；未知块跳过，奇数块尾补一字节。
fn scan_chunks(raw: &[u8]) -> Result<Chunks<'_>, AsrError> {
    let mut chunks = Chunks::default();
    let mut at = 12usize;
    while at + 8 <= raw.len() {
        let (id, body, next) = chunk(raw, at)?;
        absorb(&mut chunks, id, body)?;
        at = next;
    }
    Ok(chunks)
}

/// 读取 `at` 处的一块：返回标识、正文与下一块起点。
fn chunk(raw: &[u8], at: usize) -> Result<(&[u8], &[u8], usize), AsrError> {
    let size = u32::from_le_bytes([raw[at + 4], raw[at + 5], raw[at + 6], raw[at + 7]]);
    let size = usize::try_from(size).map_err(|_| AsrError::Field)?;
    let body = at + 8;
    let end = body.checked_add(size).ok_or(AsrError::Field)?;
    if end > raw.len() {
        return Err(AsrError::Field);
    }
    Ok((&raw[at..at + 4], &raw[body..end], end + (size & 1)))
}

/// 只收 `fmt ` 与 `data`，其余块跳过。
fn absorb<'a>(chunks: &mut Chunks<'a>, id: &[u8], body: &'a [u8]) -> Result<(), AsrError> {
    match id {
        b"fmt " => chunks.format = Some(parse_format(body)?),
        b"data" => chunks.data = Some(body),
        _ => {}
    }
    Ok(())
}

/// `data` 块必须至少一个样本；空块不是错读，而是没有录到声音。
fn samples_of(data: &[u8]) -> Result<Vec<i16>, AsrError> {
    if data.len() < 2 {
        return Err(AsrError::Empty);
    }
    Ok(data
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        .collect())
}

/// 扫描到的两个关键块；缺哪一个由调用方判定。
#[derive(Default)]
struct Chunks<'a> {
    format: Option<(u16, u16, u32, u16)>,
    data: Option<&'a [u8]>,
}

/// 解析 `fmt ` 块；返回 (format, channels, rate, bits)。
fn parse_format(body: &[u8]) -> Result<(u16, u16, u32, u16), AsrError> {
    if body.len() < 16 {
        return Err(AsrError::Field);
    }
    let tag = u16::from_le_bytes([body[0], body[1]]);
    let channels = u16::from_le_bytes([body[2], body[3]]);
    let rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
    let bits = u16::from_le_bytes([body[14], body[15]]);
    Ok((tag, channels, rate, bits))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 生成一段最小 WAV；样本数由调用方决定。
    fn wav(samples: &[i16], channels: u16, bits: u16) -> Vec<u8> {
        let data_len = (samples.len() * 2) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&16000u32.to_le_bytes());
        out.extend_from_slice(&(16000u32 * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for sample in samples {
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }

    #[test]
    fn decodes_a_mono_pcm_file() {
        let pulse = decode(&wav(&[1, -2, 3, -4], 1, 16)).expect("可解码");
        assert_eq!(pulse.samples, vec![1, -2, 3, -4]);
        assert_eq!(pulse.rate, 16000);
        assert_eq!(pulse.duration_ms(), 1);
    }

    #[test]
    fn rejects_foreign_shapes() {
        assert_eq!(decode(b"not a wave file"), Err(AsrError::Field));
        assert_eq!(decode(&wav(&[1, 2], 2, 16)), Err(AsrError::Field));
        assert_eq!(decode(&wav(&[1, 2], 1, 8)), Err(AsrError::Field));
    }

    #[test]
    fn rejects_truncated_and_empty_data() {
        let mut full = wav(&[1; 16], 1, 16);
        full.truncate(full.len() - 4);
        assert_eq!(decode(&full), Err(AsrError::Field));
        assert_eq!(decode(&wav(&[], 1, 16)), Err(AsrError::Empty));
    }

    #[test]
    fn skips_unknown_chunks() {
        let mut blob = wav(&[7, 8], 1, 16);
        // 在 fmt 前插入一个奇数长度的 LIST 块，验证块对齐。
        let mut with_list = Vec::new();
        with_list.extend_from_slice(&blob[..12]);
        with_list.extend_from_slice(b"LIST");
        with_list.extend_from_slice(&3u32.to_le_bytes());
        with_list.extend_from_slice(b"abc\0");
        with_list.extend_from_slice(&blob[12..]);
        blob = with_list;
        let pulse = decode(&blob).expect("跳过未知块");
        assert_eq!(pulse.samples, vec![7, 8]);
    }
}
