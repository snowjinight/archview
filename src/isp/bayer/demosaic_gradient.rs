//! 梯度导向去马赛克内核（Pekkuckesen & Altunbasak, "Gradient Based Threshold
//! Free CFA Interpolation", ICIP 2010）——用户复刻的 C 实现（demosaic.c）
//! 的 Rust 定点移植。
//!
//! # 算法（论文编号）
//!
//! **G 通道（式 1–8）**，对每个 R/B 位，以其为中心 ±10 的块为窗口：
//! 1. 块内 [−8..8]² 区域按 Hamilton–Adams 公式算 G 的水平/垂直估计
//!    G̃h / G̃v，形成两张色差图 Dh / Dv（式 4：R/B 位存 G̃ − 原值，
//!    G 位存 原值 − R̃，R̃ 由同向邻位原值 + HA 修正得到——色差混合
//!    近似 (G−R) ≈ (G−B)，灰区精确、彩区有偏）；
//! 2. 中心点色差 Δ = 四方向加权平均（式 5–7）：N/S 看纵向色差图 Dv 在
//!    5×5 窗内的纵向 Laplacian 之和，W/E 看横向色差图 Dh 的横向 Laplacian
//!    之和；权重 w = 1/(Σ|∇D|)²；各方向取沿该方向 5 点色差均值；
//! 3. Ĝ = 原值 + Δ（式 8）。
//!
//! **R/B 通道**：
//! - R@B / B@R：对角色差双线性——R̃@B = Ĝ_B − mean_{对角 R 位}(Ĝ − R)。
//!   论文式 (9) 的 7×7 prb 滤波器**未实现**（论文矩阵提取不确定、用户 C
//!   复刻的 13 点系数经推导在平坦区不满足色差恒定），用经典对角双线性
//!   替代；后续可按需加回 prb；
//! - R@G / B@G：论文式 (10) 四邻色差平均——四邻中同通道位取原值、
//!   异通道位取上述对偶估计。
//!
//! # 定点化
//!
//! 全链路整数：权重 w = 2⁴⁸/sum²（Q48，sum ∈ {0,1} → 1.0；sum² ≤ 2³⁶，
//! 2⁴⁸/2³⁶ = 2¹² 最小权重，u64 内不下溢），加权平均 Δ = Σ(w·d)/Σw
//! （i64，四舍五入）。
//!
//! # 与 C 代码的差异
//!
//! - `sum_grad[0]`（N 方向）漏加、N/S 同累加到 `[1]` → 分开；
//! - `(int)(x + 0.5)` 负数向零取整 → 四舍五入除法；
//! - HA 公式首项 `block[i−1][j−1]`（对角）→ 按论文 `block[i][j−1]`；
//! - 中途 CLIP 到 12bit 硬编码 → 全程 i32 不裁，仅最终输出按 bits 归一；
//! - 单趟扫描 + linebuf 的状态机（右/下邻用上一行陈旧值）→ 两遍：先全图
//!   Ĝ，再全图对偶估计，最后输出。
//!
//! 三个平面（Ĝ / 对偶估计 / 输出）均按 **padding 后坐标**索引，边缘像素
//! 的对角/四邻落在镜像区内也有合法估计值。
//! 输入 [`Bayer16`] 保持存储原值，位深归一 `(v << (16−bits)) >> 8` 在
//! 输出时一次完成。

use super::demosaic::normalize8;
use crate::isp::plane::{Bayer16, Cfa, PxType, Rgb8};

/// 色差图半径（四方向窗口 ±4 + 梯度差分 ±1 = ±5；HA 取样 ±2 → 取样
/// 半径 ±5，padding 取 PR = DR + 2 留余量）
const DR: usize = 8;
/// padding 半径
const PR: usize = DR + 2;

/// 权重 Q48：`w = 2⁴⁸ / sum²`，sum ∈ {0,1} → 1.0（饱和）。参考实现
/// （除法版，**仅测试对照用**；生产路径走 [`weight_lut`]）
#[cfg(test)]
#[inline(always)]
fn weight_q48(sum: u32) -> u64 {
    match sum {
        0 | 1 => 1u64 << 48,
        _ => (1u64 << 48) / (u64::from(sum) * u64::from(sum)),
    }
}

/// 倒数平方查表：`RCP_SQ[i] = 2³² / (1 + i/4096)²`，i ∈ [0, 4096)。
/// 编译期生成，4096 × 4B = 16KB（L1 友好）
static RCP_SQ: [u32; 4096] = build_rcp_sq();

