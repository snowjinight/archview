//! unsharp 锐化站（Yuv444 输入、只改 Y、输出 Yuv444；顺带产出 shoot 边缘
//! 掩码进 [`Frame::shoot_mask`] 供 rgb::antiring 定向）。
//!
//! 流程（均作用于 Y 8bit 视图）：
//! 1. **shoot 白边抑制**（[`shoot_ratios`]）：逐点 3×3/5×5/7×7 多尺度亮度方差
//!    按 shoot.c mode 0 整数组合出 shoot_v ∈ 0..255 标记孤立强边（halo 源），
//!    其正向增强乘 ratio = LUT[shoot_v]——shoot_v 小 ratio≈1（细纹理锐度
//!    全额保留），到压制拐点后渐进衰减。ratio 只乘在 d>0 上（亮侧白晕），
//!    暗侧压暗不受影响。曲线为空 = 关闭。
//! 2. **unsharp**：out = px + amount×(px − blur_σ(px))。
//! 3. debug dump（shoot 图 / 曲线查表 / 前后 Y / 前后增强量）落缓存目录
//!    debug/ 子目录，默认关。
//!
//! 掩码产出条件 need_shoot = dump_shoot || antiring（防振铃依赖同一份边缘
//! 检测结果做定向，不独立重扫）

use crate::isp::{Frame, IspConfig, PixelData, PixelFormat, Plane, Stage, Tier};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 锐化站 config（`[isp.sharpen]`）
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SharpenConfig {
    /// 站 bypass（true = 不登记进 pipe，直通；与其它站同一语义）
    #[serde(deserialize_with = "crate::config::de_bool")]
    pub bypass: bool,
    /// unsharp 强度 amount（0~2，默认 1.0）：out = px + amount×(px − blur(px))
    /// ——差值的放大倍数，正向增强另乘白边抑制比。越大边缘越脆，超 ~0.8
    /// 光晕/振铃明显；噪点随 amount 同步放大——控噪优先调 sigma/降噪
    pub amount: f32,
    /// unsharp 半径 σ 像素（0.1~4，默认 1.5）：决定强化频带，越大频带越低
    /// （"颗粒感"变"体积感"）。分层时优先切导向或降 σ；JPEG 块效应例外
    pub sigma: f32,
    /// 白边抑制曲线：折点 [shoot_v, ratio] 数组，折点间分段线性插值（隐含
    /// 首点 [0,1]，末点后平坦）。校验：x ∈ (0,255] 严格递增、y ∈ [0,1]，
    /// 非法回退默认曲线 + WARN；空数组 = 关闭
    pub white_edge_curve: Vec<(f32, f32)>,
    /// shoot 敏感度增益（默认 1.0，clamp [1,1024]）：缓坡等边缘的方差差
    /// 量级小、落在 0..255 低段——增益线性展宽让拐点对得上。典型 2~16
    pub white_edge_gain: f32,
    /// shoot flank 带外扩半径（0~4 默认 1，0 = 关）：max 膨胀覆盖真边缘线
    pub white_edge_dilate: u32,
    // ---- debug dump（不影响像素，不进缓存键）----
    /// dump shoot 边缘图 → debug/sharpen_shoot_dump.bmp
    #[serde(deserialize_with = "crate::config::de_bool")]
    pub dump_shoot: bool,
    /// dump 曲线查表 → debug/sharpen_curve_dump.txt
    #[serde(deserialize_with = "crate::config::de_bool")]
    pub dump_curve: bool,
    /// dump 锐化前后 Y → debug/sharpen_y_before/after.bmp
    #[serde(deserialize_with = "crate::config::de_bool")]
    pub dump_y: bool,
    /// dump 抑制前后增强量 → debug/sharpen_delta_before/after.bmp
    #[serde(deserialize_with = "crate::config::de_bool")]
    pub dump_enhance: bool,
}

impl Default for SharpenConfig {
    fn default() -> Self {
        Self {
            bypass: false,
            amount: 1.0,
            sigma: 1.5,
            white_edge_curve: DEFAULT_WHITE_EDGE_CURVE.to_vec(),
            white_edge_gain: 1.0,
            white_edge_dilate: 1,
            dump_shoot: false,
            dump_curve: false,
            dump_y: false,
            dump_enhance: false,
        }
    }
}

