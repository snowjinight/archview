//! 导向滤波降噪站（Yuv444 输入、只改 Y、输出 Yuv444）。config 见
//! [`crate::isp::DenoiseConfig`]（`[isp.denoise]`，与双边共用——按 algo 二选一）。
//!
//! self-guided 灰度版（He et al. 2010，I=P）：引导图 = 自身亮度 I。
//! O(1)/像素——窗口半径无关的滑动 box 均值 ×4 遍 + 线性算术，全程无 exp
//! （双边 3×3 每像素 9 次 exp 是其性能大头），2K 图 r=2 约 40ms 后台执行。
//! 峰值临时内存 ~4 个 f32 亮度缓冲。
//!
//! 算法：
//!   mean_I = box(I)；corr = box(I·I)；cov = corr − mean_I²
//!   a = cov/(cov+ε)；b = (1−a)·mean_I；q = box(a)·I + box(b)
//! ε 是"结构方差容忍度"：局部方差 ≪ ε 的区域（平坦/弱纹理）q→局部均值
//! （噪点被平均）；方差 ≫ ε 的区域（强边缘/渐变）a→0、b→I、q→I 原值保留。
//! 与双边 σc 的换算：亮度差容忍 D 级 ↔ 方差容忍 D²，故 ε = strength²。
//! 渐进渐变（皮肤、头发过渡带）局部方差远小于强边缘 → 不被吸干，这是相对
//! 双边的核心增益；孤立强噪点抑制弱于双边（噪点抬高了局部方差，a 不趋零）
//! ——噪点类型按图源 A/B 选择。

use crate::isp::{DenoiseAlgo, Frame, IspConfig, PixelData, PixelFormat, Stage, Tier};

/// 导向滤波降噪站
pub struct Guided;

impl Stage for Guided {
    fn name(&self) -> &'static str {
        "yuv444::denoise[guided]"
    }
    fn input(&self) -> PixelFormat {
        PixelFormat::Yuv444
    }
    fn output(&self) -> PixelFormat {
        PixelFormat::Yuv444
    }
    fn bypass(&self, cfg: &IspConfig, _tier: Tier) -> bool {
        !cfg.denoise.enable || cfg.denoise.algo() != DenoiseAlgo::Guided
    }
    fn run(&self, frame: &mut Frame, cfg: &IspConfig) -> Result<(), String> {
        let t = std::time::Instant::now();
        let mut yuv = match frame.take_px() {
            PixelData::Yuv444(y) => y,
            other => return Err(format!("denoise[guided] 站输入须 Yuv444，实得 {:?}", other.format())),
        };
        let (w, h) = (yuv.w as usize, yuv.h as usize);
        let luma = yuv.luma8();
        let out = guided_denoise(&luma, w, h, cfg.denoise.guided_strength, cfg.denoise.guided_radius);
        yuv.set_luma8(&out);
        frame.px = PixelData::Yuv444(yuv);
        tracing::debug!("降噪[导向]耗时: {}ms", t.elapsed().as_millis());
        Ok(())
    }
}

/// 导向滤波核心（纯函数：Y 8bit 平面 → 平滑后 Y 8bit 平面）
pub fn guided_denoise(src: &[u8], w: usize, h: usize, strength: f32, radius: u32) -> Vec<u8> {
    let r = radius.clamp(1, 8) as usize;
    let s = strength.clamp(0.1, 100.0);
    let eps = s * s;
    let lum: Vec<f32> = src.iter().map(|v| f32::from(*v)).collect();
    let mut mean_i = box_filter(&lum, w, h, r);
    // corr = box(I·I) − mean_I² → 原地换算成 a = cov/(cov+ε)
    let sq: Vec<f32> = lum.iter().map(|v| v * v).collect();
    let mut a = box_filter(&sq, w, h, r);
    drop(sq);
    for i in 0..a.len() {
        let cov = a[i] - mean_i[i] * mean_i[i];
        a[i] = cov / (cov + eps);
    }
    // b = (1−a)·mean_I 原地写进 mean_i（mean_I 已消费完）
    for i in 0..mean_i.len() {
        mean_i[i] = (1.0 - a[i]) * mean_i[i];
    }
    let mean_a = box_filter(&a, w, h, r);
    drop(a);
    let mean_b = box_filter(&mean_i, w, h, r);
    // q = mean_a·I + mean_b → 逐像素回写 Y（无需 q 缓冲）
    src.iter()
        .enumerate()
        .map(|(i, v)| {
            let delta = mean_a[i] * lum[i] + mean_b[i] - lum[i];
            (f32::from(*v) + delta).clamp(0.0, 255.0) as u8
        })
        .collect()
}