const fn build_rcp_sq() -> [u32; 4096] {
    let mut a = [0u32; 4096];
    let mut i = 0;
    while i < 4096 {
        let f = 1.0 + (i as f64) / 4096.0;
        a[i] = (4294967296.0 / (f * f)) as u32;
        i += 1;
    }
    a
}

/// 权重 Q48 的分段查表版（与 [`weight_q48`] 相对误差 ≤ 0.05%）：
/// `sum = 2^k · (1 + f)`，f ∈ [0,1) 量化 12 位 → `w = RCP_SQ[f12] << 16 >> 2k`。
/// sum ∈ {0,1} → 2⁴⁸（1.0 饱和）；sum 大时右移到 0 = 下溢可接受
#[inline(always)]
fn weight_lut(sum: u32) -> u64 {
    if sum <= 1 {
        return 1u64 << 48;
    }
    let lz = sum.leading_zeros();
    let k = 31 - lz; // sum ∈ [2^k, 2^(k+1))
    // f12 = (sum − 2^k) × 4096 / 2^k = ((sum << 12) − 2^(k+12)) >> k
    let f12 = ((u64::from(sum) << 12) - (1u64 << (k + 12))) >> k;
    let f12 = (f12 as usize).min(4095);
    (u64::from(RCP_SQ[f12]) << 16) >> (2 * k as u32)
}

/// Hamilton–Adams 估计（论文式 1）：`((l + r) >> 1) + ((2c − ll − rr) >> 2)`，
/// l/r = 相邻同色位、ll/rr = 隔位同色位、c = 中心。平坦场（全等 c）→
/// c + 0 = c 精确恒等。
///
/// 注：用户 C 代码写的是 `4c − ll − rr`，平坦场得 1.5c（不恒等），
/// 按论文改为 `2c`
#[inline(always)]
fn ha(c: i32, l: i32, r: i32, ll: i32, rr: i32) -> i32 {
    ((l + r) >> 1) + ((c << 1) - ll - rr >> 2)
}

/// 四舍五入除 4（对负数正确：floor((x+2)/4)，算术右移）
#[inline(always)]
fn div4_round(x: i32) -> i32 {
    (x + 2) >> 2
}

/// Pass 0：全图（padding 域）两张色差图 Δh / Δv（式 1–4，每像素一次 HA
/// 估计——相邻位的色差图窗口重叠 15/16，全图算一次远优于逐位重算）。
/// 返回 (dh, dv)，i32 pw×ph 平面，stride = pw
fn color_diff_maps(cfa: Cfa, p: &Pad) -> (Vec<i32>, Vec<i32>) {
    let (pw, ph) = (p.pw, p.ph);
    let mut dh = vec![0i32; pw * ph];
    let mut dv = vec![0i32; pw * ph];
    // HA 取样 ±2：需 px ∈ [2, pw−2)；外圈留 0（只有镜像区，原图距边界 PR）
    for py in 2..ph - 2 {
        for px in 2..pw - 2 {
            let c = p.get(px, py);
            let gh = ha(c, p.get(px - 1, py), p.get(px + 1, py), p.get(px - 2, py), p.get(px + 2, py));
            let gv = ha(c, p.get(px, py - 1), p.get(px, py + 1), p.get(px, py - 2), p.get(px, py + 2));
            // R/B 位：Δ = G̃ − 原值；G 位：Δ = 原值 − R̃（式 4）。
            // G 位的 R̃/B̃ 用同向邻位原值 + HA 修正（色差混合近似）
            if cfa.px_type(px, py).is_rb() {
                dh[py * pw + px] = gh - c;
                dv[py * pw + px] = gv - c;
            } else {
                dh[py * pw + px] = c - gh;
                dv[py * pw + px] = c - gv;
            }
        }
    }
    (dh, dv)
}

