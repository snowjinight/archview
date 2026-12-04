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
//!        ─→ [ccm] ─→ [gamma] ─→ [resize] ─→ [antiring] ─→ [contrast] ─→ Rgb8
//!   Bayer16 ─→ [blc] ─→ [awb] ─→ [wbc] ─→ [demosaic] ─→ （接入上行 Rgb8 链）
//!   ```
//! - **两次放大编排**（UI 层职责，算法层提供 [`Tier`]）：imgview 基础档
//!   `Tier::Base` 仅 resize(×ppp)——增强链不登记，保留原图风味（13 章
//!   「仅高清档」决议）；full 档 `Tier::Full` 从原图重跑完整链
//!   denoise→sharpen→resize(×ppp×3)→antiring。raw 软解 `Tier::Raw` 不放大
//!   （resize 站不登记）；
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

pub use bayer::awb::{Awb, AwbConfig};
pub use bayer::black_level::{BlackLevel, BlackLevelConfig};
pub use bayer::demosaic::{Demosaic, DemosaicConfig};
pub use bayer::wbc::{Wbc, WbcConfig};
pub use plane::{PixelData, PixelFormat, Plane};
pub use rgb::antiring::{Antiring, AntiringConfig};
pub use rgb::ccm::{Ccm, CcmConfig};
pub use rgb::contrast::Contrast;
pub use rgb::gamma::{Gamma, GammaConfig};
pub use rgb::resize::{resize_rgb8, Resize};
pub use yuv444::denoise_bilateral::Bilateral;
pub use yuv444::denoise_guided::Guided;
pub use yuv444::sharpen::{set_dump_dir, Sharpen, SharpenConfig};

use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// 去马赛克算法（`[isp.demosaic] algo`）：config 值 "bilinear" / "gradient"
///（大小写不敏感）。**空串 / 非法值回退 gradient**（非法值由
/// `IspConfig::validate` 加载期 WARN，与 denoise.algo 同口径：配置错误
/// 不阻断整份 config 加载）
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
    #[serde(deserialize_with = "crate::config::de_bool")]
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
/// 共用同一份。所有影响像素的字段参与 [`hash_key`]（§23.9 缓存键）。
///
/// Bayer 域四站（demosaic / blc / awb / wbc）是 isp 层标准算法模块（用户
/// 决议 2026-12-02），与 denoise / sharpen 平级、各自独立 config struct
/// 定义在站文件里；**与 `[[raw.demux]]` 预设无关**——预设只管容器解析
/// （pixfmt / 宽高 / fps / bit_shift），不承载任何算法参数。四站只在
/// Bayer16 入口的 pipe 里消费，imgview 图片路径不经过
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IspConfig {
    /// RAW dump 是否走 ISP 软解管线（`[isp]` 顶层总开关，决议 #27）：
    /// false = 全部 RAW（含 bayer）回 mpv rawvideo 现状路径（bayer 即伪色
    /// 直读）——用户切换 ISP on/off 对比效果的总闸；true = 命中预设 &&
    /// soft_decodable && ≤ raw_max_pixels 的 RAW 走软解（Tier::Raw）。
    /// imgview 图片路径不受此键影响
    #[serde(deserialize_with = "crate::config::de_bool")]
    pub raw_pipe: bool,
    /// 去马赛克站 `[isp.demosaic]`
    pub demosaic: DemosaicConfig,
    /// 黑电平站 `[isp.blc]`
    pub blc: BlackLevelConfig,
    /// 自动白平衡站 `[isp.awb]`
    pub awb: AwbConfig,
    /// 白平衡校正站 `[isp.wbc]`
    pub wbc: WbcConfig,
    pub sharpen: SharpenConfig,
    pub denoise: DenoiseConfig,
    pub antiring: AntiringConfig,
    pub ccm: CcmConfig,
    /// gamma 亮度调节站 `[isp.gamma]`（RGB 域，contrast 前）
    pub gamma: GammaConfig,
    /// 软解分辨率上限（像素数，默认 24M）：超过走 mpv（阶段 2 路由用）
    pub raw_max_pixels: u64,
}

impl Default for IspConfig {
    fn default() -> Self {
        Self {
            raw_pipe: true,
            demosaic: DemosaicConfig::default(),
            blc: BlackLevelConfig::default(),
            awb: AwbConfig::default(),
            wbc: WbcConfig::default(),
            sharpen: SharpenConfig::default(),
            denoise: DenoiseConfig::default(),
            antiring: AntiringConfig::default(),
            ccm: CcmConfig::default(),
            gamma: GammaConfig::default(),
            raw_max_pixels: 24_000_000,
        }
    }
}

