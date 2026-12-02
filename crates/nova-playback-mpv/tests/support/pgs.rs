// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 自造的最小 PGS（`.sup`）样本生成器：一个纯色块，显示一段时间后清屏。
//!
//! 为什么自己写：ffmpeg 只能**解** PGS（`pgssub` 解码器 / `sup` 解复用器），没有编码器，
//! 仓库里也没有可签入的 PGS 样本；`docs/testing/wayland-acceptance.md` 里 "PGS 位图渲染
//! 未测" 的边界就是"本机无样本"。这里按 HDMV PGS 的段格式手写最小显示集，内容只有
//! 一个 320×120 的白块——**不含任何版权素材**，可重复生成，字节完全确定。
//!
//! # 段格式（与 libavcodec 的 `pgssub` 解码器逐字节对齐）
//!
//! ```text
//! 段头：'P''G' + PTS(u32 BE, 90 kHz) + DTS(u32 BE) + 类型(u8) + 长度(u16 BE)
//! 0x16 PCS：画布宽高、帧率、合成号、状态、调色板号、对象数，每个对象 id/窗口/x/y
//! 0x17 WDS：窗口 id + 窗口矩形
//! 0x14 PDS：调色板号、版本、若干 (id, Y, Cr, Cb, alpha)；**没有条目数**字段
//! 0x15 ODS：对象 id、版本、"最后一段"标志、数据长度（含 4 字节宽高）、宽、高、RLE
//! 0x80 END：空
//! ```
//!
//! RLE（libavcodec `decode_rle` 的语义）：`0x00` + `flags`，`run = flags & 0x3F`；
//! `flags & 0x40` 时再读一个高字节补成长 run（`run = (run << 8) | 低字节`）；
//! `flags & 0x80` 时再读一个颜色索引，否则颜色是 0（透明）。`run == 0` 表示换行。
//! 颜色索引 0 = 透明，1 = 白（Y=235, Cr=Cb=128, alpha=255）。
//!
//! 生成器只写冒烟单测需要的东西，不追求覆盖 PGS 的全部特性（调色板更新、裁剪、多对象
//! 都不做）；改它之前先看 `docs/testing/track-acceptance.md` 的边界一节。

use std::time::Duration;

/// 显示集的段类型。
const SEGMENT_PCS: u8 = 0x16;
const SEGMENT_WDS: u8 = 0x17;
const SEGMENT_PDS: u8 = 0x14;
const SEGMENT_ODS: u8 = 0x15;
const SEGMENT_END: u8 = 0x80;

/// 单段 payload 的上限（段长度字段只有 2 字节）。
const MAX_SEGMENT_PAYLOAD: u16 = u16::MAX;
/// RLE 单次 run 的上限（`flags & 0x3F` 是 run 高 6 位，低 8 位在下一字节）。
const MAX_RLE_RUN: usize = 0x3FFF;
/// 透明色（调色板条目 0）。
const TRANSPARENT: u8 = 0;
/// 白色块用的调色板条目。
const WHITE: u8 = 1;
/// 调色板 / 对象 / 窗口都只用 0 号。
const PALETTE_ID: u8 = 0;
const OBJECT_ID: u16 = 0;
const WINDOW_ID: u8 = 0;
/// PGS 的帧率字段；解码器忽略它，取 0x10（23.976）与常见样本一致。
const FRAME_RATE_23_976: u8 = 0x10;
/// PCS 组合状态：epoch start（清掉之前的对象/调色板）。
const COMPOSITION_STATE_EPOCH_START: u8 = 0x80;
/// PCS 组合状态：normal（沿用已有对象/调色板，对象数为 0 即清屏）。
const COMPOSITION_STATE_NORMAL: u8 = 0x00;
/// ODS 的 "last in sequence" 标志（没有分段拼接）。
const SEQUENCE_LAST: u8 = 0xC0;

/// 字幕画布尺寸，必须与实际视频尺寸一致。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Canvas {
    /// 视频宽度（像素）。
    pub width: u16,
    /// 视频高度（像素）。
    pub height: u16,
}

/// 一个纯色块；坐标从画面左上角算起。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    /// 左边缘。
    pub x: u16,
    /// 上边缘。
    pub y: u16,
    /// 宽度（像素）。
    pub width: u16,
    /// 高度（像素）。
    pub height: u16,
}

