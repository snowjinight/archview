//! ISP 算法层（架构设计 §23）：像素算法的纯函数集合 + 固定拓扑 pipe。
//!
//! 分层定位：**无 IO、无 UI**——输入 [`Frame`] + [`IspConfig`]，原地输出。
//! `ColorImage` 转换 / 文件读取全部在 imgview / rawdec 侧。算法层可以在没有
//! UI 的测试里直接跑；encode 引擎未来接入也零改动。
//!
//! 目录按**输入像素格式**分（不按"域"分，决议 #6）：`csc/` `yuv444/` `rgb/`
//! `bayer/`；一文件 = 一个 Stage 实现 + 它专属的 config struct（站名即文件名，
//! config 编辑器按节跳转直达算法）。
//!
//! # pipe 模型（§23.3）
//!
//! - **帧上下文 [`Frame`]** = 管道里的水：像素 [`PixelData`] + 站间边车
//!   （shoot 掩码 / 放大前源）+ 调用上下文（resize 规格 / per-file LUT）。
//!   站签名 `run(&self, frame: &mut Frame, cfg)` **原地改写**，不拷贝；
//!   格式切换（csc）时整块替换 `frame.px`，旧缓冲 drop；
//! - **固定拓扑**（§23.3.3）：
//!   ```text
//!   Rgb8 ─→ [csc rgb→yuv444] ─→ [denoise] ─→ [sharpen] ─→ [csc yuv444→rgb8]
//!        ─→ [ccm] ─→ [resize] ─→ [antiring] ─→ Rgb8
//!   ```
//! - **两次放大编排**（UI 层职责，算法层提供 [`Tier`]）：imgview 基础档
//!   `Tier::Base` 跑 csc→denoise→sharpen→csc→resize(×ppp)；full 档
//!   `Tier::Full` 从原图重跑完整链 resize(×ppp×3)→antiring。raw 软解
//!   `Tier::Raw` 不放大（resize 站不登记）；
//! - **每站独立 bypass**：`bypass(cfg)` build 期判定登记与否；`skip(frame)`
//!   run 期判定前级数据是否就位（数据依赖，非开关联动）。
//!
//! 本期（阶段 1）：Rgb8 / Bayer16 / Yuv420 / Yuv400 四入口全路径
//! （§23.11 阶段 1）。

pub mod bayer;
pub mod csc;
pub mod plane;
pub mod rgb;
pub mod yuv444;

pub use bayer::Demosaic;
pub use plane::{PixelData, PixelFormat, Plane};
pub use rgb::antiring::{Antiring, AntiringConfig};
pub use rgb::ccm::{Ccm, CcmConfig};
pub use rgb::contrast::Contrast;
pub use rgb::resize::{resize_rgb8, Resize};
pub use yuv444::denoise_bilateral::Bilateral;
pub use yuv444::denoise_guided::Guided;
pub use yuv444::sharpen::{set_dump_dir, Sharpen, SharpenConfig};

use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// 去马赛克算法（预设级 `[raw.demux.isp] demosaic`）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum DemosaicAlgo {
    /// 双线性：占位 / 对照（每相位 1/d² 加权邻点）
    Bilinear,
    /// 梯度导向（ICIP 2010）：HA 色差 + 四方向梯度加权，默认
    #[default]
    Gradient,
}

impl DemosaicAlgo {
    /// 字符串解析：trim + 大小写不敏感；非法值回退 gradient 并返回 false
    pub fn parse(s: &str) -> (Self, bool) {
        match s.trim().to_ascii_lowercase().as_str() {
            "bilinear" => (Self::Bilinear, true),
            "gradient" => (Self::Gradient, true),
            _ => (Self::Gradient, false),
        }
    }
}

/// 预设级 Bayer 域参数（`[raw.demux.isp]`，§23.6.1）：传感器物理参数，
/// 每条 raw 预设独立。本阶段只有 demosaic 算法选择；black_level /
/// white_level / wb 阶段 3 加字段。随 [`Frame::raw_isp`] 注入
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RawIspParams {
    pub demosaic: DemosaicAlgo,
}

impl Default for RawIspParams {
    fn default() -> Self {
        Self { demosaic: DemosaicAlgo::Gradient }
    }
}

impl RawIspParams {
    /// 影响像素的字段哈希（§23.9）
    pub fn hash_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.demosaic.hash(&mut h);
        h.finish()
    }
}

/// 降噪算法（config `denoise_algo`："bilateral" / "guided"）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum DenoiseAlgo {
    /// 导向滤波：按结构方差区分"平坦"与"渐变"（He et al. 2010 self-guided），
    /// 噪点压掉而弱纹理/过渡带保留，锯齿感最弱、暗部渐变无分层；O(1)/px
    #[default]
    Guided,
    /// 3×3 双边滤波：按亮度差定权重，孤立强噪点抑制更狠、眼部更锐；
    /// 渐进弱纹理会被吸干 → 涂抹感
    Bilateral,
}