impl SharpenConfig {
    pub const OFF: Self = Self {
        bypass: true,
        amount: 0.0,
        sigma: 0.0,
        white_edge_curve: Vec::new(),
        white_edge_gain: 1.0,
        white_edge_dilate: 1,
        dump_shoot: false,
        dump_curve: false,
        dump_y: false,
        dump_enhance: false,
    };

    /// 折点 → 256 项查表（非法回退默认曲线）
    pub fn white_edge_lut(&self) -> Option<[f32; 256]> {
        parse_white_edge_curve(&self.white_edge_curve, &DEFAULT_WHITE_EDGE_CURVE).0
    }

    /// 曲线校验文案（None = 合法或关闭）
    pub fn validate(&self) -> Option<String> {
        let (_, ok) = parse_white_edge_curve(&self.white_edge_curve, &DEFAULT_WHITE_EDGE_CURVE);
        (!ok).then(|| {
            "[isp.sharpen] white_edge_curve 折点非法（需 x∈(0,255] 严格递增、y∈[0,1]），回退默认曲线"
                .to_string()
        })
    }

    /// 影响像素的字段哈希（dump 开关除外）
    pub fn hash_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.bypass.hash(&mut h);
        self.amount.to_bits().hash(&mut h);
        self.sigma.to_bits().hash(&mut h);
        if let Some(lut) = self.white_edge_lut() {
            lut.len().hash(&mut h);
            for v in lut {
                v.to_bits().hash(&mut h);
            }
        } else {
            0u8.hash(&mut h);
        }
        self.white_edge_gain.to_bits().hash(&mut h);
        self.white_edge_dilate.hash(&mut h);
        h.finish()
    }
}

/// 默认白边抑制曲线折点（2026-11-18 用户 release 实测定版）
pub const DEFAULT_WHITE_EDGE_CURVE: [(f32, f32); 5] = [
    (100.0, 1.0),
    (150.0, 0.9),
    (200.0, 0.6),
    (240.0, 0.3),
    (255.0, 0.05),
];

/// 锐化站
pub struct Sharpen;

impl Stage for Sharpen {
    fn name(&self) -> &'static str {
        "yuv444::sharpen"
    }
    fn input(&self) -> PixelFormat {
        PixelFormat::Yuv444
    }
    fn output(&self) -> PixelFormat {
        PixelFormat::Yuv444
    }
    fn bypass(&self, cfg: &IspConfig, tier: Tier) -> bool {
        // 基础档不登记（13 章「仅高清档」决议：翻页保留原图风味，
        // 只有高清档深放大才跑锐化增强细节）
        tier == Tier::Base || cfg.sharpen.bypass
    }
    fn run(&self, frame: &mut Frame, cfg: &IspConfig) -> Result<(), String> {
        let sc = &cfg.sharpen;
        let lut = sc.white_edge_lut();
        // 原地取出 Yuv444（mem::replace 占位，零拷贝）
        let mut yuv = match frame.take_px() {
            PixelData::Yuv444(y) => y,
            other => return Err(format!("sharpen 站输入须 Yuv444，实得 {:?}", other.format())),
        };
        let (w, h) = (yuv.w as usize, yuv.h as usize);
        // 防振铃可能消费掩码（antiring 将登记 + resize 将跑）时才产出
        let need_shoot =
            sc.dump_shoot || (!cfg.antiring.bypass && frame.resize.is_some());
        let mut luma = yuv.luma8();
        let mask = sharpen_y(
            &mut luma,
            w,
            h,
            sc.amount,
            sc.sigma,
            lut.as_ref(),
            sc.white_edge_gain,
            sc.white_edge_dilate,
            need_shoot,
            &DumpFlags {
                curve: sc.dump_curve,
                y: sc.dump_y,
                enhance: sc.dump_enhance,
            },
        );
        yuv.set_luma8(&luma);
        if let Some(m) = mask {
            frame.shoot_mask = Some(Plane::new(w as u32, h as u32, m));
        }
        frame.px = PixelData::Yuv444(yuv);
        Ok(())
    }
}

/// debug dump 目录（缓存目录 debug/ 子目录；OnceLock 全局量）
static DUMP_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// 设置 debug dump 落盘目录（缓存目录；dump 文件固定名覆盖）
pub fn set_dump_dir(dir: &std::path::Path) {
    let _ = DUMP_DIR.set(dir.join("debug"));
}

