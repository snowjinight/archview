//! 图片纹理直显服务（doc/架构设计/13_渲染架构迁移.md §13.4 第 1-4 步）：
//! 静态图与动图（gif / webp 动画）均不再经 mpv，后台线程 image crate 解码
//! → egui 纹理 → UV 变换绘制；动图按帧延迟定时 repaint 逐帧播放。
//!
//! 数据流：`App::play` 路由判定（[`wants_texture`]）→ [`ImageService::request`]
//! spawn 解码线程（zip/dir 用 VFS 虚拟文件读取；7z/RAR 读已落盘缓存）→
//! 降采样/上采样 → mpsc 回 UI 线程 → [`ImageService::poll`] 上传纹理进 LRU。
//!
//! - 尺寸适配两档（见 [`resample`]）：基础档 = 原图×ppp 预放大（阈值型，
//!   native×ppp ≤ `image_max_dim` 才升，翻页即 100% 密度直出；超限原尺寸
//!   直进）；full 高清档 = 原图×ppp×3（clamp 型，封顶 [`FULL_MAX_DIM`] +
//!   像素预算 [`FULL_MAX_PIXELS`]，深放大按需二次解码）。病态图（>8192）
//!   一律降采样兜底。full 的原图源优先复用 base worker 留存的单槽缓存
//!   （免二次解码），无缓存才从源重新解码
//! - 重采样统一走 fast_image_resize 的 SIMD Lanczos3（与 image crate 同核，
//!   SSE4/AVX2 提速 ~10 倍，33MP 级 600ms→~80ms）
//! - 动图：gif 经 `AnimationDecoder::into_frames` 全帧预解码（单帧 gif 解出
//!   1 帧自动归静态；动图不做预放大——多帧 ×factor² 爆显存）。帧延迟 < 20ms
//!   按浏览器惯例钳到 100ms（坏帧疯闪）；帧数封顶 [`MAX_ANIM_FRAMES`] 防内存
//!   失控。逐帧纹理 + `tick` 推进，UI 每帧取当前帧并
//!   `request_repaint_after(帧延迟)` 驱动播放。
//! - webp：`has_animation()`（VP8X 头 ANIM 位）先验分流——动画走 gif 同款
//!   逐帧解码；静态走单帧 decode（image-webp 静态文件 `num_frames()==0`，
//!   `into_frames` 解出空集，实测踩坑，不可盲目逐帧）。
//! - 失败：解码错误经 [`ImgEvent::Failed`] 回传，UI 回退 mpv 播放该条目。
//!
//! 缩放/平移的纯几何函数（[`fit_scale`]/[`zoom_pan`]/[`clamp_pan`]）也放在这里，
//! 便于单测与 UI 层复用。

use crate::iosched::{IoClass, IoJob, IoScheduler};
use crate::isp::{Frame, IspConfig, PixelData, PixelFormat, ResizeSpec, Tier};
use crate::vfs::{ArchiveVFS, VirtualEntry};
use egui::TextureOptions;
use image::{AnimationDecoder, GenericImageView};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, Read, Seek};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 动图帧数封顶：动图全帧驻留显存（每帧 = 宽×高×4 字节），超限截断防失控
/// （500 帧长图罕见；截断后循环播放缺失尾段，优于解码失败回退 mpv）
const MAX_ANIM_FRAMES: usize = 512;

/// 解码看门狗超时：正常解码（含大图、GIF 多帧、冷盘 IO）远小于此；
/// 超过视为线程卡死或消息丢失，剔除 pending 允许重新发起
pub(crate) const PENDING_TIMEOUT: Duration = Duration::from_secs(10);

/// full 读段看门狗阈值（排队+读段，FullBuffer 投回前）：放宽到 3×PENDING_
/// TIMEOUT——NAS 慢盘大图读 >10s 合法（含看门狗救援余量）；超时剔除可
/// 重试（不进 full_failed，区别于解码段超时的永久放弃）
pub(crate) const FULL_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// 病态图两档共用兜底：最长边超过一律降采样（LRU/动图全驻显存，
/// 8192²×4B=256MB 封顶，防 30000×30000 级病图撑爆）
const MAX_TEX_DIM: u32 = 8192;

/// full 槽纹理最长边上限：full 资格图 native ≤ image_max_dim(4096)/ppp，
/// ×ppp×3 后最长边 ≤ 12288 恰被此值覆盖；4K 级原图 clamp 到 ×3.2
pub const FULL_MAX_DIM: u32 = 12288;

/// full 槽总像素预算（二次封顶）：最长边封顶后正方形极端图（12288²≈151MP）
/// 仍会超表，按总像素等比缩回。100MP×4B = 400MB 峰值显存兜底
pub const FULL_MAX_PIXELS: u64 = 100_000_000;

/// 缓存键 = 压缩包 id + 条目下标（目录模式 id 同样有效，见 ArchiveState）
pub type ImgKey = (u64, usize);

/// 纹理上传参数：双线性 + mipmap（仅 glow 后端支持 mipmap，本项目即 glow）。
/// 缩小超过一倍时 mipmap 消除摩尔纹/闪烁，放大时双线性平滑
pub const TEX_OPTS: TextureOptions = TextureOptions {
    magnification: egui::TextureFilter::Linear,
    minification: egui::TextureFilter::Linear,
    wrap_mode: egui::TextureWrapMode::ClampToEdge,
    mipmap_mode: Some(egui::TextureFilter::Linear),
};

/// full 档纹理上传参数：双线性、**无 mipmap**。full 的甜点在 badge 300%
/// （默认阈值 2.0 从 badge 200% 起接管，badge 300% 处采样比 = 1 逐纹素
/// 直出）——若开 mipmap，缩小带的半分辨率 mip1 会让 3× Lanczos 的锐度
/// 增益打折；无 mipmap 的双线性在 ≥0.67× 缩小下仅轻微欠采样，静止图
/// 无感。base 档保留 mipmap（fit 态大图深度缩小仍需要防摩尔纹）
pub const TEX_OPTS_FULL: TextureOptions = TextureOptions {
    magnification: egui::TextureFilter::Linear,
    minification: egui::TextureFilter::Linear,
    wrap_mode: egui::TextureWrapMode::ClampToEdge,
    mipmap_mode: None,
};

/// 缩放限制：下限足够小（贴纸/小图标也能看），上限 ~25600%（看图软件量级）
pub const MIN_ZOOM: f32 = 0.05;
pub const MAX_ZOOM: f32 = 256.0;

/// 图片视图状态：zoom=None=适应窗口，Some(z)=相对基础纹理像素的倍率
/// （显示物理尺寸 = 纹理尺寸×z×ppp；"100%"落点 = 1/ppp，纹素:物理像素
/// 1:1 零重采样，见 panels.rs 双击处理）。
/// pan = 图像中心相对视口中心的偏移（像素）
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ImgView {
    pub zoom: Option<f32>,
    pub pan: egui::Vec2,
}

/// 该条目是否走纹理直显 + 配置开关。
/// 静态图与动图（gif / 动画 webp）都走：由 image crate `into_frames`
/// 逐帧解码、egui 定时 repaint 播放（13.4 第 4 步）。
/// mpv 只保留视频职责与解码失败兜底
pub fn wants_texture(cfg: &crate::config::Config, name: &str) -> bool {
    cfg.image.image_texture && cfg.is_image_ext(name)
}

/// 图片数据来源
#[derive(Clone)]
pub enum ImageSource {
    /// zip/目录：流式 open_entry 读虚拟文件解码（不解压落盘）
    Stream(Arc<dyn ArchiveVFS>, VirtualEntry),
    /// 7z/RAR：读 extract 会话已落盘的缓存文件
    File(PathBuf),
    /// raw dump 软解序列（§23.8 单栏多帧图片模型）：N 帧 = N 张独立图片，
    /// 按帧号经 isp pipe 解码进 tex-lru。`RawSeqInfo` 携带帧参数 + 内层
    /// 读源（Stream/File——读段复用 rawdec::read_frame_bytes，FrameReader
    /// 对内层源 open）
    Raw(Arc<RawSeqInfo>),
}

/// 手写 Debug（`Stream` 的 VFS trait 对象无 Debug；只打变体名 + 条目名/路径）
impl std::fmt::Debug for ImageSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImageSource::Stream(_, e) => write!(f, "Stream({:?})", e.name),
            ImageSource::File(p) => write!(f, "File({:?})", p),
            ImageSource::Raw(s) => write!(f, "Raw({:?} {}x{})", s.info.pixfmt, s.info.w, s.info.h),
        }
    }
}

/// raw 软解序列元数据（`ImageSource::Raw` 载荷；UI 在 play/load_extracted
/// 路由判定通过后构造一次，ImageService 按 key 记住它）
#[derive(Debug)]
pub struct RawSeqInfo {
    /// 内层读源（zip 流 / 落盘缓存文件）
    pub source: ImageSource,
    /// 帧参数（宽高/格式/帧数/位深），raw_frame_info 派生
    pub info: crate::rawdec::RawFrameInfo,
}

/// raw 帧缓存条目（`RawSeqState.frames` 按帧号索引）：与 `RawFrameTex`
/// 同构——contrast + isp_hash 双陈旧判定，纹理与直方图同源同帧
struct RawFrameTex {
    contrast: i32,
    /// 解码时的 ISP 参数哈希（全局 [isp] 全字段，§23.9）
    isp_hash: u64,
    tex: egui::TextureHandle,
    /// 直方图（worker 在 pipe 出口像素上统计，与纹理同源同帧）
    hist: Histogram,
    /// pipe 出口 Rgb8 checkpoint（决议 #35 上下车模型）：上游哈希不变时
    /// 跨 contrast 复用，W/S 仅末端重放（replay_contrast），不重跑读源+pipe
    checkpoint: Arc<crate::rawdec::RawCheckpoint>,
}

/// raw 序列状态（ImageService 内部二级表 `raw_seqs` 的值，§23.8）：
/// 一个 raw dump 文件 = 一个序列，持帧参数 / 读源 / 帧游标 / 排列解析
/// 缓存 / per-seq 帧表（吸收原 RawFrameService.frames 的单栏语义）
struct RawSeqState {
    info: crate::rawdec::RawFrameInfo,
    source: ImageSource,
    /// 帧游标（←/→ 步进，钳 0..frame_count-1）
    cursor: usize,
    /// bayer_auto16le 排列解析结果（key → 落定 pixfmt）：探测 = 整帧读 +
    /// 全图统计，整包不变；探针与帧解码共用
    resolved: Option<String>,
    /// 已就绪帧（按帧号）
    frames: HashMap<usize, RawFrameTex>,
}

/// raw 帧在途条目（按 (key, 帧号) 键控；contrast 不入键——同帧调对比度
/// 直接覆盖占位重发，旧代次迟到产物按 gen 丢弃）
#[derive(Clone)]
struct RawPending {
    at: Instant,
    /// 解码段计时起点（None = 仍在排队/读段）
    decode_at: Option<Instant>,
    /// raw 解码代次（与 base_gen 同源单调计数，独立于图片 pending）
    gen: u64,
    token: u64,
    class: IoClass,
    /// 提交时的 ISP 参数快照 + 哈希（worker 按快照跑 pipe；产物落地时哈希
    /// 原样写进帧表，避免 spawn→ready 间隙 set_isp 改参数导致哈希与像素错配）
    isp: IspConfig,
    isp_hash: u64,
    /// 提交时的 per-file 对比度步数（幂等守卫比对要素）
    contrast: i32,
}

/// UI 线程每帧 poll 到的事件
pub enum ImgEvent {
    /// 解码完成、纹理已上传进缓存
    Ready(ImgKey),
    /// 解码失败（key = 原请求，UI 据此回退 mpv）
    Failed(ImgKey, String),
}

/// 解码结果：静态单帧 / 动图多帧（帧 + 显示时长，顺序即播放顺序）
pub enum Decoded {
    Static(egui::ColorImage),
    Anim(Vec<(egui::ColorImage, Duration)>),
}

/// 直方图：R/G/B/亮度四通道 256 bin。解码 worker 在拿到 CPU 像素时
/// 顺手计算（O(像素) 一遍，被解码耗时掩盖），随纹理一起进 LRU。
/// 位深语义：标准 8bit 图直接计 bin；raw 由软解归一（bit_shift 左移 +
/// 转换器取高 8 位），净效果 = 全量程均匀压缩到 0..255，无高位舍弃
#[derive(Debug, PartialEq)]
pub struct Histogram {
    /// [R, G, B, 亮度] 各 256 bin
    pub ch: [[u32; 256]; 4],
}

impl Histogram {
    /// 从解码后像素统计。ColorImage 存储为预乘 alpha（from_rgba_unmultiplied
    /// 内部预乘），半透明像素先去预乘还原原色——不透明图（照片主流）零开销路径
    pub fn compute(img: &egui::ColorImage) -> Self {
        let mut h = Self { ch: [[0; 256]; 4] };
        for px in &img.pixels {
            let (r, g, b, a) = (px.r() as u32, px.g() as u32, px.b() as u32, px.a() as u32);
            let (r, g, b) = if a < 255 && a > 0 {
                (r * 255 / a, g * 255 / a, b * 255 / a)
            } else {
                (r, g, b)
            };
            h.ch[0][(r as usize).min(255)] += 1;
            h.ch[1][(g as usize).min(255)] += 1;
            h.ch[2][(b as usize).min(255)] += 1;
            // 整数 BT.601 亮度：0.299R + 0.587G + 0.114B
            let y = (r * 299 + g * 587 + b * 114) / 1000;
            h.ch[3][(y as usize).min(255)] += 1;
        }
        h
    }

    /// 四通道全局最大 bin（归一化用；空图返回 1 防除零）
    pub fn max_bin(&self) -> u32 {
        self.ch
            .iter()
            .flat_map(|c| c.iter())
            .copied()
            .max()
            .unwrap_or(1)
            .max(1)
    }
}

enum ImgMsg {
    Ready {
        key: ImgKey,
        decoded: Decoded,
        /// 直方图（静态图全图 / 动图首帧；解码失败时不产生）
        hist: Option<Histogram>,
        /// 文件短名：仅供上传日志标注
        name: String,
        /// 原图保留（仅静态且具备 full 资格的图：native×factor ≤ max_dim），
        /// 供 full 升级复用免二次解码；动图/超大图为 None
        native: Option<image::DynamicImage>,
        /// 本次解码实际应用的 EXIF 方向值（静态图；动图恒 1）——
        /// 进 ImageService.orientations 方向事实表
        orient: u8,
        /// 发起时的 base 解码代次：poll 验证 pending 内代次相符才落缓存
        /// ——invalidate/看门狗剔除后重发的请求，旧 worker 迟到产物（旧
        /// 配置纹理）按代次丢弃（与 FullReady.epoch 同口径）
        gen: u64,
    },
    Failed {
        key: ImgKey,
        error: String,
        /// 发起时的 base 解码代次（同 Ready.gen）：poll 验证代次相符才
        /// remove pending——旧请求迟到失败不吃掉新代次请求的占位
        gen: u64,
    },
    /// 代理读 buffer（设计 §19 D3）：读线程读毕投回，poll 收到后 spawn
    /// 纯 CPU 解码 worker。gen = 提交时 base 解码代次（读毕投递时代次
    /// 不符直接丢弃——取消语义）；name = 提交时快照（解码 worker 消息/
    /// 日志沿用）
    Buffer {
        key: ImgKey,
        gen: u64,
        buf: Vec<u8>,
        name: String,
    },
    /// full 档代理读 buffer（真源读的 full 才有；原图缓存命中的 full 是
    /// 纯 CPU 零 IO 直 spawn，不经此消息。name/sharpen = 提交时快照，
    /// 解码 worker 取用）
    FullBuffer {
        key: ImgKey,
        epoch: u64,
        buf: Vec<u8>,
        name: String,
        sharpen: IspConfig,
    },
    /// full 槽纹理就绪（原图 ×ppp×3，见 request_full）。epoch = 发起时的
    /// full 请求代次：被 invalidate 丢弃的旧 worker 迟到产物按代次丢弃
    FullReady {
        key: ImgKey,
        img: egui::ColorImage,
        name: String,
        epoch: u64,
    },
    /// 原图解码失败/放弃：UI 保持降采样纹理
    FullFailed {
        key: ImgKey,
        epoch: u64,
    },
    /// raw 帧代理读 buffer（§23.8）：读线程 `read_frame_bytes` 读毕投回，
    /// poll 收到后 spawn 纯 CPU 解码 worker（rawdec::convert_frame）。
    /// info = 读段可能改写的帧参数（bayer_auto 排列落定）；resolved = 排列
    /// 解析结果（入 RawSeqState.resolved 缓存）
    RawBuffer {
        key: ImgKey,
        frame: usize,
        gen: u64,
        data: Vec<u8>,
        info: crate::rawdec::RawFrameInfo,
        resolved: Option<String>,
    },
    /// raw 帧解码就绪（worker 回执）：gen = 提交时代次；isp_hash / contrast
    /// 随产物记录进帧表供陈旧判定
    RawReady {
        key: ImgKey,
        frame: usize,
        gen: u64,
        img: egui::ColorImage,
        hist: Histogram,
        /// pipe 出口 checkpoint（决议 #35）：随产物落帧表，contrast 变更时
        /// 末端重放免读源+pipe
        checkpoint: Arc<crate::rawdec::RawCheckpoint>,
    },
    /// raw 帧读段/解码段失败（读段失败由 on_done 直接投；worker 失败/
    /// panic 同款）。UI 据此对当前显示帧回退 mpv
    RawFailed {
        key: ImgKey,
        frame: usize,
        gen: u64,
        error: String,
    },
}

/// tex-lru 缓存条目：逐帧纹理 + 播放状态（静态图 = 单帧无时钟）
struct Cached {
    /// 帧纹理（静态图长度 1；动图长度 = 帧数）
    frames: Vec<egui::TextureHandle>,
    /// 各帧显示时长，与 frames 对齐（静态图 = [ZERO]）
    delays: Vec<Duration>,
    /// 当前播放帧下标
    cur: usize,
    /// 下次切帧时刻（动图专用；None = 尚未开始/静态图无时钟）
    next_at: Option<Instant>,
    /// 直方图（静态图 = 全图；动图 = 首帧），与纹理同生命周期进 LRU
    hist: Option<Histogram>,
}

/// base 档 pending 条目（设计 §19 D6：pending 语义 = "已提交等 buffer"，
/// 无记账无 io_done）：提交时捕获的解码参数随条目存放，Buffer 投回后
/// spawn 纯 CPU 解码 worker 时取用
#[derive(Clone)]
struct PendingBase {
    /// 发起时刻（看门狗超时判定；Buffer 投回时刷新——超时口径从
    /// "排队+读+解码全程"改为分段计时，慢盘大图解码段不误判重发）
    at: Instant,
    /// base 解码代次：Buffer/Ready/Failed 回传比对，代次不符 = 本请求
    /// 已被 invalidate/看门狗剔除，迟到产物丢弃（取消语义）
    gen: u64,
    /// 调度器提交令牌（看门狗剔除时 cancel_token 摘除仍在排队的旧任务）
    token: u64,
    /// 调度器队列类（看门狗 cancel_token 需按类摘除）
    class: IoClass,
    /// 基础档最大边（cfg.image.image_max_dim）
    max_dim: u32,
    /// 基础档预放大倍率 = 发起时屏幕 DPI（跨屏迁移后已缓存纹理不回炉）
    factor: f64,
    /// 基础档 ISP 参数快照（提交时的 `[isp]`：基础档只消费 resize 开关）
    isp: IspConfig,
    /// orig-lru 单张准入（预算/2）
    native_limit: u64,
    /// 会话内方向覆盖（R 键旋转不可写格式路径）
    orient_override: Option<u8>,
}

/// full worker 输入：原图缓存复用（零 IO 直 spawn）或代理读 buffer
enum FullInput {
    Cached(image::DynamicImage),
    Bytes(Vec<u8>),
}

/// full 单槽在途条目（设计 §19 D6：pending 语义 = "已提交等产物"）：
/// 解码参数随消息走，条目只管占位与看门狗计时
#[derive(Clone)]
struct FullPending {
    key: ImgKey,
    /// 发起时刻（读段计时起点：排队+读；FullBuffer 投回前超时判可重试剔除）
    at: Instant,
    /// FullBuffer 投回时刻（Some = 解码段计时起点，解码超时判永久放弃；
    /// 原图缓存直 spawn 时同为 Some——纯 CPU 无读段）
    decode_at: Option<Instant>,
    /// 调度器提交令牌（缓存直 spawn = 0 无任务；读段超时剔除时摘队）
    token: u64,
}

