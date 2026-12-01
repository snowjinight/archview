//! YUV444 → RGB8 无损逆变换（架构设计 §23.3.2 方案 A 定点实现）。
//!
//! 正变换矩阵 M（见 `rgb8_to_yuv444`）行列式 det = 236 311 000，逆变换 =
//! 伴随矩阵解线性方程组：
//! ```text
//! R = (236311·n_y −   219·n_u + 331234·n_v) / det
//! G = (236311·n_y − 81219·n_u − 168766·n_v) / det
//! B = (236311·n_y + 418781·n_u +    234·n_v) / det
//! ```
//! 分子对 RGB 域内的 (n_y,n_u,n_v) 恒被 det 整除（无舍位，往返逐位无损）；
//! 对"Y 被算法改过 Δ"的像素，分子 = det·原值 + 236311·Δ·1000，整除后 RGB
//! 精确 = 原值 + Δ——与旧 sharpen_full 的"Δ 等量加回 R/G/B"语义逐位一致，
//! 但免了它那一步 ±1 取整。中间量 ≤ ~1.3×10¹¹ 用 i64。

use crate::isp::plane::{Rgb8, Yuv444};
use crate::isp::{Frame, IspConfig, PixelData, PixelFormat, Stage, Tier};

/// det = 236 311 000（= 236311 × 1000）：分子除以 det（常数除法编译器转
/// 乘法+移位；R 行系数 −219 / 331234 不含公因子 236311，不可约分）
const DET: i64 = 236_311_000;

#[inline(always)]
fn div_det(num: i64) -> i32 {
    // 分子可能为负（Y 被压低时）；Rust 整除向零取整，与数学整除一致
    // （分子恒被 det 整除，余数为 0，取整方向无关）
    (num / DET) as i32
}

pub fn yuv444_to_rgb8(src: &Yuv444) -> Rgb8 {
    let n = src.w as usize * src.h as usize;
    let mut out = Vec::with_capacity(n * 3);
    for i in 0..n {
        let (ny, nu, nv) = (src.y.data[i] as i64, src.u.data[i] as i64, src.v.data[i] as i64);
        let r = div_det(236_311 * ny - 219 * nu + 331_234 * nv).clamp(0, 255) as u8;
        let g = div_det(236_311 * ny - 81_219 * nu - 168_766 * nv).clamp(0, 255) as u8;
        let b = div_det(236_311 * ny + 418_781 * nu + 234 * nv).clamp(0, 255) as u8;
        out.extend_from_slice(&[r, g, b]);
    }
    Rgb8::new(src.w, src.h, out)
}

/// 逆变换站（恒非 bypass：pipe 含它即需要）
pub struct Yuv444ToRgb8;

impl Stage for Yuv444ToRgb8 {
    fn name(&self) -> &'static str {
        "csc::yuv444→rgb8"
    }
    fn input(&self) -> PixelFormat {
        PixelFormat::Yuv444
    }
    fn output(&self) -> PixelFormat {
        PixelFormat::Rgb8
    }
    fn bypass(&self, _cfg: &IspConfig, _tier: Tier) -> bool {
        false
    }
    fn run(&self, frame: &mut Frame, _cfg: &IspConfig) -> Result<(), String> {
        let src = match frame.take_px() {
            PixelData::Yuv444(p) => p,
            other => return Err(format!("csc 逆变换输入须 Yuv444，实得 {:?}", other.format())),
        };
        frame.px = PixelData::Rgb8(yuv444_to_rgb8(&src));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isp::csc::rgb8_to_yuv444::rgb8_to_yuv444;

    /// 色度方向：纯红 (255,0,0) → Cr>0、Cb<0；纯蓝 (0,0,255) → Cb>0、Cr<0
    #[test]
    fn 色度符号_bt601方向() {
        let src = Rgb8::new(3, 1, vec![255, 0, 0, 0, 0, 255, 0, 255, 0]);
        let yuv = rgb8_to_yuv444(&src);
        assert!(yuv.u.data[0] < 0 && yuv.v.data[0] > 0, "红：Cb<0 Cr>0");
        assert!(yuv.u.data[1] > 0 && yuv.v.data[1] < 0, "蓝：Cb>0 Cr<0");
        // 绿：Cb<0 Cr<0
        assert!(yuv.u.data[2] < 0 && yuv.v.data[2] < 0, "绿：Cb<0 Cr<0");
    }

    /// 旧 nv12_to_rgb 浮点逆变换在中性灰上一致（§23.5.2 "Y 定义一致性"）
    #[test]
    fn 中性灰_与浮点逆变换一致() {
        let src = Rgb8::new(2, 1, vec![128, 128, 128, 77, 77, 77]);
        let yuv = rgb8_to_yuv444(&src);
        let back = yuv444_to_rgb8(&yuv);
        assert_eq!(back.data, src.data);
        assert_eq!(yuv.luma8(), vec![128, 77]);
    }
}