/// debug dump 路径（未 set_dump_dir 或建目录失败返回 None，dump 静默跳过）
fn dump_path(name: &str) -> Option<PathBuf> {
    let dir = DUMP_DIR.get()?;
    std::fs::create_dir_all(dir).ok()?;
    Some(dir.join(name))
}

/// debug dump：灰度图 bmp（缓存目录 debug/ 下固定名覆盖；失败静默 WARN）
fn dump_gray_bmp(buf: &[u8], w: usize, h: usize, name: &str, desc: &str) {
    let Some(path) = dump_path(name) else { return };
    let img = image::GrayImage::from_raw(w as u32, h as u32, buf.to_vec())
        .expect("缓冲与尺寸自洽");
    match img.save(&path) {
        Ok(()) => tracing::info!("debug dump: {desc} {:?}", path),
        Err(e) => tracing::warn!("debug dump {desc} 失败: {e}"),
    }
}

/// debug dump：白边抑制曲线查表 256 行
fn dump_curve_txt(lut: &[f32; 256]) {
    let Some(path) = dump_path("sharpen_curve_dump.txt") else {
        return;
    };
    let mut s = String::with_capacity(256 * 16);
    s.push_str("# 白边抑制曲线查表 dump：shoot_v -> ratio（折点分段线性插值）\n");
    for (v, r) in lut.iter().enumerate() {
        s.push_str(&format!("{v} {:.4}\n", *r));
    }
    match std::fs::write(&path, s) {
        Ok(()) => tracing::info!("debug dump: 白边曲线查表 {:?}", path),
        Err(e) => tracing::warn!("debug dump curve 失败: {e}"),
    }
}

/// 白边抑制比例表（每像素 0~1，1 = 不抑制）+ 可选 shoot_v 边缘图（u8 平面）。
///
/// 性能：三尺度 6 个窗口量全部从**同一份积分图** O(1) 查表复用——前缀和
/// 一次建图，替代按尺度各跑 box_filter 的 12 趟全图扫描。窗口边界 clamp
/// 到图界，u64 前缀和精确无损
pub fn shoot_ratios(
    y8: &[u8],
    w: usize,
    h: usize,
    lut: &[f32; 256],
    gain: f32,
    dilate: u32,
    need_shoot: bool,
) -> (Vec<f32>, Option<Vec<u8>>) {
    let stride = w + 1;
    let mut sum = vec![0u64; stride * (h + 1)];
    let mut sum2 = vec![0u64; stride * (h + 1)];
    for y in 0..h {
        let (cur, prev) = ((y + 1) * stride, y * stride);
        let (mut rs, mut rs2) = (0u64, 0u64);
        for x in 0..w {
            let l = u64::from(y8[y * w + x]);
            rs += l;
            rs2 += l * l;
            sum[cur + x + 1] = sum[prev + x + 1] + rs;
            sum2[cur + x + 1] = sum2[prev + x + 1] + rs2;
        }
    }
    let inv_n = [1.0f32 / 9.0, 1.0 / 25.0, 1.0 / 49.0];
    let mut sv_map = vec![0u8; w * h];
    // 内部区：k 尺度窗口 [x−k, x+k+1)×[y−k, y+k+1)，四角定址固定偏移，
    // 零除法零边界分支零逐像素 if
    for y in 3..h.saturating_sub(3) {
        for x in 3..w.saturating_sub(3) {
            let base = y * stride + x;
            let v3 = window_var(&sum, &sum2, base, stride, 1, inv_n[0]);
            let v5 = window_var(&sum, &sum2, base, stride, 2, inv_n[1]);
            let v7 = window_var(&sum, &sum2, base, stride, 3, inv_n[2]);
            sv_map[y * w + x] = shoot_v_of(v3, v5, v7, gain) as u8;
        }
    }
    // 边框窄带（3px）：窗口 clamp 到图界，通用四角查表（冷路径）
    let mut band = |y: usize, x: usize| {
        let var = |r: usize| -> f32 {
            let xa = x.saturating_sub(r);
            let ya = y.saturating_sub(r);
            let xb = (x + r + 1).min(w);
            let yb = (y + r + 1).min(h);
            let inv = 1.0 / ((xb - xa) * (yb - ya)) as f32;
            let (a, b) = (ya * stride, yb * stride);
            let mean = (sum[b + xb] + sum[a + xa] - sum[a + xb] - sum[b + xa]) as u32 as f32 * inv;
            let q = (sum2[b + xb] + sum2[a + xa] - sum2[a + xb] - sum2[b + xa]) as u32 as f32 * inv;
            q - mean * mean
        };
        sv_map[y * w + x] = shoot_v_of(var(1), var(2), var(3), gain) as u8;
    };
    for y in 0..h.min(3) {
        for x in 0..w {
            band(y, x);
        }
    }
    for y in h.saturating_sub(3)..h {
        for x in 0..w {
            band(y, x);
        }
    }
    for y in 3..h.saturating_sub(3) {
        for x in 0..w.min(3) {
            band(y, x);
        }
        for x in w.saturating_sub(3)..w {
            band(y, x);
        }
    }
    // flank 带外扩：方向保留的方差差响应天然呈"高亮带在真边缘外侧 1~2px"
    // ——小半径 max 膨胀把干净的 flank 带向外扩覆盖真边缘线本身
    if dilate > 0 {
        max_dilate(&mut sv_map, w, h, dilate as usize);
    }
    let mut ratios = vec![0f32; w * h];
    for (r, &sv) in ratios.iter_mut().zip(sv_map.iter()) {
        *r = lut[sv as usize];
    }
    (ratios, need_shoot.then_some(sv_map))
}

