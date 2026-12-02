//! 去马赛克站（Bayer16 → Rgb8）：按预设级参数 `RawIspParams::demosaic`
//! 分派到具体内核。位深归一 `(v << (16−bits)) >> 8` 在内核输出时一次
//! 完成（[`normalize8`]），站本身无状态。
//!
//! 转域站（§23.7）：无 config、不开放 bypass——bayer 必过 demosaic。
//! 站签名按外部 CFA 算法接口预留（输入 bayer raw、输出 RGB888），换
//! 内核不动 pipe 其余部分。
//!
//! 内核：
//! - [`demosaic_bilinear`]：双线性（占位 / 对照）；
//! - [`demosaic_gradient`]：梯度导向（ICIP 2010，C 代码定点移植）。

use super::demosaic_bilinear::demosaic_bilinear;
use super::demosaic_gradient::demosaic_gradient;
use crate::isp::plane::{Bayer16, Rgb8};
use crate::isp::{DemosaicAlgo, Frame, IspConfig, PixelData, PixelFormat, Stage, Tier};

/// 存储原值 → 8bit 显示值：按有效位深左对齐后取高 8 位，clamp 0..=255
/// （内核中间量可为负 / 超 16bit，此处统一裁）
#[inline(always)]
pub(crate) fn normalize8(v: i32, bits: u32) -> u8 {
    let shift = 16u32.saturating_sub(bits.clamp(1, 16));
    ((v << shift) >> 8).clamp(0, 255) as u8
}

/// 去马赛克站
pub struct Demosaic;

impl Stage for Demosaic {
    fn name(&self) -> &'static str {
        "bayer::demosaic"
    }
    fn input(&self) -> PixelFormat {
        PixelFormat::Bayer16
    }
    fn output(&self) -> PixelFormat {
        PixelFormat::Rgb8
    }
    fn bypass(&self, _cfg: &IspConfig, _tier: Tier) -> bool {
        false
    }
    fn run(&self, frame: &mut Frame, _cfg: &IspConfig) -> Result<(), String> {
        let src = match frame.take_px() {
            PixelData::Bayer16(p) => p,
            other => return Err(format!("demosaic 站输入须 Bayer16，实得 {:?}", other.format())),
        };
        if src.w < 2 || src.h < 2 {
            return Err(format!("demosaic 帧尺寸过小 {}×{}", src.w, src.h));
        }
        let raw = frame.raw_isp.clone().unwrap_or_default();
        let out = match raw.demosaic {
            DemosaicAlgo::Bilinear => demosaic_bilinear(&src),
            DemosaicAlgo::Gradient => demosaic_gradient(&src),
        };
        frame.px = PixelData::Rgb8(out);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize8_位深归一() {
        // 12bit 低对齐：0x0ABC << 4 >> 8 = 0xAB
        assert_eq!(normalize8(0x0ABC, 12), 0xAB);
        // 8bit：原值
        assert_eq!(normalize8(200, 8), 200);
        // 16bit：取高 8 位
        assert_eq!(normalize8(0xABCD, 16), 0xAB);
        // 负值 / 超界裁剪
        assert_eq!(normalize8(-5, 12), 0);
        assert_eq!(normalize8(0xFFFF, 12), 255);
        // bits=0 视为 1（saturating）
        assert_eq!(normalize8(1, 0), 128);
    }

    /// 站接线：Bayer16 入 → Rgb8 出，四排列 × 两内核尺寸正确、
    /// 自有通道直采（平坦场输出恒灰）
    #[test]
    fn demosaic_站四排列两内核() {
        use crate::isp::plane::{Cfa, Plane};
        use crate::isp::RawIspParams;
        for cfa in [Cfa::Rggb, Cfa::Bggr, Cfa::Grbg, Cfa::Gbrg] {
            for algo in [DemosaicAlgo::Bilinear, DemosaicAlgo::Gradient] {
                let mut f = Frame::new(PixelData::Bayer16(Bayer16 {
                    w: 16,
                    h: 16,
                    layout: cfa,
                    bits: 12,
                    data: Plane::new(16, 16, vec![2000; 256]),
                }));
                f.raw_isp = Some(RawIspParams { demosaic: algo });
                Demosaic.run(&mut f, &IspConfig::OFF).unwrap();
                assert_eq!(f.format(), PixelFormat::Rgb8);
                let out = f.take_px().into_rgb8().unwrap();
                assert_eq!((out.w, out.h), (16, 16));
                for i in 0..256 {
                    assert_eq!(out.px(i), [125, 125, 125], "{cfa:?} {algo:?} px {i}");
                }
            }
        }
    }
}
