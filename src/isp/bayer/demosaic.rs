//! 去马赛克站（Bayer16 → Rgb8）：按 `[isp.demosaic] algo` 分派到具体内核。
//! 位深归一 `(v << (16−bits)) >> 8` 在内核输出时一次完成（[`normalize8`]），
//! 站本身无状态。
//!
//! 站签名按外部 CFA 算法接口预留（输入 bayer raw、输出 RGB888），换内核
//! 不动 pipe 其余部分。`[isp.demosaic] bypass` 理论上可写 true，但 Bayer16
//! 入口没有本站无法转到 Rgb8——`build_pipe` 对此返回 Err（config 校验应拦）。
//!
//! 内核：
//! - [`demosaic_bilinear`]：双线性（占位 / 对照）；
//! - [`demosaic_gradient`]：梯度导向（ICIP 2010，C 代码定点移植）。

use super::demosaic_bilinear::demosaic_bilinear;
use super::demosaic_gradient::demosaic_gradient;
use crate::isp::{DemosaicAlgo, Frame, IspConfig, PixelData, PixelFormat, Stage, Tier};
use serde::{Deserialize, Serialize};

/// 存储原值 → 8bit 显示值：按有效位深左对齐后取高 8 位，clamp 0..=255
/// （内核中间量可为负 / 超 16bit，此处统一裁）
#[inline(always)]
pub(crate) fn normalize8(v: i32, bits: u32) -> u8 {
    let shift = 16u32.saturating_sub(bits.clamp(1, 16));
    ((v << shift) >> 8).clamp(0, 255) as u8
}

/// 去马赛克站 config（`[isp.demosaic]`）：显式 `bypass`（build 期；
/// Bayer16 入口下 `build_pipe` 拒绝 bypass=true）+ 算法选择。
/// 定义在本站文件（与 `SharpenConfig` / `DenoiseConfig` 同款：站文件持有
/// 自己的 config struct，config 编辑器按节跳转直达）
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DemosaicConfig {
    /// 站 bypass（true = 不登记进 pipe）。**Bayer16 入口下不可 bypass**——
    /// 不去马赛克就是伪色图（mpv rawvideo 直读效果）且 pipe 格式链断裂；
    /// 对照效果请切 `algo = "bilinear"`
    #[serde(deserialize_with = "crate::config::de_bool")]
    pub bypass: bool,
    /// 算法选择："gradient"（默认，ICIP 2010 梯度导向）/ "bilinear"（占位对照）；
    /// 非法回退 gradient + WARN（`IspConfig::validate`）
    #[serde(rename = "algo")]
    pub algo_str: String,
}

impl Default for DemosaicConfig {
    fn default() -> Self {
        Self { bypass: false, algo_str: "gradient".into() }
    }
}

impl DemosaicConfig {
    pub fn algo(&self) -> DemosaicAlgo {
        DemosaicAlgo::parse(&self.algo_str).0
    }

    /// 影响像素的字段哈希
    pub fn hash_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.bypass.hash(&mut h);
        self.algo_str.hash(&mut h);
        h.finish()
    }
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
    fn bypass(&self, cfg: &IspConfig, _tier: Tier) -> bool {
        cfg.demosaic.bypass
    }
    fn run(&self, frame: &mut Frame, cfg: &IspConfig) -> Result<(), String> {
        let src = match frame.take_px() {
            PixelData::Bayer16(p) => p,
            other => return Err(format!("demosaic 站输入须 Bayer16，实得 {:?}", other.format())),
        };
        if src.w < 2 || src.h < 2 {
            return Err(format!("demosaic 帧尺寸过小 {}×{}", src.w, src.h));
        }
        let out = match cfg.demosaic.algo() {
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
    use crate::isp::plane::Bayer16;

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
    /// 自有通道直采（平坦场输出恒灰）；bypass=true 时 build_pipe 拒绝
    #[test]
    fn demosaic_站四排列两内核() {
        use crate::isp::plane::{Cfa, Plane};
        for cfa in [Cfa::Rggb, Cfa::Bggr, Cfa::Grbg, Cfa::Gbrg] {
            for algo in [DemosaicAlgo::Bilinear, DemosaicAlgo::Gradient] {
                let mut f = Frame::new(PixelData::Bayer16(Bayer16 {
                    w: 16,
                    h: 16,
                    layout: cfa,
                    bits: 12,
                    data: Plane::new(16, 16, vec![2000; 256]),
                }));
                let mut c = IspConfig::OFF;
                c.demosaic.algo_str = format!("{algo:?}").to_lowercase();
                Demosaic.run(&mut f, &c).unwrap();
                assert_eq!(f.format(), PixelFormat::Rgb8);
                let out = f.take_px().into_rgb8().unwrap();
                assert_eq!((out.w, out.h), (16, 16));
                for i in 0..256 {
                    assert_eq!(out.px(i), [125, 125, 125], "{cfa:?} {algo:?} px {i}");
                }
            }
        }
        let mut c = IspConfig::default();
        c.demosaic.bypass = true;
        assert!(crate::isp::build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &c, Tier::Raw).is_err());
    }
}