/// k 尺度窗口方差（内部区固定偏移四角定址）
#[inline(always)]
fn window_var(sum: &[u64], sum2: &[u64], base: usize, stride: usize, k: usize, inv: f32) -> f32 {
    let br = base + (k + 1) * stride + (k + 1);
    let tl = base - k * stride - k;
    let tr = base - k * stride + (k + 1);
    let bl = base + (k + 1) * stride - k;
    let mean = (sum[br] + sum[tl] - sum[tr] - sum[bl]) as u32 as f32 * inv;
    let q = (sum2[br] + sum2[tl] - sum2[tr] - sum2[bl]) as u32 as f32 * inv;
    q - mean * mean
}

/// shoot.c mode 0 整数组合：跨尺度方差差（**方向保留，不取 abs**——实测
/// abs 响应毛躁、结构紊乱已弃用）乘敏感度增益后转 i32 CLIP 0..255。
/// 全程无 sqrt 无除法——shoot 检测不吃精度，整数化零观感损失
#[inline(always)]
fn shoot_v_of(v3: f32, v5: f32, v7: f32, gain: f32) -> usize {
    let s1 = ((((v7 - v3) * gain) as i32) / 2).clamp(0, 255);
    let s2 = (((v7 - v5) * gain) as i32).clamp(0, 255);
    (((s1 + s2 + 1) / 2).clamp(0, 255)) as usize
}

/// 分离式最大值滤波（水平一趟 + 垂直一趟，窗口 clamp 图界）
fn max_dilate(map: &mut [u8], w: usize, h: usize, r: usize) {
    let mut tmp = vec![0u8; map.len()];
    for y in 0..h {
        let row = &map[y * w..(y + 1) * w];
        let out = &mut tmp[y * w..(y + 1) * w];
        for (x, o) in out.iter_mut().enumerate() {
            let lo = x.saturating_sub(r);
            let hi = (x + r + 1).min(w);
            *o = row[lo..hi].iter().max().copied().unwrap_or(0);
        }
    }
    for x in 0..w {
        for y in 0..h {
            let lo = y.saturating_sub(r);
            let hi = (y + r + 1).min(h);
            let m = (lo..hi).map(|yy| tmp[yy * w + x]).max().unwrap_or(0);
            map[y * w + x] = m;
        }
    }
}