/// 四方向加权色差（式 5–7）的**参考实现**：直接在全图色差平面上取
/// 窗口逐点累加。仅测试对照用（生产路径走 [`DeltaSums`] 积分图版）。
/// 中心 `(cx, cy)`（padding 坐标），stride = pw
#[cfg(test)]
fn cal_delta_ref(dh: &[i32], dv: &[i32], pw: usize, cx: i32, cy: i32) -> i32 {
    #[inline(always)]
    fn at(m: &[i32], pw: usize, x: i32, y: i32) -> i32 {
        m[y as usize * pw + x as usize]
    }
    let mut sum_n = 0u32;
    let mut sum_s = 0u32;
    for j in cx - 2..=cx + 2 {
        for i in cy - 4..=cy {
            sum_n += at(dv, pw, j, i - 1).abs_diff(at(dv, pw, j, i + 1));
        }
        for i in cy..=cy + 4 {
            sum_s += at(dv, pw, j, i - 1).abs_diff(at(dv, pw, j, i + 1));
        }
    }
    let mut sum_w = 0u32;
    let mut sum_e = 0u32;
    for i in cy - 2..=cy + 2 {
        for j in cx - 4..=cx {
            sum_w += at(dh, pw, j - 1, i).abs_diff(at(dh, pw, j + 1, i));
        }
        for j in cx..=cx + 4 {
            sum_e += at(dh, pw, j - 1, i).abs_diff(at(dh, pw, j + 1, i));
        }
    }
    let dn = (0..5).map(|k| at(dv, pw, cx, cy - 4 + k)).sum::<i32>() / 5;
    let ds = (0..5).map(|k| at(dv, pw, cx, cy + k)).sum::<i32>() / 5;
    let dw = (0..5).map(|k| at(dh, pw, cx - 4 + k, cy)).sum::<i32>() / 5;
    let de = (0..5).map(|k| at(dh, pw, cx + k, cy)).sum::<i32>() / 5;
    combine(dn, ds, dw, de, sum_n, sum_s, sum_w, sum_e, weight_q48)
}

/// 四方向均值 + 权重 → Δ（式 5 的加权平均）。`wf` 为权重函数（生产 LUT /
/// 测试除法版）
#[inline(always)]
fn combine(dn: i32, ds: i32, dw: i32, de: i32, sum_n: u32, sum_s: u32, sum_w: u32, sum_e: u32, wf: fn(u32) -> u64) -> i32 {
    let (wn, ws, ww, we) = (wf(sum_n), wf(sum_s), wf(sum_w), wf(sum_e));
    let wsum = (wn + ws + ww + we) as i64;
    let acc = wn as i64 * i64::from(dn) + ws as i64 * i64::from(ds) + ww as i64 * i64::from(dw) + we as i64 * i64::from(de);
    ((acc + (wsum >> 1)) / wsum) as i32
}

/// 梯度图 + 行滚动二维前缀和（局部性优化，方案 A）：
///
/// 两张梯度图（式 7）
/// ```text
///   Gv(x,y) = |dv(x,y−1) − dv(x,y+1)|     （N/S 方向看纵向色差的纵向差分）
///   Gh(x,y) = |dh(x−1,y) − dh(x+1,y)|     （W/E 方向看横向色差的横向差分）
/// ```
/// 每行做水平前缀和 `Pv(y,x) = Σ_{x'≤x} Gv(x',y)`（u32：行内 ≤ pw·2¹⁴ < 2³²）。
///
/// 垂直方向维护三个**二维前缀和**累加器（长度 pw+1 的 u32 数组），每个
/// = 窗口内各行 Pv 的逐列累加：
/// ```text
///   CN[x] = Σ_{y'∈[cy−4, cy]} Pv(y', x)   → N 窗列区间 [a,b] 和 = CN[b] − CN[a−1]
///   CS[x] = Σ_{y'∈[cy, cy+4]} Pv(y', x)   → S 窗同上
///   CH[x] = Σ_{y'∈[cy−2, cy+2]} Ph(y', x) → W/E 窗列区间 [cx−4,cx] / [cx,cx+4]
/// ```
/// 行推进 O(pw)：各减离开行、加进入行。每像素四方向 sum 各 O(1)。
///
/// 行缓存取 11 行环形（CS 窗底 cy+4 的 Gv 需读到 cy+5 → Pv 填到 cy+5）。
/// 内存 ~11 × (pw+1) × 4B × 2 + 3 × (pw+1) × 4B ≈ 0.6MB（pw=6000），L2 友好。
struct DeltaSums {
    pw: usize,
    /// 水平前缀和行缓存（环形 11 行，下标 y mod 11），每行长度 pw+1
    pv_rows: Vec<Vec<u32>>,
    ph_rows: Vec<Vec<u32>>,
    /// 二维前缀和累加器（当前行 cy 的），长度 pw+1
    cn: Vec<u32>,
    cs: Vec<u32>,
    ch: Vec<u32>,
    /// Pv/Ph 已填充到的最高行（含）
    filled_to: i32,
    /// 累加器当前代表的行（cn 窗底 = cs 窗顶 = ch 窗中心）
    row: i32,
}

impl DeltaSums {
    fn new(pw: usize) -> Self {
        Self {
            pw,
            pv_rows: vec![vec![0u32; pw + 1]; 11],
            ph_rows: vec![vec![0u32; pw + 1]; 11],
            cn: vec![0u32; pw + 1],
            cs: vec![0u32; pw + 1],
            ch: vec![0u32; pw + 1],
            filled_to: -1,
            row: -1,
        }
    }