/// 一维滑动 box 均值两段式（水平→垂直），边缘 clamp 重复采样。每像素 O(1)
/// （加新列减旧列）与半径无关；两段式共分配 2 个 (w×h) 缓冲
pub fn box_filter(src: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let win = (2 * r + 1) as f32;
    let mut tmp = vec![0f32; w * h];
    for y in 0..h {
        let row = &src[y * w..(y + 1) * w];
        let out = &mut tmp[y * w..(y + 1) * w];
        let mut sum = 0f32;
        for j in 0..(2 * r + 1) {
            let x = (j as isize - r as isize).clamp(0, w as isize - 1) as usize;
            sum += row[x];
        }
        for x in 0..w {
            out[x] = sum / win;
            let add = (x + r + 1).min(w - 1);
            let sub = (x as isize - r as isize).clamp(0, w as isize - 1) as usize;
            sum += row[add] - row[sub];
        }
    }
    let mut dst = vec![0f32; w * h];
    let mut colsum = vec![0f32; w];
    for j in 0..(2 * r + 1) {
        let y = (j as isize - r as isize).clamp(0, h as isize - 1) as usize;
        for (x, cs) in colsum.iter_mut().enumerate() {
            *cs += tmp[y * w + x];
        }
    }
    for y in 0..h {
        let out = &mut dst[y * w..(y + 1) * w];
        out.copy_from_slice(&colsum);
        for v in out.iter_mut() {
            *v /= win;
        }
        let add = (y + r + 1).min(h - 1);
        let sub = (y as isize - r as isize).clamp(0, h as isize - 1) as usize;
        for (x, cs) in colsum.iter_mut().enumerate() {
            *cs += tmp[add * w + x] - tmp[sub * w + x];
        }
    }
    dst
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_filter_滑动均值与朴素参考一致() {
        let (w, h, r) = (17, 13, 2);
        let src: Vec<f32> = (0..w * h).map(|i| (i * 37 % 91) as f32 - 45.0).collect();
        let got = box_filter(&src, w, h, r);
        for y in 0..h {
            for x in 0..w {
                let mut s = 0f32;
                for dy in -(r as isize)..=(r as isize) {
                    for dx in -(r as isize)..=(r as isize) {
                        let ny = (y as isize + dy).clamp(0, h as isize - 1) as usize;
                        let nx = (x as isize + dx).clamp(0, w as isize - 1) as usize;
                        s += src[ny * w + nx];
                    }
                }
                let want = s / ((2 * r + 1) * (2 * r + 1)) as f32;
                assert!((got[y * w + x] - want).abs() < 1e-3, "({x},{y})");
            }
        }
    }

    /// 压噪与保边：平坦区噪点能量下降 >60%，强边竖带不被吸干
    #[test]
    fn guided_denoise_压噪与保边() {
        let (w, h) = (48usize, 16usize);
        let mut img = vec![0u8; w * h];
        for y in 0..h {
            for x in 0..w {
                let base: i16 = if (20..28).contains(&x) { 200 } else { 80 };
                let noise: i16 = if (20..28).contains(&x) {
                    0
                } else {
                    ((x * 7 + y * 13) % 23) as i16 - 11
                };
                img[y * w + x] = (base + noise).clamp(0, 255) as u8;
            }
        }
        let out = guided_denoise(&img, w, h, 15.0, 2);
        for y in 0..h {
            for x in 20..28 {
                let d = i32::from(out[y * w + x]) - i32::from(img[y * w + x]);
                assert!((-8..=2).contains(&d), "强边被改 ({x},{y}) Δ={d}");
            }
        }
        let noise_energy = |im: &[u8]| {
            let mut sum = 0f64;
            let mut sum2 = 0f64;
            let mut n = 0u64;
            for y in 0..h {
                for x in 0..w {
                    if (20..28).contains(&x) {
                        continue;
                    }
                    let l = f64::from(im[y * w + x]);
                    sum += l;
                    sum2 += l * l;
                    n += 1;
                }
            }
            (sum2 / n as f64 - (sum / n as f64).powi(2)).sqrt()
        };
        assert!(
            noise_energy(&out) < noise_energy(&img) * 0.4,
            "噪点未被压住: {} → {}",
            noise_energy(&img),
            noise_energy(&out)
        );
    }
}