pub struct ImageService {
    /// 统一 IO 代理读调度器（App 构造共享；提交/查询只在 UI 线程）
    sched: Arc<IoScheduler>,
    tx: Sender<ImgMsg>,
    rx: Receiver<ImgMsg>,
    ctx: egui::Context,
    /// 解码中集合：已提交等 buffer（含调度器排队/在读/解码 worker 在跑）。
    /// 防重复提交同一条目（请求 → Buffer → Ready/Failed 才移除）。
    /// 看门狗超时剔除允许重新发起；代次供 poll 验证迟到产物
    pending: HashMap<ImgKey, PendingBase>,
    /// base 解码请求代次（单调递增）：提交时捕获、Ready 回传比对
    base_gen: u64,
    /// **per-file 显示对比度**（W/S 快捷键，值 = ×1.25 步数 n）：App 共享
    /// 同一 Rc<RefCell>（单源真值，视频属性/图片 LUT/对比 raw 重放都读
    /// 这里）。poll 上传期应用 LUT——解码发起在先、调对比度在后也恒拿到
    /// 最新值，无 worker 竞态
    contrast_map: std::rc::Rc<std::cell::RefCell<HashMap<ImgKey, i32>>>,
    /// 基础档 ISP 参数（config `[isp]`，热重载经 set_isp 同步）：基础档只消费
    /// `resize.enable`（预放大节点），降噪/锐化归 full 档（调用方每次传入）
    isp: IspConfig,
    /// **tex-lru**：GPU 纹理缓存 LRU（front = 最近使用；back = 最久未用，
    /// 逐出候选）。全图的翻页缓存——条目内容 = base 档显示纹理（GPU 显存
    /// TextureHandle）：小图 = native×ppp 预放大、大图 = native 直出、
    /// 超大图（>8192）= 降采样缩略；±1 邻居预解码结果也进这里。容量 =
    /// image_cache_count（默认 3）。解码线程产出的 CPU 像素在此上传 GPU
    /// 后即丢弃，CPU 侧不驻留 ×ppp 中间产物
    cache: VecDeque<(ImgKey, Cached)>,
    cap: usize,
    /// 最近一次成功显示的条目：逐出保护。滚轮连翻时每跳 ±1 预取的推入
    /// 洪水会把正在显示的条目从队尾挤出（cap 小时必现），导致该图
    /// frame()=None 而 pending 已空 → 永久停在"正在解码图片…"占位符
    shown: Option<ImgKey>,
    /// 对比模式显示集合：多栏同时显示时全部受逐出保护（预取洪水不挤掉
    /// 任何一栏）；单图模式恒空，与 shown 互不干扰
    shown_multi: Vec<ImgKey>,
    /// **full-slot**：GPU full 高清纹理单槽（非 LRU）：大图放大到 1:1 附近
    /// 时按需解码不降采样版本无缝换画。单槽不进 LRU——原图显存大（12288
    /// 最长边 + 100MP 预算，峰值 ~400MB），只随当前显示条目存续
    /// （frame() 切条目即弃）
    full: Option<(ImgKey, egui::TextureHandle)>,
    /// full 槽在途条目（key + 分段计时 + 调度器令牌，见 [`FullPending`]）：
    /// 原图缓存命中的 full 是纯 CPU 直 spawn，真源读的 full 等调度器投回
    /// FullBuffer——两者都占单槽到 FullReady/FullFailed
    full_pending: Option<FullPending>,
    /// full 请求代次：invalidate 丢弃在途 full worker 时递增——迟到消息按
    /// 代次判旧（旧 worker 产物是旧解码/增强配置，不能顶掉新参数请求）
    full_epoch: u64,
    /// 原图解码放弃标记（失败/超时/动图）：防止每帧重触发无限重解
    full_failed: Option<ImgKey>,
    /// 调度器提交令牌发生器（0 = 无令牌哨兵，从 1 起发）：
    /// 看门狗剔除重发前 cancel_token 摘队用
    next_token: u64,
    /// **orig-lru**：CPU 原图缓存 LRU（base worker 顺手留存，静态图按
    /// orig-lru 准入判据）：三个消费者——① full 升级复用免二次熵解码；
    /// ② alt+点击像素探针取**原图**像素值（显示纹理是插值重采样结果，
    /// 取样会拿到缩放插值而非真实像素，见 [`ImageService::original_pixel`]；
    /// 预算制后任意准入尺寸都有读数）；③ per-file 对比度 W/S native 重建
    /// （免重解码，毫秒级）。张数 cap 随当前栏数自适应（当前栏数 + 2，
    /// 单图 3、对比 n 栏 n+2）+ 字节预算（config image.image_orig_cache_mb）
    /// 双护栏逐出最旧（当前显示受保护），随翻页自然更替。**不与 tex-lru
    /// 重复**——持有的是原始分辨率 CPU 像素
    natives: VecDeque<(ImgKey, image::DynamicImage)>,
    /// orig-lru 字节预算（config image.image_orig_cache_mb）：natives 当前
    /// 驻留字节总数随推入/逐出维护，超预算逐出最旧（当前显示受保护）
    orig_budget: usize,
    /// natives 当前驻留字节总数（as_bytes().len() 增量维护）
    natives_bytes: usize,
    /// 方向事实表：各 key 最近一次解码应用的 EXIF 方向值（静态图；动图
    /// 不记录）。R 键旋转在此值上轮转；写回路径写完文件后立即同步更新
    orientations: HashMap<ImgKey, u8>,
    /// 方向覆盖表：不可写格式（GIF/BMP/lossy webp/压缩包内/RAW）的 R 键
    /// 旋转只存会话内存——request 时下发给 worker 覆盖文件 EXIF 方向。
    /// 可写格式不走此表（直接写回文件）
    rotoverride: HashMap<ImgKey, u8>,
    /// **raw 序列二级表**（§23.8，决议 #19：raw 帧与图片共享 tex-lru 容量
    /// `image_cache_count`）：key → 序列状态（帧参数/读源/游标/帧表）。
    /// 不扩 ImgKey 元组（对现有 LRU 代码扰动最小）；游标步进即换帧号
    /// = 新 key 语义，走与图片翻页同构的 ±1 帧预取链
    raw_seqs: HashMap<ImgKey, RawSeqState>,
    /// raw 帧在途（(key, 帧号) 键控；contrast 不入键，同帧调对比度覆盖重发）
    raw_pending: HashMap<(ImgKey, usize), RawPending>,
    /// raw 帧解码代次（单调递增）：raw_pending/RawBuffer/RawReady 回传比对
    raw_gen: u64,
    /// raw 帧 tex-lru 时序（front = 最近显示；back = 逐出候选）。全局
    /// 计数 ≤ cap：所有序列的已就绪帧合计受 `image_cache_count` 约束
    raw_lru: VecDeque<(ImgKey, usize)>,
}

