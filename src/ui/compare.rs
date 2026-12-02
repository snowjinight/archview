//! 多图对比视图（方案 PLAN_compare_view.md）：文件列表多选 2~6 张图分栏
//! 同步缩放对比；raw dump（[[raw.demux]] 预设命中）走软解帧提取入栏，
//! 共享帧游标同步比对。
//!
//! 分层定位：UI 层组合功能 + ImageService 扩展，**VFS 层零改动**——各栏
//! 只是同一 VirtualFile 流的并列消费者。同步缩放语义 = 方案 A（相对各栏
//! fit 的倍率 + 归一化图像坐标 pan），不同分辨率图天然"内容对齐"。
//! 对比模式是独立第三个快捷键模态（compare_shortcuts），mpv 完全不在场。

use super::*;
use crate::rawdec::{raw_frame_info, RawFrameInfo};

pub(super) const COMPARE_MIN: usize = 2;
pub(super) const COMPARE_MAX: usize = 6;

// ---------------------------------------------------------------------------
// 类型
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(super) enum PaneKind {
    /// 静态图：ImageService 纹理路径
    Image,
    /// raw dump：软解帧提取路径
    Raw(RawFrameInfo),
    /// raw 预设参数错误 / 软解不支持该格式（占位显示错误文案，不阻塞其它栏）
    RawErr(String),
    /// 图片侧不参与对比（动画 webp 嗅探命中）：占位文案，不发起解码
    Unsupported(String),
}

#[derive(Clone)]
pub(super) struct ComparePane {
    /// entry 下标
    pub idx: usize,
    pub key: ImgKey,
    pub name: String,
    pub source: ImageSource,
    pub kind: PaneKind,
    /// 非流式源"已完整落地"缓存：流式恒 true；非流式在 build_compare_pane
    /// 时查一次 metadata，此后由 poll_extract 的 FileDone 事件置位——
    /// 替代旧版 compare_tick 每帧每栏 fs::metadata 轮询（空闲 CPU 优化）
    pub landed: bool,
}

pub(super) struct CompareSession {
    /// 滑动域快照：进入对比时按入口谓词过滤后的 view 索引序列（搜索/切
    /// 标签改变 view 时快照不重建，滑动在快照内进行）
    pub domain: Vec<usize>,
    /// 当前窗口各栏（长度 = 栏数；初始 = 选中项按视图序，可非连续——
    /// 首次滑动后吸附为连续窗口）
    pub panes: Vec<ComparePane>,
    /// 共享缩放：相对各栏 fit 的倍率（None = 各栏适应窗口；Some 底界
    /// 1.0 = fit，顶界 MAX_ZOOM）。**对比模式无 100% 语义**（各栏 fit
    /// 基准不同，"100%"失去单一含义）
    pub zoom: Option<f32>,
    /// 共享平移：视口中心指向的归一化图像坐标（0.5,0.5 = 居中）——
    /// 不同尺寸图"内容对齐"的关键
    pub center: egui::Vec2,
    /// 共享帧游标（raw 栏按此取帧，各栏钳制到 frame_count-1；badge 显示
    /// 错位，不要求所选文件帧数相同）
    pub cursor: usize,
    /// 主栏下标（full 高清档升级跟随最后交互的栏，其余栏保持 base 档）
    pub master: usize,
    /// 挂起的整组滑动（方向, Incoming key, entry 下标, 挂起时刻, 已提示）：
    /// PgUp/PgDn 时 Incoming 纹理未就绪且"就绪在路上"则不换屏（避免最后
    /// 一栏"等待落地"的割裂感），compare_tick 轮询就绪后自动滑动。**提示
    /// 延迟化**：挂起本身静默（快滑百毫秒级完成，提前提示只会闪现误导），
    /// 等待超 300ms 才上屏"预取下一组中"。每次按键覆盖旧挂起（不排队，
    /// 语义 = 最新意图）
    pub pending_slide: Option<(i32, ImgKey, usize, std::time::Instant, bool)>,
    /// 预取候选（窗口前/后各 1 张静态图，compare_after_change 维护）：
    /// 流式已就地发起解码；非流式由 compare_tick 在文件落地后补发
    pub prefetch: Vec<(ImgKey, ImageSource, String, u64)>,
    /// 主栏 (fit 显示尺寸, 原生像素尺寸)：compare_view 每帧记录（纹理
    /// 就绪的主栏才更新）。0 键"主栏 100%"的换算依据——共享 zoom 是
    /// 相对各栏 fit 的倍率，无单一 100% 语义，只能锚定主栏换算
    pub master_fit: Option<(egui::Vec2, egui::Vec2)>,
    /// 空格自动翻页开关（对比会话内记忆，随会话消亡——退出对比不泄漏
    /// 回单图幻灯片）：间隔复用 cfg.ui.slideshow_secs，到期整组前滑 1
    /// （compare_slide：就绪闸门/末组停住语义免费复用）
    pub autoplay: bool,
    /// 自动翻页计时锚点（秒，ctx.input time 同源）：窗口首栏条目变化
    /// （自动/手动滑动、Z/X 换血、B 回锚点）即重置——手动操作重置计时
    /// 与单图幻灯片一致
    pub autoplay_anchor: f64,
    /// 锚点对应的窗口首栏条目（变化检测用）
    pub autoplay_idx: Option<usize>,
    /// 动画 webp 嗅探（挪出 UI 线程，设计 §18.3.4）：key → Some(false) =
    /// 在途占位（假定静态，兜底语义：嗅探任务丢失/读失败时窗格按静态
    /// 放行，不产生永久 None 卡死）/ Some(true) = 动画终态。窗格构建对
    /// webp 假定静态（PaneKind::Image），嗅探走统一调度器读段（头部分
    /// 块读，探针类同款），结果经 channel 由 compare_tick 收回改判
    /// Unsupported。有键即不重发
    pub webp_sniff: std::collections::HashMap<ImgKey, Option<bool>>,
    /// 嗅探回执通道（会话创建时建对；worker 断连即嗅探线程静默退出）
    pub webp_tx: std::sync::mpsc::Sender<(ImgKey, bool)>,
    pub webp_rx: std::sync::mpsc::Receiver<(ImgKey, bool)>,
}

/// 手写 Default：channel 套件无 Default（测试用 `..Default::default()`
/// 构造会话依赖此实现；webp_tx/webp_rx 同 channel 建对）
impl Default for CompareSession {
    fn default() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        Self {
            domain: Vec::new(),
            panes: Vec::new(),
            zoom: None,
            center: egui::vec2(0.5, 0.5),
            cursor: 0,
            master: 0,
            pending_slide: None,
            prefetch: Vec::new(),
            master_fit: None,
            autoplay: false,
            autoplay_anchor: 0.0,
            autoplay_idx: None,
            webp_sniff: std::collections::HashMap::new(),
            webp_tx: tx,
            webp_rx: rx,
        }
    }
}

impl CompareSession {
    /// 全部栏的显示键（LRU 逐出保护集合）
    pub fn shown_keys(&self) -> Vec<ImgKey> {
        self.panes.iter().map(|p| p.key).collect()
    }

    /// 会话是否含多帧 raw 栏（←/→ 帧游标语义的判据，确定性非启发式）
    pub fn has_multi_frame_raw(&self) -> bool {
        self.panes
            .iter()
            .any(|p| matches!(&p.kind, PaneKind::Raw(i) if i.frame_count > 1))
    }

    /// raw 栏帧游标上限（全部栏帧数的最大值；纯静态会话 = 0）
    fn raw_max_frames(&self) -> usize {
        self.panes
            .iter()
            .map(|p| match &p.kind {
                PaneKind::Raw(i) => i.frame_count,
                _ => 1,
            })
            .max()
            .unwrap_or(1)
    }
}

// ---------------------------------------------------------------------------
// 纯几何函数（方案 A 同步语义；独立单测钉死）
// ---------------------------------------------------------------------------

/// 视口中心应指向的归一化图像坐标，按单栏约束钳制：大图（显示尺寸 >
/// 视口）不露边（center ∈ [半视口/disp, 1 − 半视口/disp]），小图归中居中。
/// 与单图模式 clamp_pan 语义同构，坐标系换成归一化
pub fn clamp_center(center: egui::Vec2, disp: egui::Vec2, viewport: egui::Vec2) -> egui::Vec2 {
    fn axis(c: f32, d: f32, vp: f32) -> f32 {
        if d <= vp || d <= 0.0 {
            0.5
        } else {
            let m = vp * 0.5 / d;
            c.clamp(m, 1.0 - m)
        }
    }
    egui::vec2(
        axis(center.x, disp.x, viewport.x),
        axis(center.y, disp.y, viewport.y),
    )
}

