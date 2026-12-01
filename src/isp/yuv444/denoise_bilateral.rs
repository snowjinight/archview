//! 3×3 双边滤波降噪站（Yuv444 输入、只改 Y、输出 Yuv444）。config 见
//! [`crate::isp::DenoiseConfig`]（`[isp.denoise]`，按 algo 二选一）。
//!
//! 保边降噪（锐化前置）：空间权重固定 3×3 高斯 σs=1.0，颜色权重按中心与
//! 邻点**亮度差的指数衰减**——`sigma_c`（亮度级 0~100）是颜色容忍度：亮度
//! 差小于它的邻点参与平均。sigma_c 越大平均越猛，皮肤渐变/毛孔等弱纹理也
//! 被抹掉（涂抹感）；越小只压最细噪点、弱纹理全保。
//! YUV 域语义：作用于 Y 平面，色度不被降噪（彩色噪点保留）。中心权重恒
//! 1.0 无除零；O(n·9) 纯 Rust，2K 图 ~10ms 后台执行

use crate::isp::{DenoiseAlgo, Frame, IspConfig, PixelData, PixelFormat, Stage, Tier};

/// 双边滤波降噪站
pub struct Bilateral;

impl Stage for Bilateral {
    fn name(&self) -> &'static str {
        "yuv444::denoise[bilateral]"
    }
    fn input(&self) -> PixelFormat {
        PixelFormat::Yuv444
    }
    fn output(&self) -> PixelFormat {
        PixelFormat::Yuv444
    }
    fn bypass(&self, cfg: &IspConfig, _tier: Tier) -> bool {
        !cfg.denoise.enable || cfg.denoise.algo() != DenoiseAlgo::Bilateral
    }
    fn run(&self, frame: &mut Frame, cfg: &IspConfig) -> Result<(), String> {
        let t = std::time::Instant::now();
        let mut yuv = match frame.take_px() {
            PixelData::Yuv444(y) => y,
            other => return Err(format!("denoise[bilateral] 站输入须 Yuv444，实得 {:?}", other.format())),
        };
        let (w, h) = (yuv.w as usize, yuv.h as usize);
        let luma = yuv.luma8();
        let out = bilateral_3x3(&luma, w, h, cfg.denoise.bilateral_strength.clamp(0.1, 100.0));
        yuv.set_luma8(&out);
        frame.px = PixelData::Yuv444(yuv);
        tracing::debug!("降噪[双边]耗时: {}ms", t.elapsed().as_millis());
        Ok(())
    }
}

/// 双边滤波核心（纯函数：Y 8bit 平面 → 平滑后 Y 8bit 平面）
pub fn bilateral_3x3(src: &[u8], w: usize, h: usize, sigma_c: f32) -> Vec<u8> {
    // 3×3 高斯 σs=1.0：exp(-0.5/2σs²)=0.6065（正交）、exp(-1/2σs²)=0.3679（对角）
    const SW: [f32; 9] = [
        0.3679, 0.6065, 0.3679, 0.6065, 1.0, 0.6065, 0.3679, 0.6065, 0.3679,
    ];
    let (w, h) = (w as i64, h as i64);
    let mut out = Vec::with_capacity(src.len());
    for y in 0..h {
        for x in 0..w {
            let idx = (y * w + x) as usize;
            let lc = f32::from(src[idx]);
            let (mut acc, mut wsum) = (0f32, 0f32);
            let mut k = 0;
            for dy in -1i64..=1 {
                for dx in -1i64..=1 {
                    // 边界钳位到图内（边缘邻点重复采样，简单且够用）
                    let (ny, nx) = ((y + dy).clamp(0, h - 1), (x + dx).clamp(0, w - 1));
                    let j = (ny * w + nx) as usize;
                    let d = f32::from(src[j]) - lc;
                    let wgt = SW[k] * (-(d * d) / (2.0 * sigma_c * sigma_c)).exp();
                    acc += wgt * f32::from(src[j]);
                    wsum += wgt;
                    k += 1;
                }
            }
            out.push((acc / wsum).clamp(0.0, 255.0) as u8);
        }
    }
    out
}
