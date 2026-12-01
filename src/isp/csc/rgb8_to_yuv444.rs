//! RGB8 → YUV444 无损正变换（架构设计 §23.3.2 方案 A 定点实现）。
//!
//! BT.601 full-range 整数矩阵**不除不舍位**：
//! ```text
//! n_y =  299·R + 587·G + 114·B     ∈ 0..255000
//! n_u = −169·R − 331·G + 500·B     ∈ −127500..127500
//! n_v =  500·R − 419·G −  81·B     ∈ −127500..127500
//! ```
//! 三者即 BT.601 的 Y×1000 / (Cb−128)×1000 / (Cr−128)×1000 精确值。逆变换
//! （`yuv444_to_rgb8`）用伴随矩阵解方程组，整除无余数 → 逐位往返无损。
//! O(n) 整数乘加，无浮点。

use crate::isp::plane::{Plane, Rgb8, Yuv444};
use crate::isp::{Frame, IspConfig, PixelData, PixelFormat, Stage, Tier};

pub fn rgb8_to_yuv444(src: &Rgb8) -> Yuv444 {
    let n = src.w as usize * src.h as usize;
    let mut y = Vec::with_capacity(n);
    let mut u = Vec::with_capacity(n);
    let mut v = Vec::with_capacity(n);
    for i in 0..n {
        let p = src.px(i);
        let (r, g, b) = (i32::from(p[0]), i32::from(p[1]), i32::from(p[2]));
        y.push((299 * r + 587 * g + 114 * b) as u32);
        u.push(-169 * r - 331 * g + 500 * b);
        v.push(500 * r - 419 * g - 81 * b);
    }
    Yuv444 {
        w: src.w,
        h: src.h,
        y: Plane::new(src.w, src.h, y),
        u: Plane::new(src.w, src.h, u),
        v: Plane::new(src.w, src.h, v),
    }
}

/// 正变换站（恒非 bypass：pipe 含它即需要）。
///
/// 公式即 JPEG-YCbCr（BT.601 full-range）经典矩阵 0.299/0.587/0.114、
/// −0.1687/−0.3313/0.5、0.5/−0.4187/−0.0813 的 ×1000 整数精确形式；显示用
/// 的 +128 偏置不存（逆变换不需要）。**可配**的 9 系数 + 3 偏置归 rgb::ccm
/// 站（色彩校正），与本站"无损中转"职责分离
pub struct Rgb8ToYuv444;

impl Stage for Rgb8ToYuv444 {
    fn name(&self) -> &'static str {
        "csc::rgb8→yuv444"
    }
    fn input(&self) -> PixelFormat {
        PixelFormat::Rgb8
    }
    fn output(&self) -> PixelFormat {
        PixelFormat::Yuv444
    }
    fn bypass(&self, _cfg: &IspConfig, _tier: Tier) -> bool {
        false
    }
    fn run(&self, frame: &mut Frame, _cfg: &IspConfig) -> Result<(), String> {
        let src = match frame.take_px() {
            PixelData::Rgb8(p) => p,
            other => return Err(format!("csc 正变换输入须 Rgb8，实得 {:?}", other.format())),
        };
        frame.px = PixelData::Yuv444(rgb8_to_yuv444(&src));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn sample_rgb(step: u8) -> Vec<[u8; 3]> {
        let mut out = Vec::new();
        for r in (0..=255).step_by(step as usize) {
            for g in (0..=255).step_by(step as usize) {
                for b in (0..=255).step_by(step as usize) {
                    out.push([r, g, b]);
                }
            }
        }
        out
    }

    /// 全 256³ 采样（1670 万像素）往返逐像素相等——测试即规格
    #[test]
    fn rgb8_yuv444_往返_全256立方逐位无损() {
        let side = 256usize;
        let n = side * side * side;
        let mut data = Vec::with_capacity(n * 3);
        for r in 0..=255u8 {
            for g in 0..=255u8 {
                for b in 0..=255u8 {
                    data.extend_from_slice(&[r, g, b]);
                }
            }
        }
        // 65536×256 正好容纳 256³ 像素
        let src = Rgb8::new(65536, 256, data);
        let yuv = rgb8_to_yuv444(&src);
        let back = crate::isp::csc::yuv444_to_rgb8::yuv444_to_rgb8(&yuv);
        assert_eq!(back.data, src.data, "往返必须逐位相等");
    }

    #[test]
    fn 中性灰_y等于自身_uv为零() {
        // R=G=B=v → n_y = 1000v（Y8 = v 精确）、n_u = n_v = 0
        let src = Rgb8::new(4, 1, vec![0, 0, 0, 128, 128, 128, 200, 200, 200, 255, 255, 255]);
        let yuv = rgb8_to_yuv444(&src);
        assert_eq!(yuv.luma8(), vec![0, 128, 200, 255]);
        assert!(yuv.u.data.iter().all(|&u| u == 0));
        assert!(yuv.v.data.iter().all(|&v| v == 0));
    }

    /// 8bit 亮度与旧 luma_plane（+500 四舍五入）一致：pipe 中转不改变 Y 域语义
    #[test]
    fn 亮度8bit_与旧luma_plane舍入一致() {
        let pxs = sample_rgb(7);
        let mut data = Vec::new();
        for p in &pxs {
            data.extend_from_slice(p);
        }
        let src = Rgb8::new(pxs.len() as u32, 1, data);
        let yuv = rgb8_to_yuv444(&src);
        for (i, p) in pxs.iter().enumerate() {
            let old = (u32::from(p[0]) * 299 + u32::from(p[1]) * 587 + u32::from(p[2]) * 114 + 500) / 1000;
            assert_eq!(u32::from(yuv.luma8()[i]), old, "pixel {p:?}");
        }
    }

    /// 写回语义：Δ=0 像素 n_y 逐位不变；Δ≠0 像素逆变换 RGB 精确 = 原值 + Δ
    #[test]
    fn set_luma8_余数保留_delta精确加回() {
        let pxs = sample_rgb(11);
        let mut data = Vec::new();
        for p in &pxs {
            data.extend_from_slice(p);
        }
        let src = Rgb8::new(pxs.len() as u32, 1, data);
        let mut yuv = rgb8_to_yuv444(&src);
        let before = yuv.y.data.clone();
        let mut luma = yuv.luma8();
        // 偶数位 +5、奇数位 −3（clamp 到 0..255）
        for (i, l) in luma.iter_mut().enumerate() {
            *l = if i % 2 == 0 {
                l.saturating_add(5)
            } else {
                l.saturating_sub(3)
            };
        }
        // 第 0 个像素保持原值（Δ=0）
        let mut luma = luma;
        luma[0] = ((before[0] + 500) / 1000) as u8;
        yuv.set_luma8(&luma);
        assert_eq!(yuv.y.data[0], before[0], "Δ=0 像素 n_y 必须逐位不变");
        let back = crate::isp::csc::yuv444_to_rgb8::yuv444_to_rgb8(&yuv);
        for (i, p) in pxs.iter().enumerate() {
            let d = i32::from(luma[i]) - i32::from(((before[i] + 500) / 1000) as u8);
            let got = back.px(i);
            for c in 0..3 {
                let want = (i32::from(p[c]) + d).clamp(0, 255);
                assert_eq!(
                    i32::from(got[c]), want,
                    "pixel {p:?} Δ={d} 通道 {c}: 逆变换应精确 = 原值+Δ（饱和裁剪）"
                );
            }
        }
    }
}
