//! 黑电平站 BLC（Bayer16 → Bayer16）：传感器暗电流底噪扣减，在位深归一
//! **之前**作用于存储原值（扣在位深归一前的原值单位）。不去黑电平的后果：
//! 暗部发灰发绿（G 通道底噪通常最高）、对比度被压缩。
//!
//! **用户决议（2026-12-02）：BLC 是传感器标定量，只信手动配置**。
//! - `[isp.blc] black_level = 0`（默认）：**不扣**，像素直通；每帧 INFO 报
//!   全帧 CFA 四相位 **1% 分位**估计值作推荐（`Pipe::run` 拼进站行：
//!   "BLC 未配置…推荐填入"），用户看到后按需填进 config；
//! - `black_level > 0`：全帧统一减去该值（saturating，钳 0），估计值仍
//!   打印供对照（实际 OB 若与估计差一个量级，说明标定值可疑）。
//! - `[isp.blc] auto_blc = true`（2026-12-02 追加）：**用逐帧估计覆盖用户
//!   配置**——忽略 `black_level`，按 CFA 四相位各扣各自的 1% 分位估计
//!   （per-CFA，非统一值）。平坦场（灰卡/纯色背景）上估计 = 全帧亮度，
//!   会把整幅图扣黑——仅适合有真实暗部的自然图像，且是"自动接管型"
//!   模块，默认关。
//!
//! 估计取 1% 分位而非全局 min：min 受单像素坏点支配（一个 0 就把估计拉到
//! 底）；5% 又会把真实暗部细节算进底噪。直方图桶数 = 1 << min(bits, 14)，
//! O(n) 一趟计数 + 一趟累计，无浮点无排序。
//!
//! build 期 bypass（`[isp.blc] bypass = true`，决议 #28 同款）：站不登记，
//! 估计也不算；非 bypass 时 `black_level = 0` 仍登记（要打推荐日志）。

use crate::isp::{Frame, IspConfig, PixelData, PixelFormat, Stage, Tier};
use serde::{Deserialize, Serialize};

/// 黑电平站 config（`[isp.blc]`）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BlackLevelConfig {
    /// 站 bypass（true = 不登记进 pipe，不算估计不扣）
    #[serde(deserialize_with = "crate::config::de_bool")]
    pub bypass: bool,
    /// 黑电平（存储原值单位）：0 = 不扣（默认，INFO 报估计推荐）；>0 = 全帧统一减。
    /// `auto_blc = true` 时本键被忽略
    pub black_level: u32,
    /// 自动黑电平（true = 用逐帧 1% 分位估计覆盖 `black_level`，per-CFA 各扣
    /// 各自估计；默认 false）。平坦场会扣黑整幅图，显式 opt-in
    #[serde(deserialize_with = "crate::config::de_bool")]
    pub auto_blc: bool,
}

impl Default for BlackLevelConfig {
    fn default() -> Self {
        Self { bypass: false, black_level: 0, auto_blc: false }
    }
}

impl BlackLevelConfig {
    /// 影响像素的字段哈希
    pub fn hash_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.bypass.hash(&mut h);
        self.black_level.hash(&mut h);
        self.auto_blc.hash(&mut h);
        h.finish()
    }
}

/// 黑电平站
pub struct BlackLevel;

impl Stage for BlackLevel {
    fn name(&self) -> &'static str {
        "bayer::black_level"
    }
    fn input(&self) -> PixelFormat {
        PixelFormat::Bayer16
    }
    fn output(&self) -> PixelFormat {
        PixelFormat::Bayer16
    }
    fn bypass(&self, cfg: &IspConfig, _tier: Tier) -> bool {
        cfg.blc.bypass
    }
    fn run(&self, frame: &mut Frame, cfg: &IspConfig) -> Result<(), String> {
        let p = match &mut frame.px {
            PixelData::Bayer16(p) => p,
            other => return Err(format!("black_level 站输入须 Bayer16，实得 {:?}", other.format())),
        };
        let est = estimate_ob(p);
        let ob = if cfg.blc.auto_blc {
            // 自动：逐帧估计覆盖用户配置，per-CFA 各扣各的估计
            est
        } else if cfg.blc.black_level > 0 {
            [cfg.blc.black_level; 4]
        } else {
            // 不扣：估计值进 Frame 边车（Pipe::run 拼进 INFO 行推荐给用户）
            frame.black_level = None;
            frame.blc_estimate = Some(est);
            return Ok(());
        };
        apply_ob(p, &ob);
        frame.black_level = Some(ob);
        frame.blc_estimate = Some(est);
        Ok(())
    }
}

