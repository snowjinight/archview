//! per-file 显示对比度站（Rgb8 → Rgb8，pipe 末端）。W/S 快捷键的 LUT 不属于
//! `[isp]` 配置（per-file 会话状态），经 [`Frame::contrast_lut`] 注入：
//! None = 不调（run 期 skip）。
//!
//! build 期**常驻登记**（决议 #35，2026-12-02：`bypass()` 恒 false，无 LUT
//! 时 run 期 skip）——imgview 标准图片路径仍在 poll 上传期对 ColorImage 应用
//! LUT（§23.8 "不与 ISP 参数混在一起"，不设 `contrast_lut`，本站恒 skip）；
//! raw 软解路径经 `Frame::contrast_lut` 注入、由本站执行末端重放（23.5.4）

use crate::isp::{Frame, IspConfig, PixelData, PixelFormat, Stage, Tier};

/// 步数 → 对比度斜率倍率（s = 1.25^n；OSD 与 LUT/mpv 换算共用）
pub fn contrast_factor(n: i32) -> f64 {
    1.25f64.powf(n as f64)
}

/// OSD 文案：步数 → 倍率显示（0 = 复位）
pub fn contrast_label(n: i32) -> String {
    if n == 0 {
        "对比度 ×1.00（复位）".into()
    } else {
        format!("对比度 ×{:.2}", contrast_factor(n))
    }
}

/// per-file 显示对比度 LUT（W/S 快捷键）：n = 步数（0 = 不调）。绕固定锚点
/// 127.5 的线性映射 out = (v−127.5)×s + 127.5（s = 1.25^n），与 mpv contrast
/// 属性同一条曲线：锚点不动——黑还是黑、白还是白，无 gamma 提亮"黑位发灰"
/// 问题；s>1 增强、s<1 降低。None = n==0（恒等）
pub fn contrast_lut(n: i32) -> Option<[u8; 256]> {
    if n == 0 {
        return None;
    }
    let s = 1.25f64.powf(n as f64);
    let mut lut = [0u8; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        *v = ((i as f64 - 127.5) * s + 127.5).round().clamp(0.0, 255.0) as u8;
    }
    Some(lut)
}

/// LUT 逐像素应用到 RGB8 紧凑缓冲。O(n) 单次遍历
pub fn apply_lut_rgb8(data: &mut [u8], lut: &[u8; 256]) {
    for v in data.iter_mut() {
        *v = lut[*v as usize];
    }
}

/// 对比度站
pub struct Contrast;

impl Stage for Contrast {
    fn name(&self) -> &'static str {
        "rgb::contrast"
    }
    fn input(&self) -> PixelFormat {
        PixelFormat::Rgb8
    }
    fn output(&self) -> PixelFormat {
        PixelFormat::Rgb8
    }
    fn bypass(&self, _cfg: &IspConfig, _tier: Tier) -> bool {
        false
    }
    fn skip(&self, frame: &Frame) -> bool {
        frame.contrast_lut.is_none()
    }
    fn run(&self, frame: &mut Frame, _cfg: &IspConfig) -> Result<(), String> {
        let lut = frame
            .contrast_lut
            .ok_or("contrast 站缺 LUT（skip 判定与 run 不一致）")?;
        let mut rgb = match frame.take_px() {
            PixelData::Rgb8(p) => p,
            other => return Err(format!("contrast 站输入须 Rgb8，实得 {:?}", other.format())),
        };
        apply_lut_rgb8(&mut rgb.data, &lut);
        frame.px = PixelData::Rgb8(rgb);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isp::plane::Rgb8;

    #[test]
    fn contrast_lut_方向边界与单调() {
        assert!(contrast_lut(0).is_none());
        let up = contrast_lut(1).unwrap();
        let down = contrast_lut(-1).unwrap();
        assert!(up[192] > 192);
        assert!(up[64] < 64);
        assert!(down[192] < 192 && down[64] > 64);
        assert_eq!(up[0], 0);
        assert_eq!(up[255], 255);
        assert!(up.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(up[128], 128, "锚点不动");
    }

    #[test]
    fn contrast_站skip与run() {
        let lut = contrast_lut(1).unwrap();
        let mut f = Frame::new(PixelData::Rgb8(Rgb8::new(1, 1, vec![200, 100, 50])));
        assert!(Contrast.skip(&f), "无 LUT 应 skip");
        f.contrast_lut = Some(lut);
        assert!(!Contrast.skip(&f));
        Contrast.run(&mut f, &IspConfig::OFF).unwrap();
        assert_eq!(f.take_px().into_rgb8().unwrap().data, vec![lut[200], lut[100], lut[50]]);
    }
}