impl DenoiseAlgo {
    /// 字符串解析：trim + 大小写不敏感；非法值回退导向并返回 false
    pub fn parse(s: &str) -> (Self, bool) {
        match s.trim().to_ascii_lowercase().as_str() {
            "guided" => (Self::Guided, true),
            "bilateral" => (Self::Bilateral, true),
            _ => (Self::Guided, false),
        }
    }
}

/// 降噪站 config（`[isp.denoise]`）：显式 `bypass` + 两算法参数独立，按 `algo` 二选一
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DenoiseConfig {
    /// 站 bypass（true = 不登记进 pipe，直通；与其它站同一语义）
    pub bypass: bool,
    /// 算法选择："guided"（默认）/"bilateral"；非法回退导向 + WARN
    #[serde(rename = "algo")]
    pub algo_str: String,
    /// 双边颜色容忍度 σc（0~100 亮度级，默认 10，仅 bilateral）：
    ///   5~10 温和 / 10~20 通用 / 20~50 激进 / >50 ≈ 普通模糊
    pub bilateral_strength: f32,
    /// 导向结构容忍度（0~100 亮度级，默认 10，仅 guided）：内部 ε = D²
    pub guided_strength: f32,
    /// 导向窗口半径（1~8，默认 1 = 3×3，仅 guided）
    pub guided_radius: u32,
}

impl Default for DenoiseConfig {
    fn default() -> Self {
        Self {
            bypass: false,
            algo_str: "guided".into(),
            bilateral_strength: 10.0,
            guided_strength: 10.0,
            guided_radius: 1,
        }
    }
}

impl DenoiseConfig {
    pub fn algo(&self) -> DenoiseAlgo {
        DenoiseAlgo::parse(&self.algo_str).0
    }
}

/// ISP 算法层总 config（`[isp]` 节）：子节 = 算法站。imgview 与 raw 软解
/// 共用同一份。所有影响像素的字段参与 [`hash_key`]（§23.9 缓存键）
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IspConfig {
    /// RAW dump 是否走 ISP 软解管线（`[isp]` 顶层总开关，决议 #27）：
    /// false = 全部 RAW（含 bayer）回 mpv rawvideo 现状路径（bayer 即伪色
    /// 直读）——用户切换 ISP on/off 对比效果的总闸；true = 命中预设 &&
    /// soft_decodable && ≤ raw_max_pixels 的 RAW 走软解（Tier::Raw）。
    /// imgview 图片路径不受此键影响
    pub raw_pipe: bool,
    pub sharpen: SharpenConfig,
    pub denoise: DenoiseConfig,
    pub antiring: AntiringConfig,
    pub ccm: CcmConfig,
    /// 软解分辨率上限（像素数，默认 24M）：超过走 mpv（阶段 2 路由用）
    pub raw_max_pixels: u64,
}

impl Default for IspConfig {
    fn default() -> Self {
        Self {
            raw_pipe: true,
            sharpen: SharpenConfig::default(),
            denoise: DenoiseConfig::default(),
            antiring: AntiringConfig::default(),
            ccm: CcmConfig::default(),
            raw_max_pixels: 24_000_000,
        }
    }
}

impl IspConfig {
    /// 全关档（零增强 / 测试用）：各增强站显式 bypass；转域站（csc）无
    /// config、按入口自动启用；resize 按档位登记（尺寸编排不受开关控制，
    /// [`Tier::Raw`] 除外）
    pub const OFF: Self = Self {
        raw_pipe: false,
        sharpen: SharpenConfig::OFF,
        denoise: DenoiseConfig {
            bypass: true,
            algo_str: String::new(),
            bilateral_strength: 0.0,
            guided_strength: 0.0,
            guided_radius: 0,
        },
        antiring: AntiringConfig { bypass: true },
        ccm: CcmConfig::IDENTITY,
        raw_max_pixels: u64::MAX,
    };

    /// 降噪/锐化的日志标记（空 = 全 bypass）
    pub fn tag(&self) -> String {
        let mut s = String::new();
        if !self.denoise.bypass {
            s.push_str(match self.denoise.algo() {
                DenoiseAlgo::Bilateral => " 降噪[双边]",
                DenoiseAlgo::Guided => " 降噪[导向]",
            });
        }
        if !self.sharpen.bypass {
            s.push_str(" 锐化");
        }
        if !self.antiring.bypass {
            s.push_str(" 防振铃");
        }
        s
    }

