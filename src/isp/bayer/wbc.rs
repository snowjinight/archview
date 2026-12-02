//! 白平衡校正站 WBC（Bayer16 → Bayer16）：demosaic 前按 CFA 通道乘增益，
//! R 位 × rgain、B 位 × bgain、G 位不动（传感器色彩空间 → 中性）。
//!
//! 增益来源二选一（**用户决议 2026-12-02：AWB 开时接管 WBC**）：
//! - 上游 [`super::awb`] 站产出的 [`Frame::awb_gains`]（AWB 登记）——用户配的
//!   `rgain` / `bgain` 无效，INFO 日志报"AWB 接管"；
//! - `[isp.wbc] rgain / bgain`（AWB bypass，默认）——机型标定值（平台 AWB
//!   收敛值）直接填。
//!
//! 定点实现：f32 增益预转 Q16（u32，65536 = ×1），逐像素 `(v × k) >> 16`，
//! u16 × Q16 不溢出 u32；clamp 到 bits 满量程 `(1 << bits) − 1`（防 demosaic
//! 归一前超界）。O(n) 一趟原地改写，无浮点。
//!
//! build 期 bypass：`[isp.wbc] bypass = true` 不登记——但 AWB 登记时强制
//! 登记（边车必须有消费者，否则 AWB 白算），与 antiring 依赖 sharpen 掩码
//! 同款"build 期依赖编码"。

use crate::isp::plane::{Bayer16, PxType};
use crate::isp::{Frame, IspConfig, PixelData, PixelFormat, Stage, Tier};
use serde::{Deserialize, Serialize};

/// Q16 定点增益（65536 = ×1）
pub(crate) const Q16: u32 = 65536;

/// 白平衡校正站 config（`[isp.wbc]`）
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WbcConfig {
    /// 站 bypass（true = 不登记；AWB 登记时忽略本键强制登记）
    #[serde(deserialize_with = "crate::config::de_bool")]
    pub bypass: bool,
    /// 手动 R 增益（默认 1.0；AWB 开时无效）
    pub rgain: f32,
    /// 手动 B 增益（默认 1.0；AWB 开时无效）
    pub bgain: f32,
}

impl Default for WbcConfig {
    fn default() -> Self {
        Self { bypass: false, rgain: 1.0, bgain: 1.0 }
    }
}

impl WbcConfig {
    /// 影响像素的字段哈希（f32 用 to_bits）
    pub fn hash_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.bypass.hash(&mut h);
        self.rgain.to_bits().hash(&mut h);
        self.bgain.to_bits().hash(&mut h);
        h.finish()
    }
}

/// 白平衡校正站
pub struct Wbc;

impl Stage for Wbc {
    fn name(&self) -> &'static str {
        "bayer::wbc"
    }
    fn input(&self) -> PixelFormat {
        PixelFormat::Bayer16
    }
    fn output(&self) -> PixelFormat {
        PixelFormat::Bayer16
    }
    fn bypass(&self, cfg: &IspConfig, _tier: Tier) -> bool {
        // AWB 登记 → 强制登记（边车要有消费者）；否则按显式 bypass
        cfg.wbc.bypass && cfg.awb.bypass
    }
    fn run(&self, frame: &mut Frame, cfg: &IspConfig) -> Result<(), String> {
        let awb = frame.awb_gains.take();
        let (kr, kb, by_awb) = match awb {
            Some(g) => (q16(g[0]), q16(g[2]), true),
            None => (q16(cfg.wbc.rgain), q16(cfg.wbc.bgain), false),
        };
        frame.wb_gains = Some([kr, Q16, kb]);
        if kr == Q16 && kb == Q16 {
            return Ok(());
        }
        let p = match &mut frame.px {
            PixelData::Bayer16(p) => p,
            other => return Err(format!("wbc 站输入须 Bayer16，实得 {:?}", other.format())),
        };
        apply_wb(p, kr, kb);
        tracing::debug!(
            "wbc: {} rgain={:.3} bgain={:.3}",
            if by_awb { "AWB 接管" } else { "手动" },
            kr as f64 / 65536.0,
            kb as f64 / 65536.0
        );
        Ok(())
    }
}

fn q16(v: f32) -> u32 {
    (v as f64 * 65536.0).round().clamp(0.0, u32::MAX as f64) as u32
}