/// 单栏图像屏幕矩形：视口中心指向 `center`（归一化图像坐标）。
/// 推导：p + center*disp = vp.center → 中心 = vp.center + (0.5 − center)*disp
pub fn pane_image_rect(vp: egui::Rect, disp: egui::Vec2, center: egui::Vec2) -> egui::Rect {
    egui::Rect::from_center_size(vp.center() + (egui::vec2(0.5, 0.5) - center) * disp, disp)
}

/// 共享锚点缩放（方案 A 的 zoom_pan 同构）：锚点（delta = 锚点相对视口
/// 中心的像素偏移）下的图像点保持不动。推导：锚点图像坐标 u = center +
/// delta/disp，缩放后锚点仍显示 u → center' = center + delta*(1/disp_before
/// − 1/disp_after)。disp 按交互栏（主栏）取值，center 是共享归一化量，
/// 各栏自动对齐
pub fn sync_zoom_center(
    center: egui::Vec2,
    delta: egui::Vec2,
    disp_before: egui::Vec2,
    disp_after: egui::Vec2,
) -> egui::Vec2 {
    fn ax(c: f32, d: f32, db: f32, da: f32) -> f32 {
        if db <= 0.0 || da <= 0.0 {
            return c;
        }
        c + d * (1.0 / db - 1.0 / da)
    }
    egui::vec2(
        ax(center.x, delta.x, disp_before.x, disp_after.x),
        ax(center.y, delta.y, disp_before.y, disp_after.y),
    )
}

/// 共享缩放步进：底界 = 1.0（fit；缩到 fit 及以下落 None），顶界 MAX_ZOOM。
/// fit 态（None）只放大不缩小（已是底线）
pub fn sync_zoom_step(zoom: Option<f32>, factor: f32) -> Option<f32> {
    match zoom {
        None => (factor > 1.0).then(|| factor.min(MAX_ZOOM)),
        Some(z) => {
            let nz = z * factor;
            if nz <= 1.0 {
                None
            } else {
                Some(nz.min(MAX_ZOOM))
            }
        }
    }
}

/// 网格布局：2=1×2，3=1×3，4=2×2，5=3+2（上 3 下 2，下行每格更宽），6=3×2。
/// 固定映射（方案定案：不加布局配置项）
pub fn grid_cells(area: egui::Rect, n: usize) -> Vec<egui::Rect> {
    let n = n.clamp(COMPARE_MIN, COMPARE_MAX);
    let row_counts: &[usize] = match n {
        2 => &[2],
        3 => &[3],
        4 => &[2, 2],
        5 => &[3, 2],
        _ => &[3, 3],
    };
    let gap = 2.0;
    let rh =
        ((area.height() - gap * (row_counts.len() - 1) as f32) / row_counts.len() as f32).max(1.0);
    let mut out = Vec::with_capacity(n);
    let mut y = area.top();
    for rc in row_counts {
        let cw = ((area.width() - gap * (*rc as f32 - 1.0)) / *rc as f32).max(1.0);
        let mut x = area.left();
        for _ in 0..*rc {
            out.push(egui::Rect::from_min_size(
                egui::pos2(x, y),
                egui::vec2(cw, rh),
            ));
            x += cw + gap;
        }
        y += rh + gap;
    }
    out
}

// ---------------------------------------------------------------------------
// 滑动窗口纯逻辑（domain 快照上的窗口运算）
// ---------------------------------------------------------------------------

/// 整组滑动 ±1（窗口首/末栏在 domain 中的位置推算，散点初始选中项在首次
/// 滑动后吸附为连续窗口）。越界返回 None（调用方提示"已到列表开头/末尾"）
pub fn slide_window(domain: &[usize], panes: &[usize], dir: i32) -> Option<Vec<usize>> {
    let first = *panes.first()?;
    let q = domain.iter().position(|&i| i == first)?;
    let n = panes.len();
    let start = if dir > 0 { q + 1 } else { q.checked_sub(1)? };
    if start + n > domain.len() {
        return None;
    }
    Some(domain[start..start + n].to_vec())
}

/// 栏数放大：从窗口末栏之后的 domain 条目追加（跳过已在窗口中的），一个
/// 都加不了返回 None（调用方提示滑动域条目不足）
pub fn grow_window(domain: &[usize], panes: &[usize], n: usize) -> Option<Vec<usize>> {
    let last = *panes.last()?;
    let p = domain.iter().position(|&i| i == last)?;
    let mut out = panes.to_vec();
    let mut added = false;
    for &i in &domain[p + 1..] {
        if out.len() >= n {
            break;
        }
        if !out.contains(&i) {
            out.push(i);
            added = true;
        }
    }
    added.then_some(out)
}

// ---------------------------------------------------------------------------
// 入口谓词与选择
// ---------------------------------------------------------------------------

/// 对比入口谓词：静态图（gif 恒为动图，排除；webp 静态/动画按名不可分，
/// 放行后在窗格构建时以 VP8X 头嗅探分流，见 [`App::build_compare_pane`]）
/// ∨ raw 预设命中。标准视频（mpv 域）不参与——对比模式 mpv 不在场
pub(super) fn compare_eligible(cfg: &Config, name: &str) -> bool {
    let ext = std::path::Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let anim = ext == "gif";
    (cfg.is_image_ext(name) && !anim) || cfg.raw_demux(name).is_some()
}

/// 动画 webp 嗅探：与 imgview 解码分流同一判据（image crate
/// `WebPDecoder::has_animation`，VP8X ANIM 位）。打开/解析失败一律按静态
/// 处理（不可误拦静态图；失败图交 ImageService 走正常失败路径）
pub(super) fn webp_animated(source: &ImageSource) -> bool {
    fn sniff(r: impl std::io::Read + std::io::Seek) -> Option<bool> {
        // WebPDecoder::new 要求 BufRead（imgview 同款用法），裸流套 BufReader
        let mut br = std::io::BufReader::new(r);
        let dec = image::codecs::webp::WebPDecoder::new(&mut br).ok()?;
        Some(dec.has_animation())
    }
    match source {
        ImageSource::Stream(vfs, e) => vfs.open_entry(e).ok().and_then(sniff).unwrap_or(false),
        ImageSource::File(p) => std::fs::File::open(p).ok().and_then(sniff).unwrap_or(false),
        // raw 序列只进单图态 ImageService，对比模式 raw 走 RawFrameService
        // 自己的 Stream/File 源——此处不可达
        ImageSource::Raw(_) => false,
    }
}

/// 解码源就绪判定：流式包条目可直接读；非流式包（7z/RAR）条目必须已
/// 完整解压落地（长度一致）——半截文件发起解码必然失败，且两个解码服务
/// 的失败都是确定性的（ImageService/img_fallback、RawFrameService/errs），
/// 落地检查前置是防污染的统一闸门
pub(super) fn source_ready(source: &ImageSource, size: u64) -> bool {
    match source {
        ImageSource::Stream(..) => true,
        ImageSource::File(d) => std::fs::metadata(d).is_ok_and(|m| m.len() == size),
        ImageSource::Raw(..) => true,
    }
}

impl App {
    /// 进入对比视图（右键菜单「对比显示」/ 选中态 C 键）。
    /// 合格数 <2 提示不放行；>6 取视图序前 6 张 + 提示
    pub(super) fn try_enter_compare(&mut self) {
        if self.compare.is_some() {
            return;
        }
        let Some(a) = self.archive.as_ref() else {
            self.set_notice("未打开媒体源，无法对比显示");
            return;
        };
        let pos_of = |i: usize| a.view.iter().position(|&v| v == i);
        // 选中项 ∩ 谓词，按视图序（滑动域 = 整个 view ∩ 谓词的快照）
        let mut sel: Vec<usize> = self
            .selected
            .iter()
            .copied()
            .filter(|i| pos_of(*i).is_some())
            .collect();
        sel.sort_by_key(|i| pos_of(*i).unwrap_or(usize::MAX));
        let eligible: Vec<usize> = sel
            .into_iter()
            .filter(|i| compare_eligible(&self.cfg, &a.entries[*i].name))
            .collect();
        if eligible.len() < COMPARE_MIN {
            self.set_notice(
                "对比显示需要选中 2 个以上合格条目（静态图或 raw 预设命中；动图/标准视频不参与）",
            );
            return;
        }
        let truncated = eligible.len() > COMPARE_MAX;
        let domain: Vec<usize> = a
            .view
            .iter()
            .copied()
            .filter(|i| compare_eligible(&self.cfg, &a.entries[*i].name))
            .collect();
        let panes: Vec<ComparePane> = eligible
            .into_iter()
            .take(COMPARE_MAX)
            .map(|i| self.build_compare_pane(a, i))
            .collect();
        self.enter_compare_with(domain, panes);
        // 选择已转化为会话窗口：进入成功即清空选中集（右键补选的行同样
        // 一并清掉）；失败路径（<2 合格等）早退不清，便于调整后重试
        let sel_count = self.selected.len();
        self.selected.clear();
        if truncated {
            self.set_notice(format!(
                "选中 {sel_count} 张超出上限，前 {COMPARE_MAX} 张入栏"
            ));
        }
    }