    /// 计算第 y 行 Gv/Gh 的水平前缀和并写入环形缓冲。需 y ∈ [1, ph−1)
    /// （取 ±1 邻）；越界行填 0
    fn fill_row(&mut self, dh: &[i32], dv: &[i32], y: i32, ph: i32) {
        let pw = self.pw;
        let slot = (y.rem_euclid(11)) as usize;
        let pv = &mut self.pv_rows[slot];
        let phh = &mut self.ph_rows[slot];
        pv[0] = 0;
        phh[0] = 0;
        if y < 1 || y + 1 >= ph {
            pv[1..].fill(0);
            phh[1..].fill(0);
            return;
        }
        let base = y as usize * pw;
        let row_up_dv = &dv[base - pw..];
        let row_dn_dv = &dv[base + pw..];
        let row_dh = &dh[base..];
        let mut acc_v = 0u32;
        let mut acc_h = 0u32;
        for x in 0..pw {
            // Gv(x,y) = |dv(x,y−1) − dv(x,y+1)|
            let gv = row_up_dv[x].abs_diff(row_dn_dv[x]) as u32;
            // Gh(x,y) = |dh(x−1,y) − dh(x+1,y)|，边缘 clamp 到 0（镜像区）
            let gl = if x >= 1 { row_dh[x - 1] } else { 0 };
            let gr = if x + 1 < pw { row_dh[x + 1] } else { 0 };
            let gh = gl.abs_diff(gr) as u32;
            acc_v = acc_v.wrapping_add(gv);
            acc_h = acc_h.wrapping_add(gh);
            pv[x + 1] = acc_v;
            phh[x + 1] = acc_h;
        }
    }

    /// Pv/Ph 填充到 y_fill（含）
    fn fill_until(&mut self, dh: &[i32], dv: &[i32], y_fill: i32, ph: i32) {
        while self.filled_to < y_fill {
            self.filled_to += 1;
            self.fill_row(dh, dv, self.filled_to, ph);
        }
    }

    /// 累加器逐行 += Pv(y)/Ph(y)：对 cn/cs/ch 之一
    #[inline(always)]
    fn acc_add(dst: &mut [u32], src: &[u32], sign: i32) {
        for (d, &s) in dst.iter_mut().zip(src) {
            *d = if sign > 0 { d.wrapping_add(s) } else { d.wrapping_sub(s) };
        }
    }

    /// 确保行 cy 可查询：首次调用从 cy−4 起重建累加器，之后逐行推进
    fn ensure(&mut self, dh: &[i32], dv: &[i32], cy: i32, ph: i32) {
        // Pv 需覆盖 [cy−4, cy+5]（S 窗底 cy+4 的 Pv 行 + 1 行余量）
        self.fill_until(dh, dv, cy + 5, ph);
        if self.row < 0 {
            // 首次：清零后按窗累加
            self.cn.fill(0);
            self.cs.fill(0);
            self.ch.fill(0);
            for yy in cy - 4..=cy {
                let r = self.pv_rows[yy.rem_euclid(11) as usize].clone();
                Self::acc_add(&mut self.cn, &r, 1);
            }
            for yy in cy..=cy + 4 {
                let r = self.pv_rows[yy.rem_euclid(11) as usize].clone();
                Self::acc_add(&mut self.cs, &r, 1);
            }
            for yy in cy - 2..=cy + 2 {
                let r = self.ph_rows[yy.rem_euclid(11) as usize].clone();
                Self::acc_add(&mut self.ch, &r, 1);
            }
            self.row = cy;
            return;
        }
        // 逐行推进（通常一次；跳跃时循环）
        while self.row < cy {
            let r = self.row;
            // cn: 窗 [r−4, r] → [r−3, r+1]：减 r−4，加 r+1
            let (o, i) = (self.pv_rows[(r - 4).rem_euclid(11) as usize].clone(), self.pv_rows[(r + 1).rem_euclid(11) as usize].clone());
            Self::acc_add(&mut self.cn, &o, -1);
            Self::acc_add(&mut self.cn, &i, 1);
            // cs: 窗 [r, r+4] → [r+1, r+5]：减 r，加 r+5
            let (o, i) = (self.pv_rows[r.rem_euclid(11) as usize].clone(), self.pv_rows[(r + 5).rem_euclid(11) as usize].clone());
            Self::acc_add(&mut self.cs, &o, -1);
            Self::acc_add(&mut self.cs, &i, 1);
            // ch: 窗 [r−2, r+2] → [r−1, r+3]：减 r−2，加 r+3
            let (o, i) = (self.ph_rows[(r - 2).rem_euclid(11) as usize].clone(), self.ph_rows[(r + 3).rem_euclid(11) as usize].clone());
            Self::acc_add(&mut self.ch, &o, -1);
            Self::acc_add(&mut self.ch, &i, 1);
            self.row += 1;
        }
    }