impl ImageService {
    pub fn new(
        ctx: egui::Context,
        cap: usize,
        contrast_map: std::rc::Rc<std::cell::RefCell<HashMap<ImgKey, i32>>>,
        orig_budget: usize,
        sched: Arc<IoScheduler>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            sched,
            tx,
            rx,
            ctx,
            contrast_map,
            isp: IspConfig::default(),
            pending: HashMap::new(),
            base_gen: 0,
            cache: VecDeque::new(),
            cap: cap.max(1),
            shown: None,
            shown_multi: Vec::new(),
            full: None,
            full_pending: None,
            full_epoch: 0,
            full_failed: None,
            next_token: 1,
            natives: VecDeque::new(),
            orig_budget: orig_budget.max(1),
            natives_bytes: 0,
            orientations: HashMap::new(),
            rotoverride: HashMap::new(),
            raw_seqs: HashMap::new(),
            raw_pending: HashMap::new(),
            raw_gen: 0,
            raw_lru: VecDeque::new(),
        }
    }

    /// 同步基础档 ISP 参数（config 热重载）：只影响 resize 开关——增强算法
    /// 归 full 档（每次 request_full 由调用方传入最新 config）
    pub fn set_isp(&mut self, isp: IspConfig) {
        self.isp = isp;
    }

    /// builder 形态（App 构造）
    pub fn with_isp(mut self, isp: IspConfig) -> Self {
        self.isp = isp;
        self
    }

    /// 更新 LRU 容量（config 热重载同步 ui.image_cache_count）。
    /// 收缩在下次推入时生效（逐出按本字段比较，已缓存内容不主动丢弃）
    pub fn set_cap(&mut self, cap: usize) {
        self.cap = cap.max(1);
    }

    /// 更新 orig-lru 字节预算（config 热重载同步 image.image_orig_cache_mb）。
    /// 收缩在下次推入时生效
    pub fn set_orig_budget(&mut self, mb: u32) {
        self.orig_budget = (mb.clamp(64, 4096) as usize) * 1024 * 1024;
    }

    /// 丢弃指定条目的显示缓存（config 热重载后当前播放项重放用）：tex 条目
    /// 与 full 三态清掉，下次 request 走全新解码（新配置生效）。natives 保留
    /// ——原图像素与解码配置无关，探针 / 对比度重建继续可用
    pub fn invalidate(&mut self, key: ImgKey) {
        if let Some(i) = self.pos(key) {
            self.cache.remove(i);
        }
        // 在途条目随 invalidate 剔除：清 pending + cancel_token 摘队（防白读），
        // 迟到 buffer/迟到产物按 gen 代次校验丢弃（设计 §19 D6）
        if let Some(p) = self.pending.remove(&key) {
            self.sched.cancel_token(p.class, p.token);
        }
        // 在途 full worker 同 key：清 pending（摘队）+ 递增代次——迟到的
        // FullBuffer/FullReady/FullFailed 按代次丢弃（其产物是旧配置参数，
        // 不能顶掉 invalidate 后的新参数请求）
        if self.full.as_ref().is_some_and(|(k, _)| *k == key) {
            self.full = None;
        }
        if self.full_pending.as_ref().is_some_and(|fp| fp.key == key) {
            if let Some(fp) = self.full_pending.take() {
                self.sched.cancel_token(IoClass::Decode, fp.token);
            }
            self.full_epoch += 1;
        }
        if self.full_failed.as_ref() == Some(&key) {
            self.full_failed = None;
        }
        // raw 序列：清全部帧 + 在途（新配置重解），序列元数据（帧参数/读源/
        // 游标/排列解析）保留——它们与解码配置无关
        self.invalidate_raw(key);
    }

    /// raw 序列重载：清帧表 + 在途占位（摘队），保留序列元数据与游标
    fn invalidate_raw(&mut self, key: ImgKey) {
        if let Some(s) = self.raw_seqs.get_mut(&key) {
            s.frames.clear();
        }
        self.raw_lru.retain(|(k, _)| *k != key);
        let stale: Vec<usize> = self
            .raw_pending
            .keys()
            .filter(|(k, _)| *k == key)
            .map(|(_, f)| *f)
            .collect();
        for f in stale {
            if let Some(p) = self.raw_pending.remove(&(key, f)) {
                self.sched.cancel_token(p.class, p.token);
            }
        }
    }

    /// 丢弃指定条目全部缓存**含 natives 原图**（旋转/评级写回后专用）：
    /// 写回改变了文件内容语义（新 EXIF 方向），旧原图像素（已按旧方向
    /// 矫正）不能再供探针/full 复用/对比度重建——三消费者都会用过期像素。
    /// 全部清掉，下次 request 走全新解码
    pub fn invalidate_full(&mut self, key: ImgKey) {
        self.invalidate(key);
        if let Some(pos) = self.natives.iter().position(|(k, _)| *k == key) {
            if let Some((_, old)) = self.natives.remove(pos) {
                self.natives_bytes -= old.as_bytes().len();
            }
        }
    }

    /// 摘除仍排队的预取任务并清其占位（切条目播放时调用，§19 取消语义
    /// 扩展）：旧条目的邻居预取在 Prefetch FIFO 里排在队首，切条目后多已
    /// 陈旧——不摘会在新邻居预取之前被读线程消费（插队一个读段）。逐条
    /// `cancel_token` 摘除：返回 >0（仍在排队）连带清 pending 占位——迟到
    /// buffer 因占位缺失被 gen 校验丢弃；返回 0（已出队在读，读无法中断）
    /// 保留占位让 buffer 正常落地解码。Decode 类占位不受影响。
    /// 返回摘除的排队任务数
    pub fn cancel_queued_prefetch(&mut self) -> usize {
        let tokens: Vec<(ImgKey, u64)> = self
            .pending
            .iter()
            .filter(|(_, p)| p.class == IoClass::Prefetch)
            .map(|(k, p)| (*k, p.token))
            .collect();
        let mut n = 0;
        for (k, token) in tokens {
            if self.sched.cancel_token(IoClass::Prefetch, token) > 0 {
                self.pending.remove(&k);
                n += 1;
            }
        }
        // raw 邻帧预取同款：Prefetch 类占位摘队（Decode 类当前帧不动）
        let raw_tokens: Vec<((ImgKey, usize), u64)> = self
            .raw_pending
            .iter()
            .filter(|(_, p)| p.class == IoClass::Prefetch)
            .map(|(k, p)| (*k, p.token))
            .collect();
        for (k, token) in raw_tokens {
            if self.sched.cancel_token(IoClass::Prefetch, token) > 0 {
                self.raw_pending.remove(&k);
                n += 1;
            }
        }
        n
    }

    /// 方向事实读取（R 键轮转基准）：无记录 = 1（未矫正）
    pub fn orientation(&self, key: ImgKey) -> u8 {
        self.orientations.get(&key).copied().unwrap_or(1)
    }

    /// 方向事实写入（R 键写回成功后立即同步，防 full 档在 base 重解码
    /// 完成前用旧方向二次解码出错误朝向）
    pub fn record_orientation(&mut self, key: ImgKey, o: u8) {
        self.orientations.insert(key, o);
    }

    /// 会话内方向覆盖（不可写格式）：request 时下发 worker 覆盖文件 tag
    pub fn set_orient_override(&mut self, key: ImgKey, o: u8) {
        self.rotoverride.insert(key, o);
    }

    /// 清除方向覆盖（可写格式写回文件后调用——文件 tag 已是新值，
    /// 覆盖残留会让后续解码跳过文件读取走旧覆盖值）
    pub fn clear_orient_override(&mut self, key: ImgKey) {
        self.rotoverride.remove(&key);
    }

    /// 对比模式显示集合（逐出保护；退出对比时清空）
    pub fn set_shown_multi(&mut self, keys: Vec<ImgKey>) {
        self.shown_multi = keys;
    }

    pub fn clear_shown_multi(&mut self) {
        self.shown_multi.clear();
    }

    /// 请求解码（幂等：已缓存/已提交直接返回）。
    /// 调用方负责构造 source；max_dim 来自 cfg.image.image_max_dim；
    /// name 仅用于日志（定位"发起了没/何时发起"）；
    /// class = 调度类（当前显示 Decode / 后台预取 Prefetch）——排队/串行/
    /// 优先级全部由调度器队列序涌现（设计 §19）
    pub fn request(
        &mut self,
        key: ImgKey,
        source: ImageSource,
        max_dim: u32,
        name: &str,
        class: IoClass,
    ) {
        // raw 软解序列（§23.8）：按 key 登记序列（首见插入，再见刷新元数据
        // 但保留游标），请求游标帧（Decode/Prefetch 按调用方）+ ±1 预取
        if let ImageSource::Raw(seq) = &source {
            self.request_raw(key, seq.clone(), name, class);
            return;
        }
        if self.pending.contains_key(&key) || self.pos(key).is_some() {
            return;
        }
        self.submit_base(key, source, max_dim, name, class);
    }

    /// 当前 ISP 参数哈希（§23.9 缓存键）：全局 `[isp]` 全字段——任一变更
    /// 即视为不同产物（热重载后即使未 invalidate，下次 request 守卫也按
    /// 哈希判定陈旧重解）
    fn raw_hash(&self, _info: &crate::rawdec::RawFrameInfo) -> u64 {
        self.isp.hash_key()
    }

    /// raw 序列请求（幂等）：登记/刷新序列 → 请求 [cursor-1, cursor,
    /// cursor+1]（±1 帧预取同构图片翻页链：当前帧按调用方 class，邻帧
    /// Prefetch 让路）。帧陈旧判定三要素：contrast（contrast_map 实时读）
    /// + isp_hash（全局 ∘ 预设）+ 帧号；在途同帧不重发
    fn request_raw(
        &mut self,
        key: ImgKey,
        seq: Arc<RawSeqInfo>,
        name: &str,
        class: IoClass,
    ) {
        let hash = self.raw_hash(&seq.info);
        let contrast = self.contrast_map.borrow().get(&key).copied().unwrap_or(0);
        // 首见：插入序列（游标 0）；再见：帧参数/读源可能因配置重载变化
        //（预设改 pixfmt/宽高），刷新但保留游标（钳到新帧数）
        match self.raw_seqs.get_mut(&key) {
            None => {
                self.raw_seqs.insert(
                    key,
                    RawSeqState {
                        info: seq.info.clone(),
                        source: seq.source.clone(),
                        cursor: 0,
                        resolved: None,
                        frames: HashMap::new(),
                    },
                );
            }
            Some(s) => {
                s.info = seq.info.clone();
                s.source = seq.source.clone();
                s.cursor = s.cursor.min(seq.info.frame_count.saturating_sub(1));
            }
        }
        let max = seq.info.frame_count.saturating_sub(1);
        let cur = self.raw_seqs[&key].cursor;
        let mut wants: Vec<(usize, IoClass)> = Vec::with_capacity(3);
        wants.push((cur, class));
        if cur < max {
            wants.push((cur + 1, IoClass::Prefetch));
        }
        if cur > 0 {
            wants.push((cur - 1, IoClass::Prefetch));
        }
        for (fi, cls) in wants {
            self.request_raw_frame(key, fi, hash, contrast, name, cls);
        }
    }

    /// 单帧请求（幂等守卫：已就绪且 contrast/哈希相符 / 在途 / 序列无此帧）
    fn request_raw_frame(
        &mut self,
        key: ImgKey,
        fi: usize,
        hash: u64,
        contrast: i32,
        name: &str,
        class: IoClass,
    ) {
        let Some(s) = self.raw_seqs.get(&key) else { return };
        let fi = fi.min(s.info.frame_count.saturating_sub(1));
        // 幂等守卫：已就绪且 contrast/哈希相符、或在途且参数相符（同帧调
        // 对比度/热重载改参数 = 覆盖重发：占位换新代次，旧 worker 迟到产物
        // 按 gen 丢弃）
        if s.frames.get(&fi).is_some_and(|t| t.contrast == contrast && t.isp_hash == hash) {
            return;
        }
        if let Some(p) = self.raw_pending.get(&(key, fi)) {
            if p.contrast == contrast && p.isp_hash == hash {
                return;
            }
        }
        // checkpoint 再上车（决议 #35 上下车模型）：帧表已有同帧同上游哈希
        // 产物（仅 contrast 陈旧）→ 免读段+pipe，直接末端重放 worker（LUT +
        // 直方图，O(像素)），pending 照常登记且 decode_at 即时置位
        if let Some(t) = s.frames.get(&fi) {
            if t.isp_hash == hash && t.contrast != contrast {
                let cp = t.checkpoint.clone();
                // 覆盖重发：旧占位摘队（replay 无调度任务，cancel 空摘无害）
                if let Some(old) = self.raw_pending.remove(&(key, fi)) {
                    self.sched.cancel_token(old.class, old.token);
                }
                self.raw_gen += 1;
                let gen = self.raw_gen;
                let token = self.next_token;
                self.next_token += 1;
                let now = Instant::now();
                self.raw_pending.insert(
                    (key, fi),
                    RawPending {
                        at: now,
                        decode_at: Some(now),
                        gen,
                        token,
                        class,
                        isp: self.isp.clone(),
                        isp_hash: hash,
                        contrast,
                    },
                );
                // 内联 replay spawn（s 借用未结，&mut self 方法会冲突；
                // 失败直投 RawFailed，poll 落 errs 口径与全量链一致）
                let tx = self.tx.clone();
                let ctx = self.ctx.clone();
                let r = std::thread::Builder::new()
                    .name("rawcvt".into())
                    .spawn(move || {
                        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                            || crate::rawdec::replay_contrast(&cp, contrast),
                        ))
                        .map_err(|_| "raw 重放线程 panic".to_string())
                        .and_then(|r| r);
                        let _ = tx.send(match res {
                            Ok((img, hist)) => {
                                ImgMsg::RawReady { key, frame: fi, gen, img, hist, checkpoint: cp }
                            }
                            Err(error) => ImgMsg::RawFailed { key, frame: fi, gen, error },
                        });
                        ctx.request_repaint();
                    });
                if r.is_err() {
                    tracing::error!("raw 重放线程创建失败: {key:?} f{fi}");
                    let _ = self.tx.send(ImgMsg::RawFailed {
                        key,
                        frame: fi,
                        gen,
                        error: "raw 重放线程创建失败".into(),
                    });
                }
                return;
            }
        }
        // 读段参数快照：排列缓存命中则 pixfmt 落定（worker 免重探测）
        let mut info = s.info.clone();
        if let Some(r) = &s.resolved {
            info.pixfmt = r.clone();
            info.auto_bayer = false;
        }
        let source = s.source.clone();
        self.raw_gen += 1;
        let gen = self.raw_gen;
        let token = self.next_token;
        self.next_token += 1;
        // 覆盖重发：旧占位若仍排队则摘队（在读不摘，读毕按代次丢弃）
        if let Some(old) = self.raw_pending.remove(&(key, fi)) {
            self.sched.cancel_token(old.class, old.token);
        }
        self.raw_pending.insert(
            (key, fi),
            RawPending {
                at: Instant::now(),
                decode_at: None,
                gen,
                token,
                class,
                isp: self.isp.clone(),
                isp_hash: hash,
                contrast,
            },
        );
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let job_name = format!("raw帧 {name} f{fi}");
        let work = Box::new(move || match crate::rawdec::read_frame_bytes(&source, &mut info, fi) {
            Ok((data, resolved)) => {
                let _ = tx.send(ImgMsg::RawBuffer { key, frame: fi, gen, data, info, resolved });
                Ok(Vec::new())
            }
            Err(e) => Err(e),
        });
        let tx_done = self.tx.clone();
        let on_done = Box::new(move |r: Result<Vec<u8>, String>| {
            if let Err(e) = r {
                let _ = tx_done.send(ImgMsg::RawFailed { key, frame: fi, gen, error: e });
            }
            ctx.request_repaint();
        });
        self.sched.submit(IoJob {
            name: job_name,
            class,
            token,
            // 整帧 24~48MB 级：heavy（与 RawFrameService 同口径）
            heavy: true,
            work,
            on_done,
        });
    }

    /// raw 帧游标步进（←/→，§23.8.1）：钳 0..frame_count-1；返回是否变化。
    /// 变化即请求新游标帧（Decode）+ ±1 预取，旧帧保留在帧表（翻回即命中）
    pub fn raw_step(&mut self, key: ImgKey, delta: i32) -> bool {
        let Some(info) = self.raw_seqs.get(&key).map(|s| s.info.clone()) else {
            return false;
        };
        let max = info.frame_count.saturating_sub(1);
        let nc = (self.raw_seqs[&key].cursor as i64 + delta as i64).clamp(0, max as i64) as usize;
        if nc == self.raw_seqs[&key].cursor {
            return false;
        }
        self.raw_seqs.get_mut(&key).expect("seq 存在").cursor = nc;
        let hash = self.raw_hash(&info);
        let contrast = self.contrast_map.borrow().get(&key).copied().unwrap_or(0);
        let name = format!("{key:?}");
        let mut wants: Vec<(usize, IoClass)> = vec![(nc, IoClass::Decode)];
        if nc < max {
            wants.push((nc + 1, IoClass::Prefetch));
        }
        if nc > 0 {
            wants.push((nc - 1, IoClass::Prefetch));
        }
        for (fi, cls) in wants {
            self.request_raw_frame(key, fi, hash, contrast, &name, cls);
        }
        true
    }

    /// raw 序列帧游标 (当前帧, 帧总数)；非 raw key = None（键位路由判据：
    /// `frame_count > 1` 决定 ←/→ 是翻帧还是失效、Space 自动播放对象）
    pub fn raw_cursor(&self, key: ImgKey) -> Option<(usize, usize)> {
        self.raw_seqs
            .get(&key)
            .map(|s| (s.cursor, s.info.frame_count))
    }

    /// raw 序列元数据（探针 request_probe 需帧参数 + 读源；UI 帧角标用）
    pub fn raw_seq(&self, key: ImgKey) -> Option<Arc<RawSeqInfo>> {
        self.raw_seqs
            .get(&key)
            .map(|s| Arc::new(RawSeqInfo { source: s.source.clone(), info: s.info.clone() }))
    }

    /// 序列排列解析结果写回（UI 探针链 rawdec 解析落定后同步，两链共用）
    pub fn set_raw_resolved(&mut self, key: ImgKey, pixfmt: String) {
        if let Some(s) = self.raw_seqs.get_mut(&key) {
            s.resolved = Some(pixfmt);
        }
    }

    /// raw 帧纯 CPU 解码 worker（RawBuffer 投回后 spawn，设计 §19 D3）：
    /// 上游全量段 decode_checkpoint（isp pipe Tier::Raw，出口 checkpoint）+
    /// 末端重放 replay_contrast（LUT + 直方图）；checkpoint 随产物回传落帧表
    fn spawn_raw_worker(
        &mut self,
        key: ImgKey,
        frame: usize,
        gen: u64,
        data: Vec<u8>,
        info: crate::rawdec::RawFrameInfo,
        contrast: i32,
        isp: IspConfig,
    ) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let r = std::thread::Builder::new()
            .name("rawcvt".into())
            .spawn(move || {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::rawdec::decode_checkpoint(&info, &data, &isp).and_then(|cp| {
                        crate::rawdec::replay_contrast(&cp, contrast)
                            .map(move |(img, hist)| (img, hist, Arc::new(cp)))
                    })
                }))
                .map_err(|_| "raw 帧解码线程 panic".to_string())
                .and_then(|r| r);
                let _ = tx.send(match res {
                    Ok((img, hist, cp)) => {
                        ImgMsg::RawReady { key, frame, gen, img, hist, checkpoint: cp }
                    }
                    Err(error) => ImgMsg::RawFailed { key, frame, gen, error },
                });
                ctx.request_repaint();
            });
        if r.is_err() {
            tracing::error!("raw 解码线程创建失败: {key:?} f{frame}");
            let _ = self.tx.send(ImgMsg::RawFailed {
                key,
                frame,
                gen,
                error: "raw 解码线程创建失败".into(),
            });
        }
    }

    /// checkpoint 末端重放 worker（决议 #35 再上车）：同帧同上游哈希仅
    /// contrast 变更时免读源+pipe，checkpoint → LUT → 直方图 O(像素) 单遍。
    /// 回执复用 RawReady 同一落表口（checkpoint Arc 原样回传，跨 contrast 共享）
    fn spawn_replay_worker(
        &mut self,
        key: ImgKey,
        frame: usize,
        gen: u64,
        cp: Arc<crate::rawdec::RawCheckpoint>,
        contrast: i32,
    ) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let r = std::thread::Builder::new()
            .name("rawcvt".into())
            .spawn(move || {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::rawdec::replay_contrast(&cp, contrast)
                }))
                .map_err(|_| "raw 重放线程 panic".to_string())
                .and_then(|r| r);
                let _ = tx.send(match res {
                    Ok((img, hist)) => {
                        ImgMsg::RawReady { key, frame, gen, img, hist, checkpoint: cp }
                    }
                    Err(error) => ImgMsg::RawFailed { key, frame, gen, error },
                });
                ctx.request_repaint();
            });
        if r.is_err() {
            tracing::error!("raw 重放线程创建失败: {key:?} f{frame}");
            let _ = self.tx.send(ImgMsg::RawFailed {
                key,
                frame,
                gen,
                error: "raw 重放线程创建失败".into(),
            });
        }
    }

    /// raw 帧 tex-lru 入队 + 全局容量逐出（所有序列合计 ≤ cap）：逐出跳过
    /// 当前显示帧（shown, cursor）
    fn raw_lru_push(&mut self, key: ImgKey, frame: usize) {
        self.raw_lru.retain(|&(k, f)| !(k == key && f == frame));
        self.raw_lru.push_front((key, frame));
        let cur = self.shown.and_then(|k| self.raw_seqs.get(&k).map(|s| (k, s.cursor)));
        while self.raw_lru.len() > self.cap {
            let Some(pos) = self.raw_lru.iter().rposition(|e| Some(*e) != cur) else {
                break;
            };
            let (k, f) = self.raw_lru.remove(pos).expect("pos 有效");
            if let Some(s) = self.raw_seqs.get_mut(&k) {
                s.frames.remove(&f);
            }
        }
    }

    /// 提交代理读任务（D3）：pending 占位（解码参数随条目存）→ IoJob 入
    /// 调度器队列。读毕 on_done 投 Buffer/Failed 回执；poll 收到 Buffer 后
    /// spawn 纯 CPU 解码 worker（spawn_decode_worker）
    fn submit_base(
        &mut self,
        key: ImgKey,
        source: ImageSource,
        max_dim: u32,
        name: &str,
        class: IoClass,
    ) {
        // 基础档预放大倍率 = 屏幕 DPI（ppp）：150% 缩放屏 ×1.5。低密屏
        // （ppp<1）钳 1.0 免无谓缩小重采样。取发起时刻值；跨屏迁移后
        // 已缓存纹理不回炉（LRU 深度浅，翻几页即换血）
        let factor = (self.ctx.pixels_per_point() as f64).max(1.0);
        // orig-lru 单张准入 = 预算/2：防单张巨图独占预算（当前显示受保护
        // 的那张最坏驻留预算一半，其余合计不超另一半）
        let native_limit = (self.orig_budget / 2) as u64;
        // 会话内方向覆盖（R 键旋转不可写格式路径）：request 时快照下发，
        // worker 覆盖文件 EXIF 方向
        let orient_override = self.rotoverride.get(&key).copied();
        let isp = self.isp.clone();
        self.base_gen += 1;
        let gen = self.base_gen;
        let token = self.next_token;
        self.next_token += 1;
        self.pending.insert(
            key,
            PendingBase {
                at: Instant::now(),
                gen,
                token,
                class,
                max_dim,
                factor,
                isp,
                native_limit,
                orient_override,
            },
        );
        // 读段闭包：纯 IO（读毕由调度器投 Buffer 回执，解码在 poll 侧 spawn）
        let work_source = source;
        let work = Box::new(move || read_source_bytes(&work_source));
        let tx = self.tx.clone();
        let name = name.to_owned();
        let job_name = name.clone();
        let on_done = Box::new(move |r: Result<Vec<u8>, String>| match r {
            Ok(buf) => {
                let _ = tx.send(ImgMsg::Buffer { key, gen, buf, name });
            }
            Err(e) => {
                let _ = tx.send(ImgMsg::Failed { key, error: e, gen });
            }
        });
        self.sched.submit(IoJob {
            name: job_name,
            class,
            token,
            heavy: false,
            work,
            on_done,
        });
    }

    /// 纯 CPU 解码 worker（Buffer 投回后 spawn，设计 §19 D3）：无读段无
    /// 记账——源字节已在内存。解码对畸形文件可能 panic：捕获转 Failed，
    /// 否则线程静默死亡（无 send、无 repaint），UI 永久占位死局
    fn spawn_decode_worker(
        &mut self,
        key: ImgKey,
        buf: Vec<u8>,
        name: &str,
        p: PendingBase,
    ) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let name = name.to_owned();
        let (tx_err, ctx_err) = (tx.clone(), ctx.clone());
        let r = std::thread::Builder::new()
            .name("imgdec".into())
            .spawn(move || {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    decode_image_bytes(
                        buf,
                        &name,
                        p.max_dim,
                        false,
                        p.factor,
                        &p.isp,
                        p.native_limit,
                        p.orient_override,
                    )
                }));
                match r {
                    Ok(Ok((decoded, native, orient))) => {
                        // 直方图在解码线程顺手算（O(像素)，被解码耗时掩盖）：
                        // 静态图全图；动图取首帧
                        let hist = match &decoded {
                            Decoded::Static(img) => Some(Histogram::compute(img)),
                            Decoded::Anim(a) => a.first().map(|(f, _)| Histogram::compute(f)),
                        };
                        let _ = tx.send(ImgMsg::Ready {
                            key,
                            decoded,
                            hist,
                            name,
                            native,
                            orient,
                            gen: p.gen,
                        });
                    }
                    Ok(Err(e)) => {
                        let _ = tx.send(ImgMsg::Failed { key, error: e, gen: p.gen });
                    }
                    Err(_) => {
                        let _ = tx.send(ImgMsg::Failed {
                            key,
                            error: "解码线程 panic".into(),
                            gen: p.gen,
                        });
                    }
                }
                // 唤醒 UI 立即 poll：否则要等下一次重绘（空闲时可迟 100ms+）
                ctx.request_repaint();
            });
        if r.is_err() {
            // 线程起不来（极端）：投 Failed 让 UI 回退重试（error 级确认分支）
            tracing::error!("解码线程创建失败，投 Failed 回退: {key:?}");
            let _ = tx_err.send(ImgMsg::Failed {
                key,
                error: "解码线程创建失败".into(),
                gen: p.gen,
            });
            ctx_err.request_repaint();
        }
    }

    /// 请求解码高清纹理（full 单槽，clamp FULL_MAX_DIM + 像素预算
    /// FULL_MAX_PIXELS）：深放大按需升级，原图 Lanczos ×(ppp×3)（150%
    /// 缩放屏 ×4.5，badge 300% 处 1:1 采样）——绝不在基础纹理（已 ×ppp）
    /// 上级联再放大（两级重采样抹锐边）。倍率内部按屏幕 DPI 取值，调用方
    /// 无需传参。
    /// full 高清档派发：**先查原图缓存再决定读段**——natives 命中 = 纯
    /// CPU 重采样（fast_image_resize + 锐化），零 IO 直接 spawn worker
    /// （full 升级大多数情况走此路径）；未命中 = 真源读，提交调度器
    /// Decode 类任务（设计 §19）。已就绪/在途/已放弃无事可做；full 单槽
    /// 忙时不抢槽——触发方每帧重触发，槽腾出后自然开工
    fn dispatch_full(
        &mut self,
        key: ImgKey,
        source: ImageSource,
        name: &str,
        sharpen: IspConfig,
    ) {
        if self.has_full(key) || self.is_full_pending(key) || self.is_full_failed(key) {
            return;
        }
        // full 单槽互斥：其它条目的 full 在途时不抢槽（双 worker 并发的旧
        // 产物会被 epoch/key 检查丢弃白费一路 IO，且覆盖 full_pending 单槽）
        if self.full_pending.is_some() {
            return;
        }
        // 原图缓存命中即复用（clone 一份：natives 同时服务像素探针不能
        // take；缓冲拷贝 ~10ms 后台线程无感）；未命中走二次解码（真 IO）
        let cached = self
            .natives
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, n)| n.clone());
        let token = self.next_token;
        self.next_token += 1;
        self.full_pending = Some(FullPending {
            key,
            at: Instant::now(),
            // 缓存直 spawn = 纯 CPU 无读段，解码段计时即从现在起
            decode_at: if cached.is_some() { Some(Instant::now()) } else { None },
            token,
        });
        match cached {
            Some(img) => self.spawn_full_worker(key, FullInput::Cached(img), name, sharpen),
            None => self.submit_full_read(key, source, name, sharpen, token),
        }
    }

    /// 原图源：base worker 留存的原图缓存命中即复用（免二次解码，2K 图省
    /// ~300ms，**且零 IO——不占读线程**）；未命中（切图回跳/缓存被换）从源
    /// 重新解码（真 IO，提交调度器 Decode 类任务）。
    /// 升级资格由触发方保证：仅 native ≤ image_max_dim 的图（即基础
    /// 纹理走了预放大）值得升级；超大图原尺寸直进 LRU、深放大交给 GPU
    /// 双线性（二次解码秒级 + 300MB 级显存，增益 <×1.4 不值当）。
    /// 就绪后无缝换画
    /// （几何不变：屏幕矩形按基础纹理算，UV 全图映射对两种分辨率通用）。
    /// 幂等：已就绪/解码中/已放弃直接返回；动图不升级（全帧原图显存
    /// 不可控，触发方已用 is_static 前置过滤，单帧动图落到这里按
    /// FullFailed 放弃即可）
    /// sharpen 直传 config image.image_full_sharpen*（默认开+0.6+σ1.0+降噪）：
    /// 放大前在原图分辨率执行（观感增强，成本 ~50ms，见 sharpen_full）
    pub fn request_full(
        &mut self,
        key: ImgKey,
        source: ImageSource,
        name: &str,
        sharpen: IspConfig,
    ) {
        self.dispatch_full(key, source, name, sharpen);
    }

    /// 提交 full 档代理读任务：单槽占位已由 dispatch_full 完成，IoJob 入
    /// 调度器队列。读毕 on_done 投 FullBuffer（解码参数随消息走）/读失败
    /// 直投 FullFailed
    fn submit_full_read(
        &mut self,
        key: ImgKey,
        source: ImageSource,
        name: &str,
        sharpen: IspConfig,
        token: u64,
    ) {
        tracing::debug!("发起高清解码 {name}（源读）");
        let epoch = self.full_epoch;
        let work_source = source;
        let work = Box::new(move || read_source_bytes(&work_source));
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let name = name.to_owned();
        let job_name = format!("full {name}");
        let on_done = Box::new(move |r: Result<Vec<u8>, String>| {
            let msg = match r {
                Ok(buf) => ImgMsg::FullBuffer { key, epoch, buf, name, sharpen },
                // 读失败：FullFailed 不携带错误文本（UI 保持降采样纹理即可）
                Err(_) => ImgMsg::FullFailed { key, epoch },
            };
            let _ = tx.send(msg);
            ctx.request_repaint();
        });
        self.sched.submit(IoJob {
            name: job_name,
            class: IoClass::Decode,
            token,
            heavy: false,
            work,
            on_done,
        });
    }

    /// 纯 CPU full worker（原图缓存命中直 spawn / FullBuffer 投回后 spawn，
    /// 设计 §19 D3）：无读段无记账。畸形文件可能 panic：捕获转 FullFailed
    /// 防死局
    fn spawn_full_worker(
        &mut self,
        key: ImgKey,
        input: FullInput,
        name: &str,
        sharpen: IspConfig,
    ) {
        tracing::debug!(
            "发起高清解码 {name}（{}）",
            if matches!(input, FullInput::Cached(_)) { "原图缓存复用" } else { "源读" }
        );
        // 高清档倍率 = ppp×3：badge（zoom×ppp）300% 处 full 纹素与物理像素
        // 1:1，300%~400% 主用区间锐度完整；200%~300% 为 0.67~1× 轻微缩采样
        // （静止图无感）。默认阈值 2.0（badge 200% 滚轮档）起接管
        let factor = (self.ctx.pixels_per_point() as f64).max(1.0) * 3.0;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let name = name.to_owned();
        let (tx_err, ctx_err) = (tx.clone(), ctx.clone());
        let epoch = self.full_epoch;
        // 方向事实快照：full 档从源重解码时必须与 base 档同朝向（R 键
        // 写回路径已同步此表，见 record_orientation）
        let orient = self.orientation(key);
        let r = std::thread::Builder::new()
            .name("imgfull".into())
            .spawn(move || {
                // 同 base 解码：畸形文件可能 panic，捕获转 FullFailed 防死局
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match input {
                    FullInput::Cached(img) => {
                        tracing::debug!("高清解码复用原图缓存{} {name}", sharpen.tag());
                        Ok(build_full(img, factor, &sharpen))
                    }
                    FullInput::Bytes(buf) => {
                        // full 档：原图即输入不保留 native（native_limit 传 0）。
                        // 方向走方向事实表快照（base 解码已记录/写回路径已同步）
                        match decode_image_bytes(
                            buf,
                            &name,
                            FULL_MAX_DIM,
                            true,
                            factor,
                            &sharpen,
                            0,
                            Some(orient),
                        ) {
                            Ok((Decoded::Static(img), _, _)) => Ok(img),
                            // 单帧动图取唯一帧当静态原图
                            Ok((Decoded::Anim(mut a), _, _)) if a.len() == 1 => {
                                Ok(a.pop().expect("len==1").0)
                            }
                            Ok(_) | Err(_) => Err(()),
                        }
                    }
                }));
                let msg = match r {
                    Ok(Ok(img)) => ImgMsg::FullReady { key, img, name, epoch },
                    Ok(Err(())) | Err(_) => ImgMsg::FullFailed { key, epoch },
                };
                let _ = tx.send(msg);
                ctx.request_repaint();
            });
        if r.is_err() {
            // 线程起不来（极端）：投 FullFailed 放弃（UI 保持降采样纹理，
            // error 级确认分支）
            tracing::error!("full 解码线程创建失败，投 FullFailed: {key:?}");
            let _ = tx_err.send(ImgMsg::FullFailed { key, epoch });
            ctx_err.request_repaint();
        }
    }

    /// 每帧排空回传通道：收 Buffer spawn 解码 worker，上传纹理进 LRU，收集事件
    pub fn poll(&mut self) -> Vec<ImgEvent> {
        // 看门狗：pending 超时（读卡死/消息丢失的兜底）——剔除允许
        // 下次 play/预取重新发起，否则该图永久占位。代理读模型无记账可回：
        // 剔除清 pending + cancel_token 摘除仍在排队的旧任务（防重发堆积），
        // 迟到 buffer/产物按 gen 代次校验丢弃（设计 §19 D6）
        let now = Instant::now();
        let expired: Vec<ImgKey> = self
            .pending
            .iter()
            .filter(|(_, p)| now.duration_since(p.at) > PENDING_TIMEOUT)
            .map(|(k, _)| *k)
            .collect();
        for k in expired {
            if let Some(p) = self.pending.remove(&k) {
                // 摘除排队旧任务（在读任务不摘——读毕按代次丢弃）；
                // error 级确认超时剔除分支
                let dropped = self.sched.cancel_token(p.class, p.token);
                tracing::error!(
                    "解码超时（>{PENDING_TIMEOUT:?}）剔除，可重试: {k:?}（摘队 {dropped}）"
                );
            }
        }
        // raw 帧看门狗（与 RawFrameService 同款分段计时）：读段超
        // FULL_READ_TIMEOUT（整帧 24~48MB，NAS 慢盘大读常态）/ 解码段超
        // PENDING_TIMEOUT → 剔除占位可重试（摘队），不记终态失败
        let raw_expired: Vec<(ImgKey, usize)> = self
            .raw_pending
            .iter()
            .filter(|(_, p)| match p.decode_at {
                Some(t0) => now.duration_since(t0) > PENDING_TIMEOUT,
                None => now.duration_since(p.at) > FULL_READ_TIMEOUT,
            })
            .map(|(k, _)| *k)
            .collect();
        for k in raw_expired {
            if let Some(p) = self.raw_pending.remove(&k) {
                let dropped = self.sched.cancel_token(p.class, p.token);
                tracing::error!(
                    "raw 帧解码超时剔除，可重试: {k:?}（摘队 {dropped}）"
                );
            }
        }
        // 原图看门狗（分段计时，设计 §19）：读段超时 = 可重试剔除（排队+
        // 读段慢是 NAS 常态，放宽 FULL_READ_TIMEOUT 且不进 full_failed，
        // 触发方重触发自然重发）；解码段超时 = 永久放弃（重触发条件
        // zoom≥0.95 在显示期间恒成立，可重试会无限重解卡死图）
        if let Some(fp) = self.full_pending.clone() {
            match fp.decode_at {
                Some(t0) => {
                    if now.duration_since(t0) > PENDING_TIMEOUT {
                        let k = fp.key;
                        tracing::error!("原图解码超时（>{PENDING_TIMEOUT:?}）放弃: {k:?}");
                        self.full_pending = None;
                        self.full_failed = Some(fp.key);
                    }
                }
                None => {
                    if now.duration_since(fp.at) > FULL_READ_TIMEOUT {
                        let dropped = self.sched.cancel_token(IoClass::Decode, fp.token);
                        let k = fp.key;
                        tracing::error!(
                            "原图读段超时（>{FULL_READ_TIMEOUT:?}）剔除，可重试: {k:?}（摘队 {dropped}）"
                        );
                        self.full_pending = None;
                    }
                }
            }
        }
        let mut out = Vec::new();
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                ImgMsg::Buffer { key, gen, buf, name } => {
                    // 代次验证（不 remove：pending 占位要保留到 Ready 产物
                    // 落地——在读+解码全程 is_pending 恒真，heal 不重复补发；
                    // Ready 臂负责移除）：代次不符 = 本请求已被 invalidate/
                    // 看门狗剔除——迟到 buffer 丢弃（取消语义，设计 §19 D3）。
                    // 命中即刷新计时（分段计时：解码段独立起算，慢盘大图
                    // 读+解码全程 >10s 不再误判重发）
                    if let Some(p) = self
                        .pending
                        .get_mut(&key)
                        .filter(|p| p.gen == gen)
                    {
                        p.at = now;
                        let p = p.clone();
                        self.spawn_decode_worker(key, buf, &name, p);
                    } else {
                        tracing::debug!("迟到 Buffer 丢弃（代次不符）{key:?}");
                    }
                }
                ImgMsg::Ready {
                    key,
                    decoded,
                    hist,
                    name,
                    native,
                    orient,
                    gen,
                } => {
                    // 代次验证（先验再 remove：pending 里的条目可能是按新
                    // 代次重发的请求，误 remove 会吃掉新请求的占位，新 worker
                    // 结果反而无处落地）：代次不符 = 本 worker 已被
                    // invalidate/看门狗剔除——迟到产物（旧解码/增强配置的
                    // 纹理）丢弃。记账已前移至 worker 读毕（消息不再回账，
                    // 见 iosched.rs 槽位语义）
                    let gen_ok = self
                        .pending
                        .get(&key)
                        .is_some_and(|p| p.gen == gen);
                    if !gen_ok {
                        tracing::debug!("迟到 Ready 丢弃（代次不符）[{name}]");
                        continue;
                    }
                    self.pending.remove(&key);
                    // 方向事实表：R 键旋转基准（无覆盖时 = 文件 tag 值）
                    self.orientations.insert(key, orient);
                    // 原图入 LRU（容量随当前栏数自适应 = 纹理缓存保护集同
                    // 语义"栏数 + 2"，单图 3、对比 n 栏 n+2；封顶逐出最旧；
                    // full 就绪/失败不再清空——像素探针在 full 档显示下仍需
                    // 原图取样）
                    if let Some(n) = native {
                        // orig-lru 预算准入：超单张准入（预算/2）不驻留（探针/
                        // full 复用/对比度重建对该图退回旧行为）。张数 cap +
                        // 字节预算双护栏逐出最旧；当前显示与对比保护集跳过
                        //（全保护时暂时超支，随显示切换自然可逐出）
                        let bytes = n.as_bytes().len();
                        if bytes <= self.orig_budget / 2 {
                            self.natives.push_front((key, n));
                            self.natives_bytes += bytes;
                            let cap = self
                                .shown_multi
                                .len()
                                .max(if self.shown.is_some() { 1 } else { 0 })
                                + 2;
                            while self.natives.len() > cap
                                || self.natives_bytes > self.orig_budget
                            {
                                let Some(pos) = self
                                    .natives
                                    .iter()
                                    .rposition(|(k, _)| !self.is_protected(k))
                                else {
                                    break;
                                };
                                if let Some((_, old)) = self.natives.remove(pos) {
                                    self.natives_bytes -= old.as_bytes().len();
                                }
                            }
                        }
                    }
                    // 计时：与解码日志对照，量化"解码 vs 纹理上传"占比
                    let t = std::time::Instant::now();
                    // per-file 对比度：poll 上传期应用 LUT——解码发起在先、调
                    // 对比度在后也恒拿到最新值（worker 不读 contrast_map，
                    // 无竞态）；n≠0 时直方图改在 LUT 后像素上重算（"显示帧
                    // 与直方图一致"语义），worker 按原值算的直方图丢弃；
                    // n==0 原样直传零开销
                    let lut = {
                        let m = self.contrast_map.borrow();
                        m.get(&key).and_then(|&n| contrast_lut(n))
                    };
                    let (frames, delays, hist) = match decoded {
                        Decoded::Static(mut image) => {
                            if let Some(l) = &lut {
                                apply_contrast(&mut image, l);
                            }
                            let hist = match &lut {
                                Some(_) => Some(Histogram::compute(&image)),
                                None => hist,
                            };
                            let tex = self.tex(&key, 0, image);
                            (vec![tex], vec![Duration::ZERO], hist)
                        }
                        Decoded::Anim(anim) => {
                            let delays = anim.iter().map(|(_, d)| *d).collect::<Vec<_>>();
                            let mut first: Option<egui::ColorImage> = None;
                            let frames = anim
                                .into_iter()
                                .enumerate()
                                .map(|(i, (mut img, _))| {
                                    if let Some(l) = &lut {
                                        apply_contrast(&mut img, l);
                                    }
                                    if i == 0 {
                                        first = Some(img.clone());
                                    }
                                    self.tex(&key, i, img)
                                })
                                .collect::<Vec<_>>();
                            let hist = match &lut {
                                Some(_) => first.as_ref().map(Histogram::compute),
                                None => hist,
                            };
                            (frames, delays, hist)
                        }
                    };
                    let n = frames.len();
                    self.cache_push(
                        key,
                        Cached {
                            frames,
                            delays,
                            cur: 0,
                            next_at: None,
                            hist,
                        },
                    );
                    tracing::debug!(
                        "纹理上传[{name}] lru {} 帧: {}ms",
                        n,
                        t.elapsed().as_millis()
                    );
                    out.push(ImgEvent::Ready(key));
                }
                ImgMsg::Failed { key, error, gen } => {
                    // 代次先验再 remove（同 Ready：旧 worker 迟到失败不吃掉
                    // 新代次请求的 pending 占位）。记账已前移至 worker 读毕
                    //（含读失败路径；panic 于读段时由看门狗回账兜底）
                    if self
                        .pending
                        .get(&key)
                        .is_some_and(|p| p.gen == gen)
                    {
                        self.pending.remove(&key);
                        out.push(ImgEvent::Failed(key, error));
                    }
                }
                ImgMsg::FullReady { key, mut img, name, epoch } => {
                    // 记账已前移至 worker 读毕。
                    // 只认当前 pending 的 key + 当前代次：槽已换条目/被
                    // invalidate 的旧 worker 迟到消息丢弃（其产物是旧配置
                    // 参数，不能顶掉 invalidate 后按新配置发起的请求）。
                    // 代次先验再 take——误 take 会吃掉新请求的 pending，
                    // 新 worker 的结果反而无处落地
                    if self
                        .full_pending
                        .as_ref()
                        .is_some_and(|fp| fp.key == key)
                        && epoch == self.full_epoch
                    {
                        self.full_pending = None;
                        let t = std::time::Instant::now();
                        // full 纹理同步 per-file 对比度（与 base 纹理同标尺，深
                        // 放大与 base 档观感连续）
                        let g = self.contrast_map.borrow().get(&key).copied().unwrap_or(0);
                        if let Some(l) = contrast_lut(g) {
                            apply_contrast(&mut img, &l);
                        }
                        let tex = self.ctx.load_texture(
                            format!("img-full-{}-{}", key.0, key.1),
                            img,
                            TEX_OPTS_FULL,
                        );
                        tracing::debug!("纹理上传[{name}] full: {}ms", t.elapsed().as_millis());
                        self.full = Some((key, tex));
                        // 原图保留在 natives LRU（像素探针在 full 档显示下
                        // 仍需原图取样，不再随 full 就绪释放）
                    }
                }
                ImgMsg::FullFailed { key, epoch } => {
                    // 记账已前移至 worker 读毕。
                    if self
                        .full_pending
                        .as_ref()
                        .is_some_and(|fp| fp.key == key)
                        && epoch == self.full_epoch
                    {
                        self.full_pending = None;
                        // error 级确认失败分支（UI 保持降采样纹理）
                        tracing::error!("原图解码失败，保持降采样纹理: {key:?}");
                        self.full_failed = Some(key);
                    }
                }
                ImgMsg::FullBuffer { key, epoch, buf, name, sharpen } => {
                    // 读毕投递（设计 §19 D3）：代次 + 单槽 key 双验证，不符
                    // 丢弃（取消语义）；命中即 spawn 纯 CPU full worker，
                    // 并切换看门狗到解码段计时
                    if self
                        .full_pending
                        .as_ref()
                        .is_some_and(|fp| fp.key == key)
                        && epoch == self.full_epoch
                    {
                        if let Some(fp) = self.full_pending.as_mut() {
                            fp.decode_at = Some(Instant::now());
                        }
                        self.spawn_full_worker(key, FullInput::Bytes(buf), &name, sharpen);
                    } else {
                        tracing::debug!("迟到 FullBuffer 丢弃（代次不符）{key:?}");
                    }
                }
                ImgMsg::RawBuffer { key, frame, gen, data, info, resolved } => {
                    // 排列解析结果入序列缓存（无论占位是否在途：解析值是
                    // per-file 事实，迟到/被剔请求的探测结果同样有效）
                    if let Some(r) = &resolved {
                        self.set_raw_resolved(key, r.clone());
                    }
                    // 占位归属校验（代次）：已剔除（看门狗/invalidate）或已被
                    // 重发覆盖（调对比度）的请求迟到回执丢弃
                    let Some(p) = self
                        .raw_pending
                        .get_mut(&(key, frame))
                        .filter(|p| p.gen == gen)
                    else {
                        tracing::debug!("迟到 RawBuffer 丢弃（代次不符）{key:?} f{frame}");
                        continue;
                    };
                    p.decode_at = Some(Instant::now());
                    let p = p.clone();
                    let contrast = self.contrast_map.borrow().get(&key).copied().unwrap_or(0);
                    self.spawn_raw_worker(key, frame, gen, data, info, contrast, p.isp);
                }
                ImgMsg::RawReady { key, frame, gen, img, hist, checkpoint } => {
                    let gen_ok = self
                        .raw_pending
                        .get(&(key, frame))
                        .is_some_and(|p| p.gen == gen);
                    if !gen_ok {
                        tracing::debug!("迟到 RawReady 丢弃（代次不符）{key:?} f{frame}");
                        continue;
                    }
                    // 占位出队时取走提交期哈希（产物元数据：后续幂等守卫比对）
                    let hash = self
                        .raw_pending
                        .remove(&(key, frame))
                        .map(|p| p.isp_hash)
                        .unwrap_or(0);
                    let contrast = self.contrast_map.borrow().get(&key).copied().unwrap_or(0);
                    let tex = self.ctx.load_texture(
                        format!("img-raw-{}-{}-f{frame}", key.0, key.1),
                        img,
                        TEX_OPTS,
                    );
                    if let Some(s) = self.raw_seqs.get_mut(&key) {
                        s.frames.insert(
                            frame,
                            RawFrameTex { contrast, isp_hash: hash, tex, hist, checkpoint },
                        );
                    }
                    self.raw_lru_push(key, frame);
                    out.push(ImgEvent::Ready(key));
                }
                ImgMsg::RawFailed { key, frame, gen, error } => {
                    if self
                        .raw_pending
                        .get(&(key, frame))
                        .is_some_and(|p| p.gen == gen)
                    {
                        self.raw_pending.remove(&(key, frame));
                        // 只对当前显示帧报 Failed（UI 回退 mpv）；预取帧失败
                        // 只记日志（翻到时 request 守卫不命中会重发）
                        let cur = self.raw_seqs.get(&key).map(|s| s.cursor);
                        if cur == Some(frame) {
                            out.push(ImgEvent::Failed(key, error));
                        } else {
                            tracing::debug!("raw 预取帧解码失败 {key:?} f{frame}: {error}");
                        }
                    }
                }
            }
        }
        out
    }

    /// 像素探针取样（alt+点击）：从原图 LRU 按归一化图像坐标 (0..1) 取
    /// 最近像素的 RGB。显示纹理是重采样/插值结果，取样值必须来自原图；
    /// 返回 (原图像素坐标, RGB)。原图未保留（动图/超大图/已逐出）= None
    pub fn original_pixel(&self, key: ImgKey, uv: egui::Vec2) -> Option<((u32, u32), [u8; 3])> {
        let (_, img) = self.natives.iter().find(|(k, _)| *k == key)?;
        let (w, h) = (img.width(), img.height());
        if w == 0 || h == 0 {
            return None;
        }
        let x = ((uv.x * w as f32) as i32).clamp(0, w as i32 - 1) as u32;
        let y = ((uv.y * h as f32) as i32).clamp(0, h as i32 - 1) as u32;
        let p = img.get_pixel(x, y);
        Some(((x, y), [p[0], p[1], p[2]]))
    }

    /// 原图尺寸（像素探针跨栏同步判分辨率相等用；未保留 = None）
    pub fn native_size(&self, key: ImgKey) -> Option<(u32, u32)> {
        self.natives
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, img)| (img.width(), img.height()))
    }

    /// 当前应显示的帧（动图按 next_at 推进切帧）。返回 `(纹理, 距下次切帧)`，
    /// 静态图/未到点 = None 时长。UI 每帧对当前 key 调用并
    /// `request_repaint_after(delay)` 驱动动画；命中即提至 LRU 队首
    pub fn frame(&mut self, key: ImgKey) -> Option<(egui::TextureHandle, Option<Duration>)> {
        self.frame_ex(key, true)
    }

    /// 直方图（静态图全图 / 动图首帧 / raw 当前帧），随纹理进 LRU。
    /// 未解码/已逐出 = None；UI 覆盖层据此显示"解码中/不可用"。
    /// 不触碰 LRU 时序（不像 frame() 提队首——只读旁路，不干扰翻页保护语义）
    pub fn histogram(&self, key: ImgKey) -> Option<&Histogram> {
        if let Some(h) = self.raw_frame_now(key).map(|t| &t.hist) {
            return Some(h);
        }
        self.pos(key)
            .and_then(|p| self.cache.get(p))
            .and_then(|(_, c)| c.hist.as_ref())
    }

    /// raw 序列当前游标帧的缓存条目（未就绪/已逐出 = None）
    fn raw_frame_now(&self, key: ImgKey) -> Option<&RawFrameTex> {
        let s = self.raw_seqs.get(&key)?;
        s.frames.get(&s.cursor)
    }

    /// orig-lru 逐出保护：单图当前显示或对比显示集合内的条目不可逐出
    fn is_protected(&self, k: &ImgKey) -> bool {
        self.shown.as_ref() == Some(k) || self.shown_multi.contains(k)
    }

    /// per-file 对比度 W/S 重放（App 写 contrast_map 后调用）。natives 命中 →
    /// finish_static 精确复现 base 管线（sharpen OFF，与首次解码同代码路径）
    /// → LUT → 上传 + 直方图重算，毫秒级；未命中（动图 / 超预算巨图 /
    /// native 已逐出）→ 清该条纹理缓存返回 false，调用方重发 request——
    /// 解码结果在 poll 上传期按最新对比度落 LUT，连按自洽无需防抖。
    /// n==0 同样走重建（从带旧对比度的显示纹理回到原值）。full 槽同步
    /// 失效——缩放中的 full 由现有 per-frame ensure 按需重触发
    ///（natives 命中免二次熵解码）
    pub fn refresh_contrast(&mut self, key: ImgKey, max_dim: u32) -> bool {
        // raw 序列：contrast 在 worker 内进 pipe（直方图同源），不能像图片
        // 那样 native 重建——按新 contrast 重发游标帧 + ±1（帧号相同、
        // contrast 不同即陈旧；旧代次在途产物按 gen 丢弃）
        if let Some(seq) = self.raw_seq(key) {
            self.request_raw(key, seq, &format!("{key:?}"), IoClass::Decode);
            return true;
        }
        if self.full.as_ref().is_some_and(|(k, _)| *k == key) {
            self.full = None;
        }
        if self.full_failed.as_ref() == Some(&key) {
            self.full_failed = None;
        }
        let g = self.contrast_map.borrow().get(&key).copied().unwrap_or(0);
        let Some(native) = self
            .natives
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, n)| n.clone())
        else {
            if let Some(pos) = self.pos(key) {
                self.cache.remove(pos);
            }
            return false;
        };
        let factor = (self.ctx.pixels_per_point() as f64).max(1.0);
        let rebuilt = finish_static(native, max_dim, false, factor, &self.isp, 0)
            .ok()
            .and_then(|(d, _)| match d {
                Decoded::Static(out) => Some(out),
                _ => None,
            });
        let Some(mut img) = rebuilt else {
            if let Some(pos) = self.pos(key) {
                self.cache.remove(pos);
            }
            return false;
        };
        if let Some(l) = contrast_lut(g) {
            apply_contrast(&mut img, &l);
        }
        let hist = Histogram::compute(&img);
        let tex = self.tex(&key, 0, img);
        let cached = Cached {
            frames: vec![tex],
            delays: vec![Duration::ZERO],
            cur: 0,
            next_at: None,
            hist: Some(hist),
        };
        // 原条目在位则原位替换（保留 LRU 位置）；不在位（refresh 先于
        // 首次上传到达等边缘时序）按新条目推入
        if self.pos(key).is_some() {
            self.cache.remove(self.pos(key).expect("pos 有效"));
        }
        self.cache_push(key, cached);
        true
    }

    /// 对比模式变体：非主栏调用传 `drop_stale_full=false`——多栏每帧轮流
    /// frame() 不同 key，若人人都弃槽会把主栏刚升级的 full 纹理立即抖掉；
    /// 只有主栏（真正拥有 full 槽的栏）走 true，主栏切换时自然淘汰旧槽
    pub fn frame_ex(
        &mut self,
        key: ImgKey,
        drop_stale_full: bool,
    ) -> Option<(egui::TextureHandle, Option<Duration>)> {
        // raw 序列：当前游标帧（无播放时钟——多帧图片模型，翻帧由 raw_step
        // 驱动；rest 恒 None）。提 raw_lru 队首 + 标记显示中（逐出保护）
        if self.raw_seqs.contains_key(&key) {
            self.shown = Some(key);
            if drop_stale_full && self.full.as_ref().is_some_and(|(k, _)| *k != key) {
                self.full = None;
            }
            let cur = self.raw_seqs[&key].cursor;
            self.raw_lru_push(key, cur);
            let tex = self.raw_frame_now(key).map(|t| t.tex.clone());
            return tex.map(|t| (t, None));
        }
        let pos = self.pos(key)?;
        // 原图单槽生命周期跟随显示条目：切条目即弃（旧原图显存大不留驻）；
        // 放弃标记不清——解码失败是确定性的，重试只会再失败一遍
        if drop_stale_full && self.full.as_ref().is_some_and(|(k, _)| *k != key) {
            self.full = None;
        }
        // 标记显示中：cache_push 逐出时跳过（预取洪水不再挤掉正在显示的图）
        self.shown = Some(key);
        let (_, mut c) = self.cache.remove(pos).expect("pos 有效");
        if c.frames.len() > 1 {
            let now = Instant::now();
            match c.next_at {
                // 首次显示：起播时钟（当前帧延迟后切下一帧）
                None => c.next_at = Some(now + c.delays[c.cur]),
                Some(next) if now >= next => {
                    c.cur = (c.cur + 1) % c.frames.len();
                    c.next_at = Some(now + c.delays[c.cur]);
                }
                _ => {}
            }
        }
        let rest = c
            .next_at
            .filter(|_| c.frames.len() > 1)
            .map(|t| t.saturating_duration_since(Instant::now()));
        let frame = c.frames[c.cur].clone();
        self.cache.push_front((key, c));
        // 原图同步提队首：native 生命周期跟随纹理 LRU 时序（"纹理在 ⇔ 原图
        // 在"不变量）。否则来回浏览后两队列顺序分叉——纹理因最近查看留在
        // tex-lru，native 却因解码较早被挤出且切回时 has() 命中纹理不重解码，
        // native 永不回归 → 像素探针永久"原图未保留"（shoot dump 实测踩中）
        if let Some(i) = self.natives.iter().position(|(k, _)| *k == key) {
            let n = self.natives.remove(i).expect("i 有效");
            self.natives.push_front(n);
        }
        Some((frame, rest))
    }

    /// 上传一帧纹理（命名带帧号，GPU profiler 可读）
    fn tex(&self, key: &ImgKey, i: usize, image: egui::ColorImage) -> egui::TextureHandle {
        self.ctx
            .load_texture(format!("img-{}-{}-f{i}", key.0, key.1), image, TEX_OPTS)
    }

    /// 缓存命中判定（不打乱 LRU 顺序；`cached` 会把命中项移到队首）。
    /// raw 序列：当前游标帧就绪才算命中（翻帧后新帧未就绪 = 未命中，
    /// UI 占位/自愈逻辑与图片一致）
    pub fn has(&self, key: ImgKey) -> bool {
        if self.raw_seqs.contains_key(&key) {
            return self.raw_frame_now(key).is_some();
        }
        self.pos(key).is_some()
    }

    /// 解码中（含等待 poll）判定
    pub fn is_pending(&self, key: ImgKey) -> bool {
        if let Some(s) = self.raw_seqs.get(&key) {
            return self.raw_pending.contains_key(&(key, s.cursor));
        }
        self.pending.contains_key(&key)
    }

    /// 清空调度器排队任务（换压缩包/进出对比时调用）：在途读允许跑完，
    /// 迟到 buffer 按代次校验自然丢弃（取消语义，设计 §19 D3）。full 单槽
    /// 占位同步清掉 + 代次递增——否则排队中的 full 任务被 cancel 后
    /// FullBuffer 永不到，旧 key 占住单槽直至超时，期间新请求全部 no-op
    pub fn clear_queued(&mut self) {
        self.sched.cancel(IoClass::Decode);
        self.sched.cancel(IoClass::Prefetch);
        self.pending.clear();
        self.raw_pending.clear();
        self.raw_gen += 1;
        if self.full_pending.take().is_some() {
            self.full_epoch += 1;
        }
    }

    /// 静态图判定（动图不做原图升级：全帧原图显存不可控）。raw 帧无"原图"
    /// 可升级（§23.8：不进 full-slot），恒 false
    pub fn is_static(&self, key: ImgKey) -> bool {
        if self.raw_seqs.contains_key(&key) {
            return false;
        }
        self.cache
            .iter()
            .any(|(k, c)| *k == key && c.frames.len() == 1)
    }

    /// raw 序列清理（退出/切换 raw 文件时调用）：清序列表 + 帧表 + 在途
    /// 占位（摘队）。序列元数据随 key 一并丢弃（下次 play 重建）
    pub fn retain_raw_seqs(&mut self, keys: &[ImgKey]) {
        let stale: Vec<ImgKey> = self
            .raw_seqs
            .keys()
            .filter(|k| !keys.contains(k))
            .copied()
            .collect();
        for k in stale {
            self.invalidate_raw(k);
            self.raw_seqs.remove(&k);
        }
    }

    /// 原图纹理是否就绪
    pub fn has_full(&self, key: ImgKey) -> bool {
        self.full.as_ref().is_some_and(|(k, _)| *k == key)
    }

    /// 原图解码中判定
    pub fn is_full_pending(&self, key: ImgKey) -> bool {
        self.full_pending.as_ref().is_some_and(|fp| fp.key == key)
    }

    /// 原图已放弃判定（失败/超时/动图）：不再重试
    pub fn is_full_failed(&self, key: ImgKey) -> bool {
        self.full_failed == Some(key)
    }

    /// 取原图纹理（匹配单槽才有效；未就绪 = None）
    pub fn full_tex(&self, key: ImgKey) -> Option<egui::TextureHandle> {
        self.full
            .as_ref()
            .filter(|(k, _)| *k == key)
            .map(|(_, t)| t.clone())
    }

    /// 屏幕密度（发起解码与 UI"100%"落点共用同一取值来源）
    pub fn ppp(&self) -> f32 {
        self.ctx.pixels_per_point()
    }

    fn pos(&self, key: ImgKey) -> Option<usize> {
        self.cache.iter().position(|(k, _)| *k == key)
    }

    /// 入缓存并逐出最久未用（超容量时）；逐出跳过 key（刚推入）、shown
    /// （正在显示）与 shown_multi（对比模式各栏）。全都不堪逐时允许临时
    /// 超容（break），下次推入再收缩
    fn cache_push(&mut self, key: ImgKey, c: Cached) {
        self.cache.push_front((key, c));
        let shown = self.shown;
        while self.cache.len() > self.cap {
            let Some(victim) = self.cache.iter().rposition(|(k, _)| {
                *k != key && Some(*k) != shown && !self.shown_multi.contains(k)
            }) else {
                break;
            };
            self.cache.remove(victim);
        }
    }
}