/// 按 CFA 四相位（PxType 0..4 = Gr/R/B/Gb）分别取 1% 分位数（桶下界，存储
/// 原值单位）作为黑电平估计。O(n) 两趟无浮点
pub(crate) fn estimate_ob(p: &crate::isp::plane::Bayer16) -> [u32; 4] {
    let bits = p.bits.clamp(1, 14);
    let shift = 16 - bits;
    let buckets = 1usize << bits;
    let mut hist = vec![[0u32; 4]; buckets]; // [bucket][PxType]
    let stride = p.data.stride as usize;
    for y in 0..p.h as usize {
        for x in 0..p.w as usize {
            let v = p.data.data[y * stride + x];
            let pt = p.layout.px_type(x, y) as usize;
            hist[(v >> shift) as usize][pt] += 1;
        }
    }
    let mut total = [0u64; 4];
    for h in &hist {
        for pt in 0..4 {
            total[pt] += h[pt] as u64;
        }
    }
    let mut out = [0u32; 4];
    for pt in 0..4 {
        let target = total[pt] / 100;
        let mut acc = 0u64;
        'outer: for (b, h) in hist.iter().enumerate() {
            acc += h[pt] as u64;
            if acc > target {
                out[pt] = (b as u32) << shift;
                break 'outer;
            }
        }
    }
    out
}

