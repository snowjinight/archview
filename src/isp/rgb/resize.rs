//! Lanczos3 ×factor 等比上采样站（Rgb8 → Rgb8；fast_image_resize SIMD）。
//!
//! clamp 型：最长边封顶 cap + 总像素预算（按最长边等比缩，触顶/超预算不
//! 畸变）。与 image crate 的 FilterType::Lanczos3 同一卷积核，SSE4/AVX2 提速
//! ~10 倍。U8x3 直入直出（RGB 紧凑交织，无需 RGBA 转换）。
//!
//! **两次放大编排**（UI 层职责）：倍率 / 封顶 / 预算不在 config——由调用方按
//! 档位填进 [`Frame::resize`]（基础档 ×ppp、full 档 ×ppp×3）；档位决定本站
//! 是否登记（[`Tier::Raw`] 不放大）。
//!
//! **防振铃源**：放大前的 Rgb8 存进 [`Frame::pre_resize`]，供 rgb::antiring
//! 按源 cell 值域 clamp 输出（仅 antiring 可能消费时保留，省一次 clone）

use crate::isp::plane::Rgb8;
use crate::isp::{Frame, IspConfig, PixelData, PixelFormat, Stage, Tier};

/// 目标尺寸计算（×factor 后最长边封顶 cap，总像素预算二次封顶；
/// floor 取整：round 可使整数乘积反超预算）
pub fn target_size(w: u32, h: u32, factor: f64, cap: u32, max_pixels: u64) -> (u32, u32) {
    let longest = w.max(h);
    let target = ((longest as f64 * factor).round() as u32).min(cap).max(1);
    let scale = target as f64 / longest as f64;
    let mut nw = ((w as f64 * scale).round() as u32).max(1);
    let mut nh = ((h as f64 * scale).round() as u32).max(1);
    let pixels = nw as u64 * nh as u64;
    if pixels > max_pixels {
        let s = (max_pixels as f64 / pixels as f64).sqrt();
        nw = ((nw as f64 * s).floor() as u32).max(1);
        nh = ((nh as f64 * s).floor() as u32).max(1);
    }
    (nw, nh)
}

/// Lanczos3 重采样（纯函数）：尺寸不变时原样返回
pub fn resize_rgb8(src: &Rgb8, factor: f64, cap: u32, max_pixels: u64) -> Rgb8 {
    let (w, h) = (src.w, src.h);
    if w == 0 || h == 0 {
        return src.clone();
    }
    let (nw, nh) = target_size(w, h, factor, cap, max_pixels);
    if nw == w && nh == h {
        return src.clone();
    }
    use fast_image_resize as fir;
    let s = fir::images::Image::from_vec_u8(w, h, src.data.clone(), fir::PixelType::U8x3)
        .expect("源缓冲与尺寸自洽");
    let mut d = fir::images::Image::new(nw, nh, fir::PixelType::U8x3);
    let mut resizer = fir::Resizer::new();
    let options = fir::ResizeOptions::new()
        .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::Lanczos3));
    resizer.resize(&s, &mut d, &options).expect("目标尺寸有效");
    Rgb8::new(nw, nh, d.into_vec())
}

/// resize 站
pub struct Resize;

impl Stage for Resize {
    fn name(&self) -> &'static str {
        "rgb::resize"
    }
    fn input(&self) -> PixelFormat {
        PixelFormat::Rgb8
    }
    fn output(&self) -> PixelFormat {
        PixelFormat::Rgb8
    }
    fn bypass(&self, _cfg: &IspConfig, tier: Tier) -> bool {
        // 尺寸编排属 UI 层职责（两次放大的放大节点），不受任何 config 开关
        // 控制——raw/encode 档与直方图档不放大
        tier == Tier::Raw || tier == Tier::Hist
    }
    fn skip(&self, frame: &Frame) -> bool {
        // run 期：无调用上下文或倍率 ≤1 无放大语义
        frame.resize.as_ref().map_or(true, |r| r.factor <= 1.0)
    }
    fn run(&self, frame: &mut Frame, cfg: &IspConfig) -> Result<(), String> {
        let r = frame
            .resize
            .ok_or("resize 站缺调用上下文（Frame.resize=None，skip 判定与 run 不一致）")?;
        let src = match frame.take_px() {
            PixelData::Rgb8(p) => p,
            other => return Err(format!("resize 站输入须 Rgb8，实得 {:?}", other.format())),
        };
        // 防振铃可能消费（full 档 + antiring 将登记 + 掩码将产出）时保留放大前源
        if !cfg.antiring.bypass && !cfg.sharpen.bypass && frame.shoot_mask.is_some() {
            frame.pre_resize = Some(src.clone());
        }
        frame.px = PixelData::Rgb8(resize_rgb8(&src, r.factor, r.cap, r.max_pixels));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_size_封顶与比例() {
        assert_eq!(target_size(1920, 1080, 2.0, 12288, 100_000_000), (3840, 2160));
        assert_eq!(target_size(4096, 1000, 4.0, 12288, 100_000_000), (12288, 3000));
        let (w, h) = target_size(4096, 4096, 3.0, 4096, 100_000_000);
        assert_eq!(w, h);
        assert!(w as u64 * h as u64 <= 100_000_000);
    }

    #[test]
    fn resize_rgb8_尺寸与像素() {
        let src = Rgb8::new(2, 1, vec![255, 0, 0, 0, 0, 255]);
        let out = resize_rgb8(&src, 2.0, 8192, 100_000_000);
        assert_eq!((out.w, out.h), (4, 2));
        assert_eq!(out.data.len(), 4 * 2 * 3);
        let l = out.px(0);
        let r = out.px(3);
        assert!(l[0] > 200 && l[2] < 60, "左半偏红: {l:?}");
        assert!(r[2] > 200 && r[0] < 60, "右半偏蓝: {r:?}");
        let same = resize_rgb8(&src, 1.0, 8192, 100_000_000);
        assert_eq!(same.data, src.data);
    }
}