    /// 行 cy 处、列 cx 的四方向梯度 sum（式 6）：
    /// N/S 窗列区间 [cx−2, cx+2]，W/E 窗 [cx−4, cx] / [cx, cx+4]。
    /// 累加器下标 x+1 = "到 x 的前缀和"（与 [`Self::fill_row`] 一致）：
    /// 区间 [a,b] 的和 = acc[b+1] − acc[a]
    #[inline(always)]
    fn sums(&self, cx: i32) -> (u32, u32, u32, u32) {
        let (a, b) = ((cx - 2) as usize, (cx + 2) as usize);
        let sn = self.cn[b + 1].wrapping_sub(self.cn[a]);
        let ss = self.cs[b + 1].wrapping_sub(self.cs[a]);
        let (c0, c4) = (cx as usize, (cx + 4) as usize);
        let sw = self.ch[c0 + 1].wrapping_sub(self.ch[c0 - 4]);
        let se = self.ch[c4 + 1].wrapping_sub(self.ch[c0]);
        (sn, ss, sw, se)
    }
}

/// 镜像 padding 的 u16 平面（边缘按 CFA 周期反射：左 `src[k%2]`、右
/// `src[w−2+k%2]`、上下按行同款——保持 2×2 周期不在边界断裂）
struct Pad {
    pw: usize,
    ph: usize,
    data: Vec<u16>,
}

impl Pad {
    fn new(src: &Bayer16) -> Self {
        let (w, h) = (src.w as usize, src.h as usize);
        let pw = w + 2 * PR;
        let ph = h + 2 * PR;
        let s = &src.data.data;
        let mut data = vec![0u16; pw * ph];
        for y in 0..h {
            let row = &s[y * w..y * w + w];
            data[(y + PR) * pw + PR..(y + PR) * pw + PR + w].copy_from_slice(row);
            for k in 1..=PR {
                data[(y + PR) * pw + PR - k] = row[k % 2];
            }
            for k in 0..PR {
                data[(y + PR) * pw + PR + w + k] = row[w - 2 + k % 2];
            }
        }
        for k in 1..=PR {
            let (src_row, dst_row) = ((PR + k % 2) * pw, (PR - k) * pw);
            data.copy_within(src_row..src_row + pw, dst_row);
        }
        for k in 0..PR {
            let (src_row, dst_row) = ((ph - PR - 2 + k % 2) * pw, (ph - PR + k) * pw);
            data.copy_within(src_row..src_row + pw, dst_row);
        }
        Self { pw, ph, data }
    }

    #[inline(always)]
    fn get(&self, x: usize, y: usize) -> i32 {
        i32::from(self.data[y * self.pw + x])
    }
}

/// Pass 1：padding 平面内每个 R/B 位的 G 估计（i32，pw×ph；G 位填原值）。
/// 色差图全图预算一次（[`color_diff_maps`]），本遍经 [`DeltaSums`] 行滚动
/// 积分图取四方向 sum（每像素 O(1)）+ [`weight_lut`] 分段查表，再取 5 点
/// 方向均值合成 Δ
fn estimate_green(cfa: Cfa, p: &Pad) -> Vec<i32> {
    let (pw, ph) = (p.pw, p.ph);
    let (dh, dv) = color_diff_maps(cfa, p);
    let mut g = vec![0i32; pw * ph];
    let mut ds = DeltaSums::new(pw);
    let phi = ph as i32;
    // 行 [lo, hi) 内 R/B 位才做完整 cal_delta：窗 ±5 + 色差图覆盖 [2, pw−2)
    // → px ∈ [10, pw−10)、py ∈ [10, ph−10)。外圈用原值占位（只影响镜像区，
    // 原图 [PR, PR+w) 恰在合法范围内）
    let (lo, hi) = (DR + 2, pw - DR - 2);
    let (ylo, yhi) = (DR + 2, ph - DR - 2);
    for py in 0..ph {
        if py >= ylo && py < yhi {
            ds.ensure(&dh, &dv, py as i32, phi);
        }
        for px in 0..pw {
            let cur = p.get(px, py);
            if !cfa.px_type(px, py).is_rb() {
                g[py * pw + px] = cur;
                continue;
            }
            if px < lo || px >= hi || py < ylo || py >= yhi {
                g[py * pw + px] = cur;
                continue;
            }
            let (sn, ss, sw, se) = ds.sums(px as i32);
            // ---- 方向均值：沿该方向 5 点色差算术平均（f = [11111]/5）----
            let col_v = &dv[px..];
            let row_h = &dh[py * pw..];
            let dn = (0..5).map(|k| col_v[(py - 4 + k) * pw]).sum::<i32>() / 5;
            let ds_ = (0..5).map(|k| col_v[(py + k) * pw]).sum::<i32>() / 5;
            let dw_ = (0..5).map(|k| row_h[px - 4 + k]).sum::<i32>() / 5;
            let de_ = (0..5).map(|k| row_h[px + k]).sum::<i32>() / 5;
            let delta = combine(dn, ds_, dw_, de_, sn, ss, sw, se, weight_lut);
            g[py * pw + px] = cur + delta;
        }
    }
    g
}