/// 原地扣减（saturating）
fn apply_ob(p: &mut crate::isp::plane::Bayer16, ob: &[u32; 4]) {
    let stride = p.data.stride as usize;
    for y in 0..p.h as usize {
        for x in 0..p.w as usize {
            let i = y * stride + x;
            let pt = p.layout.px_type(x, y) as usize;
            let v = p.data.data[i] as u32;
            p.data.data[i] = v.saturating_sub(ob[pt]) as u16;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isp::plane::{Bayer16, Cfa, Plane};

    fn bayer(layout: Cfa, bits: u32, w: u32, h: u32, f: impl Fn(usize, usize) -> u16) -> Bayer16 {
        let mut data = Vec::with_capacity((w * h) as usize);
        for y in 0..h {
            for x in 0..w {
                data.push(f(x as usize, y as usize));
            }
        }
        Bayer16 { w, h, layout, bits, data: Plane::new(w, h, data) }
    }

    fn cfg(black_level: u32) -> IspConfig {
        let mut c = IspConfig::OFF;
        c.blc = BlackLevelConfig { bypass: false, black_level, auto_blc: false };
        c
    }

    /// auto_blc：忽略用户配置的 black_level，按四相位 1% 分位估计 per-CFA
    /// 各扣各的；边车回传实际施加的 per-CFA 值（≠ 统一值）
    #[test]
    fn black_level_auto覆盖手动() {
        let base = [64u32, 60, 62, 64]; // Gr R B Gb
        let mk = || {
            bayer(Cfa::Rggb, 12, 64, 64, |x, y| {
                let pt = Cfa::Rggb.px_type(x, y) as usize;
                let n = ((x * 7 + y * 13) % 23) as u32;
                let s = ((x * 15 + y * 3) % 1000) as u32;
                (base[pt] + n + s) as u16
            })
        };
        let mut c = cfg(999);
        c.blc.auto_blc = true;
        let mut f = Frame::new(PixelData::Bayer16(mk()));
        BlackLevel.run(&mut f, &c).unwrap();
        let ob = f.black_level.expect("auto_blc 应施加");
        let est = f.blc_estimate.unwrap();
        assert_eq!(ob, est, "auto_blc 施加值 = 估计值");
        assert!(ob.iter().all(|&v| v < 999), "不应使用手动 999: {ob:?}");
        // 施加后再估一次（扣除后底噪落在 0 桶附近）：四相位 1% 分位归 0
        match &f.px {
            PixelData::Bayer16(p) => {
                let after = estimate_ob(p);
                assert_eq!(after, [0; 4], "扣完估计值后底噪应在 0 桶: {after:?}");
            }
            _ => panic!(),
        }
        // 哈希敏感：auto_blc 影响像素
        let a = BlackLevelConfig::default();
        let mut b = a;
        b.auto_blc = true;
        assert_ne!(a.hash_key(), b.hash_key());
    }

    /// 估计（真实场景：底噪 + 信号）：四相位底噪各不同（R=60 G=64 B=62，
    /// 叠 0..22 噪声）+ 大幅信号（0..1000 渐变），1% 分位落在底噪桶下界
    /// 附近，per-CFA 分别命中
    #[test]
    fn estimate_ob_四相位分位数() {
        let base = [64u32, 60, 62, 64]; // Gr R B Gb
        let p = bayer(Cfa::Rggb, 12, 64, 64, |x, y| {
            let pt = Cfa::Rggb.px_type(x, y) as usize;
            let n = ((x * 7 + y * 13) % 23) as u32;
            let s = ((x * 15 + y * 3) % 1000) as u32;
            (base[pt] + n + s) as u16
        });
        let ob = estimate_ob(&p);
        for pt in 0..4 {
            let lo = base[pt];
            assert!(ob[pt] <= lo + 22 && ob[pt] + 16 > lo, "pt{pt}: ob={ob:?} base={base:?}");
        }
        assert!(ob[1] <= ob[0] && ob[1] <= ob[3], "R 位黑电平应 ≤ G 位: {ob:?}");
    }

    /// 默认不扣：像素原样、black_level 边车 None、估计进 blc_estimate
    #[test]
    fn black_level_默认不扣() {
        let mut f = Frame::new(PixelData::Bayer16(bayer(Cfa::Rggb, 12, 16, 16, |_, _| 1000)));
        BlackLevel.run(&mut f, &cfg(0)).unwrap();
        assert!(f.black_level.is_none());
        assert_eq!(f.blc_estimate, Some([992; 4]), "常量场 1% 分位 = 992（桶下界）");
        match &f.px {
            PixelData::Bayer16(p) => assert!(p.data.data.iter().all(|&v| v == 1000), "默认不扣像素"),
            _ => panic!(),
        }
    }

    /// 手动黑电平：统一减去、saturating 钳 0；边车回传配置值 + 估计
    #[test]
    fn black_level_手动扣减() {
        let mut f = Frame::new(PixelData::Bayer16(bayer(Cfa::Bggr, 12, 4, 4, |_, _| 100)));
        BlackLevel.run(&mut f, &cfg(60)).unwrap();
        assert_eq!(f.black_level, Some([60; 4]));
        assert!(f.blc_estimate.is_some());
        match &f.px {
            PixelData::Bayer16(p) => assert!(p.data.data.iter().all(|&v| v == 40)),
            _ => panic!(),
        }
        // 低于黑电平的像素钳 0 不回绕
        let mut f2 = Frame::new(PixelData::Bayer16(bayer(Cfa::Bggr, 12, 4, 4, |_, _| 50)));
        BlackLevel.run(&mut f2, &cfg(60)).unwrap();
        match &f2.px {
            PixelData::Bayer16(p) => assert!(p.data.data.iter().all(|&v| v == 0)),
            _ => panic!(),
        }
    }

    /// build 期 bypass：`[isp.blc] bypass = true` 时 Bayer 入口 pipe 不含本站
    #[test]
    fn black_level_bypass不登记() {
        let mut c = IspConfig::default();
        c.blc.bypass = true;
        let p = crate::isp::build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &c, Tier::Raw).unwrap();
        assert!(!p.names().contains(&"bayer::black_level"));
        assert!(p.bypassed().contains(&"bayer::black_level"));
    }
}
