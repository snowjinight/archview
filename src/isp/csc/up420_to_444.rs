//! Yuv420 → Yuv444 色度上采样站（4:2:0 → 4:4:4，有损方向：色度已丢，
//! 不可逆）。结构站（§23.7）：无 config、不开放 bypass——nv12 / yuv420p
//! 入口必过本站才能进 Yuv444 域。
//!
//! 上采样用**双线性**（不是最近邻）：4:2:0 的色度样本位于 2×2 块中心
//! （MPEG-2 "type-1" 位置），输出 (x,y) 取四个相邻色度样本按距离加权；
//! 边缘 clamp。
//!
//! 输出 Yuv444 的三平面按 pipe 的"BT.601 整数矩阵原积"约定
//! （§23.3.2 / plane.rs 模块文档）：
//! - `n_y = Y × 1000`（Y 已是 8bit 亮度，乘 1000 保持原积量纲，逆变换
//!   整除精确）；
//! - `n_u = (U − 128) × 1000`、`n_v = (V − 128) × 1000`（有符号，范围
//!   −128000..127000）。
//! 这样 csc::yuv444→rgb8 对本站输出的结果 = 旧 `nv12_to_rgb` 浮点逆变换
//! 的整数精确版（单测钉死中性灰一致）。

use crate::isp::plane::{Plane, Yuv420, Yuv444};
use crate::isp::{Frame, IspConfig, PixelData, PixelFormat, Stage, Tier};

/// 色度样本在 2×2 块中心（MPEG-2 type-1）：样本 (i,j) 位于亮度坐标
/// (2i+0.5, 2j+0.5)。输出像素 x 的样本坐标 s = x/2：偶数像素正落样本
/// （权重 1），奇数像素居两样本中点（各 1/2）。x/y 两轴独立（可分离）
#[inline(always)]
fn chroma_at(plane: &Plane<u8>, cw: usize, ch: usize, x: usize, y: usize) -> i32 {
    let x0 = x / 2;
    let x1 = (x0 + 1).min(cw - 1);
    let y0 = y / 2;
    let y1 = (y0 + 1).min(ch - 1);
    // 四分制权重：对 x1/y1 的权重（偶数 0、奇数 2）
    let wx = ((x & 1) * 2) as i32;
    let wy = ((y & 1) * 2) as i32;
    let g = |cx: usize, cy: usize| -> i32 { i32::from(plane.data[cy * cw + cx]) };
    let v = (4 - wx) * (4 - wy) * g(x0, y0)
        + wx * (4 - wy) * g(x1, y0)
        + (4 - wx) * wy * g(x0, y1)
        + wx * wy * g(x1, y1);
    (v + 8) / 16
}

pub fn up420_to_444(src: &Yuv420) -> Yuv444 {
    let (w, h) = (src.w as usize, src.h as usize);
    let (cw, ch) = (src.u.w as usize, src.u.h as usize);
    let mut y = Vec::with_capacity(w * h);
    let mut u = Vec::with_capacity(w * h);
    let mut v = Vec::with_capacity(w * h);
    for yy in 0..h {
        for xx in 0..w {
            y.push(i32::from(src.y.data[yy * src.y.stride as usize + xx]) as u32 * 1000);
            u.push((chroma_at(&src.u, cw, ch, xx, yy) - 128) * 1000);
            v.push((chroma_at(&src.v, cw, ch, xx, yy) - 128) * 1000);
        }
    }
    Yuv444 {
        w: src.w,
        h: src.h,
        y: Plane::new(src.w, src.h, y),
        u: Plane::new(src.w, src.h, u),
        v: Plane::new(src.w, src.h, v),
    }
}

/// 上采样站（恒非 bypass）
pub struct Up420To444;

impl Stage for Up420To444 {
    fn name(&self) -> &'static str {
        "csc::up420→444"
    }
    fn input(&self) -> PixelFormat {
        PixelFormat::Yuv420
    }
    fn output(&self) -> PixelFormat {
        PixelFormat::Yuv444
    }
    fn bypass(&self, _cfg: &IspConfig, _tier: Tier) -> bool {
        false
    }
    fn run(&self, frame: &mut Frame, _cfg: &IspConfig) -> Result<(), String> {
        let src = match frame.take_px() {
            PixelData::Yuv420(p) => p,
            other => return Err(format!("up420→444 输入须 Yuv420，实得 {:?}", other.format())),
        };
        frame.px = PixelData::Yuv444(up420_to_444(&src));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isp::csc::yuv444_to_rgb8::yuv444_to_rgb8;

    fn yuv420(w: u32, h: u32, y: u8, u: u8, v: u8) -> Yuv420 {
        let (cw, ch) = ((w / 2).max(1), (h / 2).max(1));
        Yuv420 {
            w,
            h,
            y: Plane::new(w, h, vec![y; (w * h) as usize]),
            u: Plane::new(cw, ch, vec![u; (cw * ch) as usize]),
            v: Plane::new(cw, ch, vec![v; (cw * ch) as usize]),
        }
    }

    /// 中性灰 (128,128,128) → RGB (128,128,128) 精确（与旧 nv12_to_rgb 一致）
    #[test]
    fn up420_中性灰精确() {
        let src = yuv420(8, 8, 128, 128, 128);
        let yuv = up420_to_444(&src);
        assert_eq!(yuv.luma8(), vec![128; 64]);
        assert!(yuv.u.data.iter().all(|&u| u == 0));
        assert!(yuv.v.data.iter().all(|&v| v == 0));
        let rgb = yuv444_to_rgb8(&yuv);
        assert!(rgb.data.chunks_exact(3).all(|c| c == [128, 128, 128]));
    }

    /// 色度方向：纯红 YUV (Y=76,U=84,V=255) → R 主导（BT.601 方向）
    #[test]
    fn up420_色度方向() {
        let src = yuv420(4, 4, 76, 84, 255);
        let rgb = yuv444_to_rgb8(&up420_to_444(&src));
        let p = rgb.px(5);
        assert!(p[0] > 200 && p[1] < 60 && p[2] < 60, "纯红: {p:?}");
    }

    /// 常量色度场：上采样不改变色度值（任何位置都 = 原值）
    #[test]
    fn up420_常量场不变() {
        let src = yuv420(6, 6, 100, 200, 30);
        let yuv = up420_to_444(&src);
        assert!(yuv.u.data.iter().all(|&u| u == 72_000), "U−128 = 72 → 72000");
        assert!(yuv.v.data.iter().all(|&v| v == -98_000));
    }
}