/// 生成一个 `.sup`：`show_from` 起显示白块，`show_until` 起清屏（播放器一般显示到下一次
/// 显示集为止）。
///
/// 前置条件：`block` 完全落在 `canvas` 内。违反时是测试夹具写错了，直接 `assert`。
pub fn sup(canvas: Canvas, block: Block, show_from: Duration, show_until: Duration) -> Vec<u8> {
    assert!(
        u32::from(block.x) + u32::from(block.width) <= u32::from(canvas.width),
        "色块超出画布宽度：{block:?} / {canvas:?}"
    );
    assert!(
        u32::from(block.y) + u32::from(block.height) <= u32::from(canvas.height),
        "色块超出画布高度：{block:?} / {canvas:?}"
    );
    assert!(
        show_until > show_from,
        "清屏时间必须晚于显示时间：{show_from:?} / {show_until:?}"
    );

    let mut out = Vec::new();
    out.extend(display_set(
        canvas,
        Some(block),
        0,
        show_from,
        COMPOSITION_STATE_EPOCH_START,
    ));
    out.extend(display_set(
        canvas,
        None,
        1,
        show_until,
        COMPOSITION_STATE_NORMAL,
    ));
    out
}

/// 一个完整显示集：PCS [+ WDS + PDS + ODS] + END。
fn display_set(
    canvas: Canvas,
    block: Option<Block>,
    composition_number: u16,
    at: Duration,
    state: u8,
) -> Vec<u8> {
    let pts = to_90k(at);
    let mut out = Vec::new();
    out.extend(segment(
        SEGMENT_PCS,
        pts,
        &presentation_composition(canvas, block, composition_number, state),
    ));
    if let Some(block) = block {
        out.extend(segment(SEGMENT_WDS, pts, &window(block)));
        out.extend(segment(SEGMENT_PDS, pts, &palette()));
        out.extend(segment(SEGMENT_ODS, pts, &object(block)));
    }
    out.extend(segment(SEGMENT_END, pts, &[]));
    out
}