/// 原地增益（Q16 定点），clamp 到 bits 满量程
fn apply_wb(p: &mut Bayer16, kr: u32, kb: u32) {
    let full = if p.bits >= 16 { u32::MAX } else { (1u32 << p.bits) - 1 };
    let stride = p.data.stride as usize;
    for y in 0..p.h as usize {
        for x in 0..p.w as usize {
            let i = y * stride + x;
            let k = match p.layout.px_type(x, y) {
                PxType::R => kr,
                PxType::B => kb,
                _ => 0,
            };
            if k != 0 {
                let v = (u32::from(p.data.data[i]) * k) >> 16;
                p.data.data[i] = v.min(full) as u16;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isp::plane::{Cfa, Plane};

    fn bayer(layout: Cfa, base: [u16; 4], w: u32, h: u32) -> Bayer16 {
        let mut data = Vec::with_capacity((w * h) as usize);
        for y in 0..h {
            for x in 0..w {
                data.push(base[layout.px_type(x as usize, y as usize) as usize]);
            }
        }
        Bayer16 { w, h, layout, bits: 12, data: Plane::new(w, h, data) }
    }

    fn cfg(rgain: f32, bgain: f32) -> IspConfig {
        let mut c = IspConfig::OFF;
        c.wbc = WbcConfig { bypass: false, rgain, bgain };
        c
    }

    /// AWB 边车接管：用户配 rgain/bgain=9.0 被忽略，用边车值；R/B 拉到与 G 同值
    #[test]
    fn wbc_awb接管() {
        let mut f = Frame::new(PixelData::Bayer16(bayer(Cfa::Rggb, [1000, 500, 400, 1000], 4, 4)));
        f.awb_gains = Some([2.0, 1.0, 2.5]);
        Wbc.run(&mut f, &cfg(9.0, 9.0)).unwrap();
        match &f.px {
            PixelData::Bayer16(p) => assert!(p.data.data.iter().all(|&v| v == 1000), "{:?}", p.data.data),
            _ => panic!(),
        }
        assert_eq!(f.wb_gains, Some([131072, 65536, 163840]));
        assert!(f.awb_gains.is_none(), "边车已消费");
    }

    /// 手动：rgain/bgain 直接作用；恒等直通
    #[test]
    fn wbc_手动与直通() {
        let mut f = Frame::new(PixelData::Bayer16(bayer(Cfa::Bggr, [1000, 500, 400, 1000], 4, 4)));
        Wbc.run(&mut f, &cfg(2.0, 2.5)).unwrap();
        match &f.px {
            PixelData::Bayer16(p) => assert!(p.data.data.iter().all(|&v| v == 1000)),
            _ => panic!(),
        }
        assert_eq!(f.wb_gains, Some([131072, 65536, 163840]));
        let mut f2 = Frame::new(PixelData::Bayer16(bayer(Cfa::Rggb, [1000, 500, 400, 1000], 4, 4)));
        Wbc.run(&mut f2, &cfg(1.0, 1.0)).unwrap();
        match &f2.px {
            // RGGB (1,0) = Gr 位 1000，(0,0) = R 位 500：恒等直通
            PixelData::Bayer16(p) => {
                assert_eq!(p.data.data[0], 500, "R 位恒等直通");
                assert_eq!(p.data.data[1], 1000, "G 位恒等直通");
            }
            _ => panic!(),
        }
    }

    /// 增益后 clamp 到 bits 满量程（12bit：≤4095），不污染 16bit 容器高位
    #[test]
    fn wbc_钳满量程() {
        let mut f = Frame::new(PixelData::Bayer16(bayer(Cfa::Rggb, [4000; 4], 4, 4)));
        Wbc.run(&mut f, &cfg(4.0, 4.0)).unwrap();
        match &f.px {
            PixelData::Bayer16(p) => {
                for (i, &v) in p.data.data.iter().enumerate() {
                    let is_rb = matches!(Cfa::Rggb.px_type(i % 4, i / 4), PxType::R | PxType::B);
                    assert_eq!(v, if is_rb { 4095 } else { 4000 }, "px {i}");
                }
            }
            _ => panic!(),
        }
    }

    /// build 期：显式 bypass 不登记；AWB 登记时强制登记（边车要有消费者）
    #[test]
    fn wbc_bypass与awb依赖() {
        let mut c = IspConfig::default();
        c.wbc.bypass = true;
        let p = crate::isp::build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &c, Tier::Raw).unwrap();
        assert!(!p.names().contains(&"bayer::wbc"));
        c.awb.bypass = false;
        let p = crate::isp::build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &c, Tier::Raw).unwrap();
        assert!(p.names().contains(&"bayer::wbc"), "AWB 登记时 WBC 必须登记");
        assert!(!p.bypassed().contains(&"bayer::wbc"));
    }
}