impl IspConfig {
    /// 全关档（零增强 / 测试用）：各增强站显式 bypass；转域站（csc）无
    /// config、按入口自动启用；resize 按档位登记（尺寸编排不受开关控制，
    /// [`Tier::Raw`] 除外）。Bayer 域四站保留登记：demosaic 转域必需、
    /// blc / wbc 默认即恒等（0 / 1.0，便于 BLC 推荐日志与 WBC 边车透传）
    pub const OFF: Self = Self {
        raw_pipe: false,
        demosaic: DemosaicConfig { bypass: false, algo_str: String::new() },
        blc: BlackLevelConfig { bypass: false, black_level: 0, auto_blc: false },
        awb: AwbConfig { bypass: true },
        wbc: WbcConfig { bypass: false, rgain: 1.0, bgain: 1.0 },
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
        gamma: GammaConfig { bypass: false, gamma: 1.0 },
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
    /// 任一参数变更 → 哈希变（config 热重载后旧纹理按哈希陈旧）。
    /// `raw_pipe` 本身是路由开关，但它决定软解 pipe 的 tier（决议 #37：
    /// false = Tier::Hist 最小通路）→ 像素产物随其变化，必须入哈希——
    /// 否则热重载切换后对比模式帧表按旧哈希命中，残留全量 pipe 产物
    pub fn hash_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.raw_pipe.hash(&mut h);
        self.sharpen.hash_key().hash(&mut h);
        self.denoise.bypass.hash(&mut h);
        self.denoise.algo_str.hash(&mut h);
        self.denoise.bilateral_strength.to_bits().hash(&mut h);
        self.denoise.guided_strength.to_bits().hash(&mut h);
        self.denoise.guided_radius.hash(&mut h);
        self.antiring.bypass.hash(&mut h);
        self.ccm.hash_key().hash(&mut h);
        self.gamma.hash_key().hash(&mut h);
        self.demosaic.hash_key().hash(&mut h);
        self.blc.hash_key().hash(&mut h);
        self.awb.hash_key().hash(&mut h);
        self.wbc.hash_key().hash(&mut h);
        h.finish()
    }

