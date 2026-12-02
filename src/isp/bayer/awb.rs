//! 自动白平衡站 AWB（Bayer16 → Bayer16，**不改像素**）：灰世界统计——按
//! R / G（Gr+Gb 合并）/ B 三通道均值算 `rgain = g/r`、`bgain = g/b`，写进
//! [`Frame::awb_gains`] 边车交 WBC 站施加。传感器原始响应 G 通常显著高于
//! R/B（量子效率 + CFA 滤色片透射率差异），不做 WB 的 bayer 图整体偏绿
//! （640x360 cmodel dump 实测：R=788 G=1108 B=672 → rgain 1.40 bgain 1.65）。
//!
//! **用户决议（2026-12-02）**：AWB 开时**接管** WBC——用户配的 rgain/bgain
//! 无效，由本站逐帧算出的值替代；AWB bypass（默认）时 WBC 用手动值。
//! 逐帧独立统计（与相机逐帧 AWB 一致；帧间光照突变时各帧各自中性）。
//!
//! 灰世界在大面积单色主体（草地/肤色特写）场景会偏——INFO 日志报出本帧
//! 增益，用户可据此关 AWB 切手动填固定值。
//!
//! build 期 bypass：`[isp.awb] bypass = true`（**默认**——自动接管型模块
//! 默认不参与，与 CCM 同款"显式 opt-in"）不登记，零统计开销。

use crate::isp::plane::{Bayer16, PxType};
use crate::isp::{Frame, IspConfig, PixelData, PixelFormat, Stage, Tier};
use serde::{Deserialize, Serialize};

/// 自动白平衡站 config（`[isp.awb]`）：只有开关——灰世界无参数可调
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AwbConfig {
    /// 站 bypass（true = 不登记；默认 true——AWB 开即接管 WBC 的 rgain/bgain，
    /// 属于显式选择，不默认开启）
    #[serde(deserialize_with = "crate::config::de_bool")]
    pub bypass: bool,
}

impl Default for AwbConfig {
    fn default() -> Self {
        Self { bypass: true }
    }
}

impl AwbConfig {
    /// 影响像素的字段哈希
    pub fn hash_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.bypass.hash(&mut h);
        h.finish()
    }
}

/// 自动白平衡站
pub struct Awb;

impl Stage for Awb {
    fn name(&self) -> &'static str {
        "bayer::awb"
    }
    fn input(&self) -> PixelFormat {
        PixelFormat::Bayer16
    }
    fn output(&self) -> PixelFormat {
        PixelFormat::Bayer16
    }
    fn bypass(&self, cfg: &IspConfig, _tier: Tier) -> bool {
        cfg.awb.bypass
    }
    fn run(&self, frame: &mut Frame, _cfg: &IspConfig) -> Result<(), String> {
        let p = match &frame.px {
            PixelData::Bayer16(p) => p,
            other => return Err(format!("awb 站输入须 Bayer16，实得 {:?}", other.format())),
        };
        frame.awb_gains = Some(gray_world_gains(p));
        Ok(())
    }
}

/// 灰世界增益：三通道（R / G=Gr+Gb / B）均值 → `[g/r, 1.0, g/b]`
pub(crate) fn gray_world_gains(p: &Bayer16) -> [f32; 3] {
    let mut sum = [0u64; 3];
    let mut cnt = [0u64; 3];
    let stride = p.data.stride as usize;
    for y in 0..p.h as usize {
        for x in 0..p.w as usize {
            let v = p.data.data[y * stride + x] as u64;
            let c = match p.layout.px_type(x, y) {
                PxType::R => 0,
                PxType::B => 2,
                _ => 1,
            };
            sum[c] += v;
            cnt[c] += 1;
        }
    }
    let mean = |c: usize| sum[c] as f32 / cnt[c].max(1) as f32;
    let (mr, mg, mb) = (mean(0), mean(1), mean(2));
    // 全黑帧（除零 / 零增益）：恒等
    if mg <= 0.0 || mr <= 0.0 || mb <= 0.0 {
        return [1.0, 1.0, 1.0];
    }
    [mg / mr, 1.0, mg / mb]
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

    /// 灰世界增益：R=788 G=1108 B=672（真实 cmodel dump 四相位均值）
    /// → rgain 1.406 bgain 1.649；四排列同一结果；全黑恒等
    #[test]
    fn gray_world_四排列同增益() {
        // PxType 顺序 Gr R B Gb
        let base = [1108u16, 788, 672, 1106];
        for cfa in [Cfa::Rggb, Cfa::Bggr, Cfa::Grbg, Cfa::Gbrg] {
            let g = gray_world_gains(&bayer(cfa, base, 64, 64));
            assert!((g[0] - 1.406).abs() < 0.01, "{cfa:?} {:?}", g);
            assert!((g[1] - 1.0).abs() < 1e-6);
            assert!((g[2] - 1.648).abs() < 0.01, "{cfa:?} {:?}", g);
        }
        assert_eq!(gray_world_gains(&bayer(Cfa::Rggb, [0; 4], 4, 4)), [1.0, 1.0, 1.0]);
    }

    /// 站：登记时产边车、像素不动；默认 bypass 不登记
    #[test]
    fn awb_站开关() {
        let mut f = Frame::new(PixelData::Bayer16(bayer(Cfa::Rggb, [1108, 788, 672, 1106], 4, 4)));
        Awb.run(&mut f, &IspConfig::default()).unwrap();
        let g = f.awb_gains.expect("AWB 站应产边车");
        assert!((g[0] - 1.406).abs() < 0.01 && (g[2] - 1.648).abs() < 0.01);
        match &f.px {
            // RGGB (0,0) = R 位 788：AWB 站不改像素
            PixelData::Bayer16(p) => assert_eq!(p.data.data[0], 788, "AWB 站不改像素"),
            _ => panic!(),
        }
        // 默认 bypass=true：build 期不登记
        let p = crate::isp::build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &IspConfig::default(), Tier::Raw).unwrap();
        assert!(!p.names().contains(&"bayer::awb"));
        assert!(p.bypassed().contains(&"bayer::awb"));
        let mut c = IspConfig::default();
        c.awb.bypass = false;
        let p = crate::isp::build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &c, Tier::Raw).unwrap();
        assert!(p.names().contains(&"bayer::awb"));
    }
}
