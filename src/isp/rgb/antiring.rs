//! anti-ringing 防振铃站（Rgb8 → Rgb8，**边缘定向**，放大后处理）。
//!
//! Lanczos3 负瓣在强边两侧产生越出源邻域值域的过冲/欠冲（Gibbs 振铃，
//! ×4.5 放大后白线/暗线，与 unsharp 白边同向叠加——shoot 治的是放大前、
//! 这个治放大时）。原理：放大锐度 = 源边缘过渡等比保持，是**域内**属性；
//! 振铃 = 负瓣加权和越过源邻域值域的过冲/欠冲，是**域外**属性——越界值在
//! 源图中不存在，必为插值伪像。把输出像素 clamp 回源对应 cell 的逐通道
//! min/max：对域内像素恒等映射，只剪伪像，锐度无损（mpv zscale antiring
//! 同思路）。
//!
//! 实现：sharpen 站产出的 shoot_v 掩码（[`Frame::shoot_mask`]）标出强边
//! 源像素，±1 膨胀为标记 cell 集——源侧只对标记 cell 统计 3×3 逐通道
//! min/max，输出侧无标记行整行跳过。O(边缘区) 而非 O(全图)。
//!
//! bypass（build 期）：antiring 关 / sharpen 不跑 / 曲线关闭（无掩码可依）/
//! 非 full 档；skip（run 期）：前级掩码缺失或 resize 未产放大前源

use crate::isp::{Frame, IspConfig, PixelData, PixelFormat, Stage, Tier};
use serde::{Deserialize, Serialize};

/// 防振铃站 config（`[isp.antiring]`）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AntiringConfig {
    /// 站 bypass（true = 不登记进 pipe，直通）。依赖锐化链产出的 shoot 掩码
    /// 做定向——锐化 bypass 或曲线关闭时本站随之强制 bypass（build 期依赖
    /// 编码）。强边显"肉"或怀疑压细节时可 bypass 掉对比
    pub bypass: bool,
}

impl Default for AntiringConfig {
    fn default() -> Self {
        Self { bypass: false }
    }
}

/// 强边阈值：shoot_v ≥ 此值的源像素（±1 邻域 cell）才参与防振铃——振铃
/// 幅度 ∝ 边缘对比度，弱边振铃本就 ≤2 级无需处理；强边像素占比通常 ~5-15%
const SHOOT_RING_THRESHOLD: u8 = 32;

/// 防振铃站
pub struct Antiring;

impl Stage for Antiring {
    fn name(&self) -> &'static str {
        "rgb::antiring"
    }
    fn input(&self) -> PixelFormat {
        PixelFormat::Rgb8
    }
    fn output(&self) -> PixelFormat {
        PixelFormat::Rgb8
    }
    fn bypass(&self, cfg: &IspConfig, tier: Tier) -> bool {
        // 仅 full 档（基础档 ×ppp 振铃不可感知，省 O(边缘区) 扫描）；
        // 显式 bypass 或依赖缺失（锐化 bypass / 白边曲线关）均不登记
        tier != Tier::Full
            || cfg.antiring.bypass
            || cfg.sharpen.bypass
            || cfg.sharpen.white_edge_lut().is_none()
    }
    fn skip(&self, frame: &Frame) -> bool {
        frame.shoot_mask.is_none() || frame.pre_resize.is_none()
    }
    fn run(&self, frame: &mut Frame, _cfg: &IspConfig) -> Result<(), String> {
        let mask = frame
            .shoot_mask
            .take()
            .ok_or("antiring 站缺 shoot_mask（skip 判定与 run 不一致）")?;
        let src = frame
            .pre_resize
            .take()
            .ok_or("antiring 站缺 pre_resize（skip 判定与 run 不一致）")?;
        let mut out = match frame.take_px() {
            PixelData::Rgb8(p) => p,
            other => return Err(format!("antiring 站输入须 Rgb8，实得 {:?}", other.format())),
        };
        let t = std::time::Instant::now();
        antiring(
            &src.data,
            src.w as usize,
            src.h as usize,
            &mut out.data,
            out.w as usize,
            out.h as usize,
            &mask.data,
        );
        tracing::info!("防振铃耗时: {:.0}ms", t.elapsed().as_secs_f64() * 1000.0);
        frame.px = PixelData::Rgb8(out);
        Ok(())
    }
}