/// Pass 2：每个 R/B 位的对偶通道估计（i32，pw×ph；G 位填 0）。对角邻
/// 取 ±1，最外圈无法取——保持 0（只有镜像区用到，原图 [PR..PR+w) 距
/// 边界 10 像素，其四邻/对角的对偶估计均在合法内圈）
fn estimate_rb(cfa: Cfa, p: &Pad, g: &[i32]) -> Vec<i32> {
    let (pw, ph) = (p.pw, p.ph);
    let mut rb = vec![0i32; pw * ph];
    for py in 1..ph - 1 {
        for px in 1..pw - 1 {
            if !cfa.px_type(px, py).is_rb() {
                continue;
            }
            // 对角 4 邻必为对偶通道位（Bayer 周期）：R 位的对角是 B 位
            let mut sum = 0i32;
            for (dx, dy) in [(-1isize, -1isize), (1, -1), (-1, 1), (1, 1)] {
                let (nx, ny) = ((px as isize + dx) as usize, (py as isize + dy) as usize);
                sum += g[ny * pw + nx] - p.get(nx, ny);
            }
            rb[py * pw + px] = g[py * pw + px] - div4_round(sum);
        }
    }
    rb
}

/// Pass 3：输出 Rgb8（只取原图区域 [PR..PR+w) × [PR..PR+h)）
fn output(src: &Bayer16, p: &Pad, g: &[i32], rb: &[i32]) -> Rgb8 {
    let (w, h) = (src.w as usize, src.h as usize);
    let cfa = src.layout;
    let pw = p.pw;
    let bits = src.bits;
    let mut out = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            let (px, py) = (x + PR, y + PR);
            let cur = p.get(px, py);
            let t = cfa.px_type(px, py);
            let (r, gg, b) = match t {
                PxType::R => (cur, g[py * pw + px], rb[py * pw + px]),
                PxType::B => (rb[py * pw + px], g[py * pw + px], cur),
                PxType::Gr | PxType::Gb => {
                    // 式 (10)：R = G − ¼ Σ_{四邻}(Ĝ_n − R_n)。四邻中 R 位
                    // 取原值、B 位取其 R̃（rb 平面）；B 同理
                    let mut dr = 0i32;
                    let mut db = 0i32;
                    for (dx, dy) in [(-1isize, 0isize), (1, 0), (0, -1), (0, 1)] {
                        let (nx, ny) = ((px as isize + dx) as usize, (py as isize + dy) as usize);
                        let n = p.get(nx, ny);
                        let ng = g[ny * pw + nx];
                        let nrb = rb[ny * pw + nx];
                        match cfa.px_type(nx, ny) {
                            PxType::R => {
                                dr += ng - n;
                                db += ng - nrb;
                            }
                            PxType::B => {
                                dr += ng - nrb;
                                db += ng - n;
                            }
                            _ => {}
                        }
                    }
                    (cur - div4_round(dr), cur, cur - div4_round(db))
                }
            };
            out.push(normalize8(r, bits));
            out.push(normalize8(gg, bits));
            out.push(normalize8(b, bits));
        }
    }
    Rgb8::new(src.w, src.h, out)
}