    /// 快速对比入口（主键表 X，无选中兜底）：以当前播放条目为起点，自动
    /// 携带视图序下一个合格条目，2 栏进入对比。与选中集入口（C）互补：
    /// - 仅选中集为空时生效（有选中走 C，X 不响应，入口语义不交叠）；
    /// - 当前未播放 / 播放的是标准视频（谓词不含）提示不放行；
    /// - 起点已是 domain 最后一项时回绕到第一个合格条目（任何位置按 X
    ///   都能进入对比；PgUp/PgDn 组滑动不回绕，二者语义独立）
    pub(super) fn try_quick_compare(&mut self) {
        if self.compare.is_some() || !self.selected.is_empty() {
            return;
        }
        let Some(a) = self.archive.as_ref() else {
            self.set_notice("未打开媒体源，无法对比显示");
            return;
        };
        let Some(cur) = self.playing else {
            self.set_notice("未在播放图片，无法快速对比（选中条目后按 C 进入对比）");
            return;
        };
        if !compare_eligible(&self.cfg, &a.entries[cur].name) {
            self.set_notice("当前播放的不是图片或 raw，无法快速对比");
            return;
        }
        // domain = view ∩ 谓词快照（与选中集入口同一构造，见 try_enter_compare）
        let domain: Vec<usize> = a
            .view
            .iter()
            .copied()
            .filter(|i| compare_eligible(&self.cfg, &a.entries[*i].name))
            .collect();
        let Some(pos) = domain.iter().position(|&i| i == cur) else {
            // playing 已被搜索过滤出当前视图：不猜测用户意图，提示后重试
            self.set_notice("当前播放条目不在当前视图中，无法快速对比");
            return;
        };
        if domain.len() < COMPARE_MIN {
            self.set_notice("视图中合格条目不足（需 2 个以上静态图或 raw 预设命中）");
            return;
        }
        // 下一个合格条目：cur 之后第一个，末尾回绕到第一个（回绕语义用户定案）
        let next = domain[(pos + 1) % domain.len()];
        let panes = vec![
            self.build_compare_pane(a, cur),
            self.build_compare_pane(a, next),
        ];
        self.enter_compare_with(domain, panes);
    }

    fn build_compare_pane(&self, a: &super::ArchiveState, idx: usize) -> ComparePane {
        let e = &a.entries[idx];
        let key = (a.id, idx);
        let source = if a.stream {
            ImageSource::Stream(a.vfs.clone(), e.clone())
        } else {
            let dir = crate::cache::cache_dir(&self.cfg);
            ImageSource::File(crate::cache::dest_path(&dir, a.id, idx, &e.name))
        };
        let kind = match self.raw_demux_opts(&e.name, Some(e.size)) {
            Err(msg) => PaneKind::RawErr(msg),
            Ok(None) => {
                // webp 静态/动画按名不可分：嗅探已挪出 UI 线程（设计
                // §18.3.4）——已知动画结果直接改判；未知/在途假定静态放行，
                // compare_after_change 派发嗅探、compare_tick 收回改判
                let known = self
                    .compare
                    .as_ref()
                    .and_then(|s| s.webp_sniff.get(&key))
                    .copied()
                    .flatten();
                if known == Some(true) {
                    tracing::debug!("对比窗格排除动画 webp [{}]（嗅探缓存）", e.name);
                    PaneKind::Unsupported("动画 webp 不参与对比".into())
                } else {
                    PaneKind::Image
                }
            }
            Ok(Some(rl)) => match raw_frame_info(&rl, e.size) {
                Ok(info) => PaneKind::Raw(info),
                Err(msg) => PaneKind::RawErr(msg),
            },
        };
        // landed 先于 source move 计算（ImageSource 非 Copy）
        let landed = a.stream || source_ready(&source, e.size);
        ComparePane {
            idx,
            key,
            name: e.name.clone(),
            source,
            kind,
            landed,
        }
    }
    fn enter_compare_with(&mut self, domain: Vec<usize>, panes: Vec<ComparePane>) {
        // 停播 + 清单图模式状态（对比模式 mpv 不在场）
        if let Some(p) = &self.player {
            p.stop();
        }
        self.playing = None;
        self.slideshow_on = false;
        self.hold_img = None;
        self.img_source = None;
        self.dragging = false;
        self.error = None;
        self.notice = None;
        self.probe = None; // 探针锚定单图模式内容，进对比即失效
        // 单图模式的在途/排队读请求（含预取候选）对对比会话是陈旧意图：
        // 换模态取消清空，窗口栏/候选由 compare_after_change 重发
        self.img.clear_queued();
        tracing::info!("进入对比视图: {} 栏", panes.len());
        let (webp_tx, webp_rx) = std::sync::mpsc::channel();
        self.compare = Some(CompareSession {
            domain,
            panes,
            zoom: None,
            center: egui::vec2(0.5, 0.5),
            cursor: 0,
            master: 0,
            pending_slide: None,
            prefetch: Vec::new(),
            master_fit: None,
            autoplay: false,
            autoplay_anchor: 0.0,
            autoplay_idx: None,
            webp_sniff: std::collections::HashMap::new(),
            webp_tx,
            webp_rx,
        });
        self.compare_after_change();
    }

    /// 窗口变更（进入/滑动/增减栏）后的公共收尾：发起解码 + shown 集合 +
    /// 双向预取（"就绪再滑动"体验的前置条件）
    fn compare_after_change(&mut self) {
        // webp 栏嗅探派发（挪出 UI 线程，§18.3.4）：新进窗口的 webp Image 栏
        // 无嗅探记录的逐栏 spawn，结果异步改判
        self.compare_webp_sniff_dispatch();
        let (keys, wants, cands) = {
            let Some(s) = &self.compare else { return };
            let keys = s.shown_keys();
            let wants: Vec<(ImgKey, ImageSource, String)> = s
                .panes
                .iter()
                .filter(|p| matches!(p.kind, PaneKind::Image))
                .filter(|p| p.landed)
                .map(|p| (p.key, p.source.clone(), p.name.clone()))
                .collect();
            // 预取候选：窗口前/后各 1 张合格静态图（滑动 Incoming 恒在
            // 其中）。深度 1 = "栏数+1"语义：稳态翻页延迟由就绪闸门 + 解码
            // 耗时吸收，不为连续快翻预驻一整组纹理。候选一律只记键不立即
            // 发起——由 compare_tick 以 Prefetch 类提交调度器，窗口栏为
            // Decode 类，读线程按 Decode > Prefetch 队列序取任务：被解码
            // 占住的读让预取自然排队、读毕即消费（窗口优先由优先级涌现，
            // 设计 §19；旧版手工 window_busy 闸门已随之删除）
            let mut cands: Vec<(ImgKey, ImageSource, String, u64)> = Vec::new();
            if let Some(a) = self.archive.as_ref() {
                let pf = s
                    .panes
                    .first()
                    .and_then(|f| s.domain.iter().position(|&i| i == f.idx));
                let pl = s
                    .panes
                    .last()
                    .and_then(|l| s.domain.iter().position(|&i| i == l.idx));
                let push = |i: usize, cands: &mut Vec<(ImgKey, ImageSource, String, u64)>| {
                    let e = &a.entries[i];
                    if compare_eligible(&self.cfg, &e.name)
                        && self
                            .raw_demux_opts(&e.name, Some(e.size))
                            .ok()
                            .flatten()
                            .is_none()
                    {
                        let source = if a.stream {
                            ImageSource::Stream(a.vfs.clone(), e.clone())
                        } else {
                            let dir = crate::cache::cache_dir(&self.cfg);
                            ImageSource::File(crate::cache::dest_path(&dir, a.id, i, &e.name))
                        };
                        cands.push(((a.id, i), source, e.name.clone(), e.size));
                    }
                };
                // 回退方向（PgUp 的 Incoming = 窗口首栏前一条）
                if let Some(p) = pf {
                    for &i in s.domain[..p].iter().rev() {
                        if cands.len() >= 1 {
                            break;
                        }
                        push(i, &mut cands);
                    }
                }
                // 前进方向（PgDn 的 Incoming = 窗口末栏后一条）
                let base = cands.len();
                if let Some(p) = pl {
                    for &i in &s.domain[p + 1..] {
                        if cands.len() - base >= 1 {
                            break;
                        }
                        push(i, &mut cands);
                    }
                }
            }
            (keys, wants, cands)
        };
        // LRU 保护集 = 当前窗口 + 预取候选（窗口纹理与预取纹理都不被逐出，
        // 滑动换屏时 Incoming 恒命中——6+2 语义）；候选同步入会话供
        // compare_tick 在窗口就绪后统一补发
        let mut protect = keys.clone();
        protect.extend(cands.iter().map(|(k, _, _, _)| *k));
        if let Some(s) = &mut self.compare {
            s.prefetch = cands.clone();
        }
        self.img.set_shown_multi(protect);
        self.rawdec.retain(&keys);
        let max_dim = self.cfg.image.image_max_dim;
        for (key, source, name) in wants {
            self.img
                .request(key, source, max_dim, &name, IoClass::Decode);
        }
        // 预取候选不在此处发起：由 compare_tick 统一补发（Prefetch 类，
        // 窗口优先 = 就绪闸门 + Decode > Prefetch 队列序涌现；快盘下窗口
        // 毫秒级就绪、预取紧跟无损失）
        // raw 帧对齐游标（进入/滑动后游标已重置/保持，按需补发）
        self.compare_request_raw_frames();
    }