/// per-file 显示对比度步进标尺：n = 按键次数（正 = 增强），每步对比度斜率
/// ×1.25（降低 ×0.8 = 精确逆操作）。图片/raw 软解 LUT 路径的步数上限：
/// 斜率 1.25^6 ≈ 3.8 时画面已接近黑白两色，再大无意义
pub(crate) const CONTRAST_STEP_MAX: i32 = 6;
/// mpv 路径步数上限：contrast 属性域 ±100，一步斜率 ×1.25 ≈ contrast ±25，
/// ±4 步即触属性边界——钳住防"OSD 倍率在涨画面却不再变化"
pub(crate) const CONTRAST_STEP_MAX_MPV: i32 = 4;

/// per-file 对比度标尺 / LUT：单一实现在 isp::rgb::contrast（pipe 末端站与
/// imgview poll 上传期共用），此处 re-export 保持 UI 层调用路径不变
pub(crate) use crate::isp::rgb::contrast::{contrast_label, contrast_lut};

/// LUT 逐像素应用到 ColorImage（RGB 查表，alpha 不动）。O(像素) 单次遍历，
/// 4K 图 ~10ms——W/S 按键重放在 UI 线程可接受。egui 类型桥接留在 imgview
/// （isp 不依赖 egui）
pub(crate) fn apply_contrast(img: &mut egui::ColorImage, lut: &[u8; 256]) {
    for px in &mut img.pixels {
        // ColorImage 像素为预乘 alpha（from_rgba_unmultiplied 构造），
        // 重建时保持 alpha 通道语义一致
        *px = egui::Color32::from_rgba_unmultiplied(
            lut[px.r() as usize],
            lut[px.g() as usize],
            lut[px.b() as usize],
            px.a(),
        );
    }
}