    /// 缓存键哈希（§23.9）：全部影响像素的字段参与，f32 用 to_bits。
    /// 任一参数变更 → 哈希变（config 热重载后旧纹理按哈希陈旧）
    pub fn hash_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.sharpen.hash_key().hash(&mut h);
        self.denoise.bypass.hash(&mut h);
        self.denoise.algo_str.hash(&mut h);
        self.denoise.bilateral_strength.to_bits().hash(&mut h);
        self.denoise.guided_strength.to_bits().hash(&mut h);
        self.denoise.guided_radius.hash(&mut h);
        self.antiring.bypass.hash(&mut h);
        self.ccm.hash_key().hash(&mut h);
        h.finish()
    }

    /// 非法值校验：返回 WARN 文案列表（空 = 全部合法）。曲线/算法名解析
    /// 时回退默认，这里只负责让用户知道
    pub fn validate(&self) -> Vec<String> {
        let mut v = Vec::new();
        if let Some(w) = self.sharpen.validate() {
            v.push(w);
        }
        if !self.denoise.bypass && !DenoiseAlgo::parse(&self.denoise.algo_str).1 {
            v.push(format!(
                "[isp.denoise] algo = {:?} 无效（仅 bilateral/guided），回退导向",
                self.denoise.algo_str
            ));
        }
        v
    }
}

/// 档位（UI 层编排两次放大的算法层表达）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    /// imgview 基础档：denoise/sharpen 后 resize ×ppp（翻页即 100% 密度）
    Base,
    /// imgview full 档：完整链 resize ×ppp×3 → antiring
    Full,
    /// raw 软解 / encode：不放大，无 antiring
    Raw,
}

/// resize 站的调用上下文（屏幕 DPI × 档位倍率、尺寸封顶、像素预算——
/// imgview 按档位组装，非 config）
#[derive(Clone, Copy, Debug)]
pub struct ResizeSpec {
    pub factor: f64,
    pub cap: u32,
    pub max_pixels: u64,
}

/// 帧上下文 = 管道里的水：像素 + 站间边车 + 调用上下文。
/// 站原地改写（`frame.px` 整块替换或原地处理），全链路零站间拷贝
pub struct Frame {
    /// 当前像素（格式随 pipe 推进变化：Rgb8 ⇄ Yuv444）
    pub px: PixelData,
    /// sharpen 站产出 → antiring 消费：源尺寸 shoot_v 图
    pub shoot_mask: Option<Plane<u8>>,
    /// resize 站产出 → antiring 消费：放大前 Rgb8
    pub pre_resize: Option<plane::Rgb8>,
    /// resize 站调用上下文（None = resize 站 run 期 skip）
    pub resize: Option<ResizeSpec>,
    /// per-file 对比度 LUT（W/S 快捷键；None = 不调 → contrast 站 skip）
    pub contrast_lut: Option<[u8; 256]>,
    /// 预设级 Bayer 域参数（bayer::demosaic 站读；None = 默认值）。
    ///   imgview 图片路径不填（无 Bayer 入口）
    pub raw_isp: Option<RawIspParams>,
}

impl Frame {
    pub fn new(px: PixelData) -> Self {
        Self {
            px,
            shoot_mask: None,
            pre_resize: None,
            resize: None,
            contrast_lut: None,
            raw_isp: None,
        }
    }

    pub fn format(&self) -> PixelFormat {
        self.px.format()
    }

    pub fn size(&self) -> (u32, u32) {
        self.px.size()
    }

    /// 取走像素（pipe 跑完后调用方消费）
    pub fn take_px(&mut self) -> PixelData {
        std::mem::replace(&mut self.px, PixelData::Rgb8(plane::Rgb8::new(0, 0, Vec::new())))
    }
}

/// pipe 站：一文件一实现。`bypass` 是 **build 期**判定（仅看 config，决定
/// 要不要登记进 pipe）；`skip` 是 **run 期**判定（看 frame 边车——如
/// antiring 需前级 sharpen 掩码与 resize 源存在）
pub trait Stage: Send + Sync {
    fn name(&self) -> &'static str;
    fn input(&self) -> PixelFormat;
    /// 本站产出的像素格式（通常 = input；csc / demosaic 是例外）
    fn output(&self) -> PixelFormat;
    /// build 期 bypass：参数关闭 / 该档位不适用 → 不登记进 pipe
    fn bypass(&self, cfg: &IspConfig, tier: Tier) -> bool;
    /// run 期跳过：前级数据缺失即直通（数据依赖，非开关联动，§23.3.1）
    fn skip(&self, _frame: &Frame) -> bool {
        false
    }
    fn run(&self, frame: &mut Frame, cfg: &IspConfig) -> Result<(), String>;
}

/// 组装好的站序列（Arc 共享给 worker 线程；站无状态）
#[derive(Clone)]
pub struct Pipe {
    entry: PixelFormat,
    exit: PixelFormat,
    tier: Tier,
    stages: Arc<[Box<dyn Stage>]>,
}

impl std::fmt::Debug for Pipe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pipe {:?}→{:?} {:?} [", self.entry, self.exit, self.tier)?;
        for (i, s) in self.stages.iter().enumerate() {
            if i > 0 {
                write!(f, " → ")?;
            }
            write!(f, "{}", s.name())?;
        }
        write!(f, "]")
    }
}