    /// raw 栏帧请求对齐共享游标（compare_tick 每帧调用；幂等）。
    /// 源就绪判定读 `landed` 缓存（build 时/FileDone 事件置位）——半截文件
    /// 解码必失败，且 RawFrameService.errs 是确定性失败不重试，落地前请求
    /// 会永久污染
    fn compare_request_raw_frames(&mut self) {
        let wants: Vec<(ImgKey, ImageSource, RawFrameInfo, usize)> = {
            let Some(s) = &self.compare else { return };
            s.panes
                .iter()
                .filter_map(|p| match &p.kind {
                    PaneKind::Raw(info) if p.landed => {
                        let want = s.cursor.min(info.frame_count.saturating_sub(1));
                        Some((p.key, p.source.clone(), info.clone(), want))
                    }
                    _ => None,
                })
                .collect()
        };
        for (key, source, info, want) in wants {
            let contrast = self
                .contrast_map
                .borrow()
                .get(&key)
                .copied()
                .unwrap_or(0);
            self.rawdec.request(key, &source, &info, want, contrast);
        }
    }

    /// 对比视图对比度步进（W/S 快捷键）：W=+1 步（×1.25）、S=-1 步（×0.8），
    /// 当前全部栏各自的 key 各调一步（步数上限 ±6）。图片栏 refresh_contrast
    /// （natives 毫秒级重建，未命中清缓存由 compare_tick 自愈补发）；raw 栏
    /// 不动手——compare_request_raw_frames 幂等守卫含 contrast，下一帧自动按
    /// 新值重解。OSD 显示主栏（或首栏）的新倍率
    fn compare_adjust_contrast(&mut self, up: bool) {
        let Some(s) = &self.compare else { return };
        // 先收 owned 列表结束借用（后续 refresh_contrast 要 &mut self）
        let items: Vec<(ImgKey, bool)> = s
            .panes
            .iter()
            .map(|p| (p.key, matches!(p.kind, PaneKind::Image)))
            .collect();
        let step = if up { 1 } else { -1 };
        let mut head = 0i32;
        {
            let mut m = self.contrast_map.borrow_mut();
            for (k, _) in &items {
                let v = (m.get(k).copied().unwrap_or(0) + step)
                    .clamp(-crate::imgview::CONTRAST_STEP_MAX, crate::imgview::CONTRAST_STEP_MAX);
                m.insert(*k, v);
                head = v;
            }
        }
        self.set_notice(crate::imgview::contrast_label(head));
        let max_dim = self.cfg.image.image_max_dim;
        for (k, is_image) in items {
            if is_image {
                // 返 false（natives 未命中）时 refresh 已清缓存条目，
                // compare_tick 的 image 栏自愈下一帧自动补发重解码
                let _ = self.img.refresh_contrast(k, max_dim);
            }
        }
    }

    /// webp 嗅探派发（挪出 UI 线程，§18.3.4）：Image 栏 webp 无嗅探记录的
    /// 逐栏提交调度器 Decode 小读任务——读段统一进调度器读线程（NAS 流式
    /// 源不再卡 UI；头部分块读几个 round trip）。已在途/已决的 key 不重发
    fn compare_webp_sniff_dispatch(&mut self) {
        let Some(s) = &mut self.compare else {
            return;
        };
        let jobs: Vec<(ImgKey, ImageSource, String)> = s
            .panes
            .iter()
            .filter(|p| matches!(p.kind, PaneKind::Image))
            .filter(|p| p.name.to_ascii_lowercase().ends_with(".webp"))
            .filter(|p| !s.webp_sniff.contains_key(&p.key))
            .map(|p| (p.key, p.source.clone(), p.name.clone()))
            .collect();
        // 占位（Some(false) = 在途假定静态，兜底防任务丢失卡死）防重发：
        // 收集后统一插入（filter/map 闭包借用与 insert 互斥借用，不能合并）
        for (key, _, _) in &jobs {
            s.webp_sniff.entry(*key).or_insert(Some(false));
        }
        let tx = s.webp_tx.clone();
        let ctx = self.egui_ctx.clone();
        for (key, source, name) in jobs {
            let tx = tx.clone();
            let ctx = ctx.clone();
            let label = name.clone();
            let work = Box::new(move || {
                // 读段（调度器串行）：嗅探 = 头部 chunk 读，结果编码进返回值
                let animated = webp_animated(&source);
                Ok::<Vec<u8>, String>(vec![animated as u8])
            });
            let on_done = Box::new(move |r: Result<Vec<u8>, String>| {
                // 读失败按静态处理（放行解码，解码侧自会报错）；bool 解码 =
                // buf 首字节
                if let Err(e) = &r {
                    tracing::error!("webp 嗅探读失败按静态处理 [{label}]: {e}");
                }
                let animated = r.ok().and_then(|b| b.first().copied()).unwrap_or(0) == 1;
                let _ = tx.send((key, animated));
                ctx.request_repaint();
            });
            self.io.submit(IoJob {
                name: format!("webp嗅探 {name}"),
                class: IoClass::Decode,
                token: 0,
                heavy: false,
                work,
                on_done,
            });
        }
    }

    /// 嗅探结果收回：动画命中改判栏 kind = Unsupported + 撤销该栏已发的
    /// 解码（invalidate 只清占位，迟到解码产物按占位校验丢弃——新调度器
    /// 无记账）；结果落缓存，滑动把该条目带回窗口时直接命中改判，不再嗅探
    fn compare_webp_sniff_poll(&mut self) {
        let Some(s) = &mut self.compare else {
            return;
        };
        let mut results = Vec::new();
        while let Ok((key, animated)) = s.webp_rx.try_recv() {
            results.push((key, animated));
        }
        for (key, animated) in results {
            s.webp_sniff.insert(key, Some(animated));
            if animated {
                if let Some(p) = s.panes.iter_mut().find(|p| p.key == key) {
                    tracing::debug!("对比窗格排除动画 webp [{}]（异步嗅探改判）", p.name);
                    p.kind = PaneKind::Unsupported("动画 webp 不参与对比".into());
                    self.img.invalidate(key);
                }
            }
        }
    }