pub fn demosaic_gradient(src: &Bayer16) -> Rgb8 {
    let p = Pad::new(src);
    let g = estimate_green(src.layout, &p);
    let rb = estimate_rb(src.layout, &p, &g);
    output(src, &p, &g, &rb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isp::plane::{Bayer16, Cfa, Plane};

    fn bayer(w: u32, h: u32, cfa: Cfa, bits: u32, f: impl Fn(usize, usize) -> u16) -> Bayer16 {
        let mut data = Vec::with_capacity((w * h) as usize);
        for y in 0..h as usize {
            for x in 0..w as usize {
                data.push(f(x, y));
            }
        }
        Bayer16 { w, h, layout: cfa, bits, data: Plane::new(w, h, data) }
    }

    /// 平坦灰场：各通道原值相等，输出应全为同灰（四排列）
    #[test]
    fn gradient_平坦灰场恒等() {
        let v = 2000u16;
        for cfa in [Cfa::Rggb, Cfa::Bggr, Cfa::Grbg, Cfa::Gbrg] {
            let src = bayer(16, 16, cfa, 12, |_, _| v);
            let out = demosaic_gradient(&src);
            // 2000 << 4 = 32000 → >> 8 = 125
            for i in 0..256 {
                let px = out.px(i);
                assert_eq!(px, [125, 125, 125], "{cfa:?} px {i}: {px:?}");
            }
        }
    }

    /// 水平阶跃：左半黑右半白（R/G/B 同步）→ 输出无伪色（R≈G≈B）
    #[test]
    fn gradient_阶跃无伪色() {
        let src = bayer(24, 8, Cfa::Rggb, 12, |x, _| if x < 12 { 200 } else { 3800 });
        let out = demosaic_gradient(&src);
        for y in 0..8 {
            for x in 0..24 {
                let [r, g, b] = out.px(y * 24 + x);
                assert!(
                    (r as i32 - g as i32).abs() <= 2 && (g as i32 - b as i32).abs() <= 2,
                    "({x},{y}) 伪色: {r},{g},{b}"
                );
            }
            // 远离边缘处保持原值
            let l = out.px(y * 24 + 2);
            let rgt = out.px(y * 24 + 21);
            assert!(l[0] <= 14 && rgt[0] >= 235, "阶跃两侧应保持: {l:?} {rgt:?}");
        }
    }

    /// 位深归一：8bit 数据（bits=8）存储原值 → 自有通道直采 = 原值
    #[test]
    fn gradient_位深归一8bit() {
        let src = bayer(8, 8, Cfa::Rggb, 8, |x, y| ((x * 31 + y * 17) % 256) as u16);
        let out = demosaic_gradient(&src);
        assert_eq!(out.px(0)[0], 0, "(0,0) R 位直采");
        assert_eq!(out.px(1)[1], 31, "(1,0) Gr 位直采");
    }

    /// 四 CFA 排列下，纯红场（仅 R 位有值）输出 R 主导、G/B 弱
    #[test]
    fn gradient_四排列纯红场() {
        for cfa in [Cfa::Rggb, Cfa::Bggr, Cfa::Grbg, Cfa::Gbrg] {
            let src = bayer(12, 12, cfa, 12, |x, y| {
                if cfa.px_type(x, y) == PxType::R { 4000 } else { 0 }
            });
            let out = demosaic_gradient(&src);
            let c = out.px(6 * 12 + 6);
            assert!(c[0] > 180, "{cfa:?} 中心 R 应主导: {c:?}");
            assert!(c[1] < 60 && c[2] < 60, "{cfa:?} G/B 应弱: {c:?}");
        }
    }

    /// cal_delta：常量场四方向全权重 → Δ = 常量；N/S 有梯度时其权重被压低
    #[test]
    fn cal_delta_常量场与梯度压低() {
        // 全图色差平面 stride = 32，中心 (16, 16)
        let (pw, ph, cx, cy) = (32usize, 32usize, 16i32, 16i32);
        let flat = |v: i32| vec![v; pw * ph];
        assert_eq!(cal_delta_ref(&flat(7), &flat(7), pw, cx, cy), 7);
        // dh 常量 0；dv 仅 (cx, cy−1) = 100：N/S 的 5 点均值 = 20，W/E = 0；
        // N/S 窗含 |dv(cy−2)−dv(cy)| = 100（j 遍历 5 列 → 各 10 次）
        // → sum = 1000，w = 1e−6 ≪ wW = wE = 1 → Δ ≈ 0
        let mut dv1 = flat(0);
        dv1[(cy as usize - 1) * pw + cx as usize] = 100;
        let d = cal_delta_ref(&flat(0), &dv1, pw, cx, cy);
        assert!((0..=1).contains(&d), "N/S 权重应被压低: {d}");
    }

    /// 权重分段查表 vs 除法参考：全 sum 域相对误差 ≤ 0.05%（f 12 位量化
    /// 的一阶误差），{0,1} 饱和一致，大 sum 下溢到 0 不 panic
    #[test]
    fn weight_lut_与除法版一致() {
        for &s in &[0u32, 1, 2, 3, 4, 7, 100, 4095, 65535, 409_500] {
            let (a, b) = (weight_q48(s), weight_lut(s));
            if s <= 1 {
                assert_eq!(a, b);
                continue;
            }
            let (hi, lo) = (a.max(b), a.min(b));
            let rel = (hi - lo) as f64 / hi as f64;
            assert!(rel < 5e-4, "sum {s}: div {a} lut {b} rel {rel:e}");
        }
        // 大 sum：不 panic（移位量 < 64）
        let _ = weight_lut(u32::MAX);
    }

    /// 积分图版四方向 sum == 参考实现逐点累加（随机色差图，全部合法中心）。
    /// 两者算法独立（前缀和 vs 直接循环），相等即互验
    #[test]
    fn delta_sums_与参考一致() {
        let (pw, ph) = (48usize, 48usize);
        let mut st = 0x2545F4914F6CDD1Du64;
        let mut rnd = || {
            st ^= st << 13;
            st ^= st >> 7;
            st ^= st << 17;
            ((st & 0x1FFF) as i32) - 4096
        };
        let dh: Vec<i32> = (0..pw * ph).map(|_| rnd()).collect();
        let dv: Vec<i32> = (0..pw * ph).map(|_| rnd()).collect();
        let mut ds = DeltaSums::new(pw);
        // 逐行 ensure + 每列比对（覆盖首次重建与逐行 advance 两条路径）
        for cy in 10..ph as i32 - 10 {
            ds.ensure(&dh, &dv, cy, ph as i32);
            for cx in 10..pw as i32 - 10 {
                let (sn, ss, sw, se) = ds.sums(cx);
                // 参考：按式 7 直接累加
                let (mut rn, mut rs, mut rw, mut re) = (0u32, 0u32, 0u32, 0u32);
                for j in cx - 2..=cx + 2 {
                    for i in cy - 4..=cy {
                        let (a, b) = (dv[((i - 1) * pw as i32 + j) as usize], dv[((i + 1) * pw as i32 + j) as usize]);
                        rn += a.abs_diff(b) as u32;
                    }
                    for i in cy..=cy + 4 {
                        let (a, b) = (dv[((i - 1) * pw as i32 + j) as usize], dv[((i + 1) * pw as i32 + j) as usize]);
                        rs += a.abs_diff(b) as u32;
                    }
                }
                for i in cy - 2..=cy + 2 {
                    for j in cx - 4..=cx {
                        let (a, b) = (dh[(i * pw as i32 + j - 1) as usize], dh[(i * pw as i32 + j + 1) as usize]);
                        rw += a.abs_diff(b) as u32;
                    }
                    for j in cx..=cx + 4 {
                        let (a, b) = (dh[(i * pw as i32 + j - 1) as usize], dh[(i * pw as i32 + j + 1) as usize]);
                        re += a.abs_diff(b) as u32;
                    }
                }
                assert_eq!((sn, ss, sw, se), (rn, rs, rw, re), "({cx},{cy})");
            }
        }
    }

    /// 端到端：优化版 demosaic_gradient 与"参考 cal_delta_ref + 除法权重"
    /// 逐像素结果差 ≤ 1（LUT 量化误差经加权平均后的上界）
    #[test]
    fn gradient_优化版与参考版一致() {
        let (w, h) = (48u32, 40u32);
        let mut st = 0x9E3779B97F4A7C15u64;
        let data: Vec<u16> = (0..(w * h) as usize)
            .map(|_| {
                st = st.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                ((st >> 33) & 0xFFF) as u16
            })
            .collect();
        let src = Bayer16 { w, h, layout: Cfa::Rggb, bits: 12, data: Plane::new(w, h, data) };
        let fast = demosaic_gradient(&src);
        // 参考：复用 color_diff_maps + 逐位 cal_delta_ref
        let p = Pad::new(&src);
        let (dh, dv) = color_diff_maps(src.layout, &p);
        let (pw, ph) = (p.pw, p.ph);
        let mut g = vec![0i32; pw * ph];
        for py in 0..ph {
            for px in 0..pw {
                let cur = p.get(px, py);
                if !src.layout.px_type(px, py).is_rb() || px < 10 || py < 10 || px + 10 >= pw || py + 10 >= ph {
                    g[py * pw + px] = cur;
                    continue;
                }
                g[py * pw + px] = cur + cal_delta_ref(&dh, &dv, pw, px as i32, py as i32);
            }
        }
        let rb = estimate_rb(src.layout, &p, &g);
        let slow = output(&src, &p, &g, &rb);
        assert_eq!(fast.data.len(), slow.data.len());
        let mut max_diff = 0i32;
        for (a, b) in fast.data.iter().zip(&slow.data) {
            max_diff = max_diff.max((i32::from(*a) - i32::from(*b)).abs());
        }
        assert!(max_diff <= 1, "优化版与参考版最大差 {max_diff}");
    }
}