/// 后台线程主体：读源 → 解码（gif/webp 逐帧）→ 尺寸适配 → RGBA。
/// full=false 基础档（factor=ppp）/ true 高清档（factor=ppp×3），
/// 两档策略见 resample；factor 由 ImageService 按屏幕 DPI 内部取值；
/// sharpen = 高清档 ISP 参数快照（`cfg.isp`，热重载后新请求随消息走新值；
/// 基础档测试传 [`IspConfig::OFF`]——尺寸编排不受开关控制）
/// 返回 (结果, 原图保留)：原图仅基础档静态且满足 orig-lru 准入时带回
///（小图 native×factor ≤ max_dim 同预放大判据，或字节数 ≤ 单张准入
/// native_limit_bytes = orig 预算/2），供 full 升级复用/像素探针/per-file
/// 对比度重建三个消费者使用
/// 旧签名包装（现仅测试调用；生产链路走 decode_image_orient）。
#[cfg(test)]
fn decode_image(
    source: &ImageSource,
    max_dim: u32,
    full: bool,
    factor: f64,
    name: &str,
    sharpen: &IspConfig,
    native_limit_bytes: u64,
) -> Result<(Decoded, Option<image::DynamicImage>), String> {
    // 无方向覆盖的默认入口（单测与 full 档旧调用形态）
    decode_image_orient(source, max_dim, full, factor, name, sharpen, native_limit_bytes, None)
        .map(|(d, n, _)| (d, n))
}

/// 源读（读段，I1）：闸门持有方调用——**一次 IO 拿全源字节**（设计 §18 C7：
/// File 分支现状是"EXIF 头开一次 + 解码流式开一次"两次 NAS round trip，
/// 拆分后合一；Stream 分支 read_to_end 原样）
fn read_source_bytes(source: &ImageSource) -> Result<Vec<u8>, String> {
    match source {
        ImageSource::File(path) => {
            std::fs::read(path).map_err(|e| format!("读取图片失败: {e}"))
        }
        ImageSource::Stream(vfs, entry) => {
            let mut vf = vfs
                .open_entry(entry)
                .map_err(|e| format!("打开压缩包条目失败: {e}"))?;
            // 条目大小已知：按声明容量预分配（防恶意声明封顶 1 GiB）
            let mut buf = Vec::with_capacity(entry.size.clamp(0, 1024 * 1024 * 1024) as usize);
            vf.read_to_end(&mut buf)
                .map_err(|e| format!("读取压缩包条目失败: {e}"))?;
            Ok(buf)
        }
        // raw 序列不走整文件读（request 对 Raw 变体分流到 request_raw，按帧
        // 经 rawdec::read_frame_bytes 读）；到此处 = 调用方误用
        ImageSource::Raw(_) => Err("Raw 序列不支持整文件读取（应按帧读）".into()),
    }
}

/// 解码段（纯 CPU，源字节已在内存）：RAW 拦截 → EXIF 方向（内存解析，
/// 零额外 IO）→ ImageReader::from_bytes 解码。
/// 返回 (结果, 原图保留, 实际应用的 EXIF 方向)：原图仅基础档静态且满足
/// orig-lru 准入时带回（native_limit_bytes），full 档传 0 不保留
fn decode_image_bytes(
    buf: Vec<u8>,
    name: &str,
    max_dim: u32,
    full: bool,
    factor: f64,
    sharpen: &IspConfig,
    native_limit_bytes: u64,
    orient_override: Option<u8>,
) -> Result<(Decoded, Option<image::DynamicImage>, u8), String> {
    // 相机 RAW 拦截：with_guessed_format 对 ARW/NEF 探不出格式（返回 None），
    // 须按扩展名先行拦截（方案 §4.3）。失败 fall through 原路径——改名伪
    // raw 由 ImageReader 报错 → mpv 回退
    if is_raw_photo_ext(name) {
        if let Ok((img, o)) = decode_raw_preview(&buf, orient_override) {
            tracing::debug!("RAW 预览 [{name}] {}x{} orient={o}", img.width(), img.height());
            return finish_static(img, max_dim, full, factor, sharpen, native_limit_bytes)
                .map(|(d, n)| (d, n, o));
        }
    }
    // EXIF 方向（R 旋转覆盖优先；buf 已在内存走 read_meta_bytes，畸形文件
    // 静默回 1——方向缺失不影响解码主链路）
    let orient = orient_override.unwrap_or_else(|| {
        crate::meta::read_meta_bytes(&buf).map(|m| m.orientation).unwrap_or(1)
    });
    let reader = image::ImageReader::new(std::io::Cursor::new(buf))
        .with_guessed_format()
        .map_err(|e| format!("识别图片格式失败: {e}"))?;
    decode_any(reader, max_dim, full, factor, name, sharpen, native_limit_bytes, orient)
}

/// 读段 + 解码段串接（测试包装用；生产 worker 走两段分离——读毕回账后
/// 解码不占槽，见 spawn_base/spawn_full）
#[cfg(test)]
fn decode_image_orient(
    source: &ImageSource,
    max_dim: u32,
    full: bool,
    factor: f64,
    name: &str,
    sharpen: &IspConfig,
    native_limit_bytes: u64,
    orient_override: Option<u8>,
) -> Result<(Decoded, Option<image::DynamicImage>, u8), String> {
    let buf = read_source_bytes(source)?;
    decode_image_bytes(buf, name, max_dim, full, factor, sharpen, native_limit_bytes, orient_override)
}

/// 按格式分流：gif 与动画 webp 走逐帧解码（单帧归静态）；静态 webp 与其余
/// 格式走单帧 decode。webp 经 `has_animation()`（VP8X 头 ANIM 位）先验分流：
/// 静态文件 `num_frames()==0`、`into_frames` 解出空集（LOG2 踩坑），不可盲目逐帧
fn decode_any<R: BufRead + Seek>(
    reader: image::ImageReader<R>,
    max_dim: u32,
    full: bool,
    factor: f64,
    name: &str,
    sharpen: &IspConfig,
    native_limit_bytes: u64,
    orient: u8,
) -> Result<(Decoded, Option<image::DynamicImage>, u8), String> {
    let fmt = reader.format();
    // 日志用短名（压缩包条目路径不含目录）
    let base = std::path::Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    if fmt == Some(image::ImageFormat::Gif) {
        let t = std::time::Instant::now();
        let dec = image::codecs::gif::GifDecoder::new(reader.into_inner())
            .map_err(|e| format!("打开 GIF 失败: {e}"))?;
        let frames = collect_frames(dec.into_frames(), max_dim)?;
        tracing::debug!(
            "解码 gif [{base}] {} 帧: {}ms",
            frames.len(),
            t.elapsed().as_millis()
        );
        // 动图（含单帧）不保留原图：不做 full 升级，缓存白驻。
        // 动图无方向语义（帧序列已含变换），EXIF 方向不适用
        return Ok(if frames.len() == 1 {
            let (img, _) = frames.into_iter().next().expect("len==1");
            (Decoded::Static(img), None, 1)
        } else {
            (Decoded::Anim(frames), None, 1)
        });
    }
    let t = std::time::Instant::now();
    // webp 分流：动画（VP8X ANIM 位置位）复用 gif 全套逐帧机制——帧迭代
    // 产画布尺寸合成帧 + 毫秒延迟，与 gif 帧完全同构；静态走 ImageDecoder
    // 直解（read_image 自带 seek 回图像数据块），接下方共享尾部
    let img = if fmt == Some(image::ImageFormat::WebP) {
        let dec = image::codecs::webp::WebPDecoder::new(reader.into_inner())
            .map_err(|e| format!("打开 WebP 失败: {e}"))?;
        if dec.has_animation() {
            let t = std::time::Instant::now();
            let frames = collect_frames(dec.into_frames(), max_dim)?;
            tracing::debug!(
                "解码 webp 动画 [{base}] {} 帧: {}ms",
                frames.len(),
                t.elapsed().as_millis()
            );
            // 同 gif：动图（含单帧）不保留原图；方向不适用
            return Ok(if frames.len() == 1 {
                let (img, _) = frames.into_iter().next().expect("len==1");
                (Decoded::Static(img), None, 1)
            } else {
                (Decoded::Anim(frames), None, 1)
            });
        }
        image::DynamicImage::from_decoder(dec).map_err(|e| format!("解码图片失败: {e}"))?
    } else {
        reader.decode().map_err(|e| format!("解码图片失败: {e}"))?
    };
    // EXIF 方向矫正（≤4096 像素级重排，被解码耗时掩盖）：手机横拍照片
    // 依赖此步正立显示；R 键旋转覆盖与文件 tag 同走一个 T(o) 变换
    //（PLAN_image_meta.md §5.A）
    let img = crate::meta::apply_orientation(img, orient);
    // 两档尺寸适配（策略见 resample）：基础档 LRU 存 native×ppp（翻页
    // 即 100% 密度直出）；高清档 full 槽存 native×ppp×3（深放大用，
    // clamp 12288 + 像素预算）。factor 由 ImageService 按屏幕 DPI 定。
    // 共享尾部抽为 finish_static，与 RAW 预览拦截分支共用（方案 §4.3）
    let (w, h) = (img.width(), img.height());
    let (decoded, native) = finish_static(img, max_dim, full, factor, sharpen, native_limit_bytes)?;
    // 尺寸命名日志：native_size 原图 / lru_size 基础纹理 / full_size
    // full 槽纹理（箭头一致 = 未触发重采样，尺寸原样直进）
    let Decoded::Static(out) = &decoded else {
        unreachable!("finish_static 恒返回 Static")
    };
    tracing::debug!(
        "解码 {fmt:?} [{base}] orient={orient} native_size={w}x{h} {}_size={}x{}{}: {}ms",
        if full { "full" } else { "lru" },
        out.size[0],
        out.size[1],
        if full { sharpen.tag() } else { String::new() },
        t.elapsed().as_millis()
    );
    Ok((decoded, native, orient))
}

/// `DynamicImage` → RGB8 紧凑缓冲（剥 alpha；非 RGB8 先转 RGB8）
fn rgb8_of(img: &image::DynamicImage) -> crate::isp::plane::Rgb8 {
    let rgb = img.to_rgb8();
    crate::isp::plane::Rgb8::new(rgb.width(), rgb.height(), rgb.into_raw())
}

/// RGB8 → egui ColorImage（非预乘 RGBA，alpha=255）
fn color_image_rgb8(rgb: crate::isp::plane::Rgb8) -> egui::ColorImage {
    let n = rgb.w as usize * rgb.h as usize;
    let mut px = Vec::with_capacity(n);
    for i in 0..n {
        let p = rgb.px(i);
        px.push(egui::Color32::from_rgb(p[0], p[1], p[2]));
    }
    egui::ColorImage::new([rgb.w as usize, rgb.h as usize], px)
}

/// ISP pipe 执行（imgview 侧桥接）：&DynamicImage → Rgb8 → Frame → pipe →
/// ColorImage。`tier` + `resize` 规格由调用方按档位组装。Err = pipe 为空
/// （零增强零放大，调用方走原 color_image 路径省一次 Rgb8 往返）或执行失败
fn run_isp(
    img: &image::DynamicImage,
    cfg: &IspConfig,
    tier: Tier,
    resize: Option<ResizeSpec>,
) -> Result<egui::ColorImage, String> {
    let pipe = crate::isp::build_pipe(PixelFormat::Rgb8, PixelFormat::Rgb8, cfg, tier)?;
    if pipe.is_empty() {
        return Err(PIPE_EMPTY.to_string());
    }
    let mut frame = Frame::new(PixelData::Rgb8(rgb8_of(img)));
    frame.resize = resize;
    pipe.run(&mut frame, cfg)?;
    match frame.take_px() {
        PixelData::Rgb8(rgb) => Ok(color_image_rgb8(rgb)),
        other => Err(format!("pipe 出口格式不符 {:?}", other.format())),
    }
}

const PIPE_EMPTY: &str = "pipe 为空";

/// 基础档尺寸策略 → (resize 规格, 是否走降采样兜底)：
/// - 最长边 > MAX_TEX_DIM：降采样兜底（small=true，调用方 thumbnail）
/// - native×factor ≤ max_dim 且 factor > 1：预放大 ×factor（cap = max_dim）
/// - 否则原尺寸直进（spec=None → resize 站 skip）
fn resample_spec(w: u32, h: u32, max_dim: u32, factor: f64) -> (Option<ResizeSpec>, bool) {
    let longest = w.max(h);
    if longest > MAX_TEX_DIM {
        return (None, true);
    }
    if factor > 1.0 && (longest as f64 * factor).round() <= max_dim as f64 {
        (
            Some(ResizeSpec { factor, cap: max_dim, max_pixels: u64::MAX }),
            false,
        )
    } else {
        (None, false)
    }
}

/// full 档 resize 规格（×factor 封顶 FULL_MAX_DIM + 像素预算）
fn full_spec(factor: f64) -> ResizeSpec {
    ResizeSpec { factor, cap: FULL_MAX_DIM, max_pixels: FULL_MAX_PIXELS }
}

/// 静态图共享尾部：两档尺寸适配 → RGBA，并按 orig-lru 准入判据决定是否保留
/// 原图。**观感增强经 isp pipe**（架构设计 §23.5.1）：full 档跑完整链
/// csc→denoise→sharpen→csc→resize→antiring；基础档只跑 resize（预放大节点，
/// 无增强——"两次放大"的第一次）。[`decode_any`] 与 RAW 预览拦截分支共用
fn finish_static(
    img: image::DynamicImage,
    max_dim: u32,
    full: bool,
    factor: f64,
    isp: &IspConfig,
    native_limit_bytes: u64,
) -> Result<(Decoded, Option<image::DynamicImage>), String> {
    // 原图保留（仅基础档）：full=true 时原图即输入，无需缓存
    let native = if full {
        None
    } else {
        let longest = img.width().max(img.height());
        let fits_tex = (longest as f64 * factor).round() <= max_dim as f64;
        let fits_budget = native_limit_bytes > 0 && img.as_bytes().len() as u64 <= native_limit_bytes;
        (fits_tex || fits_budget).then(|| img.clone())
    };
    let (w, h) = (img.width(), img.height());
    // 基础档：零增强（降噪/锐化/防振铃归 full 档）；resize 站按档位登记，
    // 尺寸编排（×ppp 预放大）不受开关控制
    let (tier, cfg, spec, thumb) = if full {
        (Tier::Full, isp, Some(full_spec(factor)), false)
    } else {
        let (spec, small) = resample_spec(w, h, max_dim, factor);
        (Tier::Base, &IspConfig::OFF, spec, small)
    };
    let out = if thumb {
        // 病态图（>8192）降采样兜底：image crate thumbnail（mipmap 友好）
        Err("病态图降采样兜底".into())
    } else {
        run_isp(&img, cfg, tier, spec)
    };
    let out = match out {
        Ok(ci) => Decoded::Static(ci),
        Err(reason) => {
            if reason != PIPE_EMPTY && !reason.contains("兜底") {
                tracing::error!("isp pipe [{tier:?}] 失败，回退原路径: {reason}");
            }
            // pipe 为空 = 基础档无预放大（原尺寸直进）/ 病态图降采样
            Decoded::Static(color_image(if thumb {
                thumbnail_cap(img, MAX_TEX_DIM)
            } else {
                img
            }))
        }
    };
    if let Decoded::Static(o) = &out {
        tracing::debug!(
            "isp[{tier:?}] native_size={w}x{h} out_size={}x{}{}",
            o.size[0],
            o.size[1],
            if full { isp.tag() } else { String::new() }
        );
    }
    Ok((out, native))
}

/// full 槽构建（原图缓存命中路径，免读源）：完整 isp 链
/// （原图分辨率增强 → ×factor Lanczos → 防振铃）→ RGBA
fn build_full(img: image::DynamicImage, factor: f64, isp: &IspConfig) -> egui::ColorImage {
    match run_isp(&img, isp, Tier::Full, Some(full_spec(factor))) {
        Ok(ci) => ci,
        Err(e) => {
            tracing::error!("full 档 isp pipe 失败，回退 Lanczos 直放大: {e}");
            color_image(upscale(img, factor, FULL_MAX_DIM))
        }
    }
}

/// 相机 RAW 家族扩展名（Sony ARW 家族 + Nikon NEF 家族），与 config
/// `image_extensions` 中的 raw 段一致，常量硬编码——拦截发生在
/// wants_texture（is_image_ext）放行后的 decode 层，只认这几家。
/// 用 Path::extension 判定，"arw" 这类无扩展名裸名不算（防误伤）
fn is_raw_photo_ext(name: &str) -> bool {
    const RAW_EXTS: &[&str] = &["arw", "nef", "nrw", "srf", "sr2", "arq"];
    std::path::Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| RAW_EXTS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// 相机 RAW 内嵌 JPEG 预览解码（内存源：zip/目录条目已全量读入）。
/// raw-files 只解析文件结构（自带 64KiB 块缓存），读出相机内嵌的最大
/// JPEG 预览再交 image 解码——成本与普通 jpg 同量级，LRU/高清档/
/// 看门狗机制照常生效。识别/解码失败返回 Err，调用方 fall through。
/// 返回 (矫正后位图, 实际应用的 EXIF 方向值)：R 键覆盖优先，否则用
/// raw-files 读出的 Orientation（raw-files 变体与 EXIF 1-8 一一对应）
fn decode_raw_preview(
    bytes: &[u8],
    orient_override: Option<u8>,
) -> Result<(image::DynamicImage, u8), String> {
    let mut f = raw_files::RawFile::from_bytes(bytes).map_err(|e| format!("RAW 识别失败: {e}"))?;
    let pv = f.largest_preview().ok_or("RAW 无内嵌预览")?;
    let jpeg = f
        .read_preview(&pv)
        .map_err(|e| format!("读预览失败: {e}"))?;
    let img = image::load_from_memory(&jpeg).map_err(|e| format!("预览解码失败: {e}"))?;
    let o = orient_override.unwrap_or_else(|| raw_orient_u8(pv.orientation()));
    Ok((crate::meta::apply_orientation(img, o), o))
}

/// raw-files `Orientation` → EXIF 1-8 数值（变体名与 image crate 一一对应）
fn raw_orient_u8(o: raw_files::Orientation) -> u8 {
    use raw_files::Orientation as O;
    match o {
        O::NoTransforms => 1,
        O::FlipHorizontal => 2,
        O::Rotate180 => 3,
        O::FlipVertical => 4,
        O::Rotate90FlipH => 5,
        O::Rotate90 => 6,
        O::Rotate270FlipH => 7,
        O::Rotate270 => 8,
    }
}

/// 帧迭代收集：逐帧尺寸适配 + 延迟钳正 + 帧数封顶
fn collect_frames(
    frames: image::Frames,
    max_dim: u32,
) -> Result<Vec<(egui::ColorImage, Duration)>, String> {
    let mut out = Vec::new();
    for fr in frames {
        let fr = fr.map_err(|e| format!("动画帧解码失败: {e}"))?;
        let delay = anim_delay(fr.delay());
        // 动图不预放大（多帧全驻显存，×factor² 爆炸）；超限降采样
        // ——全帧常驻，6000px 级 GIF ×几十帧会爆显存，静图的"原尺寸
        // 直进"不适用；cap 同样受 8192 硬上限约束（防超大配置+病图）
        let img = thumbnail_cap(
            image::DynamicImage::ImageRgba8(fr.into_buffer()),
            max_dim.min(MAX_TEX_DIM),
        );
        out.push((color_image(img), delay));
        if out.len() >= MAX_ANIM_FRAMES {
            tracing::warn!("动图超 {MAX_ANIM_FRAMES} 帧，截断剩余帧");
            break;
        }
    }
    if out.is_empty() {
        return Err("动画无有效帧".into());
    }
    Ok(out)
}

/// 帧显示时长：GIF 惯例——< 20ms（多为浏览器时代的 0 延迟优化写法）钳到
/// 100ms，否则疯闪；分母 0 等病态值按 100ms 兜底。
/// 注意 `numer_denom_ms` 的比值单位本身就是毫秒（image 0.25 语义：
/// from_numer_denom_ms(n, de) = n/de ms，GIF 解码产出 (delay_cs*10, 1)），
/// 不可再 ×1000；换 µs 计算保留亚毫秒精度
fn anim_delay(d: image::Delay) -> Duration {
    let (n, de) = d.numer_denom_ms();
    let d = Duration::from_micros(n as u64 * 1_000 / de.max(1) as u64);
    if d < Duration::from_millis(20) {
        Duration::from_millis(100)
    } else {
        d
    }
}

/// Lanczos3 ×factor 等比上采样（isp::resize_rgb8 同核：fast_image_resize SIMD
/// U8x3 直入直出；目标尺寸 = isp::target_size 封顶 cap + 像素预算）。
/// 本函数只做 DynamicImage 包装转换——pipe 失败兜底路径用，正常路径走
/// isp::Resize 站
fn upscale(img: image::DynamicImage, factor: f64, cap: u32) -> image::DynamicImage {
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return img;
    }
    let rgb = img.to_rgb8();
    let src = crate::isp::plane::Rgb8::new(w, h, rgb.into_raw());
    let out = crate::isp::resize_rgb8(&src, factor, cap, FULL_MAX_PIXELS);
    image::DynamicImage::ImageRgb8(
        image::RgbImage::from_raw(out.w, out.h, out.data).expect("目标缓冲与尺寸自洽"),
    )
}

/// 等比降到 cap 内（快速 box 采样，缩小超一倍时 mipmap 消摩尔纹）
fn thumbnail_cap(img: image::DynamicImage, cap: u32) -> image::DynamicImage {
    let (w, h) = (img.width(), img.height());
    let longest = w.max(h);
    if longest <= cap {
        return img;
    }
    let scale = cap as f64 / longest as f64;
    let nw = ((w as f64 * scale).round() as u32).max(1);
    let nh = ((h as f64 * scale).round() as u32).max(1);
    img.thumbnail(nw, nh)
}

/// DynamicImage → egui ColorImage（RGBA，unmultiplied——egui 内部预乘）
fn color_image(img: image::DynamicImage) -> egui::ColorImage {
    let rgba = img.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw())
}

// ---- 缩放/平移几何（纯函数，UI 层复用 + 单测） ----

/// 适应窗口的缩放倍率：纹理按此倍率显示恰好装进视口（保持纵横比）
pub fn fit_scale(viewport: egui::Rect, native: egui::Vec2) -> f32 {
    let (vw, vh) = (viewport.width().max(1.0), viewport.height().max(1.0));
    (vw / native.x).min(vh / native.y)
}

/// 缩放后的平移量：保持屏幕锚点 `rel`（相对视口中心）下的图像点不动。
/// `pan` = 图像中心相对视口中心的偏移；`rel = 锚点 - 视口中心`
pub fn zoom_pan(pan: egui::Vec2, cur_zoom: f32, new_zoom: f32, rel: egui::Vec2) -> egui::Vec2 {
    let cz = cur_zoom.max(f32::EPSILON);
    // 锚点下的图像坐标（相对图像中心，单位 = 原生像素）
    let ip = (rel - pan) / cz;
    // 新倍率下让同一图像坐标仍落在锚点下
    rel - ip * new_zoom
}