/// 防振铃核心（纯函数，原地 clamp out）：src = 放大前 Rgb8 像素、out = 放大后
/// 像素缓冲、shoot_mask = 源尺寸的 shoot_v 图
pub fn antiring(
    src: &[u8],
    sw: usize,
    sh: usize,
    out: &mut [u8],
    ow: usize,
    oh: usize,
    shoot_mask: &[u8],
) {
    if sw == 0 || sh == 0 || ow == 0 || oh == 0 {
        return;
    }
    // 标记 cell 表（shoot_v≥阈值 的 ±1 膨胀）+ 每源行标记数（行级 O(1) 快速跳过）
    let mut marked = vec![0u8; sw * sh];
    let mut rowsum = vec![0u32; sh];
    for sy in 0..sh {
        for sx in 0..sw {
            if shoot_mask[sy * sw + sx] >= SHOOT_RING_THRESHOLD {
                for dy in sy.saturating_sub(1)..=(sy + 1).min(sh - 1) {
                    for dx in sx.saturating_sub(1)..=(sx + 1).min(sw - 1) {
                        let i = dy * sw + dx;
                        if marked[i] == 0 {
                            marked[i] = 1;
                            rowsum[dy] += 1;
                        }
                    }
                }
            }
        }
    }
    // 源侧标记 cell 的 3×3 逐通道 min/max（图界 clamp；仅标记 cell 被填写）
    let mut cmin = vec![255u8; sw * sh * 3];
    let mut cmax = vec![0u8; sw * sh * 3];
    for sy in 0..sh {
        if rowsum[sy] == 0 {
            continue;
        }
        let y0 = sy.saturating_sub(1);
        let y1 = (sy + 1).min(sh - 1);
        for sx in 0..sw {
            if marked[sy * sw + sx] == 0 {
                continue;
            }
            let x0 = sx.saturating_sub(1);
            let x1 = (sx + 1).min(sw - 1);
            let mut mn = [255u8; 3];
            let mut mx = [0u8; 3];
            for ny in y0..=y1 {
                for nx in x0..=x1 {
                    let p = (ny * sw + nx) * 3;
                    for c in 0..3 {
                        mn[c] = mn[c].min(src[p + c]);
                        mx[c] = mx[c].max(src[p + c]);
                    }
                }
            }
            let base = (sy * sw + sx) * 3;
            cmin[base..base + 3].copy_from_slice(&mn);
            cmax[base..base + 3].copy_from_slice(&mx);
        }
    }
    let inv_x = sw as f64 / ow as f64;
    let inv_y = sh as f64 / oh as f64;
    // 列映射预计算（ow 项，全部输出行共享）
    let sx_map: Vec<usize> = (0..ow)
        .map(|ox| (((ox as f64 + 0.5) * inv_x) as usize).min(sw - 1))
        .collect();
    for oy in 0..oh {
        let syrow = (((oy as f64 + 0.5) * inv_y) as usize).min(sh - 1);
        if rowsum[syrow] == 0 {
            continue; // 本输出行对应的源行无任何标记 cell，整行免扫
        }
        let sy = syrow * sw * 3;
        let row = &mut out[oy * ow * 3..(oy + 1) * ow * 3];
        // 行内按 cell 分组：min/max 每 cell 只 load 一次，其输出列区间连续直跑
        let mut ox = 0;
        while ox < ow {
            let sx = sx_map[ox];
            let end = ox + sx_map[ox..].iter().take_while(|&&s| s == sx).count();
            if marked[syrow * sw + sx] == 0 {
                ox = end;
                continue; // 未标记 cell 不碰（平坦/纹理区，无振铃）
            }
            let ci = sy + sx * 3;
            let (mn0, mn1, mn2) = (cmin[ci], cmin[ci + 1], cmin[ci + 2]);
            let (mx0, mx1, mx2) = (cmax[ci], cmax[ci + 1], cmax[ci + 2]);
            for q in row[ox * 3..end * 3].chunks_exact_mut(3) {
                let (r, g, b) = (q[0], q[1], q[2]);
                if r < mn0 || r > mx0 || g < mn1 || g > mx1 || b < mn2 || b > mx2 {
                    q[0] = r.clamp(mn0, mx0);
                    q[1] = g.clamp(mn1, mx1);
                    q[2] = b.clamp(mn2, mx2);
                }
            }
            ox = end;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isp::plane::Rgb8;
    use crate::isp::yuv444::sharpen::{build_white_edge_lut, shoot_ratios, DEFAULT_WHITE_EDGE_CURVE};

    fn luma_of(rgb: &[u8]) -> Vec<u8> {
        rgb.chunks_exact(3)
            .map(|c| ((u32::from(c[0]) * 299 + u32::from(c[1]) * 587 + u32::from(c[2]) * 114 + 500) / 1000) as u8)
            .collect()
    }

    /// 灰底 128 + 白块 255：Lanczos ×4 后强边旁有越界振铃（欠冲 <128），
    /// antiring 后全部钳回源全局值域 [128,255]
    #[test]
    fn antiring_振铃钳回源值域() {
        let (w, h) = (16usize, 16usize);
        let mut src = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                let v = if (4..12).contains(&x) && (4..12).contains(&y) { 255 } else { 128 };
                for c in 0..3 {
                    src[(y * w + x) * 3 + c] = v;
                }
            }
        }
        let src_img = Rgb8::new(16, 16, src);
        let out = crate::isp::rgb::resize::resize_rgb8(&src_img, 4.0, 8192, 100_000_000);
        let mut fixed = out.data.clone();
        let lut = build_white_edge_lut(&DEFAULT_WHITE_EDGE_CURVE);
        let (_, mask) = shoot_ratios(&luma_of(&src_img.data), w, h, &lut, 1.0, 1, true);
        let mask = mask.expect("棋盘强边应产出掩码");
        antiring(&src_img.data, w, h, &mut fixed, 64, 64, &mask);
        assert_ne!(out.data, fixed, "强边振铃应被 clamp 修正");
        assert!(
            fixed.chunks_exact(3).all(|p| p[0] >= 128 && p[1] >= 128 && p[2] >= 128),
            "欠冲振铃应钳回源值域下界 128"
        );
        // 线性渐变：clamp 量仅限 fir 实现误差级别（≤2 级）
        let mut ramp = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                let v = (x * 16) as u8;
                for c in 0..3 {
                    ramp[(y * w + x) * 3 + c] = v;
                }
            }
        }
        let ramp_img = Rgb8::new(16, 16, ramp);
        let r_out = crate::isp::rgb::resize::resize_rgb8(&ramp_img, 4.0, 8192, 100_000_000);
        let mut r_fixed = r_out.data.clone();
        let (_, r_mask) = shoot_ratios(&luma_of(&ramp_img.data), w, h, &lut, 1.0, 1, true);
        antiring(&ramp_img.data, w, h, &mut r_fixed, 64, 64, &r_mask.unwrap());
        let maxdiff = r_out
            .data
            .chunks_exact(3)
            .zip(r_fixed.chunks_exact(3))
            .map(|(a, b)| (0..3).map(|c| (a[c] as i32 - b[c] as i32).abs()).max().unwrap())
            .max()
            .unwrap();
        assert!(maxdiff <= 2, "渐变 clamp 幅度应仅限 fir 实现误差级别: {maxdiff}");
    }

    #[test]
    fn antiring_空掩码恒等() {
        let src = vec![128u8; 4 * 4 * 3];
        let out = vec![100u8; 8 * 8 * 3];
        let mut fixed = out.clone();
        antiring(&src, 4, 4, &mut fixed, 8, 8, &[0u8; 16]);
        assert_eq!(fixed, out, "无标记 cell 时完全恒等");
    }
}