    /// 每帧 tick（ui() 轮询）：raw 结果排空、raw 帧对齐、image 栏自愈、
    /// 非流式落地检查 + 解压会话触发
    pub(super) fn compare_tick(&mut self) {
        if self.compare.is_none() {
            return;
        }
        self.rawdec.poll();
        self.compare_webp_sniff_poll();
        self.compare_request_raw_frames();
        // image 栏自愈（被挤出/在途丢失一帧内补发，同 heal_current_image）；
        // 源未落地（landed=false）不请求——防 img_fallback 确定性污染
        let (heals, unlanded): (Vec<(ImgKey, ImageSource, String)>, Vec<usize>) = {
            let Some(s) = &self.compare else { return };
            let heals = s
                .panes
                .iter()
                .filter(|p| matches!(p.kind, PaneKind::Image))
                .filter(|p| !self.img.has(p.key) && !self.img.is_pending(p.key))
                .filter(|p| p.landed)
                .map(|p| (p.key, p.source.clone(), p.name.clone()))
                .collect();
            // 未落地且需要源文件的栏（主栏优先，其余按栏序）：解压会话
            // 触发候选队列。动画 webp（Unsupported）与 RawErr（raw 预设
            // 解析失败）不消费源文件，不参与触发
            let needs_source =
                |p: &ComparePane| matches!(p.kind, PaneKind::Image | PaneKind::Raw(_));
            let mut unlanded = Vec::new();
            if let Some(m) = s.panes.get(s.master) {
                if !m.landed && needs_source(m) {
                    unlanded.push(m.idx);
                }
            }
            for (i, p) in s.panes.iter().enumerate() {
                if i != s.master && !p.landed && needs_source(p) {
                    unlanded.push(p.idx);
                }
            }
            (heals, unlanded)
        };
        let max_dim = self.cfg.image.image_max_dim;
        for (key, source, name) in heals {
            tracing::warn!("对比栏图片不在缓存且无在途解码，补发请求: {name}");
            self.img
                .request(key, source, max_dim, &name, IoClass::Decode);
        }
        // 预取候选补发：Prefetch 类直发——调度器读线程串行 + 优先级队列
        // 内建"Decode > Prefetch"次序，窗口优先不再需要手工 window_busy
        // 闸门（被解码占住的读让预取自然排队，读毕即消费）；
        // source_ready 防半截文件污染（raw 栏的 rawdec 队列本就单 worker
        // 串行，不参与）
        let cands = self
            .compare
            .as_ref()
            .map(|s| s.prefetch.clone())
            .unwrap_or_default();
        for (key, source, name, size) in cands {
            if !self.img.has(key) && !self.img.is_pending(key) {
                let ready = match &source {
                    ImageSource::File(_) => source_ready(&source, size),
                    ImageSource::Stream(..) | ImageSource::Raw(..) => true,
                };
                if ready {
                    self.img
                        .request(key, source, max_dim, &name, IoClass::Prefetch);
                }
            }
        }
        // 解压会话触发：窗口内任一需要源的栏未落地时，按"主栏优先、栏序
        // 接力"重定向 start_extract。一次只发一个：redirect 重建 pending 会
        // 丢弃旧目标（extract.rs），连发候选会互相踩踏永不落地；会话
        // pending 非空（有批在解）时等排空再发下一项——SingleFile 非固态
        // 包每批只解锚点一项，前项 FileDone 置位 landed 后下一轮 tick 接力
        // 下一栏；solid 包 compute_batch 滑窗通常一次覆盖整窗，后续栏多为
        // 已落地直接跳过。防重试风暴：密码框在场（Failed(is_pwd) 已触发）
        // 或错误横幅在场（Failed 其它错误已报）时不再触发，等用户处理
        if self.pw_prompt.is_none() && self.error.is_none() {
            let busy = self.extract.as_ref().is_some_and(|j| !j.pending.is_empty());
            if !busy {
                if let Some(&idx) = unlanded.first() {
                    self.start_extract(idx);
                }
            }
        }
        // 挂起滑动：Incoming 就绪后自动整组滑；就绪路径消失（解码失败 /
        // 解压会话不再排期）则放弃挂起——下次按键走"立即滑动"兜底
        let pend = self.compare.as_ref().and_then(|s| s.pending_slide);
        if let Some((dir, key, idx, since, noticed)) = pend {
            if self.img.has(key) {
                if let Some(s) = &mut self.compare {
                    s.pending_slide = None;
                }
                self.compare_slide(dir);
            } else {
                let coming = self.img.is_pending(key)
                    || self
                        .extract
                        .as_ref()
                        .is_some_and(|j| j.pending.contains_key(&idx));
                if !coming {
                    if let Some(s) = &mut self.compare {
                        s.pending_slide = None;
                    }
                } else if !noticed && since.elapsed() >= std::time::Duration::from_millis(300) {
                    // 真等到了才提示：快滑（百毫秒级）全程静默
                    if let Some(s) = &mut self.compare {
                        if let Some(p) = &mut s.pending_slide {
                            p.4 = true;
                        }
                    }
                    self.set_notice("预取下一组中，就绪后自动滑动");
                }
            }
        }
    }

    /// 整组滑动 ±1（窗口重算 + 解码请求 + 游标重置；zoom/center 保持——
    /// 扫序列时用户调好的倍率通常想沿用）
    pub(super) fn compare_slide(&mut self, dir: i32) {
        let (new_idx, n) = {
            let Some(s) = &self.compare else { return };
            let idxs: Vec<usize> = s.panes.iter().map(|p| p.idx).collect();
            (slide_window(&s.domain, &idxs, dir), s.panes.len())
        };
        let Some(idxs) = new_idx else {
            self.set_notice(if dir > 0 {
                "已到列表末尾"
            } else {
                "已到列表开头"
            });
            return;
        };
        // 就绪闸门：Incoming（新入栏条目）纹理未就绪且"就绪在路上"时挂起
        // 整组滑动，compare_tick 轮询就绪后自动滑——换屏瞬间全栏一致，
        // 避免"末栏等待落地"的割裂感。无就绪路径（解码失败 / 未落地且
        // 解压会话不覆盖）时立即滑动，栏内占位文案兜底
        let incoming = if dir > 0 {
            idxs.last().copied()
        } else {
            idxs.first().copied()
        };
        if let Some(i) = incoming {
            let pane = {
                let Some(a) = self.archive.as_ref() else {
                    return;
                };
                self.build_compare_pane(a, i)
            };
            // 闸门只管静态图（raw 软解毫秒级 / 占位文案即时呈现，不值得等）
            if matches!(pane.kind, PaneKind::Image) && !self.img.has(pane.key) {
                let wait_worth = match &pane.source {
                    ImageSource::Stream(..) => {
                        if !self.img.is_pending(pane.key) {
                            // 预取网漏网（如刚切栏数后立即滑动）：当场发起
                            // （用户翻页目标 = Decode 类，可见内容优先）
                            let max_dim = self.cfg.image.image_max_dim;
                            self.img.request(
                                pane.key,
                                pane.source.clone(),
                                max_dim,
                                &pane.name,
                                IoClass::Decode,
                            );
                        }
                        true
                    }
                    // 非流式：解码在途或解压会话已排期（pending 表含该条）
                    // 才值得等；会话不覆盖时挂起只会卡死翻页
                    ImageSource::File(..) | ImageSource::Raw(..) => {
                        self.img.is_pending(pane.key)
                            || self
                                .extract
                                .as_ref()
                                .is_some_and(|j| j.pending.contains_key(&i))
                    }
                };
                if wait_worth {
                    // 静默挂起：tick 轮询就绪自动滑；等待超 300ms 才提示
                    // （快滑百毫秒级完成，提前提示只会闪现误导——见 pending_slide 注释）
                    if let Some(s) = &mut self.compare {
                        s.pending_slide =
                            Some((dir, pane.key, i, std::time::Instant::now(), false));
                    }
                    return;
                }
            }
        }
        let Some(a) = self.archive.as_ref() else {
            return;
        };
        let panes: Vec<ComparePane> = idxs
            .into_iter()
            .take(n)
            .map(|i| self.build_compare_pane(a, i))
            .collect();
        if let Some(s) = &mut self.compare {
            s.panes = panes;
            s.cursor = 0;
            s.master = s.master.min(s.panes.len() - 1);
            s.pending_slide = None;
        }
        self.compare_after_change();
    }

    /// 栏数动态切换（compare_step_count 的 Z/X 步进落点 = 窗口宽度语义）：
    /// 缩小保前栏、放大追加
    pub(super) fn compare_set_count(&mut self, n: usize) {
        let n = n.clamp(COMPARE_MIN, COMPARE_MAX);
        let (cur, result) = {
            let Some(s) = &self.compare else { return };
            let idxs: Vec<usize> = s.panes.iter().map(|p| p.idx).collect();
            (
                s.panes.len(),
                if n < idxs.len() {
                    Some(idxs[..n].to_vec())
                } else if n > idxs.len() {
                    grow_window(&s.domain, &idxs, n)
                } else {
                    None
                },
            )
        };
        if n == cur {
            return;
        }
        let Some(idxs) = result else {
            if n > cur {
                self.set_notice("滑动域条目不足，无法增加栏数");
            }
            return;
        };
        // 已有栏原样保留整块状态（解码纹理在 rawdec/img 里按 key 命中，
        // pane 对象克隆即可；key = (包 id, idx) 与包绑定不变）
        let old: Vec<ComparePane> = match &self.compare {
            Some(s) => s.panes.clone(),
            None => return,
        };
        let Some(a) = self.archive.as_ref() else {
            return;
        };
        let panes: Vec<ComparePane> = idxs
            .iter()
            .map(|&i| match old.iter().position(|p| p.idx == i) {
                Some(pos) => old[pos].clone(),
                None => self.build_compare_pane(a, i),
            })
            .collect();
        let Some(s) = &mut self.compare else { return };
        s.panes = panes;
        s.master = s.master.min(s.panes.len() - 1);
        self.compare_after_change();
    }

    /// 栏数 ±1 步进（Z/X）：下界 COMPARE_MIN，2 栏再减 = 自然退出对比
    /// 模式（回落播放主栏条目，与 Esc 退出同一路径）；上界 COMPARE_MAX。
    /// 窗口重算复用 compare_set_count（缩小保前栏、放大 grow_window 追加）
    pub(super) fn compare_step_count(&mut self, dir: i32) {
        let cur = self
            .compare
            .as_ref()
            .map(|s| s.panes.len())
            .unwrap_or(0);
        if dir < 0 {
            if cur <= COMPARE_MIN {
                self.exit_compare();
            } else {
                self.compare_set_count(cur - 1);
            }
        } else if cur < COMPARE_MAX {
            self.compare_set_count(cur + 1);
        }
    }