/// 锐化主体（纯函数：Y 8bit 平面原地修改；返回 shoot 掩码供防振铃）
pub fn sharpen_y(
    y8: &mut [u8],
    w: usize,
    h: usize,
    amount: f32,
    sigma: f32,
    white_edge: Option<&[f32; 256]>,
    shoot_gain: f32,
    shoot_dilate: u32,
    need_shoot: bool,
    dump: &DumpFlags,
) -> Option<Vec<u8>> {
    if dump.curve {
        if let Some(lut) = white_edge {
            dump_curve_txt(lut);
        }
    }
    let amount = amount.clamp(0.0, 2.0);
    let sigma = sigma.clamp(0.1, 4.0);
    let (ratios, shoot_img) = match white_edge {
        Some(lut) => shoot_ratios(y8, w, h, lut, shoot_gain, shoot_dilate, need_shoot),
        None => (Vec::new(), None),
    };
    if let Some(g) = &shoot_img {
        dump_gray_bmp(g, w, h, "sharpen_shoot_dump.bmp", "锐化 shoot 边缘图");
    }
    if dump.y {
        dump_gray_bmp(y8, w, h, "sharpen_y_before.bmp", "锐化输入 Y");
    }
    let blurred = gaussian_blur(y8, w, h, sigma);
    // debug dump 缓冲：增强量差异值（**+128 偏移**，128 = 零点增强）
    let n = w * h;
    let mut delta_before = dump.enhance.then(|| vec![0u8; n]);
    let mut delta_after = dump.enhance.then(|| vec![0u8; n]);
    for (i, (p, b)) in y8.iter_mut().zip(blurred.iter()).enumerate() {
        let ratio = if ratios.is_empty() { 1.0 } else { ratios[i] };
        let yv = f32::from(*p);
        let d = yv - f32::from(*b);
        let e = if d > 0.0 {
            amount * ratio * d
        } else {
            amount * d
        };
        if let Some(buf) = &mut delta_before {
            buf[i] = (amount * d + 128.0).clamp(0.0, 255.0) as u8;
        }
        if let Some(buf) = &mut delta_after {
            buf[i] = (e + 128.0).clamp(0.0, 255.0) as u8;
        }
        *p = (yv + e).clamp(0.0, 255.0) as u8;
    }
    if let Some(buf) = delta_before {
        dump_gray_bmp(&buf, w, h, "sharpen_delta_before.bmp", "锐化未抑制增强量");
    }
    if let Some(buf) = delta_after {
        dump_gray_bmp(&buf, w, h, "sharpen_delta_after.bmp", "锐化抑制后增强量");
    }
    if dump.y {
        dump_gray_bmp(y8, w, h, "sharpen_y_after.bmp", "锐化输出 Y");
    }
    shoot_img
}

/// Gaussian 模糊（image crate `imageops::blur` 同核：u8 亮度平面 → u8 平面）
pub fn gaussian_blur(src: &[u8], w: usize, h: usize, sigma: f32) -> Vec<u8> {
    let img = image::GrayImage::from_raw(w as u32, h as u32, src.to_vec())
        .expect("缓冲与尺寸自洽");
    image::imageops::blur(&img, sigma).into_raw()
}

/// debug dump 开关组（shoot 图的 dump 条件由 need_shoot 决定——
/// `dump_shoot` 已并入 need_shoot，产物存在即 dump，无需独立开关位）
#[derive(Clone, Copy, Debug, Default)]
pub struct DumpFlags {
    pub curve: bool,
    pub y: bool,
    pub enhance: bool,
}

/// config 曲线解析：折点校验（x ∈ (0,255] 严格递增、y ∈ [0,1]），非法回退
/// 默认曲线并返回 false；空表 = 关闭返回 (None, true)
pub fn parse_white_edge_curve(
    curve: &[(f32, f32)],
    default: &[(f32, f32)],
) -> (Option<[f32; 256]>, bool) {
    if curve.is_empty() {
        return (None, true);
    }
    let valid = curve[0].0 > 0.0
        && curve
            .iter()
            .all(|&(x, y)| (0.0..=255.0).contains(&x) && (0.0..=1.0).contains(&y))
        && curve.windows(2).all(|w| w[0].0 < w[1].0);
    if valid {
        (Some(build_white_edge_lut(curve)), true)
    } else {
        (Some(build_white_edge_lut(default)), false)
    }
}