/// 平移边界：图大于视口的轴，图像边缘不得露进视口（拖不丢，画面总覆盖该轴）；
/// 图不大于视口的轴归零居中（fit/矮图拖拽自动回位，标准看图行为）
pub fn clamp_pan(pan: egui::Vec2, disp: egui::Vec2, viewport: egui::Rect) -> egui::Vec2 {
    let mut p = pan;
    let c = viewport.center();
    // 图覆盖视口的条件：中心 ∈ [right-half, left+half]（disp ≥ 宽时区间有效）
    if disp.x <= viewport.width() {
        p.x = 0.0;
    } else {
        let half = disp.x / 2.0;
        p.x = (c.x + p.x).clamp(viewport.right() - half, viewport.left() + half) - c.x;
    }
    if disp.y <= viewport.height() {
        p.y = 0.0;
    } else {
        let half = disp.y / 2.0;
        p.y = (c.y + p.y).clamp(viewport.bottom() - half, viewport.top() + half) - c.y;
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试调度器：默认 IoConfig（io_parallel_max_num=1，让路全开）
    fn test_sched() -> std::sync::Arc<crate::iosched::IoScheduler> {
        crate::iosched::IoScheduler::new(&crate::config::IoConfig::default())
    }

    fn test_cfg(image_texture: bool) -> crate::config::Config {
        let mut c = crate::config::Config::default();
        c.image.image_texture = image_texture;
        c
    }

    /// 开启锐化的测试配置（其余增强站全关：降噪滤波对合成阶跃图基本不动，
    /// 测试只验 unsharp 行为；白边抑制用默认曲线）
    fn sharpen_on(amount: f32) -> IspConfig {
        let mut c = IspConfig::OFF;
        c.sharpen = crate::isp::SharpenConfig {
            bypass: false,
            amount,
            sigma: 1.0,
            ..crate::isp::SharpenConfig::default()
        };
        c
    }

    #[test]
    fn wants_texture_路由判定() {
        let cfg = test_cfg(true);
        // 静态图与动图（gif/webp）全走纹理——mpv 只保留视频
        assert!(wants_texture(&cfg, "page.jpg"));
        assert!(wants_texture(&cfg, "PAGE.PNG"));
        assert!(wants_texture(&cfg, "a.bmp"));
        assert!(wants_texture(&cfg, "anim.gif"));
        assert!(wants_texture(&cfg, "anim.webp"));
        assert!(wants_texture(&cfg, "static.webp"));
        // 非图片
        assert!(!wants_texture(&cfg, "video.mp4"));
        // 配置关闭
        assert!(!wants_texture(&test_cfg(false), "page.jpg"));
    }

    #[test]
    fn 直方图_分箱与预乘还原() {
        // 4 像素：不透明红、不透明绿、半透明白（预乘存储）、全透明
        let img = egui::ColorImage::from_rgba_unmultiplied(
            [2, 2],
            &[
                255, 0, 0, 255, // 红
                0, 255, 0, 255, // 绿
                128, 128, 128, 128, // 半透明白（存储为预乘 64,64,64）
                0, 0, 0, 0, // 全透明
            ],
        );
        let h = Histogram::compute(&img);
        assert_eq!(h.ch[0][255], 1, "红像素 R=255");
        assert_eq!(h.ch[1][255], 1, "绿像素 G=255");
        // 半透明白去预乘还原 ≈128（预乘 64.25→64 取整有 ±1 误差）：
        // 等灰图亮度 = 灰度本身（299+587+114=1000）
        let luma_sum: u32 = h.ch[3][120..=140].iter().sum();
        assert_eq!(luma_sum, 1, "半透明白还原后亮度落 120..140 窗口");
        // 每通道计满全部 4 像素（含全透明——按存储值 0 计入）
        for c in &h.ch {
            assert_eq!(c.iter().sum::<u32>(), 4, "每通道计满 4 像素");
        }
        // bin0 聚合零分量：红像素 G/B + 绿像素 R/B + 透明像素 RGB → B 通道 3 个
        assert_eq!(h.max_bin(), 3);
    }

    #[test]
    fn 直方图_空图防除零() {
        let img = egui::ColorImage::new([4, 4], vec![egui::Color32::BLACK; 16]);
        let h = Histogram::compute(&img);
        // 全黑图：所有像素落 bin 0，max_bin 取 bin0 计数
        assert_eq!(h.max_bin(), 16);
        let empty = egui::ColorImage::new([0, 0], vec![]);
        assert_eq!(Histogram::compute(&empty).max_bin(), 1, "空图兜底 1 防除零");
    }

    #[test]
    fn fit_scale_按纵横比装进视口() {
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 500.0));
        // 2000×500 → 宽度受限：0.5
        assert!((fit_scale(vp, egui::vec2(2000.0, 500.0)) - 0.5).abs() < 1e-6);
        // 200×1000 → 高度受限：0.5
        assert!((fit_scale(vp, egui::vec2(200.0, 1000.0)) - 0.5).abs() < 1e-6);
        // 小图允许放大适配
        assert!((fit_scale(vp, egui::vec2(100.0, 50.0)) - 10.0).abs() < 1e-6);
    }

    #[test]
    fn zoom_pan_键盘缩放_锚点视口中心() {
        // pan=0 时中心锚点缩放保持 pan=0
        assert_eq!(
            zoom_pan(egui::Vec2::ZERO, 2.0, 4.0, egui::Vec2::ZERO),
            egui::Vec2::ZERO
        );
        // 锚点=中心（rel=0）：pan 按倍率比缩放
        let out = zoom_pan(egui::vec2(30.0, -10.0), 2.0, 4.0, egui::Vec2::ZERO);
        assert!((out.x - 60.0).abs() < 1e-4 && (out.y + 20.0).abs() < 1e-4);
    }

    #[test]
    fn zoom_pan_鼠标锚点_图像点保持不动() {
        // pan=(100,0)，缩放 2→4，锚点在右侧 200px 处
        let out = zoom_pan(egui::vec2(100.0, 0.0), 2.0, 4.0, egui::vec2(200.0, 0.0));
        // 锚点下的图像坐标：(200-100)/2 = 50px；新 pan = 200 - 50*4 = 0
        assert!((out.x).abs() < 1e-4 && out.y.abs() < 1e-4);
    }

    #[test]
    fn clamp_pan_大图不露边_小图居中() {
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        // 大幅拖拽 4000×3000 图：边缘恰好贴住视口右/下（不露边）
        let p = clamp_pan(
            egui::vec2(10_000.0, -10_000.0),
            egui::vec2(4000.0, 3000.0),
            vp,
        );
        // x: 中心 clamp 到 [800-2000, 0+2000]=[-1200,2000] → 2000-400=1600
        // y: 中心 clamp 到 [600-1500, 0+1500]=[-900,1500] → -900-300=-1200
        assert_eq!(p, egui::vec2(1600.0, -1200.0));
        // 宽图高不足（disp.y < 视口高）：y 轴拖拽后归零居中，x 轴正常平移
        let p = clamp_pan(egui::vec2(-500.0, 77.0), egui::vec2(4000.0, 300.0), vp);
        assert_eq!(p, egui::vec2(-500.0, 0.0));
        // fit 小图（两轴均 ≤ 视口）：拖拽自动回位居中
        let p = clamp_pan(egui::vec2(50.0, -30.0), egui::vec2(400.0, 300.0), vp);
        assert_eq!(p, egui::Vec2::ZERO);
    }

    #[test]
    #[ignore]
    fn fir_诊断_指令集与耗时() {
        // 临时诊断：dev 下 fir_resize 吞吐异常（~4s/40MP，AVX2 基准应为
        // ~0.1s/40MP）——打印实际选中的指令集 + 分档计时 + 强制各指令集
        // 对比，定位 SIMD 是否真正生效。cargo test fir_诊断 -- --ignored --nocapture
        use fast_image_resize as fir;
        use std::time::Instant;
        println!("fir 默认指令集: {:?}", fir::Resizer::new().cpu_extensions());
        for (nw, nh) in [(3840, 2160u32), (7680, 4320), (11520, 6480)] {
            let img = image::DynamicImage::ImageRgba8(image::RgbaImage::new(2560, 1440));
            let t = Instant::now();
            let out = upscale(img, nw as f64, nw);
            println!(
                "upscale 2560x1440 → {}x{} ({}MP): {}ms",
                nw,
                nh,
                nw as u64 * nh as u64 / 1_000_000,
                t.elapsed().as_millis()
            );
            std::hint::black_box(&out);
        }
        // 强制指令集对比（11520×6480 档）
        let src = fir::images::Image::from_vec_u8(
            2560,
            1440,
            vec![0u8; 2560 * 1440 * 4],
            fir::PixelType::U8x4,
        )
        .unwrap();
        for ext in [
            fir::CpuExtensions::None,
            fir::CpuExtensions::Sse4_1,
            fir::CpuExtensions::Avx2,
        ] {
            if !ext.is_supported() {
                println!("{ext:?}: CPU 不支持，跳过");
                continue;
            }
            let mut dst = fir::images::Image::new(11520, 6480, fir::PixelType::U8x4);
            let mut resizer = fir::Resizer::new();
            unsafe { resizer.set_cpu_extensions(ext) };
            let opts = fir::ResizeOptions::new()
                .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::Lanczos3));
            let t = Instant::now();
            resizer.resize(&src, &mut dst, &opts).unwrap();
            println!("强制 {ext:?}: {}ms", t.elapsed().as_millis());
            std::hint::black_box(&dst);
        }
    }

    #[test]
    fn resample_spec_基础档按密度预放大() {
        // 阈值型：native×factor ≤ max_dim 才预放大 ×factor（factor=ppp，
        // 150% 屏 ×1.5）——翻页即 100% 密度直出
        let (spec, small) = resample_spec(20, 10, 4096, 2.0);
        assert!(!small);
        let s = spec.expect("阈值内应产出放大规格");
        assert_eq!((s.factor, s.cap), (2.0, 4096));
        let (spec, small) = resample_spec(2000, 1000, 4096, 1.5);
        assert!(!small && spec.map(|s| s.factor) == Some(1.5));
        // 超阈值：原尺寸直进（超大图免降采样损失，深放大交给 GPU 双线性）
        let (spec, small) = resample_spec(3000, 2000, 4096, 1.5);
        assert!(!small && spec.is_none(), "×1.5 超 4096 原图直进");
        // ppp=1.0 屏（factor=1）：不无谓重采样
        let (spec, small) = resample_spec(800, 600, 4096, 1.0);
        assert!(!small && spec.is_none());
    }

    #[test]
    fn full_spec_封顶与预算() {
        // clamp 型：无条件 ×factor、按最长边封顶 FULL_MAX_DIM(12288) +
        // 总像素预算 FULL_MAX_PIXELS（尺寸数学在 isp::target_size，isp 层
        // 已有单测覆盖 1920×2 / 4096×4 触顶 / 正方形预算缩回）
        let s = full_spec(3.0);
        assert_eq!((s.cap, s.max_pixels), (FULL_MAX_DIM, FULL_MAX_PIXELS));
    }

    #[test]
    fn resample_spec_病态图8192兜底() {
        // 基础档兜底：>8192 病图等比降到 8192（快速 box 采样 + mipmap）
        let (spec, small) = resample_spec(9000, 7000, 4096, 1.0);
        assert!(small && spec.is_none());
        // 高清档同样先兜底（防御性路径，full 资格图理论到不了这）
        let (spec, small) = resample_spec(10000, 8000, 8192, 3.0);
        assert!(small && spec.is_none(), "病态图兜底优先于预放大");
    }

    #[test]
    fn thumbnail_cap_动图降采样() {
        // 动图帧：不预放大，超 cap 降采样（全帧驻显存）；限内原样
        let out = thumbnail_cap(image::DynamicImage::new_rgb8(6000, 4000), 4096);
        assert_eq!((out.width(), out.height()), (4096, 2731)); // 4000×4096/6000=2730.7
        let out = thumbnail_cap(image::DynamicImage::new_rgb8(100, 80), 4096);
        assert_eq!((out.width(), out.height()), (100, 80));
    }

    #[test]
    fn decode_锐化接线_解码链生效() {
        // 垂直阶跃（左 64 右 192）同图开/关锐化各解一次，full 档下边缘
        // 像素必须有差异——守卫"sharpen 参数传了但 decode_any 没用"的
        // 接线回归（曾因编辑竞态断线且既有测试全绿，靠编译警告才暴露）
        let mut img = image::GrayImage::new(64, 32);
        for row in img.rows_mut() {
            for (x, p) in row.enumerate() {
                *p = image::Luma([if x < 32 { 64 } else { 192 }]);
            }
        }
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageLuma8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        let dir = std::env::temp_dir().join(format!("archview_imgtest_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("sharpen_wire.png");
        std::fs::write(&p, buf.get_ref()).unwrap();
        let decode = |cfg: IspConfig| {
            let out = decode_image(
                &ImageSource::File(p.clone()),
                8192,
                true,
                1.0,
                "s.png",
                &cfg,
                0,
            )
            .unwrap();
            let (out, _) = out;
            let Decoded::Static(img) = out else {
                panic!("PNG 应走静态路径");
            };
            img
        };
        let (off, on) = (decode(IspConfig::OFF), decode(sharpen_on(0.6)));
        std::fs::remove_file(&p).ok();
        assert_eq!(off.size, on.size);
        assert_ne!(off.pixels, on.pixels, "锐化开/关边缘像素应有差异");
    }

    #[test]
    fn 降噪独立于锐化开关() {
        // 锐化 bypass 而降噪登记时，降噪仍生效——两站解耦（历史上降噪嵌在
        // 锐化链里被锐化开关连带关闭，是用户报的 bug）。接线层验证：
        // run_isp（decode_any 同一条桥）按 cfg 组 pipe，denoise 站独立登记
        let cfg = {
            let mut c = IspConfig::OFF;
            c.denoise = crate::isp::DenoiseConfig {
                bypass: false,
                guided_strength: 50.0,
                guided_radius: 2,
                ..crate::isp::DenoiseConfig::default()
            };
            c
        };
        // 带噪平坦图：随机点噪声被导向滤波压掉
        let mut img = image::RgbaImage::new(64, 64);
        for y in 0..64u32 {
            for x in 0..64u32 {
                let n = ((x * 7 + y * 13) % 11) as i32 - 5; // 伪随机 ±5
                let v = (128 + n).clamp(0, 255) as u8;
                img.put_pixel(x, y, image::Rgba([v, v, v, 255]));
            }
        }
        let before = img.clone();
        let after = run_isp(
            &image::DynamicImage::ImageRgba8(img),
            &cfg,
            Tier::Raw,
            None,
        )
        .unwrap();
        let diff = before
            .pixels()
            .zip(after.pixels.iter())
            .filter(|(a, b)| a.0[0] != b.r() || a.0[1] != b.g() || a.0[2] != b.b())
            .count();
        assert!(diff > 64 * 64 / 10, "锐化关时降噪仍应生效: diff={diff}");
        // 全关档（Raw tier）：contrast 常驻登记（决议 #35）但无 LUT，run 期
        // skip——像素恒等直通（零开销由 skip 保证，不再依赖空 pipe 路由）
        let off = run_isp(
            &image::DynamicImage::ImageRgba8(before.clone()),
            &IspConfig::OFF,
            Tier::Raw,
            None,
        )
        .unwrap();
        let same = before
            .pixels()
            .zip(off.pixels.iter())
            .all(|(a, b)| a.0[0] == b.r() && a.0[1] == b.g() && a.0[2] == b.b());
        assert!(same, "全关应恒等直通");
    }

    /// 内存中生成 PNG 字节
    fn png_bytes(w: u32, h: u32) -> Vec<u8> {
        let img = image::DynamicImage::new_rgb8(w, h);
        let mut buf = std::io::Cursor::new(Vec::new());
        img.write_to(&mut buf, image::ImageFormat::Png).unwrap();
        buf.into_inner()
    }

    /// 内存中生成 2 帧 GIF（默认帧延迟 0 → 触发 100ms 钳正）
    fn gif_bytes_2帧(w: u32, h: u32) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut buf);
            for _ in 0..2 {
                let fr = image::Frame::new(image::RgbaImage::from_pixel(
                    w,
                    h,
                    image::Rgba([255u8, 0, 0, 255]),
                ));
                enc.encode_frame(fr).unwrap();
            }
        } // drop enc 释放 &mut buf
        buf.into_inner()
    }

    #[test]
    fn anim_delay_短帧钳正() {
        use std::time::Duration;
        // from_numer_denom_ms(n, de) = n/de 毫秒（比值即毫秒，image animation.rs）
        let d = image::Delay::from_numer_denom_ms(100, 1000); // 0.1ms
        assert_eq!(anim_delay(d), Duration::from_millis(100));
        let d = image::Delay::from_numer_denom_ms(0, 1000); // 0ms
        assert_eq!(anim_delay(d), Duration::from_millis(100), "0 延迟钳 100ms");
        let d = image::Delay::from_numer_denom_ms(1, 100); // 0.01ms
        assert_eq!(anim_delay(d), Duration::from_millis(100), "亚毫秒钳 100ms");
        let d = image::Delay::from_numer_denom_ms(50, 1); // 50ms（GIF 5cs 真实值）
        assert_eq!(anim_delay(d), Duration::from_millis(50), "50ms 保持");
        let d = image::Delay::from_numer_denom_ms(80, 1); // 80ms（GIF 8cs）
        assert_eq!(anim_delay(d), Duration::from_millis(80), "80ms 保持");
    }

    #[test]
    fn decode_动画多帧与延迟钳正() {
        let dir = std::env::temp_dir().join(format!("archview_imgtest_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("anim.gif");
        std::fs::write(&p, gif_bytes_2帧(8, 6)).unwrap();
        let out = decode_image(
            &ImageSource::File(p.clone()),
            4096,
            false,
            2.0,
            "t.png",
            &IspConfig::OFF,
            0,
        )
        .unwrap();
        std::fs::remove_file(&p).ok();
        let (out, _) = out;
        let Decoded::Anim(frames) = out else {
            panic!("2 帧 GIF 应解出 Anim");
        };
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].0.size, [8, 6]);
        // GIF 帧延迟 0 → 浏览器惯例钳 100ms
        assert_eq!(frames[0].1, Duration::from_millis(100));
    }

    /// 生成带真实帧延迟的多帧 GIF（Frame::from_parts 显式指定 Delay；
    /// delay_ms 须为 10 的倍数——GIF 磁盘格式以 10ms 为单位存储）
    fn gif_bytes_delayed(w: u32, h: u32, delay_ms: u32, n: u32) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut buf);
            for i in 0..n {
                let fr = image::Frame::from_parts(
                    image::RgbaImage::from_pixel(
                        w,
                        h,
                        image::Rgba([if i % 2 == 0 { 255 } else { 0 }, 0, 0, 255]),
                    ),
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(delay_ms, 1),
                );
                enc.encode_frame(fr).unwrap();
            }
        } // drop enc 释放 &mut buf
        buf.into_inner()
    }

    #[test]
    fn decode_动画真实延迟() {
        // 回归：旧版 anim_delay 把毫秒比值再 ×1000，80ms 的 GIF 帧被算成
        // 80s/帧 → 画面永远停在第一帧（UI 只显示首帧）。image 0.25 的 GIF
        // 解码产出 Delay = (delay_cs*10, 1)，即比值已换算成毫秒，不得再乘
        let dir = std::env::temp_dir().join(format!("archview_imgtest_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("anim_delay.gif");
        std::fs::write(&p, gif_bytes_delayed(8, 6, 80, 2)).unwrap();
        let out = decode_image(
            &ImageSource::File(p.clone()),
            4096,
            false,
            2.0,
            "t.png",
            &IspConfig::OFF,
            0,
        )
        .unwrap();
        std::fs::remove_file(&p).ok();
        let (out, _) = out;
        let Decoded::Anim(frames) = out else {
            panic!("带真实延迟的 2 帧 GIF 应解出 Anim");
        };
        assert_eq!(frames.len(), 2);
        assert_eq!(
            frames[0].1,
            Duration::from_millis(80),
            "80ms 帧延迟应按原值播放（旧版 ×1000 bug 会算成 80s）"
        );
    }

    #[test]
    fn decode_单帧gif归静态() {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut buf);
            enc.encode_frame(image::Frame::new(image::RgbaImage::new(4, 4)))
                .unwrap();
        } // drop enc 释放 &mut buf
        let dir = std::env::temp_dir().join(format!("archview_imgtest_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("single.gif");
        std::fs::write(&p, buf.into_inner()).unwrap();
        let out = decode_image(
            &ImageSource::File(p.clone()),
            4096,
            false,
            2.0,
            "t.png",
            &IspConfig::OFF,
            0,
        )
        .unwrap();
        std::fs::remove_file(&p).ok();
        let (out, _) = out;
        assert!(
            matches!(out, Decoded::Static(_)),
            "单帧动画应归静态（免时钟开销）"
        );
    }

    #[test]
    fn decode_静态webp归静态() {
        // 回归：image-webp 静态文件 num_frames()==0，若走 into_frames 解出
        // 空集误报"动画无有效帧"回退 mpv（LOG2 实测踩坑）；webp 必须走静图
        let img = image::DynamicImage::new_rgb8(8, 6);
        let mut buf = std::io::Cursor::new(Vec::new());
        img.write_to(&mut buf, image::ImageFormat::WebP).unwrap();
        let dir = std::env::temp_dir().join(format!("archview_imgtest_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.webp");
        std::fs::write(&p, buf.into_inner()).unwrap();
        let out = decode_image(
            &ImageSource::File(p.clone()),
            4096,
            false,
            2.0,
            "t.png",
            &IspConfig::OFF,
            0,
        )
        .unwrap();
        std::fs::remove_file(&p).ok();
        let (out, _) = out;
        let Decoded::Static(tex) = out else {
            panic!("静态 webp 应走静图路径");
        };
        // 8x6 ≤512 触发小图 ×2 上采样（resample 既有行为）
        assert_eq!(tex.size, [16, 12]);
    }

    #[test]
    fn decode_动画webp逐帧() {
        // 夹具：ffmpeg libwebp 生成的 2 帧动画（红/蓝 20×14，100ms/帧，
        // VP8X ANIM 位置位 + ANIM/ANMF 块）——has_animation 路由进 gif
        // 同款逐帧机制；动图不预放大，帧为画布原尺寸。
        // 夹具由 cargo run --bin smoke_setup 生成于 smoke/img/anim2.webp
        // （src/bin/smoke_setup.rs::gen_img 同参数管线），缺失即 panic
        let bytes = std::fs::read(crate::smoke::require("img/anim2.webp")).unwrap();
        let dir = std::env::temp_dir().join(format!("archview_imgtest_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("anim2.webp");
        std::fs::write(&p, bytes).unwrap();
        let out = decode_image(
            &ImageSource::File(p.clone()),
            4096,
            false,
            2.0,
            "anim2.webp",
            &IspConfig::OFF,
            0,
        )
        .unwrap();
        std::fs::remove_file(&p).ok();
        let (out, _) = out;
        let Decoded::Anim(frames) = out else {
            panic!("动画 webp 应走逐帧路径（Decoded::Anim）");
        };
        assert_eq!(frames.len(), 2, "两个 ANMF 帧都应解出");
        assert_eq!(frames[0].0.size, [20, 14], "动图帧为画布原尺寸（不预放大）");
        assert_eq!(frames[0].1, Duration::from_millis(100));
        // 帧序与颜色：首帧红、次帧蓝（lavfi 纯色 + VP8L 无损，通道优势明显）
        let (r, g, b, _) = frames[0].0.pixels[0].to_tuple();
        assert!(
            r > 200 && g < 60 && b < 60,
            "首帧应为红色，实为 ({r},{g},{b})"
        );
        let (r, g, b, _) = frames[1].0.pixels[0].to_tuple();
        assert!(
            b > 200 && r < 60 && g < 60,
            "次帧应为蓝色，实为 ({r},{g},{b})"
        );
    }

    #[test]
    fn decode_高清路径中图两倍预放大() {
        // 800×600：基础档阈值内升 ×factor（见 decode_file_从临时文件解码），
        // 高清档 clamp 型同样 ×2（800×2=1600 ≤12288 未触顶）——深放大
        // 区间 Lanczos 细节优于 GPU 双线性
        let png = png_bytes(800, 600);
        let dir = std::env::temp_dir().join(format!("archview_imgtest_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("full.png");
        std::fs::write(&p, &png).unwrap();
        let out = decode_image(
            &ImageSource::File(p.clone()),
            8192,
            true,
            2.0,
            "t.png",
            &IspConfig::OFF,
            0,
        )
        .unwrap();
        std::fs::remove_file(&p).ok();
        let (out, _) = out;
        let Decoded::Static(img) = out else {
            panic!("PNG 应走静态路径");
        };
        assert_eq!(img.size, [1600, 1200]);
    }

    #[test]
    fn decode_高清路径按屏幕密度预放大() {
        // 800×600 ×1.5（150% DPI 屏 100% 查看密度）→ 1200×900：恰好 1:1
        // 物理像素、单级 Lanczos 直出（固定 ×2 再被 mip 缩回是两级重采样，
        // 锐边被抹——用户实测 100% 查看发糊的根因）
        let png = png_bytes(800, 600);
        let dir = std::env::temp_dir().join(format!("archview_imgtest_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("full_dpi.png");
        std::fs::write(&p, &png).unwrap();
        let out = decode_image(
            &ImageSource::File(p.clone()),
            8192,
            true,
            1.5,
            "t.png",
            &IspConfig::OFF,
            0,
        )
        .unwrap();
        std::fs::remove_file(&p).ok();
        let (out, _) = out;
        let Decoded::Static(img) = out else {
            panic!("PNG 应走静态路径");
        };
        assert_eq!(img.size, [1200, 900]);
    }

    #[test]
    fn decode_file_从临时文件解码() {
        // 600×400：大于上采样阈值（512）且小于降采样阈值，尺寸原样保留
        let png = png_bytes(600, 400);
        let dir = std::env::temp_dir().join(format!("archview_imgtest_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.png");
        std::fs::write(&p, &png).unwrap();
        let out = decode_image(
            &ImageSource::File(p.clone()),
            4096,
            false,
            2.0,
            "t.png",
            &IspConfig::OFF,
            0,
        )
        .unwrap();
        std::fs::remove_file(&p).ok();
        let (out, _) = out;
        let Decoded::Static(img) = out else {
            panic!("PNG 应走静态路径");
        };
        assert_eq!(img.size, [1200, 800]);
    }

    /// 直接塞一帧进服务缓存（跳过后台线程，同步可控）
    fn feed(svc: &mut ImageService, key: ImgKey, decoded: Decoded, name: &str) {
        let hist = match &decoded {
            Decoded::Static(img) => Some(Histogram::compute(img)),
            Decoded::Anim(a) => a.first().map(|(f, _)| Histogram::compute(f)),
        };
        // 测试直喂：代次机制要求 Ready 与 pending 占位匹配——pending 无该
        // key（未走真实 request）时补一个占位，有则沿用真实代次
        let gen = match svc.pending.get(&key) {
            Some(p) => p.gen,
            None => {
                svc.base_gen += 1;
                let g = svc.base_gen;
                svc.pending.insert(
                    key,
                    PendingBase {
                        at: std::time::Instant::now(),
                        gen: g,
                        token: 0,
                        class: IoClass::Decode,
                        max_dim: 0,
                        factor: 1.0,
                        isp: IspConfig::OFF,
                        native_limit: 0,
                        orient_override: None,
                    },
                );
                g
            }
        };
        let _ = svc.tx.send(ImgMsg::Ready {
            key,
            decoded,
            hist,
            native: None,
            name: name.to_owned(),
            orient: 1,
            gen,
        });
        svc.poll();
    }

    #[test]
    fn lru_容量逐出_跳过当前() {
        let mut svc = ImageService::new(egui::Context::default(), 2, Default::default(), 0, test_sched());
        let cur = (1, 5);
        let ready = |svc: &mut ImageService, key: ImgKey| {
            feed(
                svc,
                key,
                Decoded::Static(egui::ColorImage::new(
                    [4, 4],
                    vec![egui::Color32::WHITE; 16],
                )),
                "t.png",
            );
        };
        // 依次就绪 3 张：cap=2 应逐出最早的 (1,0)，保留 (1,1) 与当前 (1,5)
        ready(&mut svc, (1, 0));
        ready(&mut svc, (1, 1));
        ready(&mut svc, cur);
        assert!(svc.frame((1, 1)).is_some());
        assert!(svc.frame(cur).is_some());
        assert!(svc.frame((1, 0)).is_none(), "最久未用应被逐出");
        // 访问顺序变为 [(1,5), (1,1)]；新入 (1,2) 超容时跳过当前 (1,5)，逐出 (1,1)
        let _ = svc.frame(cur); // cur 提到队首
        ready(&mut svc, (1, 2));
        assert!(svc.frame((1, 2)).is_some());
        assert!(svc.frame(cur).is_some(), "当前显示的图不应被逐出");
        assert!(svc.frame((1, 1)).is_none());
    }

    #[test]
    fn lru_预取洪水不逐出正在显示的条目() {
        let mut svc = ImageService::new(egui::Context::default(), 2, Default::default(), 0, test_sched());
        let cur = (1, 5);
        let ready = |svc: &mut ImageService, key: ImgKey| {
            feed(
                svc,
                key,
                Decoded::Static(egui::ColorImage::new(
                    [4, 4],
                    vec![egui::Color32::WHITE; 16],
                )),
                "t.png",
            );
        };
        // 显示中（frame 标记 shown）
        ready(&mut svc, cur);
        assert!(svc.frame(cur).is_some());
        // 模拟滚轮连翻：±1 预取陆续就绪推入，超容时不得挤掉显示中的 cur
        ready(&mut svc, (1, 4));
        ready(&mut svc, (1, 6));
        ready(&mut svc, (1, 3));
        // 卡死 bug 回归：修复前 cur 被逐出且 pending 已空，frame=None 永久占位
        assert!(svc.frame(cur).is_some(), "正在显示的图不应被预取洪水挤出");
    }

    /// 切条目摘除排队预取（§19 取消语义扩展）：排队任务摘队 + 清占位；
    /// 已出队在读（token 先被摘）保留占位让 buffer 照常落地；Decode 类
    /// 占位不受影响
    #[test]
    fn cancel_queued_prefetch_摘队清占位_在途保留() {
        let sched = test_sched();
        let mut svc =
            ImageService::new(egui::Context::default(), 2, Default::default(), 0, sched.clone());
        // 占住唯一读线程（max=1）：阻塞任务等信号，保证后续请求必在排队
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        sched.submit(crate::iosched::IoJob {
            name: "gate".into(),
            class: IoClass::Decode,
            token: 0,
            heavy: false,
            work: Box::new(move || {
                let _ = started_tx.send(());
                let _ = go_rx.recv();
                Ok(Vec::new())
            }),
            on_done: Box::new(|_| {}),
        });
        assert_eq!(
            started_rx.recv_timeout(std::time::Duration::from_secs(5)),
            Ok(()),
            "读线程应被 gate 任务占住"
        );
        // 两个 Prefetch 请求（读线程忙，必排队）+ 一个 Decode 请求（对照组）
        svc.request(
            (1, 0),
            ImageSource::File("nope_a".into()),
            512,
            "a.png",
            IoClass::Prefetch,
        );
        svc.request(
            (1, 1),
            ImageSource::File("nope_b".into()),
            512,
            "b.png",
            IoClass::Prefetch,
        );
        svc.request(
            (1, 2),
            ImageSource::File("nope_c".into()),
            512,
            "c.png",
            IoClass::Decode,
        );
        assert!(svc.is_pending((1, 0)) && svc.is_pending((1, 1)) && svc.is_pending((1, 2)));
        assert_eq!(sched.queued(IoClass::Prefetch), 2);
        // 模拟 (1,1) 已出队在读：手动摘掉其排队任务（此后服务侧摘不到）
        let t1 = svc.pending[&(1, 1)].token;
        assert_eq!(sched.cancel_token(IoClass::Prefetch, t1), 1);
        // 摘除：只应摘到 (1,0)
        assert_eq!(svc.cancel_queued_prefetch(), 1);
        assert!(!svc.is_pending((1, 0)), "排队任务应连占位一起清");
        assert!(svc.is_pending((1, 1)), "在途任务占位应保留（读毕照常落地）");
        assert!(svc.is_pending((1, 2)), "Decode 类占位不受影响");
        assert_eq!(sched.queued(IoClass::Prefetch), 0);
        // 放行 gate 收尾（其余排队 Decode 任务随后自行动作，不影响断言）
        let _ = go_tx.send(());
    }

    #[test]
    fn frame_动图推进状态机() {
        let mut svc = ImageService::new(egui::Context::default(), 2, Default::default(), 0, test_sched());
        let key = (2, 0);
        let frame = |c: u8| egui::ColorImage::new([4, 4], vec![egui::Color32::from_gray(c); 16]);
        feed(
            &mut svc,
            key,
            Decoded::Anim(vec![
                (frame(10), Duration::from_millis(30)),
                (frame(20), Duration::from_millis(30)),
                (frame(30), Duration::from_millis(30)),
            ]),
            "t.gif",
        );
        // 首次取帧：第 0 帧，给出起播时长
        let (tex, rest) = svc.frame(key).expect("命中");
        assert_eq!(tex.name(), "img-2-0-f0");
        let rest = rest.expect("动图应有切帧时长");
        assert!(rest <= Duration::from_millis(30));
        // 未到点重复取：仍第 0 帧
        std::thread::sleep(Duration::from_millis(5));
        let (tex, _) = svc.frame(key).unwrap();
        assert_eq!(tex.name(), "img-2-0-f0");
        // 睡过延迟：推进到第 1 帧
        std::thread::sleep(rest + Duration::from_millis(5));
        let (tex, _) = svc.frame(key).unwrap();
        assert_eq!(tex.name(), "img-2-0-f1");
        // 环绕：再推 2 次回到 f0
        for _ in 0..2 {
            let (_, rest) = svc.frame(key).unwrap();
            std::thread::sleep(rest.unwrap() + Duration::from_millis(5));
            let _ = svc.frame(key).unwrap(); // 推进时钟
        }
        let (tex, _) = svc.frame(key).unwrap();
        assert_eq!(tex.name(), "img-2-0-f0", "应环绕回第 0 帧");
    }

    #[test]
    fn frame_静态图无时钟() {
        let mut svc = ImageService::new(egui::Context::default(), 2, Default::default(), 0, test_sched());
        let key = (3, 0);
        feed(
            &mut svc,
            key,
            Decoded::Static(egui::ColorImage::new(
                [4, 4],
                vec![egui::Color32::WHITE; 16],
            )),
            "t.png",
        );
        let (tex, rest) = svc.frame(key).unwrap();
        assert_eq!(tex.name(), "img-3-0-f0");
        assert!(rest.is_none(), "静态图不应驱动 repaint");
    }

    #[test]
    fn request_去重与失败事件() {
        let mut svc = ImageService::new(egui::Context::default(), 3, Default::default(), 0, test_sched());
        let missing = || ImageSource::File(std::path::PathBuf::from("definitely_missing.png"));
        // 同 key 重复请求：第一次发牌解码，第二次被 pending 幂等检查吞掉
        //（在途去重优先于 admission，不重复排队）
        svc.request((9, 9), missing(), 4096, "t.png", IoClass::Decode);
        svc.request((9, 9), missing(), 4096, "t.png", IoClass::Decode);
        assert_eq!(svc.pending.len(), 1);
        // 缺失文件 → Failed 事件，pending 清除（自旋等待后台线程，毫秒级）
        let evs = loop {
            let evs = svc.poll();
            if !evs.is_empty() {
                break evs;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        match &evs[0] {
            ImgEvent::Failed(key, _) => assert_eq!(*key, (9, 9)),
            ImgEvent::Ready(_) => panic!("缺失文件不应解码成功"),
        }
        assert!(svc.pending.is_empty());
        assert_eq!(svc.sched.queued(IoClass::Decode), 0, "失败后调度器无遗留任务");
        // pending 清除后可重新请求（重试语义）
        svc.request(
            (9, 9),
            ImageSource::File(std::path::PathBuf::from("x.png")),
            4096,
            "t.png",
            IoClass::Decode,
        );
        assert_eq!(svc.pending.len(), 1);
    }

    /// full 读段路径门控：原图缓存未命中 = 真源读提交调度器（Decode 类
    /// 任务）；**命中 = 纯 CPU 重采样（fast_image_resize + 锐化）零 IO，
    /// 不经调度器直接 spawn worker**——full 升级大多数情况走缓存命中路径
    #[test]
    fn full_原图缓存命中不经调度器() {
        // orig_budget 给足（16MB）：natives 准入按预算逐出，0 会让测试原图
        // 推入即逐出、命中路径测不到
        let mut svc = ImageService::new(
            egui::Context::default(),
            3,
            Default::default(),
            16 * 1024 * 1024,
            test_sched(),
        );
        let missing = || ImageSource::File(std::path::PathBuf::from("definitely_missing.png"));
        // ① 未命中：真源读提交调度器——缺失文件读秒败（FullFailed），自旋
        // 等待收尾（毫秒级）
        svc.request_full((9, 9), missing(), "t.png", IspConfig::OFF);
        assert!(svc.is_full_pending((9, 9)));
        loop {
            svc.poll();
            if svc.full_pending.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(svc.sched.queued(IoClass::Decode), 0, "读毕后调度器应清空");
        // ② 命中：原图已入 natives（base worker 产出的常见状态），full
        // 直接 spawn worker 且不经调度器
        // 测试直喂（代次匹配）：补 pending 占位 + 捕获代次
        svc.base_gen += 1;
        let g2 = svc.base_gen;
        svc.pending.insert(
            (9, 8),
            PendingBase {
                at: std::time::Instant::now(),
                gen: g2,
                token: 0,
                class: IoClass::Decode,
                max_dim: 0,
                factor: 1.0,
                isp: IspConfig::OFF,
                native_limit: 0,
                orient_override: None,
            },
        );
        let _ = svc.tx.send(ImgMsg::Ready {
            key: (9, 8),
            decoded: Decoded::Static(egui::ColorImage::new(
                [4, 4],
                vec![egui::Color32::WHITE; 16],
            )),
            hist: None,
            native: Some(image::DynamicImage::new_rgba8(8, 8)),
            name: "t2.png".into(),
            orient: 1,
            gen: g2,
        });
        svc.poll();
        svc.request_full((9, 8), missing(), "t2.png", IspConfig::OFF);
        assert!(svc.is_full_pending((9, 8)), "命中 full 应直接开工");
        assert_eq!(
            svc.sched.queued(IoClass::Decode),
            0,
            "原图缓存命中的纯 CPU full 不经调度器"
        );
        // ③ 迟到收尾：FullReady 落纹理（不参与调度记账——新模型无记账）
        let _ = svc.tx.send(ImgMsg::FullReady {
            key: (9, 8),
            img: egui::ColorImage::new([4, 4], vec![egui::Color32::WHITE; 16]),
            name: "t2.png".into(),
            epoch: svc.full_epoch,
        });
        svc.poll();
        assert!(svc.has_full((9, 8)), "FullReady 应落纹理");
    }

    // ---- 相机 RAW 预览（方案 §4.3）----

    /// invalidate 剔除在途解码条目：新模型无记账（记账已随旧调度器拆除），
    /// 剔除只清 pending 占位；旧 worker 迟到 buffer/产物按代次校验丢弃
    /// （取消语义，设计 §19 D3/D6）
    #[test]
    fn invalidate_剔除在途_迟到消息代次丢弃() {
        let mut svc = ImageService::new(egui::Context::default(), 2, Default::default(), 0, test_sched());
        // 直塞 pending 模拟在途（worker 卡死读段场景：消息不会到来）
        svc.base_gen = 1;
        svc.pending.insert(
            (1, 0),
            PendingBase {
                at: std::time::Instant::now(),
                gen: 1,
                token: 0,
                class: IoClass::Decode,
                max_dim: 0,
                factor: 1.0,
                isp: IspConfig::OFF,
                native_limit: 0,
                orient_override: None,
            },
        );
        svc.invalidate((1, 0));
        assert!(!svc.pending.contains_key(&(1, 0)), "invalidate 必须清占位");
        // 迟到 Buffer（旧 gen）：丢弃，不 spawn 解码 worker
        let _ = svc.tx.send(ImgMsg::Buffer {
            key: (1, 0),
            gen: 1,
            buf: vec![1, 2, 3],
            name: "t.png".into(),
        });
        svc.poll();
        assert!(!svc.pending.contains_key(&(1, 0)), "迟到 Buffer 不得重建占位");
        assert!(svc.pos((1, 0)).is_none(), "迟到 Buffer 不得产生缓存");
    }

    #[test]
    fn is_raw_photo_ext_判定() {
        // Sony ARW 家族 + Nikon NEF 家族，大小写不敏感、可带路径
        assert!(is_raw_photo_ext("DSC01234.ARW"));
        assert!(is_raw_photo_ext("dsc.nef"));
        assert!(is_raw_photo_ext("a/b/c.NRW"));
        assert!(is_raw_photo_ext("x.SRF"));
        assert!(is_raw_photo_ext("x.sr2"));
        assert!(is_raw_photo_ext("x.ArQ"));
        // 非 RAW / 无扩展名裸名（Path::extension 语义）/ 后缀更长不算
        assert!(!is_raw_photo_ext("x.jpg"));
        assert!(!is_raw_photo_ext("arw"));
        assert!(!is_raw_photo_ext("x.arwx"));
    }

    #[test]
    fn decode_raw_preview_垃圾字节报错供fall_through() {
        // 改名伪 raw（内容非相机文件）→ 识别失败 Err → decode_image
        // 拦截分支 fall through 原路径（ImageReader 大概率也失败 → mpv 回退）
        assert!(decode_raw_preview(b"definitely not a camera raw file", None).is_err());
        assert!(decode_raw_preview(&[], None).is_err());
    }

    // EXIF 方向 8 值映射测试已迁移 src/meta.rs（apply_orientation_八个exif方向映射
    // + 与旋转映射自洽），此处不再重复

    #[test]
    fn finish_static_抽取后行为不变() {
        // 共享尾部抽取回归：基础档阈值内 ×factor 预放大；原图资格命中时
        // 顺带带回供 full 升级复用
        let (out, native) = finish_static(
            image::DynamicImage::new_rgb8(100, 50),
            4096,
            false,
            2.0,
            &IspConfig::OFF,
            0,
        )
        .unwrap();
        let Decoded::Static(out) = out else {
            panic!("finish_static 恒返回 Static");
        };
        assert_eq!(out.size, [200, 100]);
        assert!(native.is_some(), "100×50×2≤4096 应命中原图保留资格");
    }

    // ---- per-file 显示对比度（W/S 快捷键）----

    #[test]
    fn contrast_lut_方向边界与单调() {
        assert!(contrast_lut(0).is_none(), "n=0 恒等应返 None（调用方零开销直通）");
        let up = contrast_lut(1).unwrap();
        let down = contrast_lut(-1).unwrap();
        // 对比度方向：+1 步（×1.25）亮处更亮暗处更暗（锚点 127.5 不动）；
        // -1 步（×0.8）向中灰收敛
        assert!(up[192] > 192, "+1 步亮半区应更亮，实际 {}", up[192]);
        assert!(up[64] < 64, "+1 步暗半区应更暗，实际 {}", up[64]);
        assert!(down[192] < 192 && down[64] > 64, "-1 步应向中灰收敛");
        // 端点钳制 + 全程单调不减（亮度序保持，直方图形状不折叠）
        assert_eq!(up[0], 0);
        assert_eq!(up[255], 255);
        for w in up.windows(2) {
            assert!(w[0] <= w[1], "LUT 应单调不减: {} > {}", w[0], w[1]);
        }
        // 锚点不动（128 落 127.5+0.5s，任何步数四舍五入回 128——黑位不抬升
        // 是"不发灰"的关键不变量）
        assert_eq!(up[128], 128);
        assert_eq!(down[128], 128);
        // 步进复合：+2 步比 +1 步对比更强；深降档不发散仍单调
        let up2 = contrast_lut(2).unwrap();
        assert!(up2[192] > up[192] && up2[64] < up[64], "+2 步应比 +1 步对比更强");
        let deep = contrast_lut(-6).unwrap();
        // 深降档向锚点收敛：两端都拉回中灰附近（不再顶到黑/白边界）
        assert!(deep[255] < 255 && deep[0] > 0);
        for w in deep.windows(2) {
            assert!(w[0] <= w[1]);
        }
    }

    #[test]
    fn apply_contrast_像素与alpha保持() {
        let mut img = egui::ColorImage::from_rgba_unmultiplied([1, 1], &[200, 200, 200, 255]);
        let lut = contrast_lut(2).unwrap();
        // ColorImage 存储为预乘 alpha（from_rgba_unmultiplied 内部转换），
        // 半透明像素 RGB 已缩放——用不透明像素（alpha=255，预乘=原值，
        // 与真实解码产物一致）做方向性断言，alpha 恒不变
        let before = img.pixels[0].r();
        apply_contrast(&mut img, &lut);
        let px = img.pixels[0];
        assert!(px.r() > before, "亮值（>锚点）经增强 LUT 应更亮");
        assert_eq!(px.a(), 255, "alpha 不动");
    }

    /// 塞一帧就绪消息（native 可带）进服务缓存（跳过后台线程，同步可控）
    fn feed_native(
        svc: &mut ImageService,
        key: ImgKey,
        decoded: Decoded,
        native: Option<image::DynamicImage>,
        name: &str,
    ) {
        let hist = match &decoded {
            Decoded::Static(img) => Some(Histogram::compute(img)),
            Decoded::Anim(a) => a.first().map(|(f, _)| Histogram::compute(f)),
        };
        // 测试直喂（代次匹配）：pending 无该 key 时补占位，有则沿用真实代次
        let gen = match svc.pending.get(&key) {
            Some(p) => p.gen,
            None => {
                svc.base_gen += 1;
                let g = svc.base_gen;
                svc.pending.insert(
                    key,
                    PendingBase {
                        at: std::time::Instant::now(),
                        gen: g,
                        token: 0,
                        class: IoClass::Decode,
                        max_dim: 0,
                        factor: 1.0,
                        isp: IspConfig::OFF,
                        native_limit: 0,
                        orient_override: None,
                    },
                );
                g
            }
        };
        let _ = svc.tx.send(ImgMsg::Ready {
            key,
            decoded,
            hist,
            native,
            name: name.to_owned(),
            orient: 1,
            gen,
        });
        svc.poll();
    }

    #[test]
    fn natives_预算准入与逐出() {
        // 预算 8MB（单张准入 4MB）：850×850 RGBA ≈ 2.89MB 准入；shown 保护
        // 使张数 cap = 1+2 = 3，3 张 ≈ 8.67MB 超预算 → 预算护栏逐出最旧
        let mut svc = ImageService::new(
            egui::Context::default(),
            2,
            Default::default(),
            8 * 1024 * 1024,
            test_sched(),
        );
        svc.shown = Some((1, 5));
        let nat = |v: u8| {
            image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
                850,
                850,
                image::Rgba([v, 0, 0, 255]),
            ))
        };
        for i in 0..6u8 {
            feed_native(
                &mut svc,
                (1, i as usize),
                Decoded::Static(egui::ColorImage::new([4, 4], vec![egui::Color32::WHITE; 16])),
                Some(nat(10 + i)),
                "t.png",
            );
        }
        assert!(
            svc.natives_bytes <= 8 * 1024 * 1024,
            "超预算必须逐出，实际 {} 字节",
            svc.natives_bytes
        );
        assert!(svc.natives.len() <= 3, "张数 cap = 栏数+2");
        assert!(
            svc.natives.iter().any(|(k, _)| *k == (1, 5)),
            "最新一张（且为当前显示）应保留"
        );
        assert!(
            svc.natives.iter().all(|(k, _)| k.1 >= 4),
            "最旧的应被逐出，剩余下标: {:?}",
            svc.natives.iter().map(|(k, _)| k.1).collect::<Vec<_>>()
        );
    }

    #[test]
    fn refresh_contrast_natives重建与直方图重算() {
        let map: std::rc::Rc<
            std::cell::RefCell<std::collections::HashMap<ImgKey, i32>>,
        > = Default::default();
        let mut svc = ImageService::new(egui::Context::default(), 2, map.clone(), 4 * 1024 * 1024, test_sched());
        let key = (7, 0);
        // 灰 100 平坦图：native 带回（预算内）→ refresh 毫秒级重建
        feed_native(
            &mut svc,
            key,
            Decoded::Static(egui::ColorImage::new(
                [8, 8],
                vec![egui::Color32::from_gray(100); 64],
            )),
            Some(image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
                8,
                8,
                image::Rgba([100, 100, 100, 255]),
            ))),
            "t.png",
        );
        assert!(svc.frame(key).is_some(), "首帧应就绪");
        // 原值直方图全部落 bin 100（小图会被 finish_static ×2 上采样，
        // 像素总数取首帧实际值，不写死 64）
        let px_count = svc.histogram(key).expect("hist 应随上传就绪").ch[3][100];
        assert!(px_count > 0);
        // 调对比度 +2 步（×1.56，斜率 1.25^2）→ refresh_contrast 原位重建：
        // 灰 100 → (100−127.5)×1.5625+127.5 ≈ 85（低于锚点的值更暗）
        map.borrow_mut().insert(key, 2);
        assert!(svc.refresh_contrast(key, 4096), "natives 命中应返 true");
        let h1 = svc.histogram(key).expect("重建后 hist 应重算");
        assert_eq!(h1.ch[3][85], px_count, "全部像素应移到 LUT 后的 bin");
        assert_eq!(h1.ch[3][100], 0, "原 bin 应清空（直方图与显示帧一致）");
        assert!(svc.frame(key).is_some(), "重建后纹理应在位");
        // 复位 0 → 再次重建回原值
        map.borrow_mut().insert(key, 0);
        assert!(svc.refresh_contrast(key, 4096));
        let h2 = svc.histogram(key).expect("复位后 hist 应回原值");
        assert_eq!(h2.ch[3][100], px_count);
    }

    #[test]
    fn refresh_contrast_无native清缓存返false() {
        let mut svc = ImageService::new(egui::Context::default(), 2, Default::default(), 0, test_sched());
        let key = (7, 1);
        // 无 native（预算 0 → 准入关闭模拟巨图）：refresh 无原图可重建
        feed_native(
            &mut svc,
            key,
            Decoded::Static(egui::ColorImage::new([4, 4], vec![egui::Color32::WHITE; 16])),
            None,
            "t.png",
        );
        assert!(svc.frame(key).is_some());
        assert!(
            !svc.refresh_contrast(key, 4096),
            "natives 未命中应返 false（调用方重解码）"
        );
        assert!(svc.frame(key).is_none(), "旧纹理条目应被清掉防陈旧显示");
    }

    /// 迟到 Ready 代次丢弃：invalidate 剔除旧代次占位后，旧 worker 迟到
    /// 产物按代次丢弃（不落缓存不吃掉新请求）；新代次产物正常落缓存
    #[test]
    fn 迟到ready_代次不符丢弃_新代次落缓存() {
        let mut svc =
            ImageService::new(egui::Context::default(), 2, Default::default(), 0, test_sched());
        let key = (9, 8);
        let img = || {
            Decoded::Static(egui::ColorImage::new(
                [4, 4],
                vec![egui::Color32::WHITE; 16],
            ))
        };
        // 旧代次 gen=1 占位 → invalidate 剔除（真实场景：热重载重放/旋转写回）
        svc.base_gen = 1;
        svc.pending.insert(
            key,
            PendingBase {
                at: std::time::Instant::now(),
                gen: 1,
                token: 0,
                class: IoClass::Decode,
                max_dim: 0,
                factor: 1.0,
                isp: IspConfig::OFF,
                native_limit: 0,
                orient_override: None,
            },
        );
        svc.invalidate(key);
        assert!(!svc.pending.contains_key(&key));
        // 旧 worker 迟到 Ready（gen=1）：记账已随旧调度器拆除（消息不回账），
        // 产物按代次丢弃
        let _ = svc.tx.send(ImgMsg::Ready {
            key,
            decoded: img(),
            hist: None,
            native: None,
            name: "t.png".into(),
            orient: 1,
            gen: 1,
        });
        svc.poll();
        assert!(svc.pos(key).is_none(), "代次不符的迟到产物必须丢弃");
        // 新代次请求占位 + 对应 Ready 正常落缓存
        svc.base_gen = 2;
        svc.pending.insert(
            key,
            PendingBase {
                at: std::time::Instant::now(),
                gen: 2,
                token: 0,
                class: IoClass::Decode,
                max_dim: 0,
                factor: 1.0,
                isp: IspConfig::OFF,
                native_limit: 0,
                orient_override: None,
            },
        );
        let _ = svc.tx.send(ImgMsg::Ready {
            key,
            decoded: img(),
            hist: None,
            native: None,
            name: "t.png".into(),
            orient: 1,
            gen: 2,
        });
        svc.poll();
        assert!(svc.pos(key).is_some(), "新代次产物应落缓存");
    }

    /// dispatch_full 单槽互斥：其它条目的 full 在途时不得抢槽/覆盖
    /// full_pending 单槽（无事可做直接返回，槽腾出后触发方重触发自然开工）
    #[test]
    fn dispatch_full_单槽互斥_不覆盖在途() {
        let mut svc =
            ImageService::new(egui::Context::default(), 2, Default::default(), 0, test_sched());
        let busy_key = (9, 0);
        svc.full_pending = Some(FullPending {
            key: busy_key,
            at: std::time::Instant::now(),
            decode_at: None,
            token: 0,
        });
        let src = ImageSource::File(std::path::PathBuf::from("nowhere.bin"));
        svc.dispatch_full((9, 1), src, "u.png", IspConfig::OFF);
        assert!(
            svc.full_pending
                .as_ref()
                .is_some_and(|fp| fp.key == busy_key),
            "在途槽不得被覆盖"
        );
        assert_eq!(svc.sched.queued(IoClass::Decode), 0, "不得为第二个 full 入队");
    }

    // ---- raw 软解序列（§23.8 多帧图片模型）----

    /// 测试用 NV12 多帧文件：4×2，n 帧，每帧 Y 全 = 128（中性灰）
    fn raw_nv12_file(dir: &std::path::Path, n: usize) -> (ImageSource, crate::rawdec::RawFrameInfo, std::path::PathBuf) {
        let (w, h) = (4u32, 2u32);
        let fb = (w * h * 3 / 2) as usize;
        let p = dir.join(format!("t{n}.nv12"));
        std::fs::write(&p, vec![128u8; fb * n]).unwrap();
        let rl = crate::rawdec::RawLoad {
            w,
            h,
            pixfmt: "nv12".into(),
            fps: 25.0,
            bit_shift: 0,
            auto_bayer: false,
        };
        let info = crate::rawdec::raw_frame_info(&rl, (fb * n) as u64).unwrap();
        assert_eq!(info.frame_count, n);
        (ImageSource::File(p.clone()), info, p)
    }

    fn raw_svc() -> (ImageService, std::path::PathBuf) {
        // 每测试独立目录（并行跑互不删对方文件）：原子计数器区分
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("archview_rawseq_{}_{n}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        (ImageService::new(egui::Context::default(), 3, Default::default(), 0, test_sched()), dir)
    }

    /// 自旋直到条件满足（后台读 + 解码线程毫秒级；上限 10s 防死等）
    fn spin_until(svc: &mut ImageService, mut f: impl FnMut(&ImageService) -> bool) {
        let t0 = std::time::Instant::now();
        while !f(svc) {
            svc.poll();
            assert!(t0.elapsed() < std::time::Duration::from_secs(10), "等待超时");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// 游标帧 + ±1 预取链：request 后 f0（Decode）+ f1（Prefetch）就绪、f2 不
    /// 发；raw_step(+1) 后 f2 预取补上，翻回 f0 命中帧表不重解；is_static 恒 false
    #[test]
    fn rawseq_游标与预取链() {
        let (mut svc, dir) = raw_svc();
        let key = (7, 0);
        let (inner, info, _) = raw_nv12_file(&dir, 3);
        let seq = Arc::new(RawSeqInfo { source: inner, info });
        svc.request(key, ImageSource::Raw(seq.clone()), 4096, "t.nv12", IoClass::Decode);
        assert!(svc.is_pending(key), "游标帧在途");
        assert!(!svc.has(key), "未就绪");
        assert!(!svc.is_static(key), "raw 无原图升级");
        // f0 + f1 就绪（f2 未请求）
        spin_until(&mut svc, |s| s.raw_seqs[&key].frames.contains_key(&1));
        let s = &svc.raw_seqs[&key];
        assert!(s.frames.contains_key(&0) && s.frames.contains_key(&1));
        assert!(!s.frames.contains_key(&2), "±1 预取只到 f1");
        assert_eq!(svc.raw_cursor(key), Some((0, 3)));
        assert!(svc.has(key));
        assert!(svc.histogram(key).is_some(), "直方图随帧同源");
        let tex0 = svc.frame(key).unwrap().0.id();
        // 步进 +1：游标→1，f2 预取补上；f0/f1 仍在帧表
        assert!(svc.raw_step(key, 1));
        assert_eq!(svc.raw_cursor(key), Some((1, 3)));
        spin_until(&mut svc, |s| s.raw_seqs[&key].frames.contains_key(&2));
        assert!(svc.raw_seqs[&key].frames.contains_key(&0), "旧帧保留");
        // 翻回 f0：命中帧表（同纹理 id，无重解）
        assert!(svc.raw_step(key, -1));
        let tex0b = svc.frame(key).unwrap().0.id();
        assert_eq!(tex0, tex0b, "翻回命中 tex-lru");
        assert!(svc.raw_pending.is_empty(), "无重解在途");
        // 末端钳制：-1 再按不动；+2 到末帧后再按不动
        assert!(!svc.raw_step(key, -1));
        assert!(svc.raw_step(key, 1));
        assert!(svc.raw_step(key, 1));
        assert!(!svc.raw_step(key, 1), "末帧钳制");
        assert_eq!(svc.raw_cursor(key), Some((2, 3)));
        // 非 raw key：raw_step/raw_cursor 返回 false/None
        assert!(!svc.raw_step((99, 0), 1));
        assert_eq!(svc.raw_cursor((99, 0)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 缓存键陈旧判定（§23.9）：contrast 变更 / set_isp 参数变更 → 同帧视为
    /// 不同产物重解（旧代次迟到产物按 gen 丢弃）
    #[test]
    fn rawseq_哈希敏感度() {
        let (mut svc, dir) = raw_svc();
        let key = (7, 1);
        let (inner, info, _) = raw_nv12_file(&dir, 1);
        svc.request(key, ImageSource::Raw(Arc::new(RawSeqInfo { source: inner.clone(), info: info.clone() })), 4096, "t.nv12", IoClass::Decode);
        spin_until(&mut svc, |s| s.has(key));
        let h0 = svc.raw_seqs[&key].frames[&0].isp_hash;
        // ① contrast 变更 → refresh_contrast 对 raw 走重发（返回 true）
        svc.contrast_map.borrow_mut().insert(key, 1);
        assert!(svc.refresh_contrast(key, 4096));
        assert!(svc.raw_pending.contains_key(&(key, 0)), "contrast 变更应重发");
        spin_until(&mut svc, |s| s.raw_seqs[&key].frames[&0].contrast == 1);
        assert_eq!(svc.raw_seqs[&key].frames[&0].isp_hash, h0, "contrast 不进哈希");
        // ② set_isp 全局参数变更 → 同帧哈希变、request 重发
        let mut cfg = IspConfig::OFF;
        cfg.sharpen.bypass = false;
        svc.set_isp(cfg);
        svc.request(key, ImageSource::Raw(Arc::new(RawSeqInfo { source: inner.clone(), info: info.clone() })), 4096, "t.nv12", IoClass::Decode);
        assert!(svc.raw_pending.contains_key(&(key, 0)), "isp 变更应重发");
        spin_until(&mut svc, |s| s.raw_seqs[&key].frames[&0].isp_hash != h0);
        // ③ Bayer 域参数变更（[isp.demosaic] 算法）→ 哈希变重发（nv12 不读
        //    demosaic 但字段进哈希——任一影响像素的参数都不得漏网）
        let h1 = svc.raw_seqs[&key].frames[&0].isp_hash;
        let mut cfg2 = IspConfig::OFF;
        cfg2.sharpen.bypass = false;
        cfg2.demosaic.algo_str = "bilinear".into();
        svc.set_isp(cfg2);
        svc.request(key, ImageSource::Raw(Arc::new(RawSeqInfo { source: inner.clone(), info: info.clone() })), 4096, "t.nv12", IoClass::Decode);
        assert!(svc.raw_pending.contains_key(&(key, 0)), "demosaic 算法变更应重发");
        spin_until(&mut svc, |s| s.raw_seqs[&key].frames[&0].isp_hash != h1);
        // 同参数再 request：幂等不重发
        let seq = svc.raw_seq(key).unwrap();
        svc.request(key, ImageSource::Raw(seq), 4096, "t.nv12", IoClass::Decode);
        assert!(svc.raw_pending.is_empty(), "同参数幂等");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 冒烟（决议 #35 上下车模型）：raw 单图链路 checkpoint 跨 contrast 复用——
    /// decode f0 → refresh_contrast 触发末端重放（不再发读段 IoJob）→ 新产物
    /// checkpoint 与旧产物 Arc 同源（ptr_eq，上游段未重跑）；回退 contrast
    /// 依旧命中。哈希变更则 checkpoint 失效，整链重解产生新 checkpoint
    #[test]
    fn rawseq_checkpoint_跨contrast末端重放() {
        let (mut svc, dir) = raw_svc();
        let key = (7, 2);
        let (inner, info, _) = raw_nv12_file(&dir, 1);
        svc.request(key, ImageSource::Raw(Arc::new(RawSeqInfo { source: inner, info })), 4096, "t.nv12", IoClass::Decode);
        spin_until(&mut svc, |s| s.has(key));
        // 旧产物 checkpoint 留一份 Arc 引用（ptr_eq 比对用）
        let cp0 = svc.raw_seqs[&key].frames[&0].checkpoint.clone();
        // ① contrast 变更 → checkpoint 命中，末端重放（占位 decode_at 已置位，
        //    无读段；产物落表后 checkpoint 与旧产物同源）
        svc.contrast_map.borrow_mut().insert(key, 2);
        assert!(svc.refresh_contrast(key, 4096));
        assert!(svc.raw_pending.contains_key(&(key, 0)), "重放占位登记");
        spin_until(&mut svc, |s| {
            s.raw_seqs[&key].frames[&0].contrast == 2
        });
        assert!(
            Arc::ptr_eq(&cp0, &svc.raw_seqs[&key].frames[&0].checkpoint),
            "重放复用同一 checkpoint（上游段未重跑）"
        );
        // ② 哈希变更 → checkpoint 失效，整链重解产生新 checkpoint
        let h0 = svc.raw_seqs[&key].frames[&0].isp_hash;
        let mut cfg = IspConfig::OFF;
        cfg.sharpen.bypass = false;
        svc.set_isp(cfg);
        let seq = svc.raw_seq(key).unwrap();
        svc.request(key, ImageSource::Raw(seq), 4096, "t.nv12", IoClass::Decode);
        assert!(svc.raw_pending.contains_key(&(key, 0)), "哈希变更整链重发");
        spin_until(&mut svc, |s| s.raw_seqs[&key].frames[&0].isp_hash != h0);
        let cp_new = svc.raw_seqs[&key].frames[&0].checkpoint.clone();
        assert!(!Arc::ptr_eq(&cp0, &cp_new), "哈希变更应产生新 checkpoint");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 容量逐出：全局 raw 帧数 ≤ cap，当前显示帧受保护；invalidate 清帧表
    /// 保留序列元数据与游标；retain_raw_seqs 整表剔除
    #[test]
    fn rawseq_容量逐出与失效() {
        let (mut svc, dir) = raw_svc();
        let key = (7, 2);
        let (inner, info, _) = raw_nv12_file(&dir, 6);
        svc.request(key, ImageSource::Raw(Arc::new(RawSeqInfo { source: inner, info })), 4096, "t.nv12", IoClass::Decode);
        spin_until(&mut svc, |s| s.raw_seqs[&key].frames.len() >= 2);
        // 连翻 4 帧：每帧 ±1 预取，帧表上限 cap=3（当前显示帧受保护）
        for _ in 0..4 {
            svc.raw_step(key, 1);
            spin_until(&mut svc, |s| s.has(key) && s.raw_pending.is_empty());
        }
        assert!(svc.raw_seqs[&key].frames.len() <= svc.cap, "全局帧数 ≤ cap");
        assert!(svc.has(key), "当前帧仍在");
        assert_eq!(svc.raw_cursor(key), Some((4, 6)));
        // invalidate：帧表 + 在途清空，序列与游标保留（replay 语义）
        svc.invalidate(key);
        assert!(svc.raw_seqs[&key].frames.is_empty());
        assert!(svc.raw_lru.is_empty());
        assert_eq!(svc.raw_cursor(key), Some((4, 6)), "游标保留");
        assert!(!svc.has(key));
        // 重发：按游标帧重解
        let seq = svc.raw_seq(key).unwrap();
        svc.request(key, ImageSource::Raw(seq), 4096, "t.nv12", IoClass::Decode);
        spin_until(&mut svc, |s| s.has(key));
        assert!(svc.raw_seqs[&key].frames.contains_key(&4));
        // retain_raw_seqs：不在名单的整表剔除
        svc.retain_raw_seqs(&[]);
        assert!(svc.raw_seqs.is_empty());
        assert_eq!(svc.raw_cursor(key), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 失败回退：缺失文件 / 帧数不足 → Failed 事件（UI 据此回退 mpv）；
    /// 预取帧失败静默（不报事件）；排列解析结果入序列缓存
    #[test]
    fn rawseq_失败事件() {
        let (mut svc, dir) = raw_svc();
        // 读源缺失：读段失败 → RawFailed → Failed(key)
        let key = (7, 3);
        let rl = crate::rawdec::RawLoad {
            w: 4,
            h: 2,
            pixfmt: "nv12".into(),
            fps: 25.0,
            bit_shift: 0,
            auto_bayer: false,
        };
        let info = crate::rawdec::raw_frame_info(&rl, 12).unwrap();
        svc.request(key, ImageSource::Raw(Arc::new(RawSeqInfo { source: ImageSource::File(dir.join("nope.nv12")), info })), 4096, "t.nv12", IoClass::Decode);
        let evs = loop {
            let evs = svc.poll();
            if !evs.is_empty() {
                break evs;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        assert!(matches!(&evs[0], ImgEvent::Failed(k, _) if *k == key));
        assert!(svc.raw_pending.is_empty());
        // 预取帧失败静默：单帧文件但 frame_count 按 size 算成 2（文件实长
        // 只有 1 帧，f1 读越界失败）——f0 就绪、f1 失败无事件
        let key2 = (7, 4);
        let (inner, _info, _) = raw_nv12_file(&dir, 1);
        // 把 size 翻倍让 frame_count=2（f1 越界）
        let info2 = crate::rawdec::raw_frame_info(
            &crate::rawdec::RawLoad {
                w: 4,
                h: 2,
                pixfmt: "nv12".into(),
                fps: 25.0,
                bit_shift: 0,
                auto_bayer: false,
            },
            24,
        )
        .unwrap();
        assert_eq!(info2.frame_count, 2);
        svc.request(key2, ImageSource::Raw(Arc::new(RawSeqInfo { source: inner, info: info2 })), 4096, "t.nv12", IoClass::Decode);
        let mut events = Vec::new();
        let t0 = std::time::Instant::now();
        while t0.elapsed() < std::time::Duration::from_secs(5) && (!svc.raw_pending.is_empty() || events.is_empty()) {
            events.extend(svc.poll());
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(svc.raw_seqs[&key2].frames.contains_key(&0), "f0 就绪");
        assert!(events.iter().all(|e| matches!(e, ImgEvent::Ready(_))), "预取帧失败静默（事件数 {}）", events.len());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