    /// 对比模式评星（1-5/Q）：目标 = 主栏条目（主栏语义 = 最后点击的栏，
    /// 翻页时位置保持、B 键回锚点吸附）。仅静态图栏可评——raw 栏不在
    /// 评级真相矩阵、占位栏同理，不可评给明确提示不静默。
    /// 存储链与单图模式共用 rate_ctx：目录模式延迟批量写、压缩包会话内
    /// 记忆，列表 ★ 前缀随 a.ratings 即时亮起
    pub(super) fn compare_rate_image(&mut self, r: u8) {
        let Some(ctx) = self.compare_master_meta_ctx() else {
            self.set_notice("主栏不支持评级（仅静态图栏可评，单击某栏设为主栏）");
            return;
        };
        self.rate_ctx(r, ctx);
    }

    /// 整组自动翻页开关：**空格快捷键与控制栏 ▶/|| 中键共用同一动作**
    /// （同状态同文案，两入口不会漂移）。开启即重置计时锚点；notice 反馈
    /// 当前状态。不在对比态时静默返回（控制栏按钮只在对比态显示，快捷键
    /// 非对比态走不到这里）
    pub(super) fn compare_toggle_autoplay(&mut self, ctx: &egui::Context) {
        let (on, secs, per_frame) = {
            let now = ctx.input(|i| i.time);
            let Some(s) = self.compare.as_mut() else {
                return;
            };
            s.autoplay = !s.autoplay;
            s.autoplay_anchor = now;
            s.autoplay_idx = s.panes.first().map(|p| p.idx);
            (s.autoplay, self.cfg.ui.slideshow_secs, s.has_multi_frame_raw())
        };
        tracing::info!("对比自动翻页: {on}");
        self.set_notice(if on && per_frame {
            format!("对比自动翻帧：开（间隔 {secs:.1}s，空格停止；←/→ 手动翻帧）")
        } else if on {
            format!("对比自动翻页：开（间隔 {secs:.1}s，空格停止）")
        } else {
            "对比自动翻页：关".to_owned()
        });
    }

    /// 对比自动翻页计时（空格开关）：窗口首栏条目变化（自动/手动滑动、
    /// Z/X 换血、B 回锚点）即重置锚点——与单图幻灯片"手动切换重置计时"
    /// 一致；间隔到点整组前滑 1（compare_slide：Incoming 未就绪挂起、
    /// 就绪自动滑、末组停住）。到期翻页由精确排帧唤醒（mod.rs 心跳决策
    /// `request_repaint_after(compare_autoplay_rest)`），无周期心跳轮询
    pub(super) fn compare_autoplay_tick(&mut self, ctx: &egui::Context) {
        if !self.compare.as_ref().is_some_and(|s| s.autoplay) {
            return;
        }
        let now = ctx.input(|i| i.time);
        let secs = self.cfg.ui.slideshow_secs;
        let due = {
            let Some(s) = self.compare.as_mut() else {
                return;
            };
            let first = s.panes.first().map(|p| p.idx);
            if s.autoplay_idx != first {
                // 窗口换血（滑动/换栏/回锚点）：重置计时，本 tick 不翻页
                s.autoplay_idx = first;
                s.autoplay_anchor = now;
                return;
            }
            now - s.autoplay_anchor >= secs
        };
        if due {
            // 锚点先重置再滑动：末组停住（compare_slide 无动）不致逐帧
            // 重试；滑动实际完成（含闸门挂起后补滑）由上面的 idx 变化
            // 检测再次重置，计时从窗口落地重新起算。借用块已结束，这里
            // 可直接借整个 self 调 compare_slide
            // **统一键位模型**（§23.8.1）：会话含多帧 raw 栏 → Space 自动
            // **翻帧**（共享帧游标 +1，各栏按自己 frame_count 钳制，末帧
            // 停住）；纯静态会话 → 整组前滑 1（现状）
            self.compare.as_mut().unwrap().autoplay_anchor = now;
            if self.compare.as_ref().is_some_and(|s| s.has_multi_frame_raw()) {
                if let Some(s) = &mut self.compare {
                    let max = s.raw_max_frames();
                    s.cursor = (s.cursor + 1).min(max.saturating_sub(1));
                }
                return;
            }
            self.compare_slide(1);
        }
    }

    /// 距下次对比自动翻页的剩余时长（saturating；mod.rs 心跳决策据此精确
    /// 排帧，每个间隔只醒一次）。未开启/不在对比态返回 None。`now` =
    /// ctx.input time（秒，与 compare_autoplay_tick 计时同源同帧同值）
    pub(super) fn compare_autoplay_rest(&self, now: f64) -> Option<std::time::Duration> {
        let s = self.compare.as_ref()?;
        if !s.autoplay {
            return None;
        }
        let rest = (self.cfg.ui.slideshow_secs - (now - s.autoplay_anchor)).max(0.0);
        // 下限 1ms 防零时长忙转；上限防病态配置撑爆 Duration（同 slideshow_rest）
        Some(std::time::Duration::from_millis(
            ((rest * 1000.0) as u64).clamp(1, 3_600_000),
        ))
    }

    /// 回到锚点（对比模式语义，B 键）：锚点条目在滑动域内 → 整组滑窗
    /// 吸附到它并设为主栏（锚点尽量靠窗口中部）；不在域内提示。
    /// zoom/center/cursor 保持——回看锚点不该丢用户调好的视图
    fn compare_focus_jump(&mut self) {
        let Some(f) = self.last_focus else {
            self.set_notice("本包尚无锚点（B 依赖最后一次解压位置）");
            return;
        };
        let found: Option<(Vec<usize>, usize, usize)> = {
            let Some(s) = &self.compare else { return };
            let p = s.domain.iter().position(|&i| i == f);
            let n = s.panes.len();
            if s.domain.len() < n {
                return;
            }
            // 含 f 的连续窗口：start = p − n/2（f 靠中），钳制不越界
            p.map(|p| {
                let start = p.saturating_sub(n / 2).min(s.domain.len() - n);
                (s.domain[start..start + n].to_vec(), p - start, f)
            })
        };
        let Some((idxs, master_pos, f)) = found else {
            self.set_notice("锚点不在对比滑动域内");
            return;
        };
        let Some(a) = self.archive.as_ref() else {
            return;
        };
        let panes: Vec<ComparePane> = idxs
            .iter()
            .map(|&i| self.build_compare_pane(a, i))
            .collect();
        if let Some(s) = &mut self.compare {
            s.panes = panes;
            s.master = master_pos;
            s.pending_slide = None;
        }
        tracing::info!("对比模式回到锚点: entry {f} → 主栏");
        self.compare_after_change();
    }

    /// 退出对比：回落单图模式（播放主栏条目，已缓存秒开）
    pub(super) fn exit_compare(&mut self) {
        let Some(s) = self.compare.take() else { return };
        self.img.clear_shown_multi();
        // 对比会话的窗口栏/候选读请求是会话内意图：退出即取消清空（回落播放
        // 模态后由单图链路按需重发）
        self.img.clear_queued();
        let idx = s
            .panes
            .get(s.master)
            .or_else(|| s.panes.first())
            .map(|p| p.idx);
        tracing::info!("退出对比视图");
        if let Some(i) = idx {
            self.play(i);
        }
    }

    /// 对比模式重播（控制栏 ↺ 与配置热重载共用链路）：按当前配置**原地
    /// 重建全部栏位**并留在对比模式——栏位分类（Image/Raw/RawErr）、raw
    /// 预设参数、落地态全部重估（build_compare_pane 内部走 cfg.raw_demux
    /// 新配置）；zoom/center/cursor/master/autoplay 等会话状态保留，webp
    /// 嗅探结果按 key 复用（已知动画栏直接改判）。旧缓存全量重载：显示
    /// 缓存丢（compare_tick 自愈/对齐补发重解码），raw 帧/失败/在途清
    /// （request 幂等守卫失效重解）——重建后 kind 可能因预设增删改判，
    /// 保守对全部栏键双清（img+rawdec，未命中为无害 no-op），宁多勿漏。
    /// 与视频（销毁播放器重建）、单图（丢缓存重解码）同一"重播 = 按当前
    /// 配置重新装载当前内容"语义
    pub(super) fn compare_replay(&mut self) {
        if self.compare.is_none() || self.archive.is_none() {
            return;
        }
        // take 出会话再重建：build_compare_pane 需要完整 &self（读 cfg/
        // archive），不与 self.compare 的借用冲突
        let mut s = self.compare.take().expect("checked");
        let a = self.archive.as_ref().expect("checked");
        for p in &mut s.panes {
            *p = self.build_compare_pane(a, p.idx);
        }
        let keys: Vec<ImgKey> = s.panes.iter().map(|p| p.key).collect();
        for k in &keys {
            self.img.invalidate(*k);
        }
        self.rawdec.invalidate(&keys);
        self.compare = Some(s);
        self.egui_ctx.request_repaint();
    }
}