/// 一个段：头 + payload。
fn segment(kind: u8, pts: u32, payload: &[u8]) -> Vec<u8> {
    let length = u16::try_from(payload.len()).unwrap_or(MAX_SEGMENT_PAYLOAD);
    assert!(
        payload.len() <= usize::from(MAX_SEGMENT_PAYLOAD),
        "段 payload 超过 u16 上限：{} 字节",
        payload.len()
    );
    let mut out = Vec::with_capacity(payload.len() + 13);
    out.extend_from_slice(b"PG");
    out.extend_from_slice(&pts.to_be_bytes());
    // 没有 B 帧的图形字幕：DTS == PTS。
    out.extend_from_slice(&pts.to_be_bytes());
    out.push(kind);
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// PCS：画布、组合状态、可选的一个对象引用。
fn presentation_composition(
    canvas: Canvas,
    block: Option<Block>,
    composition_number: u16,
    state: u8,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(19);
    out.extend_from_slice(&canvas.width.to_be_bytes());
    out.extend_from_slice(&canvas.height.to_be_bytes());
    out.push(FRAME_RATE_23_976);
    out.extend_from_slice(&composition_number.to_be_bytes());
    out.push(state);
    // palette_update_flag：不更新调色板。
    out.push(0);
    out.push(PALETTE_ID);
    out.push(u8::from(block.is_some()));
    if let Some(block) = block {
        out.extend_from_slice(&OBJECT_ID.to_be_bytes());
        out.push(WINDOW_ID);
        // object_cropped_flag = 0：不裁剪。
        out.push(0);
        out.extend_from_slice(&block.x.to_be_bytes());
        out.extend_from_slice(&block.y.to_be_bytes());
    }
    out
}

/// WDS：一个窗口，与对象同位置同大小。
fn window(block: Block) -> Vec<u8> {
    let mut out = Vec::with_capacity(11);
    out.push(1);
    out.push(WINDOW_ID);
    out.extend_from_slice(&block.x.to_be_bytes());
    out.extend_from_slice(&block.y.to_be_bytes());
    out.extend_from_slice(&block.width.to_be_bytes());
    out.extend_from_slice(&block.height.to_be_bytes());
    out
}

/// PDS：条目 0 全透明、条目 1 白。条目数由段长度隐含，**字段里没有计数**。
fn palette() -> Vec<u8> {
    let entries: [(u8, u8, u8, u8, u8); 2] =
        [(TRANSPARENT, 16, 128, 128, 0), (WHITE, 235, 128, 128, 255)];
    let mut out = Vec::with_capacity(2 + entries.len() * 5);
    out.push(PALETTE_ID);
    // palette_version。
    out.push(0);
    for (id, y, cr, cb, alpha) in entries {
        out.extend_from_slice(&[id, y, cr, cb, alpha]);
    }
    out
}

/// ODS：对象头 + RLE 位图。`data_length` 含 4 字节宽高（libavcodec 会减掉）。
fn object(block: Block) -> Vec<u8> {
    let rle = rle_bitmap(block.width, block.height);
    let data_length = 4 + rle.len();
    let mut out = Vec::with_capacity(11 + rle.len());
    out.extend_from_slice(&OBJECT_ID.to_be_bytes());
    // object_version。
    out.push(0);
    out.push(SEQUENCE_LAST);
    out.extend_from_slice(&be24(data_length));
    out.extend_from_slice(&block.width.to_be_bytes());
    out.extend_from_slice(&block.height.to_be_bytes());
    out.extend_from_slice(&rle);
    out
}

/// 整块实心白（其余全透明）的 RLE：每行一个整行 run，然后 `0x00 0x00` 换行。
fn rle_bitmap(width: u16, height: u16) -> Vec<u8> {
    let mut out = Vec::new();
    for _ in 0..height {
        push_run(&mut out, usize::from(width), WHITE);
        // flags = 0 → run = 0 → 换行。
        out.extend_from_slice(&[0x00, 0x00]);
    }
    out
}

/// 写一个 run：`0x00` + flags（可带高字节）+ 颜色（`flags & 0x80` 时）。
fn push_run(out: &mut Vec<u8>, mut remaining: usize, color: u8) {
    while remaining > 0 {
        let take = remaining.min(MAX_RLE_RUN);
        if take <= 0x3F {
            out.extend_from_slice(&[0x00, 0x80 | take as u8, color]);
        } else {
            out.extend_from_slice(&[0x00, 0xC0 | (take >> 8) as u8, (take & 0xFF) as u8, color]);
        }
        remaining -= take;
    }
}

/// `Duration` → 90 kHz 时间戳（PGS 的 PTS/DTS 单位）。
fn to_90k(at: Duration) -> u32 {
    let ticks = (at.as_secs_f64() * 90_000.0).round();
    assert!(
        ticks.is_finite() && ticks >= 0.0 && ticks <= f64::from(u32::MAX),
        "时间戳超出 u32 范围：{at:?}"
    );
    ticks as u32
}

/// 24 位大端（PGS 的段内长度都是 u24）。
fn be24(value: usize) -> [u8; 3] {
    assert!(value <= 0xFF_FFFF, "u24 溢出：{value}");
    let bytes = (value as u32).to_be_bytes();
    [bytes[1], bytes[2], bytes[3]]
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANVAS: Canvas = Canvas {
        width: 640,
        height: 360,
    };
    const BLOCK: Block = Block {
        x: 160,
        y: 200,
        width: 320,
        height: 120,
    };

    /// 拆段：返回 (类型, PTS, payload)。
    fn segments(data: &[u8]) -> Vec<(u8, u32, &[u8])> {
        let mut out = Vec::new();
        let mut at = 0usize;
        while at < data.len() {
            assert_eq!(&data[at..at + 2], b"PG", "段头 magic 不对（偏移 {at}）");
            let pts = u32::from_be_bytes(data[at + 2..at + 6].try_into().expect("4 字节"));
            let dts = u32::from_be_bytes(data[at + 6..at + 10].try_into().expect("4 字节"));
            assert_eq!(pts, dts, "图形字幕的 DTS 应当等于 PTS");
            let kind = data[at + 10];
            let length = usize::from(u16::from_be_bytes(
                data[at + 11..at + 13].try_into().expect("2 字节"),
            ));
            let start = at + 13;
            let end = start + length;
            assert!(end <= data.len(), "段长度越界（偏移 {at}）");
            out.push((kind, pts, &data[start..end]));
            at = end;
        }
        out
    }

    /// 按 libavcodec `decode_rle` 的语义解 RLE，返回逐像素颜色索引。
    fn decode_rle(data: &[u8], width: usize, height: usize) -> Result<Vec<u8>, String> {
        let mut pixels = vec![0u8; width * height];
        let mut pixel_count = 0usize;
        let mut line_count = 0usize;
        let mut at = 0usize;
        while at < data.len() && line_count < height {
            let mut color = data[at];
            at += 1;
            let mut run = 1usize;
            if color == 0x00 {
                if at >= data.len() {
                    return Err("换行/run 的 flags 缺失".into());
                }
                let flags = data[at];
                at += 1;
                run = usize::from(flags & 0x3F);
                if flags & 0x40 != 0 {
                    if at >= data.len() {
                        return Err("长 run 的低字节缺失".into());
                    }
                    run = (run << 8) | usize::from(data[at]);
                    at += 1;
                }
                color = if flags & 0x80 != 0 {
                    if at >= data.len() {
                        return Err("run 的颜色索引缺失".into());
                    }
                    let color = data[at];
                    at += 1;
                    color
                } else {
                    0
                };
            }
            if run > 0 {
                if pixel_count + run > pixels.len() {
                    return Err(format!("run 超出对象面积：{pixel_count}+{run}"));
                }
                for pixel in &mut pixels[pixel_count..pixel_count + run] {
                    *pixel = color;
                }
                pixel_count += run;
            } else {
                if pixel_count % width != 0 {
                    return Err(format!(
                        "换行时本行只有 {} 像素（应为 {width}）",
                        pixel_count % width
                    ));
                }
                line_count += 1;
            }
        }
        if pixel_count < pixels.len() {
            return Err(format!(
                "RLE 数据不足：解出 {pixel_count} 像素，对象共 {} 像素",
                pixels.len()
            ));
        }
        Ok(pixels)
    }

    #[test]
    fn sup_has_epoch_start_then_clear_display_set() {
        let data = sup(
            CANVAS,
            BLOCK,
            Duration::from_secs(1),
            Duration::from_secs(4),
        );
        let segments = segments(&data);
        let kinds: Vec<u8> = segments.iter().map(|(kind, _, _)| *kind).collect();
        assert_eq!(
            kinds,
            vec![
                SEGMENT_PCS,
                SEGMENT_WDS,
                SEGMENT_PDS,
                SEGMENT_ODS,
                SEGMENT_END,
                SEGMENT_PCS,
                SEGMENT_END,
            ]
        );
        assert_eq!(segments[0].1, 90_000, "1s = 90000 个 90 kHz 刻度");
        assert_eq!(segments[5].1, 360_000, "4s = 360000 个 90 kHz 刻度");
        // 清屏显示集没有对象引用。
        assert_eq!(segments[5].2[10], 0, "清屏的 PCS 对象数应当是 0");
    }

    #[test]
    fn pcs_places_object_and_window() {
        let data = sup(
            CANVAS,
            BLOCK,
            Duration::from_secs(1),
            Duration::from_secs(2),
        );
        let segments = segments(&data);
        let pcs = segments[0].2;
        assert_eq!(&pcs[0..2], &CANVAS.width.to_be_bytes());
        assert_eq!(&pcs[2..4], &CANVAS.height.to_be_bytes());
        assert_eq!(pcs[7], COMPOSITION_STATE_EPOCH_START);
        assert_eq!(pcs[9], PALETTE_ID);
        assert_eq!(pcs[10], 1, "一个对象");
        assert_eq!(&pcs[11..13], &OBJECT_ID.to_be_bytes());
        assert_eq!(pcs[13], WINDOW_ID);
        assert_eq!(pcs[14], 0, "不裁剪");
        assert_eq!(&pcs[15..17], &BLOCK.x.to_be_bytes());
        assert_eq!(&pcs[17..19], &BLOCK.y.to_be_bytes());

        let wds = segments[1].2;
        assert_eq!(wds[0], 1);
        assert_eq!(wds[1], WINDOW_ID);
        assert_eq!(&wds[2..4], &BLOCK.x.to_be_bytes());
        assert_eq!(&wds[4..6], &BLOCK.y.to_be_bytes());
        assert_eq!(&wds[6..8], &BLOCK.width.to_be_bytes());
        assert_eq!(&wds[8..10], &BLOCK.height.to_be_bytes());
    }

    #[test]
    fn palette_has_transparent_and_white_without_entry_count() {
        let data = sup(
            CANVAS,
            BLOCK,
            Duration::from_secs(1),
            Duration::from_secs(2),
        );
        let pds = segments(&data)[2].2;
        // palette_id + version + 2 个 5 字节条目：没有条目数字段。
        assert_eq!(pds.len(), 2 + 2 * 5);
        assert_eq!(pds[0], PALETTE_ID);
        assert_eq!(pds[1], 0, "palette_version");
        assert_eq!(&pds[2..7], &[TRANSPARENT, 16, 128, 128, 0]);
        assert_eq!(&pds[7..12], &[WHITE, 235, 128, 128, 255]);
    }

    #[test]
    fn ods_length_includes_dimensions_and_rle_decodes_full_block() {
        let data = sup(
            CANVAS,
            BLOCK,
            Duration::from_secs(1),
            Duration::from_secs(2),
        );
        let ods = segments(&data)[3].2;
        assert_eq!(&ods[0..2], &OBJECT_ID.to_be_bytes());
        assert_eq!(ods[3], SEQUENCE_LAST);
        let declared =
            (usize::from(ods[4]) << 16) | (usize::from(ods[5]) << 8) | usize::from(ods[6]);
        assert_eq!(
            declared,
            4 + ods.len() - 11,
            "data_length 含 4 字节宽高、不含对象头"
        );
        let width = usize::from(u16::from_be_bytes(ods[7..9].try_into().expect("2 字节")));
        let height = usize::from(u16::from_be_bytes(ods[9..11].try_into().expect("2 字节")));
        assert_eq!(
            (width, height),
            (usize::from(BLOCK.width), usize::from(BLOCK.height))
        );

        let pixels = decode_rle(&ods[11..], width, height).expect("生成的 RLE 必须能解回来");
        assert_eq!(pixels.len(), width * height);
        assert!(
            pixels.iter().all(|pixel| *pixel == WHITE),
            "整块都是白色（调色板条目 1）"
        );
    }
}