/// 折点曲线 → 256 项 ratio 查表：隐含首点 [0, 1]，折点间**分段线性插值**，
/// 折点精确落值，末点后平坦 = 末点 y。前提：curve 非空且已通过校验
pub fn build_white_edge_lut(curve: &[(f32, f32)]) -> [f32; 256] {
    let mut lut = [1.0f32; 256];
    let (mut px, mut py) = (0.0f32, 1.0f32); // 隐含首点 [0, 1]
    let mut vi = 0usize; // 下一个待填的 shoot_v
    for &(x, y) in curve {
        let y = y.clamp(0.0, 1.0);
        let xi = (x.round() as usize).clamp(1, 255);
        while vi < xi {
            let t = (vi as f32 - px) / (x - px);
            lut[vi] = (py + (y - py) * t).clamp(0.0, 1.0);
            vi += 1;
        }
        lut[xi] = y; // 折点精确落值
        vi = xi + 1;
        px = x;
        py = y;
    }
    while vi <= 255 {
        lut[vi] = py; // 末点后平坦延伸
        vi += 1;
    }
    lut[0] = 1.0; // shoot_v=0（细纹理）恒不抑制，机制保证
    lut
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lut_default() -> [f32; 256] {
        build_white_edge_lut(&DEFAULT_WHITE_EDGE_CURVE)
    }

    fn step_y(w: usize, h: usize) -> Vec<u8> {
        let mut y = vec![0u8; w * h];
        for row in 0..h {
            for x in 0..w {
                y[row * w + x] = if x < w / 2 { 64 } else { 192 };
            }
        }
        y
    }

    /// 垂直阶跃：边缘低侧压暗 = 坡度变陡；高侧正向过冲被 shoot 压制；
    /// 关闭 shoot 恢复对称；纯色图不动
    #[test]
    fn sharpen_边缘低侧压暗_高侧过冲压制() {
        let (w, h) = (16usize, 8usize);
        let lut = lut_default();
        let mut y = step_y(w, h);
        sharpen_y(&mut y, w, h, 0.6, 1.0, Some(&lut), 1.0, 1, false, &DumpFlags::default());
        assert!(y[4 * w + 7] < 64, "边缘低侧应压暗");
        assert!(y[4 * w + 8] <= 195, "边缘高侧过冲应被压制: {}", y[4 * w + 8]);
        let mut y2 = step_y(w, h);
        sharpen_y(&mut y2, w, h, 0.6, 1.0, None, 1.0, 1, false, &DumpFlags::default());
        let hi = i32::from(y2[4 * w + 8]) - 192;
        let lo = 64 - i32::from(y2[4 * w + 7]);
        assert!((hi - lo).abs() <= 1, "关闭 shoot 后两侧应恢复对称: +{hi}/−{lo}");
        let mut flat = vec![128u8; 64];
        sharpen_y(&mut flat, 8, 8, 0.6, 1.0, Some(&lut), 1.0, 1, false, &DumpFlags::default());
        assert!(flat.iter().all(|&v| v == 128));
    }

    /// 细纹理不受抑制：幅度 8 的单像素凸起 shoot≈0，正向增强全额保留
    #[test]
    fn sharpen_细纹理不受白边抑制误伤() {
        let (w, h) = (16usize, 16usize);
        let mut y = vec![128u8; w * h];
        y[8 * w + 8] = 136;
        let lut = lut_default();
        sharpen_y(&mut y, w, h, 0.6, 1.0, Some(&lut), 1.0, 1, false, &DumpFlags::default());
        let up = i32::from(y[8 * w + 8]) - 128;
        assert!(up >= 3, "细纹理锐化被 shoot 误伤: +{up}");
    }

    /// 掩码产出条件：need_shoot=false 不产出；true 产出且强边处为高值；
    /// 曲线关闭时即便 need_shoot 也无掩码
    #[test]
    fn sharpen_掩码按需产出() {
        let (w, h) = (16usize, 8usize);
        let lut = lut_default();
        let mut y = step_y(w, h);
        assert!(sharpen_y(&mut y, w, h, 0.6, 1.0, Some(&lut), 1.0, 1, false, &DumpFlags::default()).is_none());
        let mut y = step_y(w, h);
        let m = sharpen_y(&mut y, w, h, 0.6, 1.0, Some(&lut), 1.0, 1, true, &DumpFlags::default())
            .expect("need_shoot 应产出掩码");
        assert_eq!(m[4 * 16 + 8], 255, "外扩后 flank 带覆盖边缘正中");
        let mut y = step_y(w, h);
        assert!(sharpen_y(&mut y, w, h, 0.6, 1.0, None, 1.0, 1, true, &DumpFlags::default()).is_none());
    }

    /// 缓坡增益展宽：gain=1 缓坡方差差落低段、gain=16 展宽到满；flank 外扩
    #[test]
    fn shoot_敏感度增益展宽缓坡() {
        let (w, h) = (32usize, 16usize);
        let mut img = vec![0u8; w * h];
        for y in 0..h {
            for x in 0..w {
                img[y * w + x] = 64 + (4 * x as u32).min(128) as u8;
            }
        }
        let lut = lut_default();
        let (_, lo) = shoot_ratios(&img, w, h, &lut, 1.0, 1, true);
        let (_, hi) = shoot_ratios(&img, w, h, &lut, 16.0, 1, true);
        let (lo, hi) = (lo.unwrap(), hi.unwrap());
        let (m, e) = (4 * 32 + 16, 4 * 32 + 20);
        assert!(lo[m] < 255, "增益前缓坡方差差不应顶满: {}", lo[m]);
        assert_eq!(hi[m], 255, "高增益应把缓坡方差差展宽到满");
        assert_eq!(hi[e], 255, "缓坡中部全域同样展宽");
        let (w2, h2) = (16usize, 8usize);
        let step = step_y(w2, h2);
        let (_, d0) = shoot_ratios(&step, w2, h2, &lut, 1.0, 0, true);
        let (_, d1) = shoot_ratios(&step, w2, h2, &lut, 1.0, 1, true);
        let (d0, d1) = (d0.unwrap(), d1.unwrap());
        assert!(d0[4 * 16 + 8] < 255, "外扩前边缘正中是低值");
        assert_eq!(d1[4 * 16 + 8], 255, "外扩后 flank 带覆盖边缘正中");
    }

    /// 黑方块 shoot 响应旋转对称（方差与窗口定址方向无关）
    #[test]
    fn shoot_黑方块方向对称性() {
        let lut = lut_default();
        let (w, h) = (32usize, 32usize);
        let mut img = vec![255u8; w * h];
        for y in 11..21 {
            for x in 11..21 {
                img[y * w + x] = 128;
            }
        }
        for dilate in [0u32, 1] {
            let (_, m) = shoot_ratios(&img, w, h, &lut, 1.0, dilate, true);
            let raw = m.unwrap();
            for y in 0..h {
                for x in 0..w {
                    let rotated = raw[x * 32 + (31 - y)];
                    assert_eq!(raw[y * 32 + x], rotated, "dilate={dilate} ({x},{y}) 旋转后不一致");
                }
            }
        }
    }

    /// 折点精确落值 + 分段线性插值 + 隐含首点 + 末点平坦 + 解析校验回退
    #[test]
    fn 白边曲线_lut_构建与解析() {
        let lut = build_white_edge_lut(&[(100.0, 0.8), (200.0, 0.6), (240.0, 0.2), (255.0, 0.05)]);
        assert_eq!(lut[0], 1.0);
        assert!((lut[50] - 0.9).abs() < 1e-6);
        assert_eq!(lut[100], 0.8);
        assert!((lut[220] - 0.4).abs() < 1e-6);
        assert_eq!(lut[240], 0.2);
        assert_eq!(lut[255], 0.05);
        let def = [(100.0f32, 1.0f32), (255.0, 0.05)];
        assert_eq!(parse_white_edge_curve(&[], &def), (None, true), "空数组 = 关闭");
        let (l, ok) = parse_white_edge_curve(&[(100.0, 0.8), (100.0, 0.5)], &def);
        assert!(!ok && l.unwrap()[100] != 0.5, "x 不递增应回退默认曲线");
        let (l, ok) = parse_white_edge_curve(&[(300.0, 0.8)], &def);
        assert!(!ok && l.unwrap()[255] != 0.8, "x 越界应回退默认曲线");
        let (l, ok) = parse_white_edge_curve(&[(100.0, 1.5)], &def);
        assert!(!ok && l.unwrap()[100] != 1.5, "y 越界应回退默认曲线");
        assert_eq!(parse_white_edge_curve(&[(100.0, 0.8)], &def).0.unwrap()[100], 0.8);
    }

    /// config → 站接线：默认 config 锐化对阶跃图低侧压暗；hash 不含 dump
    #[test]
    fn config_接线与哈希() {
        let sc = SharpenConfig::default();
        assert!(sc.validate().is_none());
        assert!(sc.white_edge_lut().is_some());
        let mut bad = sc.clone();
        bad.white_edge_curve = vec![(100.0, 0.5), (100.0, 0.4)];
        assert!(bad.validate().is_some(), "非法曲线应报文案");
        let h1 = sc.hash_key();
        let mut d = sc.clone();
        d.dump_y = true;
        assert_eq!(d.hash_key(), h1, "dump 开关不进哈希");
        let mut a = sc.clone();
        a.amount += 0.1;
        assert_ne!(a.hash_key(), h1);
        assert!(SharpenConfig::OFF.bypass);
    }
}