// ---------------------------------------------------------------------------
// 对比模态快捷键（独立键表；分派单位是模式，不是栏内媒体类型）
// ---------------------------------------------------------------------------

impl App {
    pub(super) fn compare_shortcuts(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // 搜索框聚焦整体让位（与主键表同款）
        if ctx.memory(|m| m.focused()) == Some(search_box_id()) {
            return;
        }
        let mut slide = 0i32;
        let mut step = 0i32;
        // Z/X = 栏数 ±1 步进（下界 2，2 栏再减 = 退出对比；上界 6）——
        // 数字键 1-5 让位给评主栏（2026-11-24 用户定案）
        let (mut count_down, mut count_up) = (false, false);
        // 1-5=评主栏星、Q=清除主栏评级（与主键表同语义；主栏 = 最后点击
        // 的栏，见 compare_rate_image）
        let mut rate_set: Option<u8> = None;
        let (mut zin, mut zout, mut zfit) = (false, false, false);
        let mut exit = false;
        // 回车 = 全屏切换（通用键，与主键表同义；对比模态全权接管后
        // 必须在此补位，否则主键表的 Enter 臂永远收不到事件）
        let mut fs_toggle = false;
        // 通用键补位（模态键表接管 = 必须盘点通用键全集）：
        // B=回到锚点（主栏吸附）、N=下一个压缩包
        let mut go_focus = false;
        let mut ask_next = false;
        // 0 = 主栏 100%：共享 zoom 是相对各栏 fit 的倍率，无单一 100%
        // 语义——按方案 A 主栏锚定原则换算（compare_view 每帧记录主栏 fit）
        let mut z100 = false;
        // Ctrl+H = 直方图开关（通用键补位）：与单图模式共用同一开关状态，
        // 每栏各画缩小版覆盖层（图片栏读 LRU、raw 栏读软解帧顺手算的直方图）
        let mut hist_toggle = false;
        // 空格 = 整组自动翻页开关（对比会话内记忆，见 compare_autoplay_tick）
        let mut autoplay_toggle = false;
        // W/S = 对比度步进（通用键补位）：当前全部栏各调一步（对比场景调
        // 对比度通常为公平比较，逐栏同调；见 compare_adjust_contrast）
        let (mut contrast_up, mut contrast_down) = (false, false);
        // L = 播放模式三态循环（通用键补位，全模式通用）：对比态无视频在播，
        // 语义 = 预置下一个视频的播放模式（与控制栏末槽播放模式键同口径）
        let mut loop_toggle = false;
        ctx.input_mut(|i| {
            i.events.retain(|e| {
                // IME 下字母键常只产 Text 事件（无 Key 事件），W/S 两路都收
                //（与主键表同款；搜索框聚焦已在上方整体让位）
                if let egui::Event::Text(t) = e {
                    if t == "w" || t == "W" {
                        contrast_up = true;
                        return false;
                    }
                    if t == "s" || t == "S" {
                        contrast_down = true;
                        return false;
                    }
                    // Q/数字 同理：评主栏（1-5=星、Q=清除，与主键表同语义）
                    if t == "q" || t == "Q" {
                        rate_set = Some(0);
                        return false;
                    }
                    if let Ok(n) = t.parse::<u8>() {
                        if (1..=5).contains(&n) {
                            rate_set = Some(n);
                            return false;
                        }
                    }
                    // Z/X 同理：栏数 −1/+1
                    if t == "z" || t == "Z" {
                        count_down = true;
                        return false;
                    }
                    if t == "x" || t == "X" {
                        count_up = true;
                        return false;
                    }
                    // B/N 同理：回锚点 / 下一个压缩包（无模式门控，与
                    // Key::B / Key::N 臂一致；此前仅 Key 臂可触发，IME
                    // 开启时两键失灵——主键表同款修复）
                    if t == "b" || t == "B" {
                        go_focus = true;
                        return false;
                    }
                    if t == "n" || t == "N" {
                        ask_next = true;
                        return false;
                    }
                    // L 同理：播放模式预置（全模式通用，与主键表 L 臂同口径；
                    // 此前对比键表未补位——主键表 L 臂被模态短路拦下，IME 下
                    // 更是两头都收不到，L 在对比模式彻底失灵）
                    if t == "l" || t == "L" {
                        loop_toggle = true;
                        return false;
                    }
                    return true;
                }
                let egui::Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } = e
                else {
                    return true;
                };
                // Ctrl+H 先于"带修饰键放行"判定（否则被当编辑类组合键漏掉）
                if modifiers.ctrl && !modifiers.shift && !modifiers.alt && *key == egui::Key::H {
                    hist_toggle = true;
                    return false;
                }
                if !modifiers.is_none() {
                    return true;
                }
                match key {
                    egui::Key::Escape => {
                        exit = true;
                        false
                    }
                    egui::Key::Enter => {
                        fs_toggle = true;
                        false
                    }
                    egui::Key::PageUp => {
                        slide = -1;
                        false
                    }
                    egui::Key::PageDown => {
                        slide = 1;
                        false
                    }
                    egui::Key::ArrowLeft => {
                        step = -1;
                        false
                    }
                    egui::Key::ArrowRight => {
                        step = 1;
                        false
                    }
                    // 1-5 = 评主栏星（Q 臂在下方；0 已被主栏 100% 占用，
                    // 2~5 不再承担栏数切换——栏数改 Z/X 步进）
                    egui::Key::Num1 => {
                        rate_set = Some(1);
                        false
                    }
                    egui::Key::Num2 => {
                        rate_set = Some(2);
                        false
                    }
                    egui::Key::Num3 => {
                        rate_set = Some(3);
                        false
                    }
                    egui::Key::Num4 => {
                        rate_set = Some(4);
                        false
                    }
                    egui::Key::Num5 => {
                        rate_set = Some(5);
                        false
                    }
                    egui::Key::Q => {
                        rate_set = Some(0);
                        false
                    }
                    // Z/X = 栏数 −1/+1（下界 2，2 栏再减 = 退出对比模式；
                    // 上界 6——见 compare_step_count）
                    egui::Key::Z => {
                        count_down = true;
                        false
                    }
                    egui::Key::X => {
                        count_up = true;
                        false
                    }
                    egui::Key::Plus | egui::Key::Equals => {
                        zin = true;
                        false
                    }
                    egui::Key::Minus => {
                        zout = true;
                        false
                    }
                    // W/S=对比度步进（全部栏同调，见 compare_adjust_contrast）
                    egui::Key::W => {
                        contrast_up = true;
                        false
                    }
                    egui::Key::S => {
                        contrast_down = true;
                        false
                    }
                    // L = 播放模式三态循环（全模式通用，见 loop_toggle 声明处）
                    egui::Key::L => {
                        loop_toggle = true;
                        false
                    }
                    // ↑/↓ = 缩放步进（与 +/− 同义，同单图模式心智：图片态
                    // 上下箭头即缩放；fit 为底，↓ 在 fit 态无事可做）
                    egui::Key::ArrowUp => {
                        zin = true;
                        false
                    }
                    egui::Key::ArrowDown => {
                        zout = true;
                        false
                    }
                    egui::Key::Home => {
                        zfit = true;
                        false
                    }
                    egui::Key::Num0 => {
                        z100 = true;
                        false
                    }
                    egui::Key::B => {
                        go_focus = true;
                        false
                    }
                    egui::Key::N => {
                        ask_next = true;
                        false
                    }
                    // 空格 = 整组自动翻页开关（与单图图片态空格=幻灯片同心智；
                    // 视频空格=暂停/恢复在对比模态无对象——mpv 不在场）
                    egui::Key::Space => {
                        autoplay_toggle = true;
                        false
                    }
                    _ => true,
                }
            });
        });
        // ←/→：仅多帧 raw 会话有语义（帧游标）；纯静态会话不响应——
        // 组滑动专属 PgUp/PgDn 与 fit 态滚轮，避免与"帧步进"心智混淆
        if step != 0 {
            let multi = self
                .compare
                .as_ref()
                .is_some_and(|s| s.has_multi_frame_raw());
            if multi {
                let (cur, max) = {
                    let s = self.compare.as_ref().unwrap();
                    (s.cursor, s.raw_max_frames())
                };
                let nc = (cur as i64 + step as i64).clamp(0, max.saturating_sub(1) as i64) as usize;
                if nc != cur {
                    if let Some(s) = &mut self.compare {
                        s.cursor = nc;
                    }
                }
            }
        }
        if slide != 0 {
            self.compare_slide(slide);
        }
        if count_down {
            self.compare_step_count(-1);
        }
        if count_up {
            self.compare_step_count(1);
        }
        if let Some(r) = rate_set {
            self.compare_rate_image(r);
        }
        // 空格：整组自动翻页开关（控制栏 ▶/|| 中键同一动作，见
        // compare_toggle_autoplay）
        if autoplay_toggle {
            self.compare_toggle_autoplay(ctx);
        }
        // L：播放模式预置（全模式通用，与主键表 / 控制栏末槽键同口径）
        if loop_toggle {
            self.cycle_play_mode();
        }
        if zin {
            if let Some(s) = &mut self.compare {
                s.zoom = sync_zoom_step(s.zoom, 1.25);
            }
        }
        if zout {
            if let Some(s) = &mut self.compare {
                s.zoom = sync_zoom_step(s.zoom, 1.0 / 1.25);
            }
        }
        if zfit {
            if let Some(s) = &mut self.compare {
                s.zoom = None;
                s.center = egui::vec2(0.5, 0.5);
            }
        }
        if z100 {
            // 主栏 100%：zoom = 1/主栏 fit 缩放比（compare_view 每帧记录
            // 主栏 (fit 显示尺寸, 原生尺寸)）；其余栏按共享倍率内容对齐跟随
            let fit_pair = self.compare.as_ref().and_then(|s| s.master_fit);
            match fit_pair {
                Some((fit, nat)) => {
                    let sf = (fit.x / nat.x).min(fit.y / nat.y);
                    if sf > 0.0 {
                        if let Some(s) = &mut self.compare {
                            s.zoom = Some((1.0 / sf).min(MAX_ZOOM));
                        }
                    }
                }
                None => self.set_notice("主栏尚未就绪，无法定位 100%"),
            }
        }
        if go_focus {
            self.compare_focus_jump();
        }
        if ask_next {
            self.ask_next_archive(false);
        }
        // Ctrl+H：直方图开关只翻状态（覆盖层绘制时按栏取数，未就绪静默）；
        // 与单图模式共用 histogram_on，退出对比后单图覆盖层跟随同一开关
        if hist_toggle {
            self.histogram_on = !self.histogram_on;
        }
        // W/S：对比度步进（全部栏同调，见 compare_adjust_contrast）
        if contrast_up {
            self.compare_adjust_contrast(true);
        }
        if contrast_down {
            self.compare_adjust_contrast(false);
        }
        if exit {
            if self.fullscreen {
                // 全屏时 Esc 先退全屏（主键表语义），再按一次退对比
                self.set_fullscreen(false, frame);
            } else {
                self.exit_compare();
            }
        }
        if fs_toggle {
            self.set_fullscreen(!self.fullscreen, frame);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::vec2;

    // ---- 动画 webp 嗅探 ----

    #[test]
    fn webp_animated_静态为否() {
        let img = image::DynamicImage::new_rgb8(8, 6);
        let mut buf = std::io::Cursor::new(Vec::new());
        img.write_to(&mut buf, image::ImageFormat::WebP).unwrap();
        let dir = std::env::temp_dir().join(format!("archview_cmptest_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("static.webp");
        std::fs::write(&p, buf.into_inner()).unwrap();
        assert!(!webp_animated(&ImageSource::File(p.clone())));
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn webp_animated_动画为是() {
        // 夹具同 imgview::decode_动画webp逐帧：smoke/img/anim2.webp（ffmpeg
        // libwebp 2 帧动画，cargo run --bin smoke_setup 生成），缺失即 panic
        let bytes = std::fs::read(crate::smoke::require("img/anim2.webp")).unwrap();
        let dir = std::env::temp_dir().join(format!("archview_cmptest_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("anim2.webp");
        std::fs::write(&p, &bytes).unwrap();
        assert!(webp_animated(&ImageSource::File(p.clone())));
        std::fs::remove_file(&p).ok();
    }

    // ---- 方案 A 几何 ----

    #[test]
    fn clamp_center_大图不露边() {
        let vp = vec2(400.0, 300.0);
        let disp = vec2(800.0, 600.0);
        let c = clamp_center(vec2(0.9, 0.1), disp, vp);
        assert!((c.x - 0.75).abs() < 1e-4, "{c:?}");
        assert!((c.y - 0.25).abs() < 1e-4, "{c:?}");
    }

    #[test]
    fn clamp_center_小图归中() {
        let vp = vec2(400.0, 300.0);
        let disp = vec2(200.0, 150.0);
        let c = clamp_center(vec2(0.9, 0.1), disp, vp);
        assert_eq!(c, vec2(0.5, 0.5));
    }

    #[test]
    fn pane_image_rect_居中时贴合() {
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 300.0));
        let disp = vec2(200.0, 150.0);
        let r = pane_image_rect(vp, disp, vec2(0.5, 0.5));
        assert!((r.left() - 100.0).abs() < 1e-4);
        assert!((r.top() - 75.0).abs() < 1e-4);
    }

    #[test]
    fn pane_image_rect_中心指向原点() {
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 300.0));
        let disp = vec2(800.0, 600.0);
        // center=(0,0) = 图像左上角(原点)显示在视口中心：
        // p = vp.center − center*disp = (200,150)
        let r = pane_image_rect(vp, disp, vec2(0.0, 0.0));
        assert!((r.left() - 200.0).abs() < 1e-4, "left={}", r.left());
        assert!((r.top() - 150.0).abs() < 1e-4, "top={}", r.top());
    }

    #[test]
    fn sync_zoom_center_锚点图像点不动() {
        let disp = vec2(800.0, 600.0);
        let disp2 = vec2(1600.0, 1200.0);
        let center = vec2(0.5, 0.5);
        let delta = vec2(100.0, -50.0);
        let c2 = sync_zoom_center(center, delta, disp, disp2);
        // 锚点图像坐标 u = center + delta/disp 缩放前后一致
        let u1 = center + delta / disp;
        let u2 = c2 + delta / disp2;
        assert!((u1 - u2).length() < 1e-4, "{u1:?} vs {u2:?}");
    }

    #[test]
    fn sync_zoom_step_底界落fit() {
        assert_eq!(sync_zoom_step(None, 1.25), Some(1.25));
        assert_eq!(sync_zoom_step(None, 0.8), None);
        assert_eq!(sync_zoom_step(Some(1.25), 0.8), None);
        assert_eq!(sync_zoom_step(Some(1.25), 1.25), Some(1.5625));
        assert_eq!(sync_zoom_step(Some(2.0), 1.0 / 1.25), Some(1.6));
    }

    // ---- 布局 ----

    #[test]
    fn grid_cells_形状与数量() {
        let area = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(900.0, 600.0));
        for (n, rows, cols_row0) in [
            (2usize, 1usize, 2usize),
            (3, 1, 3),
            (4, 2, 2),
            (5, 2, 3),
            (6, 2, 3),
        ] {
            let cells = grid_cells(area, n);
            assert_eq!(cells.len(), n, "n={n}");
            // 第一行 y 一致、第二行 y 更大
            let y0 = cells[0].top();
            assert!((cells[cols_row0 - 1].top() - y0).abs() < 1e-4);
            if rows > 1 {
                assert!(cells[cols_row0].top() > y0 + 1.0);
            }
        }
    }

    // ---- 滑动窗口 ----

    fn dom() -> Vec<usize> {
        vec![10, 20, 30, 40, 50, 60, 70, 80]
    }

    #[test]
    fn slide_前进一格() {
        let w = slide_window(&dom(), &[10, 20, 30], 1).unwrap();
        assert_eq!(w, vec![20, 30, 40]);
    }

    #[test]
    fn slide_后退一格() {
        let w = slide_window(&dom(), &[40, 50, 60], -1).unwrap();
        assert_eq!(w, vec![30, 40, 50]);
    }

    #[test]
    fn slide_越界返回none() {
        assert!(slide_window(&dom(), &[60, 70, 80], 1).is_none());
        assert!(slide_window(&dom(), &[10, 20, 30], -1).is_none());
    }

    #[test]
    fn slide_散点初始吸附连续() {
        // 选中 10, 50, 70（散点）：前滑从首栏 10 的位置 +1 起连续取 3
        let w = slide_window(&dom(), &[10, 50, 70], 1).unwrap();
        assert_eq!(w, vec![20, 30, 40]);
    }

    #[test]
    fn grow_追加后续条目() {
        let w = grow_window(&dom(), &[10, 20], 4).unwrap();
        assert_eq!(w, vec![10, 20, 30, 40]);
    }

    #[test]
    fn grow_无后续可加返回none() {
        // 窗口已含 domain 末尾且无新条目可追加
        assert!(grow_window(&dom(), &[60, 70, 80], 6).is_none());
    }

    #[test]
    fn grow_domain不足返回none() {
        // 从 [70, 80] 追加到 6 栏：70 之后只有 80（已在窗口）→ 无可加
        assert!(grow_window(&dom(), &[70, 80], 6).is_none());
    }

    #[test]
    fn grow_跳过已在窗口的条目() {
        // 散点窗口 [10, 50]：50 之后追加 60（10 不重复）
        let w = grow_window(&dom(), &[10, 50], 3).unwrap();
        assert_eq!(w, vec![10, 50, 60]);
    }
}
