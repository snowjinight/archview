//! Yuv400 → Yuv444 填充站（U = V = 128，**无损**：逆变换 R = G = B = Y
//! 精确；gray / gray16le dump 入口）。结构站（§23.7）：无 config、不
//! 开放 bypass。
//!
//! 输入 Yuv400 的 y 已是 8bit 亮度（gray16le 的位深归一 `(v << (16−bits))
//! >> 8` 在 rawdec 构造 Yuv400 时完成——Yuv400 容器是 u8，16bit 无法
//! 进入本站）。输出三平面按 pipe 原积约定：`n_y = Y×1000`、
//! `n_u = n_v = 0`（128 − 128）。

use crate::isp::plane::{Plane, Yuv400, Yuv444};
use crate::isp::{Frame, IspConfig, PixelData, PixelFormat, Stage, Tier};

/// 存储原值 u16 → 8bit 亮度（按有效位深左对齐取高 8 位）。
/// rawdec 构造 Yuv400 时调用（gray16le 入口），与 bayer::demosaic 的
/// `normalize8` 同一公式——软解路径对"原值 → 8bit"的定义统一（§23.4）
#[inline(always)]
pub fn gray16_to_y8(v: u16, bits: u32) -> u8 {
    let shift = 16u32.saturating_sub(bits.clamp(1, 16));
    ((i32::from(v) << shift) >> 8).clamp(0, 255) as u8
}

pub fn up400_to_444(src: &Yuv400) -> Yuv444 {
    let n = (src.w * src.h) as usize;
    let y = src.y.data.iter().map(|&v| u32::from(v) * 1000).collect();
    Yuv444 {
        w: src.w,
        h: src.h,
        y: Plane::new(src.w, src.h, y),
        u: Plane::new(src.w, src.h, vec![0i32; n]),
        v: Plane::new(src.w, src.h, vec![0i32; n]),
    }
}

/// 填充站（恒非 bypass）
pub struct Up400To444;

impl Stage for Up400To444 {
    fn name(&self) -> &'static str {
        "csc::up400→444"
    }
    fn input(&self) -> PixelFormat {
        PixelFormat::Yuv400
    }
    fn output(&self) -> PixelFormat {
        PixelFormat::Yuv444
    }
    fn bypass(&self, _cfg: &IspConfig, _tier: Tier) -> bool {
        false
    }
    fn run(&self, frame: &mut Frame, _cfg: &IspConfig) -> Result<(), String> {
        let src = match frame.take_px() {
            PixelData::Yuv400(p) => p,
            other => return Err(format!("up400→444 输入须 Yuv400，实得 {:?}", other.format())),
        };
        frame.px = PixelData::Yuv444(up400_to_444(&src));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isp::csc::yuv444_to_rgb8::yuv444_to_rgb8;

    /// 无损往返：R = G = B = Y 精确
    #[test]
    fn up400_灰度精确() {
        let vals: Vec<u8> = (0..=255u8).collect();
        let src = Yuv400 { w: 256, h: 1, y: Plane::new(256, 1, vals.clone()) };
        let rgb = yuv444_to_rgb8(&up400_to_444(&src));
        for (i, v) in vals.iter().enumerate() {
            assert_eq!(rgb.px(i), [*v, *v, *v]);
        }
    }

    /// gray16le 位深归一：12bit 低对齐 0x0ABC → 0xAB；16bit 0xABCD → 0xAB
    #[test]
    fn gray16_to_y8_位深归一() {
        assert_eq!(gray16_to_y8(0x0ABC, 12), 0xAB);
        assert_eq!(gray16_to_y8(0xABCD, 16), 0xAB);
        assert_eq!(gray16_to_y8(200, 8), 200);
        assert_eq!(gray16_to_y8(0xFFFF, 10), 255);
    }
}
