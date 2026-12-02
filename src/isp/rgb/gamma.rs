//! gamma 亮度调节站（Rgb8 → Rgb8，pipe 末端、contrast 前）：对三通道施加
//! 同一条 gamma 曲线 `out = 255 × (in/255)^(1/γ)`，256 项 LUT 逐像素查表。
//!
//! 与 `rgb::contrast`（绕 127.5 锚点的线性斜率，W/S 快捷键 per-file）的分工：
//! contrast 拉斜率——黑还是黑、白还是白，中间调对比；gamma 搬中间调——
//! `γ > 1` 提亮中间调（暗部细节出来，画面"发灰"）、`γ < 1` 压暗中间调
//! （对比感增强，暗部沉下去）。raw 软解做完 BLC/AWB 后若整体偏暗/偏灰，
//! 用本键调比改 WBC 增益直观——不动色彩平衡。
//!
//! 定点实现：LUT 在 build 期（站无状态，LUT 放 `Frame` 外的 `run` 内按 cfg
//! 现算 256 项，f32 powf 一次 ×256，相对 O(n) 像素可忽略）；像素侧纯查表
//! 无浮点。`γ = 1.0` 时 bypass（build 期不登记，零开销）。

use crate::isp::{Frame, IspConfig, PixelData, PixelFormat, Stage, Tier};
use serde::{Deserialize, Serialize};

/// gamma 站 config（`[isp.gamma]`）
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GammaConfig {
    /// 站 bypass（true = 不登记进 pipe，直通）
    #[serde(deserialize_with = "crate::config::de_bool")]
    pub bypass: bool,
    /// gamma 值（0.1~4.0，默认 1.0 = 恒等）：out = 255 × (in/255)^(1/γ)。
    /// >1 提亮中间调、<1 压暗中间调；1.0 时本站不登记
    pub gamma: f32,
}

impl Default for GammaConfig {
    fn default() -> Self {
        Self { bypass: false, gamma: 1.0 }
    }
}

impl GammaConfig {
    /// 是否恒等（bypass 或 γ=1）——build 期不登记的判据
    pub fn is_identity(&self) -> bool {
        self.bypass || (self.gamma - 1.0).abs() < 1e-6
    }

    /// 影响像素的字段哈希
    pub fn hash_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.bypass.hash(&mut h);
        self.gamma.to_bits().hash(&mut h);
        h.finish()
    }

    /// 256 项 LUT（非法 γ 回落恒等）
    pub fn lut(&self) -> [u8; 256] {
        let mut lut = [0u8; 256];
        let g = if self.gamma.is_finite() && self.gamma > 0.0 { self.gamma } else { 1.0 };
        for (i, v) in lut.iter_mut().enumerate() {
            *v = (255.0 * (i as f32 / 255.0).powf(1.0 / g) + 0.5).clamp(0.0, 255.0) as u8;
        }
        lut
    }
}

/// gamma 站
pub struct Gamma;

impl Stage for Gamma {
    fn name(&self) -> &'static str {
        "rgb::gamma"
    }
    fn input(&self) -> PixelFormat {
        PixelFormat::Rgb8
    }
    fn output(&self) -> PixelFormat {
        PixelFormat::Rgb8
    }
    fn bypass(&self, cfg: &IspConfig, _tier: Tier) -> bool {
        cfg.gamma.is_identity()
    }
    fn run(&self, frame: &mut Frame, cfg: &IspConfig) -> Result<(), String> {
        let lut = cfg.gamma.lut();
        let mut rgb = match frame.take_px() {
            PixelData::Rgb8(p) => p,
            other => return Err(format!("gamma 站输入须 Rgb8，实得 {:?}", other.format())),
        };
        crate::isp::rgb::contrast::apply_lut_rgb8(&mut rgb.data, &lut);
        frame.px = PixelData::Rgb8(rgb);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isp::plane::Rgb8;

    /// LUT 方向：γ>1 提亮中间调（端点 0/255 不动）、γ<1 压暗；γ=1 恒等；单调
    #[test]
    fn gamma_lut_方向端点单调() {
        let up = GammaConfig { bypass: false, gamma: 2.0 }.lut();
        let down = GammaConfig { bypass: false, gamma: 0.5 }.lut();
        let id = GammaConfig::default().lut();
        assert_eq!(up[0], 0);
        assert_eq!(up[255], 255);
        assert!(up[64] > 64 && up[128] > 128 && up[192] > 192, "γ>1 提亮: {}", up[128]);
        assert!(down[64] < 64 && down[128] < 128, "γ<1 压暗: {}", down[128]);
        assert!(up.windows(2).all(|w| w[0] <= w[1]), "LUT 单调");
        for i in 0..256 {
            assert_eq!(id[i], i as u8, "γ=1 恒等");
        }
        // 对称性：γ=2 再 γ=0.5 往返近似恒等（8bit 量化 ±1）
        for i in 0..256 {
            let back = down[up[i] as usize];
            assert!(back.abs_diff(i as u8) <= 1, "往返 {i} → {} → {back}", up[i]);
        }
        // 非法 γ（NaN / 0 / 负）回落恒等
        for bad in [f32::NAN, 0.0, -1.5] {
            let l = GammaConfig { bypass: false, gamma: bad }.lut();
            assert_eq!(l[100], 100);
        }
    }

    /// 站：γ≠1 登记、像素改写；γ=1 / bypass 不登记（零开销）；哈希敏感
    #[test]
    fn gamma_站登记与改写() {
        assert!(GammaConfig::default().is_identity(), "默认 γ=1.0 应恒等");
        let mut c2 = IspConfig::OFF;
        c2.gamma = GammaConfig { bypass: false, gamma: 2.2 };
        assert!(!Gamma.bypass(&c2, Tier::Raw));
        let mut f = Frame::new(PixelData::Rgb8(Rgb8::new(2, 1, vec![0, 64, 255, 128, 128, 128])));
        Gamma.run(&mut f, &c2).unwrap();
        let out = f.take_px().into_rgb8().unwrap();
        let lut = c2.gamma.lut();
        assert_eq!(out.px(0), [0, lut[64], 255]);
        assert_eq!(out.px(1), [lut[128]; 3]);
        assert!(lut[64] > 64 && lut[128] > 128, "γ=2.2 应提亮");
        // bypass=true 不登记
        let mut c3 = c2.clone();
        c3.gamma.bypass = true;
        assert!(Gamma.bypass(&c3, Tier::Raw));
        // 哈希
        let a = GammaConfig::default();
        let mut b = a;
        b.gamma = 2.2;
        assert_ne!(a.hash_key(), b.hash_key());
    }
}