    /// 非法值校验：返回 WARN 文案列表（空 = 全部合法）。曲线/算法名解析
    /// 时回退默认，这里只负责让用户知道
    pub fn validate(&self) -> Vec<String> {
        let mut v = Vec::new();
        if let Some(w) = self.sharpen.validate() {
            v.push(w);
        }
        if !self.demosaic.bypass && !DemosaicAlgo::parse(&self.demosaic.algo_str).1 {
            v.push(format!(
                "[isp.demosaic] algo = {:?} 无效（仅 bilinear/gradient），回退 gradient",
                self.demosaic.algo_str
            ));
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
    /// mpv 播放路径直方图旁路（决议 #36）+ raw_pipe=0 时对比模式软解
    /// （决议 #37）共用的**最小通路**：mpv 画面是原始数据直出、未经 ISP
    /// 增强，直方图/对比栏必须与所见同源——仅格式转换结构站 + contrast，
    /// 增强站（denoise/sharpen/ccm/gamma）与 resize/antiring 全部 bypass
    Hist,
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
    /// black_level 站产出：实际施加的 BLC `[Gr, R, B, Gb]`（存储原值单位；
    /// None = 未配置 black_level，不扣）
    pub black_level: Option<[u32; 4]>,
    /// black_level 站产出：全帧 1% 分位估计（Pipe::run 拼进 INFO 推荐给用户）
    pub blc_estimate: Option<[u32; 4]>,
    /// awb 站产出 → wbc 站消费：灰世界逐帧增益 `[r, g, b]`（f32；None = AWB 关）
    pub awb_gains: Option<[f32; 3]>,
    /// wbc 站产出：最终施加增益 Q16 定点 `[R, G, B]`（65536 = ×1）
    pub wb_gains: Option<[u32; 3]>,
}

impl Frame {
    pub fn new(px: PixelData) -> Self {
        Self {
            px,
            shoot_mask: None,
            pre_resize: None,
            resize: None,
            contrast_lut: None,
            black_level: None,
            blc_estimate: None,
            awb_gains: None,
            wb_gains: None,
        }
    }

    pub fn format(&self) -> PixelFormat {
        self.px.format()
    }

    /// 当前帧尺寸（pipe API 通用访问器，算法站按需取用）
    #[allow(dead_code)]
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
    /// build 期被 bypass 的站名（日志用：pipe 每次运行报一次全站去留）
    bypassed: Arc<[&'static str]>,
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

    /// 过滤后站数（通用访问器）
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.stages.len()
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.stages.iter().map(|s| s.name()).collect()
    }

    /// build 期 bypass 的站名（日志 / 测试快照用；非 test 构建仅 `run` 内部
    /// 读字段，此访问器供测试与日志口径对账——暂留）
    #[allow(dead_code)]
    pub fn bypassed(&self) -> &[&'static str] {
        &self.bypassed
    }

    /// pipe 装配档位（调用方按档位解释输出，通用访问器）
    #[allow(dead_code)]
    pub fn tier(&self) -> Tier {
        self.tier
    }

    /// 顺序执行：每站先查运行期 skip（含边车数据依赖），格式不符 = 组装
    /// 缺陷（debug_assert + Err 双保险）。调用方在 `frame.resize` /
    /// `frame.contrast_lut` 填好调用上下文后传入。
    ///
    /// **日志口径（用户决议 2026-12-02）**：每次运行 INFO 一行报全站去留
    /// （登记 / build 期 bypass / run 期 skip），每个登记站执行完 INFO 一行
    /// 耗时；站内细节 DEBUG。raw 软解逐帧翻页时每帧一组——用户要的是
    /// "看日志知道每个模块有没有跑、花了多久"
    pub fn run(&self, frame: &mut Frame, cfg: &IspConfig) -> Result<(), String> {
        debug_assert_eq!(frame.format(), self.entry, "入口格式不符");
        let t_all = std::time::Instant::now();
        // 第一趟：只判 skip，不执行（日志先把全站去留一次报全）
        let skipped: Vec<&'static str> = self
            .stages
            .iter()
            .filter(|s| s.skip(frame))
            .map(|s| s.name())
            .collect();
        let active: Vec<&'static str> = self
            .stages
            .iter()
            .map(|s| s.name())
            .filter(|n| !skipped.contains(n))
            .collect();
        tracing::info!(
            "[isp] {:?}→{:?} {:?} {}×{}：登记 [{}]{}{}",
            self.entry,
            self.exit,
            self.tier,
            frame.size().0,
            frame.size().1,
            active.join(" → "),
            if skipped.is_empty() { String::new() } else { format!(" ｜ run 期 skip [{}]", skipped.join(", ")) },
            if self.bypassed.is_empty() { String::new() } else { format!(" ｜ bypass [{}]", self.bypassed.join(", ")) },
        );
        for s in self.stages.iter() {
            if s.skip(frame) {
                tracing::debug!("[isp]   {} skip（前级数据缺失）", s.name());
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
            let t = std::time::Instant::now();
            s.run(frame, cfg)?;
            let us = t.elapsed().as_micros();
            tracing::info!(
                "[isp]   {} {:.1}ms{}",
                s.name(),
                us as f64 / 1000.0,
                stage_detail(s.name(), frame, cfg),
            );
            debug_assert_eq!(frame.format(), s.output(), "站 {} 输出格式声明不符", s.name());
        }
        tracing::info!("[isp]   合计 {:.1}ms", t_all.elapsed().as_secs_f64() * 1000.0);
        debug_assert_eq!(frame.format(), self.exit, "出口格式不符");
        Ok(())
    }
}

/// 站产出的边车摘录（拼进该站 INFO 行，省一行单独 debug）
fn stage_detail(name: &str, frame: &Frame, cfg: &IspConfig) -> String {
    match name {
        "bayer::black_level" => {
            let est = frame
                .blc_estimate
                .map(|e| format!("Gr/R/B/Gb={}/{}/{}/{}", e[0], e[1], e[2], e[3]))
                .unwrap_or_default();
            if cfg.blc.auto_blc {
                let ob = frame.black_level.unwrap_or([0; 4]);
                format!("  BLC 自动 per-CFA Gr/R/B/Gb={}/{}/{}/{}", ob[0], ob[1], ob[2], ob[3])
            } else if cfg.blc.black_level == 0 {
                format!("  BLC 未配置（不扣），估计 {est}——推荐填入 [isp.blc] black_level")
            } else {
                format!("  BLC 扣 {} 估计 {est}", cfg.blc.black_level)
            }
        }
        "bayer::awb" => frame
            .awb_gains
            .map(|g| format!("  AWB rgain={:.3} bgain={:.3}", g[0], g[2]))
            .unwrap_or_default(),
        "bayer::wbc" => frame
            .wb_gains
            .map(|g| format!("  rgain={:.3} bgain={:.3}", g[0] as f64 / 65536.0, g[2] as f64 / 65536.0))
            .unwrap_or_default(),
        "bayer::demosaic" => format!("  {:#?}", cfg.demosaic.algo()),
        _ => String::new(),
    }
}

/// 固定拓扑（§23.3.3，不开放配置）。`build_pipe(entry, exit, cfg, tier)` 取
/// entry→exit 路径上的站并过滤 build 期 bypass 站。四入口：
///
/// ```text
/// Bayer16 ─→ [black_level] ─→ [awb] ─→ [wbc] ─→ [demosaic] ──→ Rgb8 ─┐
/// Rgb8 ──────────────────────────────────────────────────────────→ ─┤
///                                                                   │ (yuv 算法要跑才转)
/// Yuv420 ─→ [up420→444] ─────────────────────────────────→ Yuv444 ←─┤
/// Yuv400 ─→ [up400→444] ─────────────────────────────────→ Yuv444   │
///                                                                   ▼
///                   Yuv444 ─→ [denoise] ─→ [sharpen] ─→ [csc: yuv444→rgb8]
///                                                                   │
///                   Rgb8 ─→ [ccm] ─→ [gamma] ─→ [resize] ─→ [antiring] ─→ Rgb8（出口）
/// ```
///
/// Bayer 入口四站在 Bayer16 域**原地改写或只产边车**，顺序固定：先扣黑
/// 电平（AWB 的灰世界统计必须在扣完 OB 的数据上算，否则底噪被当成"灰色"
/// 拉低增益），再 AWB 统计增益，再 WBC 施加（23.6.3），最后 demosaic 转域。
/// 四站都是 `[isp.blc]` / `[isp.awb]` / `[isp.wbc]` / `[isp.demosaic]` 标准
/// 算法模块，build 期 `bypass` 过滤（AWB 登记时 WBC 强制登记——边车要有
/// 消费者）；demosaic `bypass = true` 时 build 报错（Bayer16 入口不插值无法
/// 出 Rgb8；对照效果切 algo）。
/// up420 / up400 结构站恒登记；增强站按 `[isp.*]` bypass 独立过滤，
/// 被过滤的站名进 [`Pipe::bypassed`] 供日志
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
    // 登记或记 bypass（增强站统一入口）
    fn gate(
        stages: &mut Vec<Box<dyn Stage>>,
        bypassed: &mut Vec<&'static str>,
        s: Box<dyn Stage>,
        cfg: &IspConfig,
        tier: Tier,
    ) {
        if s.bypass(cfg, tier) {
            bypassed.push(s.name());
        } else {
            push(stages, s);
        }
    }
    let mut stages: Vec<Box<dyn Stage>> = Vec::new();
    let mut bypassed: Vec<&'static str> = Vec::new();
    // 决议 #36（直方图档）：增强链只留结构站 + contrast。denoise/sharpen
    // 的档位判定归一成 Base（Base 档增强站全 bypass，语义完全吻合）；
    // ccm/gamma 是纯 config 开关无档位判定，单独短路；resize/antiring
    // 的 bypass 各自排除 Hist
    let hist_mode = tier == Tier::Hist;
    let enhance_tier = if hist_mode { Tier::Base } else { tier };
    // ---- 入口转域：四种 dump 格式各自的结构站 ----
    let mut cur = entry;
    match entry {
        PixelFormat::Rgb8 | PixelFormat::Yuv444 => {}
        PixelFormat::Bayer16 => {
            // hist 档（决议 #36/#37）最小通路与 mpv 直出同源：BLC/AWB/WBC
            // 是像素校正算法（mpv rawvideo 直出画面未经这些处理），build 期
            // 强制 bypass——只留 demosaic 转域结构站（Bayer16 → Rgb8 必需）
            if hist_mode {
                bypassed.push(BlackLevel.name());
                bypassed.push(Awb.name());
                bypassed.push(Wbc.name());
            } else {
                gate(&mut stages, &mut bypassed, Box::new(BlackLevel), cfg, tier);
                gate(&mut stages, &mut bypassed, Box::new(Awb), cfg, tier);
                gate(&mut stages, &mut bypassed, Box::new(Wbc), cfg, tier);
            }
            gate(&mut stages, &mut bypassed, Box::new(Demosaic), cfg, tier);
            if cfg.demosaic.bypass {
                return Err("[isp.demosaic] bypass = true：Bayer16 入口没有去马赛克站无法转到 Rgb8，该站不能 bypass（对照效果请切 algo = \"bilinear\"）".into());
            }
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
    let has_yuv_algo =
        !denoise.bypass(cfg, enhance_tier) || !sharpen.bypass(cfg, enhance_tier);
    let yuv_needed = has_yuv_algo || exit == PixelFormat::Yuv444;
    if cur == PixelFormat::Rgb8 && yuv_needed {
        push(&mut stages, Box::new(csc::rgb8_to_yuv444::Rgb8ToYuv444));
        cur = PixelFormat::Yuv444;
    }
    if cur == PixelFormat::Yuv444 {
        gate(&mut stages, &mut bypassed, denoise, cfg, enhance_tier);
        gate(&mut stages, &mut bypassed, sharpen, cfg, enhance_tier);
    }
    if exit == PixelFormat::Yuv444 {
        return Ok(Pipe { entry, exit, tier, stages: stages.into(), bypassed: bypassed.into() });
    }
    if cur == PixelFormat::Yuv444 {
        push(&mut stages, Box::new(csc::yuv444_to_rgb8::Yuv444ToRgb8));
    }
    // ---- rgb 域：ccm → gamma → resize → antiring → contrast ----
    // hist 档：ccm/gamma 强制 bypass（纯 config 开关，无档位判定可借用）
    if hist_mode {
        bypassed.push(Ccm.name());
        bypassed.push(Gamma.name());
    } else {
        gate(&mut stages, &mut bypassed, Box::new(Ccm), cfg, tier);
        gate(&mut stages, &mut bypassed, Box::new(Gamma), cfg, tier);
    }
    gate(&mut stages, &mut bypassed, Box::new(Resize), cfg, tier);
    gate(&mut stages, &mut bypassed, Box::new(Antiring), cfg, tier);
    gate(&mut stages, &mut bypassed, Box::new(Contrast), cfg, tier);
    Ok(Pipe { entry, exit, tier, stages: stages.into(), bypassed: bypassed.into() })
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
                "rgb::antiring",
                "rgb::contrast"
            ]
        );
        // 基础档：增强链不登记（13 章「仅高清档」决议，翻页保留原图风味），
        // resize 登记（×ppp 由 frame.resize 注入）
        let base = build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &on(), Tier::Base).unwrap();
        assert_eq!(base.names(), ["rgb::resize", "rgb::contrast"]);
        // raw 档：不放大、无 antiring
        let raw = build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &on(), Tier::Raw).unwrap();
        assert_eq!(
            raw.names(),
            ["csc::rgb8→yuv444", "yuv444::denoise[guided]", "yuv444::sharpen", "csc::yuv444→rgb8", "rgb::contrast"]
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
        // 全关：Raw 档仅剩常驻 contrast（路由判据已改 [isp] raw_pipe 总闸，
        // 决议 #27/#35）；Base/Full 仍登记 resize（尺寸编排不受开关控制）
        assert_eq!(
            build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &IspConfig::OFF, Tier::Raw).unwrap().names(),
            ["rgb::contrast"]
        );
        assert_eq!(
            build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &IspConfig::OFF, Tier::Base).unwrap().names(),
            ["rgb::resize", "rgb::contrast"]
        );
        // 只开锐化关降噪：跳过 denoise
        let mut c = on();
        c.denoise.bypass = true;
        assert_eq!(
            build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &c, Tier::Full).unwrap().names(),
            ["csc::rgb8→yuv444", "yuv444::sharpen", "csc::yuv444→rgb8", "rgb::resize", "rgb::antiring", "rgb::contrast"]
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
            ["csc::rgb8→yuv444", "yuv444::denoise[guided]", "yuv444::sharpen", "csc::yuv444→rgb8", "rgb::ccm", "rgb::contrast"]
        );
        // gamma 显式 γ≠1：登记在 ccm 后 resize 前；γ=1 默认进 bypassed
        let mut c = on();
        c.gamma.gamma = 2.2;
        let p = build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &c, Tier::Full).unwrap();
        assert_eq!(
            p.names(),
            ["csc::rgb8→yuv444", "yuv444::denoise[guided]", "yuv444::sharpen", "csc::yuv444→rgb8", "rgb::gamma", "rgb::resize", "rgb::antiring", "rgb::contrast"]
        );
        assert!(!p.bypassed().contains(&"rgb::gamma"));
        let p = build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, &on(), Tier::Raw).unwrap();
        assert!(p.bypassed().contains(&"rgb::gamma"), "γ=1 默认不登记");
        // Yuv444 出口：至 sharpen 止，无逆 CSC
        assert_eq!(
            build_pipe(PixelFormat::Rgb8, PixelFormat::Yuv444, &on(), Tier::Raw).unwrap().names(),
            ["csc::rgb8→yuv444", "yuv444::denoise[guided]", "yuv444::sharpen"]
        );
        // ---- 阶段 1：Bayer16 / Yuv420 / Yuv400 入口（Raw 档）----
        // Bayer16 默认（AWB bypass）：blc → wbc → demosaic → Rgb8 汇合点 → 正 CSC
        // → denoise/sharpen → 逆 CSC；AWB 进 bypassed
        let p = build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &on(), Tier::Raw).unwrap();
        assert_eq!(
            p.names(),
            ["bayer::black_level", "bayer::wbc", "bayer::demosaic", "csc::rgb8→yuv444", "yuv444::denoise[guided]", "yuv444::sharpen", "csc::yuv444→rgb8", "rgb::contrast"]
        );
        assert_eq!(p.bypassed(), ["bayer::awb", "rgb::ccm", "rgb::gamma", "rgb::resize", "rgb::antiring"]);
        // AWB 开（bypass=false）：awb 登记、WBC 消费边车
        let mut awb_on = on();
        awb_on.awb.bypass = false;
        assert_eq!(
            build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &awb_on, Tier::Raw).unwrap().names(),
            ["bayer::black_level", "bayer::awb", "bayer::wbc", "bayer::demosaic", "csc::rgb8→yuv444", "yuv444::denoise[guided]", "yuv444::sharpen", "csc::yuv444→rgb8", "rgb::contrast"]
        );
        // WBC 显式 bypass 但 AWB 开：WBC 强制登记（边车要有消费者）
        let mut wbc_off = awb_on.clone();
        wbc_off.wbc.bypass = true;
        let p = build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &wbc_off, Tier::Raw).unwrap();
        assert!(p.names().contains(&"bayer::wbc") && !p.bypassed().contains(&"bayer::wbc"));
        // BLC 显式 bypass：不登记、不算估计
        let mut blc_off = on();
        blc_off.blc.bypass = true;
        let p = build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &blc_off, Tier::Raw).unwrap();
        assert!(!p.names().contains(&"bayer::black_level"));
        assert!(p.bypassed().contains(&"bayer::black_level"));
        // Yuv420 / Yuv400：上采样后已在 Yuv444 域，直接进 denoise（省一次正 CSC）
        assert_eq!(
            build_pipe(PixelFormat::Yuv420, PixelFormat::Rgb8, &on(), Tier::Raw).unwrap().names(),
            ["csc::up420→444", "yuv444::denoise[guided]", "yuv444::sharpen", "csc::yuv444→rgb8", "rgb::contrast"]
        );
        assert_eq!(
            build_pipe(PixelFormat::Yuv400, PixelFormat::Rgb8, &on(), Tier::Raw).unwrap().names(),
            ["csc::up400→444", "yuv444::denoise[guided]", "yuv444::sharpen", "csc::yuv444→rgb8", "rgb::contrast"]
        );
        // 全关：结构站恒登记（能显示的前提），增强站全无——bypass 站名进
        // bypassed（denoise/sharpen 在 Rgb8 汇合点因无 Y 域算法根本不在路径上）
        let p = build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &IspConfig::OFF, Tier::Raw).unwrap();
        assert_eq!(p.names(), ["bayer::black_level", "bayer::wbc", "bayer::demosaic", "rgb::contrast"]);
        assert_eq!(p.bypassed(), ["bayer::awb", "rgb::ccm", "rgb::gamma", "rgb::resize", "rgb::antiring"]);
        assert_eq!(
            build_pipe(PixelFormat::Yuv420, PixelFormat::Rgb8, &IspConfig::OFF, Tier::Raw).unwrap().names(),
            ["csc::up420→444", "csc::yuv444→rgb8", "rgb::contrast"]
        );
        assert_eq!(
            build_pipe(PixelFormat::Yuv400, PixelFormat::Rgb8, &IspConfig::OFF, Tier::Raw).unwrap().names(),
            ["csc::up400→444", "csc::yuv444→rgb8", "rgb::contrast"]
        );
        // Yuv444 出口：Bayer 经 demosaic + 正 CSC 至 sharpen 止；Yuv420 经 up 止
        assert_eq!(
            build_pipe(PixelFormat::Bayer16, PixelFormat::Yuv444, &on(), Tier::Raw).unwrap().names(),
            ["bayer::black_level", "bayer::wbc", "bayer::demosaic", "csc::rgb8→yuv444", "yuv444::denoise[guided]", "yuv444::sharpen"]
        );
        assert_eq!(
            build_pipe(PixelFormat::Yuv420, PixelFormat::Yuv444, &IspConfig::OFF, Tier::Raw).unwrap().names(),
            ["csc::up420→444"]
        );
        // Full 档：Bayer 入口完整链含 resize + antiring
        assert_eq!(
            build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &on(), Tier::Full).unwrap().names(),
            ["bayer::black_level", "bayer::wbc", "bayer::demosaic", "csc::rgb8→yuv444", "yuv444::denoise[guided]", "yuv444::sharpen", "csc::yuv444→rgb8", "rgb::resize", "rgb::antiring", "rgb::contrast"]
        );
        // hist 档（决议 #36/#37）：最小通路与 mpv 直出同源——Bayer 域只留
        // demosaic 转域结构站，BLC/AWB/WBC 像素校正强制 bypass（即使
        // auto_blc / AWB 开着也不登记，raw_pipe=0 对比软解共用本档）
        let mut 校正全开 = on();
        校正全开.awb.bypass = false;
        校正全开.blc.auto_blc = true;
        let p = build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &校正全开, Tier::Hist).unwrap();
        assert_eq!(p.names(), ["bayer::demosaic", "rgb::contrast"]);
        assert_eq!(p.bypassed(), ["bayer::black_level", "bayer::awb", "bayer::wbc", "rgb::ccm", "rgb::gamma", "rgb::resize", "rgb::antiring"]);
        // 对照：Raw 档同配置 BLC/AWB/WBC 正常登记
        let p = build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, &校正全开, Tier::Raw).unwrap();
        assert_eq!(p.names()[..4], ["bayer::black_level", "bayer::awb", "bayer::wbc", "bayer::demosaic"]);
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
            |p: &mut IspConfig| p.gamma.gamma = 2.2,
            |p: &mut IspConfig| p.gamma.bypass = true,
            |p: &mut IspConfig| p.blc.bypass = true,
            |p: &mut IspConfig| p.blc.black_level = 60,
            |p: &mut IspConfig| p.blc.auto_blc = true,
            |p: &mut IspConfig| p.awb.bypass = false,
            |p: &mut IspConfig| p.wbc.bypass = true,
            |p: &mut IspConfig| p.wbc.rgain = 1.5,
            |p: &mut IspConfig| p.wbc.bgain = 1.5,
            |p: &mut IspConfig| p.demosaic.algo_str = "bilinear".into(),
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

    /// DemosaicAlgo 解析回退 + `[isp.*]` Bayer 域四站哈希敏感（全字段）
    #[test]
    fn demosaic_解析与bayer哈希() {
        assert_eq!(DemosaicAlgo::parse("gradient"), (DemosaicAlgo::Gradient, true));
        assert_eq!(DemosaicAlgo::parse(" BILINEAR "), (DemosaicAlgo::Bilinear, true));
        assert_eq!(DemosaicAlgo::parse("malvar"), (DemosaicAlgo::Gradient, false));
        assert_eq!(DemosaicAlgo::parse(""), (DemosaicAlgo::Gradient, false));
        let base = IspConfig::default();
        assert_eq!(base.hash_key(), IspConfig::default().hash_key());
        let mut c = base.clone();
        c.demosaic.algo_str = "bilinear".into();
        assert_ne!(c.hash_key(), base.hash_key(), "demosaic algo 应进哈希");
        let mut c = base.clone();
        c.blc.black_level = 60;
        assert_ne!(c.hash_key(), base.hash_key(), "blc 应进哈希");
        let mut c = base.clone();
        c.awb.bypass = false;
        assert_ne!(c.hash_key(), base.hash_key(), "awb 应进哈希");
        let mut c = base.clone();
        c.wbc.rgain = 1.41;
        assert_ne!(c.hash_key(), base.hash_key(), "wbc rgain 应进哈希");
        let mut c = base.clone();
        c.wbc.bgain = 1.65;
        assert_ne!(c.hash_key(), base.hash_key(), "wbc bgain 应进哈希");
    }

    /// 阶段 1 端到端：Bayer16 / Yuv420 / Yuv400 入口经 pipe 出 Rgb8，
    /// 全关配置下结构站直通语义正确（平坦场 → 恒灰、尺寸不变）。
    /// `IspConfig::OFF` 下 BLC 不扣（black_level 0）/ AWB bypass / WBC 恒等即直通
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
        // 默认：BLC 不扣（black_level None）、AWB 关（awb_gains None）、WBC 恒等边车
        assert!(f.black_level.is_none() && f.blc_estimate.is_some() && f.awb_gains.is_none());
        assert_eq!(f.wb_gains, Some([65536, 65536, 65536]));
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

    /// bayer 全链路：模拟 cmodel dump——四相位底噪 ~60、通道均值 R=788
    /// G=1108 B=672，叠确定性噪声。三场景（`[isp.blc]` / `[isp.awb]` /
    /// `[isp.wbc]` 子节驱动，pipe 按场景重建——bypass 是 build 期判定）：
    /// ① 默认（BLC 不扣 / AWB bypass / 增益恒等）：像素直通出偏绿（R<G>B），
    ///    `blc_estimate` 给推荐值，`wb_gains` 恒等；
    /// ② `[isp.awb] bypass = false`：AWB 灰世界接管 WBC（用户 rgain/bgain=9
    ///    被忽略），RGB 中性（三通道均值差 ≤ 2/255）；
    /// ③ 手动 BLC + 手动 WBC：配置值直接作用（60 扣、1.405/1.663 拉中性）
    #[test]
    fn run_bayer_黑电平与白平衡链路() {
        use crate::isp::plane::{Bayer16, Cfa, Plane};
        let (w, h) = (64u32, 64u32);
        // PxType: Gr R B Gb。信号 = 底噪 + 通道响应（与真实 dump 四相位均值同比例）
        let signal = [1044u32, 728, 610, 1042];
        let noise = [64u32, 60, 62, 64];
        let mk = || {
            let mut data = Vec::with_capacity((w * h) as usize);
            for y in 0..h {
                for x in 0..w {
                    let pt = Cfa::Rggb.px_type(x as usize, y as usize) as usize;
                    let n = ((x * 7 + y * 13) % 23) as u32;
                    data.push((noise[pt] + signal[pt] + n) as u16);
                }
            }
            Bayer16 { w, h, layout: Cfa::Rggb, bits: 12, data: Plane::new(w, h, data) }
        };
        let run = |c: &IspConfig| -> (Frame, (u64, u64, u64)) {
            let pipe = build_pipe(PixelFormat::Bayer16, PixelFormat::Rgb8, c, Tier::Raw).unwrap();
            let mut f = Frame::new(PixelData::Bayer16(mk()));
            pipe.run(&mut f, c).unwrap();
            let rgb = f.take_px().into_rgb8().unwrap();
            let (mut r, mut g, mut b) = (0u64, 0u64, 0u64);
            for i in 0..(w * h) as usize {
                let p = rgb.px(i);
                r += p[0] as u64;
                g += p[1] as u64;
                b += p[2] as u64;
            }
            let n = u64::from(w * h);
            (f, (r / n, g / n, b / n))
        };
        // ① 默认：不扣、不校正——偏绿；估计值进边车
        let (f, (r, g, b)) = run(&IspConfig::default());
        assert!(f.black_level.is_none(), "默认不扣");
        let est = f.blc_estimate.expect("估计值应进边车");
        for pt in 0..4 {
            let lo = noise[pt] + signal[pt];
            assert!(est[pt] <= lo + 22 && est[pt] + 16 > lo, "pt{pt} est={est:?} lo={lo}");
        }
        assert!(f.awb_gains.is_none() && f.wb_gains == Some([65536; 3]));
        assert!(r < g && b < g, "默认应偏绿: R={r} G={g} B={b}");
        // ② AWB 开：接管 WBC（手动 rgain/bgain=9 无效），RGB 中性
        let mut c = IspConfig::default();
        c.awb.bypass = false;
        c.wbc.rgain = 9.0;
        c.wbc.bgain = 9.0;
        let (f, (r, g, b)) = run(&c);
        assert!(f.awb_gains.is_none(), "边车已被 WBC 消费");
        let gains = f.wb_gains.expect("WBC 应产边车");
        let gr = gains[0] as f64 / 65536.0;
        let gb = gains[2] as f64 / 65536.0;
        // (64+1044+11)/(60+728+11) ≈ 1.405；(1119)/(673) ≈ 1.663
        assert!((gr - 1.40).abs() < 0.03 && (gb - 1.66).abs() < 0.03, "gains {gr}/{gb}");
        assert!(
            r.abs_diff(g) <= 2 && b.abs_diff(g) <= 2,
            "AWB 后 RGB 应中性: R={r} G={g} B={b}"
        );
        // ③ 手动 BLC + 手动 WBC：配置值直接作用
        let mut c = IspConfig::default();
        c.blc.black_level = 60;
        c.wbc.rgain = 1.405;
        c.wbc.bgain = 1.663;
        let (f, (r, g, b)) = run(&c);
        assert_eq!(f.black_level, Some([60; 4]));
        assert!(r.abs_diff(g) <= 3 && b.abs_diff(g) <= 3, "手动后 RGB 应中性: R={r} G={g} B={b}");
    }
}