impl Pipe {
    /// 过滤后站数（0 = 无任何算法要跑，路由走 mpv，§23.7）
    pub fn is_empty(&self) -> bool {
        self.stages.is_empty()
    }

    pub fn len(&self) -> usize {
        self.stages.len()
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.stages.iter().map(|s| s.name()).collect()
    }

    pub fn tier(&self) -> Tier {
        self.tier
    }

    /// 顺序执行：每站先查运行期 skip（含边车数据依赖），格式不符 = 组装
    /// 缺陷（debug_assert + Err 双保险）。调用方在 `frame.resize` /
    /// `frame.contrast_lut` 填好调用上下文后传入
    pub fn run(&self, frame: &mut Frame, cfg: &IspConfig) -> Result<(), String> {
        debug_assert_eq!(frame.format(), self.entry, "入口格式不符");
        for s in self.stages.iter() {
            if s.skip(frame) {
                continue;
            }
            if frame.format() != s.input() {
                return Err(format!(
                    "pipe 格式链断裂：站 {} 要 {:?}，实得 {:?}",
                    s.name(),
                    s.input(),
                    frame.format()
                ));
            }
            s.run(frame, cfg)?;
            debug_assert_eq!(frame.format(), s.output(), "站 {} 输出格式声明不符", s.name());
        }
        debug_assert_eq!(frame.format(), self.exit, "出口格式不符");
        Ok(())
    }
}

