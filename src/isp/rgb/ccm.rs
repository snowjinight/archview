//! 色彩校正矩阵站（Rgb8 → Rgb8）：JPEG-YCbCr / BT.601 文档里"9 个矩阵系数 +
//! 3 个偏置项 = 12 参数可配"的 RGB 域落地（用户提供的算法文档 §2.3.2.1）。
//!
//! 典型用法：饱和度 / 色温微调（如 R 增益 1.05、B 0.95 偏暖）、灰点校正。
//! 系数量级 ~1.0，偏置以 8bit 级为单位（±255 范围）。
//!
//! 站开关是**显式 `bypass`**（与其它站同一语义，不用"单位阵 = 恒等即跳过"的
//! 隐式约定）——矩阵内容与是否登记正交，默认 bypass=true 不参与管线。
//!
//! 定点实现：f32 矩阵预转为 i32 ×4096（12bit 小数），逐像素整数乘加
//! （9 mul + 2 add/通道），无浮点。O(n) 一趟原地改写。

use crate::isp::{Frame, IspConfig, PixelData, PixelFormat, Stage, Tier};
use serde::{Deserialize, Serialize};

/// CCM 站 config（`[isp.ccm]`）：显式 `bypass` 站开关 + 3×3 矩阵
/// （行 = 输出通道 R/G/B，列 = 输入 R/G/B）+ 3 偏置
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CcmConfig {
    /// 站 bypass（true = 不登记进 pipe，直通）。默认 true：默认管线不参与，
    /// raw 软解做传感器 → sRGB 校正时置 false（矩阵内容与登记与否正交）
    #[serde(deserialize_with = "crate::config::de_bool")]
    pub bypass: bool,
    /// 3×3 矩阵，`matrix[out][in]`。默认单位阵
    pub matrix: [[f32; 3]; 3],
    /// 每输出通道加项（8bit 级，可负）
    pub offset: [f32; 3],
}

impl Default for CcmConfig {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl CcmConfig {
    pub const IDENTITY: Self = Self {
        bypass: true,
        matrix: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        offset: [0.0, 0.0, 0.0],
    };

    /// 影响像素的字段哈希
    pub fn hash_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.bypass.hash(&mut h);
        for row in &self.matrix {
            for v in row {
                v.to_bits().hash(&mut h);
            }
        }
        for v in &self.offset {
            v.to_bits().hash(&mut h);
        }
        h.finish()
    }

    /// f32 → i32 定点（×4096，四舍五入）
    fn fixed(&self) -> ([[i32; 3]; 3], [i32; 3]) {
        let q = |v: f32| (v * 4096.0).round() as i32;
        let m = [
            [q(self.matrix[0][0]), q(self.matrix[0][1]), q(self.matrix[0][2])],
            [q(self.matrix[1][0]), q(self.matrix[1][1]), q(self.matrix[1][2])],
            [q(self.matrix[2][0]), q(self.matrix[2][1]), q(self.matrix[2][2])],
        ];
        let o = [q(self.offset[0]), q(self.offset[1]), q(self.offset[2])];
        (m, o)
    }
}

/// 色彩校正矩阵站
pub struct Ccm;

impl Stage for Ccm {
    fn name(&self) -> &'static str {
        "rgb::ccm"
    }
    fn input(&self) -> PixelFormat {
        PixelFormat::Rgb8
    }
    fn output(&self) -> PixelFormat {
        PixelFormat::Rgb8
    }
    fn bypass(&self, cfg: &IspConfig, _tier: Tier) -> bool {
        cfg.ccm.bypass
    }
    fn run(&self, frame: &mut Frame, cfg: &IspConfig) -> Result<(), String> {
        let mut rgb = match frame.take_px() {
            PixelData::Rgb8(p) => p,
            other => return Err(format!("ccm 站输入须 Rgb8，实得 {:?}", other.format())),
        };
        let (m, o) = cfg.ccm.fixed();
        for px in rgb.data.chunks_exact_mut(3) {
            let (r, g, b) = (i32::from(px[0]), i32::from(px[1]), i32::from(px[2]));
            for c in 0..3 {
                let v = (m[c][0] * r + m[c][1] * g + m[c][2] * b + o[c] + 2048) >> 12;
                px[c] = v.clamp(0, 255) as u8;
            }
        }
        frame.px = PixelData::Rgb8(rgb);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isp::plane::Rgb8;

    #[test]
    fn ccm_bypass开关与增益() {
        let cfg = IspConfig::default();
        assert!(Ccm.bypass(&cfg, Tier::Full), "默认 bypass=true 不登记");
        let mut c = cfg.clone();
        c.ccm.bypass = false;
        assert!(!Ccm.bypass(&c, Tier::Full), "显式 bypass=false 即登记（单位阵也跑恒等）");
        c.ccm.matrix[0] = [1.1, 0.0, 0.0];
        c.ccm.offset[2] = 5.0;
        let mut f = Frame::new(PixelData::Rgb8(Rgb8::new(2, 1, vec![100, 100, 100, 255, 0, 0])));
        Ccm.run(&mut f, &c).unwrap();
        let out = f.take_px().into_rgb8().unwrap();
        // 像素 0：R = 1.1×100 = 110；B = 100 + 5 = 105
        assert_eq!(out.px(0), [110, 100, 105]);
        // 像素 1：R = 1.1×255 = 280 → clamp 255
        assert_eq!(out.px(1), [255, 0, 5]);
    }

    #[test]
    fn ccm_哈希() {
        let a = CcmConfig::default();
        let mut b = a.clone();
        b.bypass = false;
        assert_ne!(a.hash_key(), b.hash_key());
        let mut c = a.clone();
        c.matrix[1][1] = 1.05;
        assert_ne!(a.hash_key(), c.hash_key());
        let mut d = a.clone();
        d.offset[0] = -1.0;
        assert_ne!(a.hash_key(), d.hash_key());
    }
}
