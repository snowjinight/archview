//! 双线性去马赛克内核（占位实现 / `demosaic = "bilinear"` 对照）。
//!
//! 自有通道直采，缺失通道按相位在 dx,dy ∈ [−2,2] 内找同类通道邻点做
//! 1/d² 加权平均（边缘 clamp 取样）。位深归一 `(v << (16 − bits)) >> 8`
//! 在输出时一次完成。沿用旧 rawdec `bayer16le_to_rgb` 的算法（对比场景
//! 要求各栏转换一致，不做色彩科学级精度）。

use super::demosaic::normalize8;
use crate::isp::plane::{Bayer16, Cfa, Rgb8};

/// 每相位 × 每通道的插值偏移表：dx,dy ∈ [−2,2] 中该相位处为目标通道的
/// 位置，权重 = 1/距离²
#[derive(Clone)]
struct OffsetTables {
    tables: [[Vec<(isize, isize, f32)>; 3]; 4],
}

impl OffsetTables {
    fn new(cfa: Cfa) -> Self {
        let ch = cfa.channels();
        let chan_at = |x: usize, y: usize| ch[(y & 1) * 2 + (x & 1)] as usize;
        let mut tables: [[Vec<(isize, isize, f32)>; 3]; 4] = Default::default();
        for pr in 0..2usize {
            for pc in 0..2usize {
                let phase = pr * 2 + pc;
                for c in 0..3usize {
                    let mut v = Vec::new();
                    for dy in -2isize..=2 {
                        for dx in -2isize..=2 {
                            let d2 = dx * dx + dy * dy;
                            if d2 == 0 {
                                continue;
                            }
                            if chan_at(
                                (pc as isize + dx).rem_euclid(2) as usize,
                                (pr as isize + dy).rem_euclid(2) as usize,
                            ) == c
                            {
                                v.push((dx, dy, 1.0 / d2 as f32));
                            }
                        }
                    }
                    tables[phase][c] = v;
                }
            }
        }
        Self { tables }
    }
}

pub fn demosaic_bilinear(src: &Bayer16) -> Rgb8 {
    let (w, h) = (src.w as usize, src.h as usize);
    let s = &src.data.data;
    let ch = src.layout.channels();
    let chan_at = |x: usize, y: usize| ch[(y & 1) * 2 + (x & 1)] as usize;
    let at = |x: isize, y: isize| -> u16 {
        let x = x.clamp(0, w as isize - 1) as usize;
        let y = y.clamp(0, h as isize - 1) as usize;
        s[y * w + x]
    };
    let offs = OffsetTables::new(src.layout);
    let mut out = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            let phase = (y & 1) * 2 + (x & 1);
            for c in 0..3usize {
                let v = if chan_at(x, y) == c {
                    s[y * w + x]
                } else {
                    let (mut sum, mut wsum) = (0f32, 0f32);
                    for &(dx, dy, wt) in &offs.tables[phase][c] {
                        sum += at(x as isize + dx, y as isize + dy) as f32 * wt;
                        wsum += wt;
                    }
                    if wsum > 0.0 {
                        (sum / wsum + 0.5) as u16
                    } else {
                        s[y * w + x]
                    }
                };
                out.push(normalize8(i32::from(v), src.bits));
            }
        }
    }
    Rgb8::new(src.w, src.h, out)
}