/// 固定拓扑（§23.3.3，不开放配置）。`build_pipe(entry, exit, cfg, tier)` 取
/// entry→exit 路径上的站并过滤 build 期 bypass 站。四入口：
///
/// ```text
/// Bayer16 ─→ [demosaic] ──────────────────────────→ Rgb8 ─┐
/// Rgb8 ──────────────────────────────────────────────────→ ─┤
///                                                          │ (yuv 算法要跑才转)
/// Yuv420 ─→ [up420→444] ────────────────────────→ Yuv444 ←─┤
/// Yuv400 ─→ [up400→444] ────────────────────────→ Yuv444   │
///                                                          ▼
///                   Yuv444 ─→ [denoise] ─→ [sharpen] ─→ [csc: yuv444→rgb8]
///                                                          │
///                   Rgb8 ─→ [ccm] ─→ [resize] ─→ [antiring] ─→ Rgb8（出口）
/// ```
///
/// 结构站（demosaic / up420 / up400）恒登记——"能显示的前提"，无 config；
/// 增强站按 `[isp.*]` bypass 独立过滤
pub fn build_pipe(
    entry: PixelFormat,
    exit: PixelFormat,
    cfg: &IspConfig,
    tier: Tier,
) -> Result<Pipe, String> {
    fn push(stages: &mut Vec<Box<dyn Stage>>, s: Box<dyn Stage>) {
        if let Some(last) = stages.last() {
            debug_assert_eq!(last.output(), s.input(), "拓扑相邻站格式不衔接");
        }
        stages.push(s);
    }
    let mut stages: Vec<Box<dyn Stage>> = Vec::new();
    // ---- 入口转域：四种 dump 格式各自的结构站 ----
    let mut cur = entry;
    match entry {
        PixelFormat::Rgb8 | PixelFormat::Yuv444 => {}
        PixelFormat::Bayer16 => {
            push(&mut stages, Box::new(Demosaic));
            cur = PixelFormat::Rgb8;
        }
        PixelFormat::Yuv420 => {
            push(&mut stages, Box::new(csc::up420_to_444::Up420To444));
            cur = PixelFormat::Yuv444;
        }
        PixelFormat::Yuv400 => {
            push(&mut stages, Box::new(csc::up400_to_444::Up400To444));
            cur = PixelFormat::Yuv444;
        }
    }
    // ---- Y 域：denoise → sharpen（任一要跑才从 Rgb8 做正 CSC；
    // Yuv420/Yuv400 入口已在 Yuv444 域，直接进）----
    let denoise: Box<dyn Stage> = match cfg.denoise.algo() {
        DenoiseAlgo::Guided => Box::new(Guided),
        DenoiseAlgo::Bilateral => Box::new(Bilateral),
    };
    let sharpen: Box<dyn Stage> = Box::new(Sharpen);
    let has_yuv_algo = !denoise.bypass(cfg, tier) || !sharpen.bypass(cfg, tier);
    let yuv_needed = has_yuv_algo || exit == PixelFormat::Yuv444;
    if cur == PixelFormat::Rgb8 && yuv_needed {
        push(&mut stages, Box::new(csc::rgb8_to_yuv444::Rgb8ToYuv444));
        cur = PixelFormat::Yuv444;
    }
    if cur == PixelFormat::Yuv444 {
        if !denoise.bypass(cfg, tier) {
            push(&mut stages, denoise);
        }
        if !sharpen.bypass(cfg, tier) {
            push(&mut stages, sharpen);
        }
    }
    if exit == PixelFormat::Yuv444 {
        return Ok(Pipe { entry, exit, tier, stages: stages.into() });
    }
    if cur == PixelFormat::Yuv444 {
        push(&mut stages, Box::new(csc::yuv444_to_rgb8::Yuv444ToRgb8));
    }
    // ---- rgb 域：ccm → resize → antiring → contrast ----
    for s in [
        Box::new(Ccm) as Box<dyn Stage>,
        Box::new(Resize),
        Box::new(Antiring),
        Box::new(Contrast),
    ] {
        if !s.bypass(cfg, tier) {
            push(&mut stages, s);
        }
    }
    Ok(Pipe { entry, exit, tier, stages: stages.into() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on() -> IspConfig {
        IspConfig::default()
    }

    /// 站序列快照（§23.11 阶段 0）：档位 × 开关组合 → 期望站名
    #[test]
    fn build_pipe_站序列快照() {
        // full 档全开：完整链
        let full = build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &on(), Tier::Full).unwrap();
        assert_eq!(
            full.names(),
            [
                "csc::rgb8→yuv444",
                "yuv444::denoise[guided]",
                "yuv444::sharpen",
                "csc::yuv444→rgb8",
                "rgb::resize",
                "rgb::antiring"
            ]
        );
        // 基础档：resize 登记（×ppp 由 frame.resize 注入）、antiring 不登记
        let base = build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &on(), Tier::Base).unwrap();
        assert_eq!(
            base.names(),
            [
                "csc::rgb8→yuv444",
                "yuv444::denoise[guided]",
                "yuv444::sharpen",
                "csc::yuv444→rgb8",
                "rgb::resize"
            ]
        );
        // raw 档：不放大、无 antiring
        let raw = build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &on(), Tier::Raw).unwrap();
        assert_eq!(
            raw.names(),
            ["csc::rgb8→yuv444", "yuv444::denoise[guided]", "yuv444::sharpen", "csc::yuv444→rgb8"]
        );
        // bilateral 分支
        let mut c = on();
        c.denoise.algo_str = "bilateral".into();
        assert!(
            build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &c, Tier::Full)
                .unwrap()
                .names()
                .contains(&"yuv444::denoise[bilateral]")
        );
        // 全关：Raw 档空 pipe（路由判据）；Base/Full 仍登记 resize（尺寸
        // 编排不受开关控制）
        assert!(build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &IspConfig::OFF, Tier::Raw).unwrap().is_empty());
        assert_eq!(
            build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &IspConfig::OFF, Tier::Base).unwrap().names(),
            ["rgb::resize"]
        );
        // 只开锐化关降噪：跳过 denoise
        let mut c = on();
        c.denoise.bypass = true;
        assert_eq!(
            build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &c, Tier::Full).unwrap().names(),
            ["csc::rgb8→yuv444", "yuv444::sharpen", "csc::yuv444→rgb8", "rgb::resize", "rgb::antiring"]
        );
        // 曲线关闭：antiring 无掩码 → 不登记
        let mut c = on();
        c.sharpen.white_edge_curve.clear();
        assert!(
            !build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &c, Tier::Full)
                .unwrap()
                .names()
                .contains(&"rgb::antiring")
        );
        // ccm 显式 bypass=false：登记在 resize 前（矩阵内容与登记正交）
        let mut c = on();
        c.ccm.bypass = false;
        c.ccm.matrix[0] = [1.1, 0.0, 0.0];
        assert_eq!(
            build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &c, Tier::Raw).unwrap().names(),
            ["csc::rgb8→yuv444", "yuv444::denoise[guided]", "yuv444::sharpen", "csc::yuv444→rgb8", "rgb::ccm"]
        );
        // Yuv444 出口：至 sharpen 止，无逆 CSC
        assert_eq!(
            build_pipe(PixelFormat::Rgb8, PixelFormat::Yuv444, &on(), Tier::Raw).unwrap().names(),
            ["csc::rgb8→yuv444", "yuv444::denoise[guided]", "yuv444::sharpen"]
        );
        // ---- 阶段 1：Bayer16 / Yuv420 / Yuv400 入口（Raw 档）----
        // Bayer16：demosaic → Rgb8 汇合点 → 正 CSC → denoise/sharpen → 逆 CSC
        assert_eq!(
            build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &on(), Tier::Raw).unwrap().names(),
            ["bayer::demosaic", "csc::rgb8→yuv444", "yuv444::denoise[guided]", "yuv444::sharpen", "csc::yuv444→rgb8"]
        );
        // Yuv420 / Yuv400：上采样后已在 Yuv444 域，直接进 denoise（省一次正 CSC）
        assert_eq!(
            build_pipe(PixelFormat::Yuv420, PixelFormat::Rgb8, &on(), Tier::Raw).unwrap().names(),
            ["csc::up420→444", "yuv444::denoise[guided]", "yuv444::sharpen", "csc::yuv444→rgb8"]
        );
        assert_eq!(
            build_pipe(PixelFormat::Yuv400, PixelFormat::Rgb8, &on(), Tier::Raw).unwrap().names(),
            ["csc::up400→444", "yuv444::denoise[guided]", "yuv444::sharpen", "csc::yuv444→rgb8"]
        );
        // 全关：结构站恒登记（能显示的前提），增强站全无
        assert_eq!(
            build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &IspConfig::OFF, Tier::Raw).unwrap().names(),
            ["bayer::demosaic"]
        );
        assert_eq!(
            build_pipe(PixelFormat::Yuv420, PixelFormat::Rgb8, &IspConfig::OFF, Tier::Raw).unwrap().names(),
            ["csc::up420→444", "csc::yuv444→rgb8"]
        );
        assert_eq!(
            build_pipe(PixelFormat::Yuv400, PixelFormat::Rgb8, &IspConfig::OFF, Tier::Raw).unwrap().names(),
            ["csc::up400→444", "csc::yuv444→rgb8"]
        );
        // Yuv444 出口：Bayer 经 demosaic + 正 CSC 至 sharpen 止；Yuv420 经 up 止
        assert_eq!(
            build_pipe(PixelFormat::Bayer16, PixelFormat::Yuv444, &on(), Tier::Raw).unwrap().names(),
            ["bayer::demosaic", "csc::rgb8→yuv444", "yuv444::denoise[guided]", "yuv444::sharpen"]
        );
        assert_eq!(
            build_pipe(PixelFormat::Yuv420, PixelFormat::Yuv444, &IspConfig::OFF, Tier::Raw).unwrap().names(),
            ["csc::up420→444"]
        );
        // Full 档：Bayer 入口完整链含 resize + antiring
        assert_eq!(
            build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &on(), Tier::Full).unwrap().names(),
            ["bayer::demosaic", "csc::rgb8→yuv444", "yuv444::denoise[guided]", "yuv444::sharpen", "csc::yuv444→rgb8", "rgb::resize", "rgb::antiring"]
        );
    }

    fn step_rgb(w: u32, h: u32, split: u32, lo: u8, hi: u8) -> plane::Rgb8 {
        let mut data = vec![0u8; (w * h * 3) as usize];
        for y in 0..h {
            for x in 0..w {
                let v = if x < split { lo } else { hi };
                let i = ((y * w + x) * 3) as usize;
                data[i..i + 3].copy_from_slice(&[v, v, v]);
            }
        }
        plane::Rgb8::new(w, h, data)
    }

    /// 全关 pipe：Rgb8 原样进出（路由判定 + 调用方无需特判）
    #[test]
    fn run_空pipe恒等() {
        let pipe = build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &IspConfig::OFF, Tier::Base).unwrap();
        let src = plane::Rgb8::new(2, 1, vec![1, 2, 3, 250, 128, 7]);
        let mut f = Frame::new(PixelData::Rgb8(src.clone()));
        pipe.run(&mut f, &IspConfig::OFF).unwrap();
        assert_eq!(f.take_px().into_rgb8().unwrap().data, src.data);
    }

    /// 全路径接线：垂直阶跃图开锐化后边缘像素与原图有差异（低侧压暗）
    #[test]
    fn run_全路径接线生效() {
        let src = step_rgb(64, 32, 32, 64, 192);
        let mut c = IspConfig::OFF;
        c.sharpen = SharpenConfig { bypass: false, amount: 0.6, sigma: 1.0, ..SharpenConfig::default() };
        let pipe = build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &c, Tier::Raw).unwrap();
        let mut f = Frame::new(PixelData::Rgb8(src.clone()));
        pipe.run(&mut f, &c).unwrap();
        let out = f.take_px().into_rgb8().unwrap();
        assert_eq!(out.data.len(), src.data.len());
        assert_ne!(out.data, src.data, "锐化开边缘像素应有差异");
        let lo = out.px((16 * 64 + 31) as usize);
        assert!(lo[0] < 64 && lo[1] < 64 && lo[2] < 64, "边缘低侧应压暗: {lo:?}");
    }

    /// denoise 独立于 sharpen：只开降噪对噪声图有平滑
    #[test]
    fn run_降噪独立生效() {
        let (w, h) = (32u32, 32u32);
        let mut data = vec![0u8; (w * h * 3) as usize];
        for y in 0..h {
            for x in 0..w {
                let n = ((x * 7 + y * 13) % 11) as i32 - 5;
                let v = (128 + n).clamp(0, 255) as u8;
                let i = ((y * w + x) * 3) as usize;
                data[i..i + 3].copy_from_slice(&[v, v, v]);
            }
        }
        let src = plane::Rgb8::new(w, h, data);
        let mut c = IspConfig::OFF;
        c.denoise = DenoiseConfig { bypass: false, guided_strength: 50.0, guided_radius: 2, ..DenoiseConfig::default() };
        let pipe = build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &c, Tier::Raw).unwrap();
        assert!(!pipe.is_empty());
        let mut f = Frame::new(PixelData::Rgb8(src.clone()));
        pipe.run(&mut f, &c).unwrap();
        assert_ne!(f.take_px().into_rgb8().unwrap().data, src.data, "锐化关时降噪仍应生效");
    }

    /// resize + antiring 端到端（含边车传递）：放大尺寸正确、边车消费、
    /// antiring 开/关输出有差异；基础档 antiring 不登记
    #[test]
    fn run_resize_antiring_边车传递() {
        let (w, h) = (16u32, 16u32);
        let mut data = vec![0u8; (w * h * 3) as usize];
        for y in 0..h {
            for x in 0..w {
                let v = if (4..12).contains(&x) && (4..12).contains(&y) { 255 } else { 128 };
                let i = ((y * w + x) * 3) as usize;
                data[i..i + 3].copy_from_slice(&[v, v, v]);
            }
        }
        let spec = ResizeSpec { factor: 4.0, cap: 8192, max_pixels: 100_000_000 };
        let cfg = on();
        let pipe = build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &cfg, Tier::Full).unwrap();
        let mut f = Frame::new(PixelData::Rgb8(plane::Rgb8::new(w, h, data)));
        f.resize = Some(spec);
        pipe.run(&mut f, &cfg).unwrap();
        let out = f.take_px().into_rgb8().unwrap();
        assert_eq!((out.w, out.h), (64, 64), "×4 放大");
        assert!(f.shoot_mask.is_none() && f.pre_resize.is_none(), "边车应被消费");
        // bypass antiring 输出不同（振铃未钳）
        let mut c2 = cfg.clone();
        c2.antiring.bypass = true;
        let pipe2 = build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &c2, Tier::Full).unwrap();
        let mut data_b = vec![0u8; (w * h * 3) as usize];
        for y in 0..h {
            for x in 0..w {
                let v = if (4..12).contains(&x) && (4..12).contains(&y) { 255 } else { 128 };
                let i = ((y * w + x) * 3) as usize;
                data_b[i..i + 3].copy_from_slice(&[v, v, v]);
            }
        }
        let mut f2 = Frame::new(PixelData::Rgb8(plane::Rgb8::new(w, h, data_b)));
        f2.resize = Some(spec);
        pipe2.run(&mut f2, &c2).unwrap();
        assert_ne!(out.data, f2.take_px().into_rgb8().unwrap().data, "antiring 开/关应有差异");
        // 基础档：antiring 不登记，resize 仍跑
        let base = build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &cfg, Tier::Base).unwrap();
        assert!(!base.names().contains(&"rgb::antiring"));
        let mut f3 = Frame::new(PixelData::Rgb8(plane::Rgb8::new(w, h, vec![128; (w * h * 3) as usize])));
        f3.resize = Some(spec);
        base.run(&mut f3, &cfg).unwrap();
        let o3 = f3.take_px().into_rgb8().unwrap();
        assert_eq!((o3.w, o3.h), (64, 64));
        // 无 resize 上下文：resize 站 run 期 skip，尺寸不变
        let mut f4 = Frame::new(PixelData::Rgb8(plane::Rgb8::new(w, h, vec![128; (w * h * 3) as usize])));
        base.run(&mut f4, &cfg).unwrap();
        let o4 = f4.take_px().into_rgb8().unwrap();
        assert_eq!((o4.w, o4.h), (16, 16), "无 spec 不放大");
    }

    /// 哈希敏感度（§23.9）：任一参数变更 → 哈希变；同参数 → 哈希同
    #[test]
    fn hash_key_参数敏感() {
        let base = on();
        assert_eq!(base.hash_key(), on().hash_key(), "同参数哈希稳定");
        for mutate in [
            |p: &mut IspConfig| p.sharpen.amount += 0.1,
            |p: &mut IspConfig| p.sharpen.sigma += 0.1,
            |p: &mut IspConfig| p.sharpen.white_edge_curve.clear(),
            |p: &mut IspConfig| p.sharpen.white_edge_gain += 1.0,
            |p: &mut IspConfig| p.sharpen.white_edge_dilate = 2,
            |p: &mut IspConfig| p.denoise.bypass = true,
            |p: &mut IspConfig| p.denoise.algo_str = "bilateral".into(),
            |p: &mut IspConfig| p.denoise.guided_strength += 1.0,
            |p: &mut IspConfig| p.denoise.guided_radius = 3,
            |p: &mut IspConfig| p.denoise.bilateral_strength += 1.0,
            |p: &mut IspConfig| p.antiring.bypass = true,
            |p: &mut IspConfig| p.ccm.bypass = false,
            |p: &mut IspConfig| p.ccm.matrix[1][1] = 1.05,
            |p: &mut IspConfig| p.ccm.offset[0] = 2.0,
        ] {
            let mut p = base.clone();
            mutate(&mut p);
            assert_ne!(p.hash_key(), base.hash_key(), "参数变更后哈希应变");
        }
        // debug dump 开关不影响像素 → 不进哈希
        let mut p = base.clone();
        p.sharpen.dump_y = true;
        assert_eq!(p.hash_key(), base.hash_key(), "dump 开关不应影响缓存键");
    }

    #[test]
    fn denoise_algo_解析回退() {
        assert_eq!(DenoiseAlgo::parse("guided"), (DenoiseAlgo::Guided, true));
        assert_eq!(DenoiseAlgo::parse(" Bilateral "), (DenoiseAlgo::Bilateral, true));
        assert_eq!(DenoiseAlgo::parse("nlmeans"), (DenoiseAlgo::Guided, false));
    }

    /// validate：非法算法名 / 曲线 → WARN 文案
    #[test]
    fn validate_非法值文案() {
        assert!(on().validate().is_empty());
        let mut c = on();
        c.denoise.algo_str = "nlmeans".into();
        c.sharpen.white_edge_curve = vec![(100.0, 0.5), (100.0, 0.4)];
        let v = c.validate();
        assert_eq!(v.len(), 2, "{v:?}");
    }

    /// RawIspParams 哈希敏感 + DemosaicAlgo 解析回退
    #[test]
    fn raw_isp_哈希与解析() {
        assert_eq!(DemosaicAlgo::parse("gradient"), (DemosaicAlgo::Gradient, true));
        assert_eq!(DemosaicAlgo::parse(" BILINEAR "), (DemosaicAlgo::Bilinear, true));
        assert_eq!(DemosaicAlgo::parse("malvar"), (DemosaicAlgo::Gradient, false));
        let a = RawIspParams::default();
        let mut b = a.clone();
        b.demosaic = DemosaicAlgo::Bilinear;
        assert_ne!(a.hash_key(), b.hash_key());
        assert_eq!(a.hash_key(), RawIspParams::default().hash_key());
    }

    /// 阶段 1 端到端：Bayer16 / Yuv420 / Yuv400 入口经 pipe 出 Rgb8，
    /// 全关配置下结构站直通语义正确（平坦场 → 恒灰、尺寸不变）
    #[test]
    fn run_四入口端到端() {
        use crate::isp::plane::{Bayer16, Cfa, Plane, Yuv400, Yuv420};
        // Bayer16 12bit 平坦场 2000 → 125 灰
        let b = Bayer16 { w: 16, h: 16, layout: Cfa::Rggb, bits: 12, data: Plane::new(16, 16, vec![2000; 256]) };
        let pipe = build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &IspConfig::OFF, Tier::Raw).unwrap();
        let mut f = Frame::new(PixelData::Bayer16(b));
        pipe.run(&mut f, &IspConfig::OFF).unwrap();
        let out = f.take_px().into_rgb8().unwrap();
        assert_eq!((out.w, out.h), (16, 16));
        assert!(out.data.chunks_exact(3).all(|c| c == [125, 125, 125]));
        // Yuv420 中性灰 (128,128,128) → 128 灰（经 up420 + 逆 CSC）
        let y = Yuv420 {
            w: 8,
            h: 8,
            y: Plane::new(8, 8, vec![128; 64]),
            u: Plane::new(4, 4, vec![128; 16]),
            v: Plane::new(4, 4, vec![128; 16]),
        };
        let pipe = build_pipe(PixelFormat::Yuv420, PixelFormat::Rgb8, &IspConfig::OFF, Tier::Raw).unwrap();
        let mut f = Frame::new(PixelData::Yuv420(y));
        pipe.run(&mut f, &IspConfig::OFF).unwrap();
        let out = f.take_px().into_rgb8().unwrap();
        assert!(out.data.chunks_exact(3).all(|c| c == [128, 128, 128]));
        // Yuv400 灰度梯度 → R=G=B=原值
        let g = Yuv400 { w: 16, h: 1, y: Plane::new(16, 1, (0..16).map(|i| i * 17).collect()) };
        let pipe = build_pipe(PixelFormat::Yuv400, PixelFormat::Rgb8, &IspConfig::OFF, Tier::Raw).unwrap();
        let mut f = Frame::new(PixelData::Yuv400(g));
        pipe.run(&mut f, &IspConfig::OFF).unwrap();
        let out = f.take_px().into_rgb8().unwrap();
        for i in 0..16 {
            let v = (i * 17) as u8;
            assert_eq!(out.px(i), [v, v, v]);
        }
    }
}
