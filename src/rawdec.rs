//! raw 裸数据媒体层（与 imgview.rs 平级）：裸像素 dump 的参数解析、格式
//! 校验、Bayer 排列探测与软解帧提取。两类消费者：
//! - mpv 播放路径（ui/extract.rs）：RawLoad → rawvideo demuxer 拼参装载；
//! - 对比视图软解路径（ui/compare.rs）：RawFrameService 软解帧 → egui 纹理。
//!
//! 分层定位：媒体能力模块，不含 UI 组合逻辑。像素格式名单与文件名分辨率
//! 兜底见 crate::config；mpv 侧流层 bit_shift 见 player::stream_cb::ShiftReader。
//! 软解路径**不做** bit_shift 位移——帧字节原样构造 isp 入口像素（§23.4：
//! `bits = 16 − bit_shift` 元数据交 `bayer::demosaic` 站位深归一），像素
//! 运算全部在 isp pipe（结构站 + `[isp.*]` 增强站 + contrast LUT）。

use crate::config::Config;
use crate::imgview::{Histogram, ImageSource, ImgKey};
use crate::iosched::{IoClass, IoJob, IoScheduler};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Instant;

// ---------------------------------------------------------------------------
// 装载参数与预设校验
// ---------------------------------------------------------------------------

/// raw dump 命中预设且校验通过后的装载参数：`opts()` 生成 loadfile 第四
/// 参数（rawvideo demuxer 拼参）；`bit_shift` = 流层每 u16 采样左移位数
/// （0 = 不位移，仅快路径 zvf:// 生效）；`auto_bayer` = pixfmt 为伪格式
/// bayer_auto16le，装载前须经 resolve_auto_bayer 读首帧探测排列并替换
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RawLoad {
    pub(crate) w: u32,
    pub(crate) h: u32,
    pub(crate) pixfmt: String,
    pub(crate) fps: f64,
    pub(crate) bit_shift: u32,
    pub(crate) auto_bayer: bool,
}

impl RawLoad {
    /// loadfile 第四参数（拼参格式与 player e2e 测试同源）
    pub(crate) fn opts(&self) -> String {
        format!(
            "demuxer=rawvideo,demuxer-rawvideo-w={},demuxer-rawvideo-h={},\
             demuxer-rawvideo-mp-format={},demuxer-rawvideo-fps={}",
            self.w, self.h, self.pixfmt, self.fps
        )
    }
}

/// 宽高候选链（文件名分辨率兜底，方案 §13.6）：预设宽高非 0 在前，
/// 文件名内嵌 WxH 候选按出现顺序去重在后——播放 raw_demux_opts 与编码
/// resolve_encode_format 两条消费链共享的候选口径，参数解析语义必须对齐
pub(crate) fn dims_candidates(pw: u32, ph: u32, name: &str) -> Vec<(u32, u32)> {
    let mut candidates: Vec<(u32, u32)> = Vec::new();
    if pw > 0 && ph > 0 {
        candidates.push((pw, ph));
    }
    for c in crate::config::parse_filename_dims(name) {
        if !candidates.contains(&c) {
            candidates.push(c);
        }
    }
    candidates
}

/// 帧整除校验（位数为基，兼容 yuv410p=9bit 等非整数字节格式）：
/// size*8 是否为 w*h*bits 整数倍；size 未知（None）视为通过
pub(crate) fn frame_divisible(size: Option<u64>, w: u32, h: u32, bits: u32) -> bool {
    match size {
        Some(s) => s * 8 % (u64::from(w) * u64::from(h) * u64::from(bits)) == 0,
        None => true,
    }
}

/// raw dump 预设解析 + 不读文件的整除校验（方案 §4.5）：
/// Ok(Some(load)) = 命中预设且校验通过（loadfile 第四参数 + 流层
/// bit_shift）；Ok(None) = 非裸数据（标准容器，无需选项）；
/// Err(msg) = 配置错误（pixfmt 不在名单 / 宽高缺失且文件名无分辨率 /
/// 大小不整除 / bit_shift 越界或非 le 格式），调用方 set_err 并放弃装载。
/// 校验必须在 loadfile 之前：rawvideo demuxer 对尾部零头字节不报错，
/// 画面会错位且难排查。
///
/// 宽高兜底（文件名分辨率）：预设 width/height 为 0，或预设宽高整除
/// 校验失败时，解析文件名内嵌 WxH（如 fpga_in_s0_1920x1080_00_1.raw）
/// 逐候选重走整除校验，首个通过者胜出；候选序 = 预设宽高（若有效）
/// 在前、文件名按出现顺序在后
pub(crate) fn raw_demux_opts(
    cfg: &Config,
    name: &str,
    size: Option<u64>,
) -> Result<Option<RawLoad>, String> {
    let Some(d) = cfg.raw_demux(name) else {
        return Ok(None);
    };
    // 1) 格式名前置校验（名单见 README「raw 格式表」；bayer_auto16le
    //    为伪格式=16bit 容器，排列装载时自动探测）
    let Some(bits) = crate::config::raw_pixfmt_bits(&d.pixfmt) else {
        return Err(format!(
            "raw 预设像素格式 '{}' 不被支持（预设 match='{}'）。\n\
             常用：yuv420p / nv12 / yuv422p / yuyv422 / gray / gray16le / bayer_rggb8 / bayer_rggb16le / bayer_auto16le…\n\
             完整名单见 README「raw 格式表」（195 项，含全部 yuv/rgb/gray/bayer 家族）。",
            d.pixfmt, d.r#match
        ));
    };
    let auto_bayer = d.pixfmt.eq_ignore_ascii_case("bayer_auto16le");
    // 2) bit_shift 合法域：0~8；>0 须 le 结尾（按 LE u16 采样
    //    移位，be/1 字节格式位移会破坏数据）
    if d.bit_shift > 8 || d.bit_shift > 0 && !d.pixfmt.to_ascii_lowercase().ends_with("le") {
        return Err(format!(
            "raw 预设 match='{}' 的 bit_shift={} 不合法（pixfmt={}）：\
             取值 0~8；>0 时 pixfmt 须为 le 结尾的 16bit 容器格式\
             （如 bayer_bggr16le；12bit 低对齐数据填 4、10bit 填 6）。",
            d.r#match, d.bit_shift, d.pixfmt
        ));
    }
    // 3) 宽高候选：预设非 0 优先，文件名内嵌 WxH 兜底（预设配错分辨率
    //    时整除校验会失败，文件名分辨率是 dump 工具写进名字的可靠参数）
    let candidates = dims_candidates(d.width, d.height, name);
    if candidates.is_empty() {
        return Err(format!(
            "raw 预设 match='{}' 的 width/height 未填（pixfmt={}），且文件名\
             无内嵌分辨率：宽高无法确定。\n\
             请在预设填 width/height，或让文件名携带 WxH（如 xxx_1920x1080_00.raw）。",
            d.r#match, d.pixfmt
        ));
    }
    // 4) 帧整除校验（位数为基，兼容 yuv410p=9bit 等非整数字节格式），
    //    逐候选取首个通过者
    for &(w, h) in &candidates {
        if !frame_divisible(size, w, h, bits) {
            continue;
        }
        return Ok(Some(RawLoad {
            w,
            h,
            pixfmt: d.pixfmt.clone(),
            fps: d.fps,
            bit_shift: d.bit_shift,
            auto_bayer,
        }));
    }
    let tried = candidates
        .iter()
        .map(|(w, h)| format!("{w}x{h}"))
        .collect::<Vec<_>>()
        .join("、");
    Err(format!(
        "文件大小 {} B 与任一候选分辨率（{tried}）的 {} 单帧大小都不整除，无法切帧。\n\
         请核对预设 match='{}' 的 width/height/pixfmt 是否与该文件匹配。",
        size.unwrap_or(0),
        d.pixfmt,
        d.r#match
    ))
}

// ---------------------------------------------------------------------------
// Bayer 排列自动探测（伪格式 bayer_auto16le 专用）
// ---------------------------------------------------------------------------

/// 读首帧前若干行按 LE u16 解析。所有门限均为**无量纲比值**——有效位深
/// （8/10/12/14bit）与高/低对齐只决定数值尺度，不改比值统计，因此探测
/// 不需要知道位深。按 2x2 块累加四个位置的采样均值（n≈数千块：噪声被
/// 平均掉、纹理不改变均值——逐像素差分类方案在细纹理/高噪声下会把
/// "跨通道差异"淹没在"像素间涨落"里而误判不可靠，故弃用）：
/// ① G 对角判别：G 两位置同通道 → 均值差只剩统计涨落；非 G 对角是 R/B
///    跨通道 → 均值差显著。均值差小的对角线即 G 对角：反对角 → {rggb,
///    bggr}，主对角 → {gbrg, grbg}。判别须过两重门限：
///    - 结构性：较大对角均值差 > 四位置总均值 × 0.5%（排除纯灰/平场）；
///    - 分离度：较小对角均值差 < 较大者 × 40%（同通道均值差须远小于
///      跨通道差，防两对角亮度凑巧接近的题材误判）。
/// ② 组内 R/B 均值判别：大者判为 R（自然图像/彩条下 R>B 统计成立；
///    相对差 <1% 视为不可分辨）。
/// 置信不足返回 None，调用方按 RGGB 兜底。None 另见：帧过小（<8x4）/ 读取失败
pub(crate) fn detect_bayer_layout(
    read: &mut impl std::io::Read,
    w: u32,
    h: u32,
) -> Option<&'static str> {
    use std::io::Read as _;
    const MAX_ROWS: usize = 128; // 采样行数上限（1920 宽 ≈ 512KB，zip 头部解压开销可忽略）
    if w < 8 || h < 4 {
        return None;
    }
    let stride = w as usize * 2;
    let mut buf = Vec::with_capacity(MAX_ROWS * stride);
    read.take(MAX_ROWS as u64 * stride as u64)
        .read_to_end(&mut buf)
        .ok()?;
    let rows = buf.len() / stride;
    let rows = rows - rows % 2; // 2x2 块对齐
    if rows < 4 {
        return None;
    }
    let w = w as usize;
    let px = |r: usize, c: usize| -> u16 {
        u16::from_le_bytes([buf[r * stride + c * 2], buf[r * stride + c * 2 + 1]])
    };
    // 2x2 块内按位置累加（均值统计，对噪声/纹理稳健）
    let (mut s00, mut s01, mut s10, mut s11) = (0u64, 0u64, 0u64, 0u64);
    let mut n = 0u64;
    for br in (0..rows - 1).step_by(2) {
        for bc in (0..w - 1).step_by(2) {
            s00 += px(br, bc) as u64;
            s01 += px(br, bc + 1) as u64;
            s10 += px(br + 1, bc) as u64;
            s11 += px(br + 1, bc + 1) as u64;
            n += 1;
        }
    }
    if n == 0 {
        return None;
    }
    let mean = |s: u64| s as f64 / n as f64;
    let (m00, m01, m10, m11) = (mean(s00), mean(s01), mean(s10), mean(s11));
    let level = (m00 + m01 + m10 + m11) / 4.0;
    let dm = (m00 - m11).abs(); // 主对角对内均值差
    let da = (m01 - m10).abs(); // 反对角对内均值差
    let (small, large) = if dm < da { (dm, da) } else { (da, dm) };
    // ① 结构性 + 分离度（无量纲门限，位深/对齐无关）
    if large <= level * 0.005 || small * 100.0 > large * 40.0 {
        return None;
    }
    // ② R/B 判别（相对差 <1% 不可分辨；对内均值和为 0 即全黑对 → 不可分辨）
    let rb = |a: f64, b: f64| -> Option<bool> {
        if a + b <= 0.0 || (a - b).abs() * 100.0 < (a + b) * 0.5 {
            return None;
        }
        Some(a > b)
    };
    if dm > da {
        // G 在反对角 (0,1)/(1,0)，R/B 在 (0,0)/(1,1)；亮者判 R
        rb(m00, m11).map(|bright00| {
            if bright00 {
                "bayer_rggb16le"
            } else {
                "bayer_bggr16le"
            }
        })
    } else {
        // G 在主对角 (0,0)/(1,1)，R/B 在 (0,1)/(1,0)；亮者判 R
        rb(m01, m10).map(|bright01| {
            if bright01 {
                "bayer_grbg16le"
            } else {
                "bayer_gbrg16le"
            }
        })
    }
}

/// 伪格式 bayer_auto16le 的装载前解析：读首帧探测排列并替换 pixfmt；
/// 探测不可靠（数据不足/纯灰）按 RGGB 兜底并记日志
pub(crate) fn resolve_auto_bayer(r: &mut RawLoad, read: &mut impl std::io::Read) {
    if !r.auto_bayer {
        return;
    }
    r.auto_bayer = false;
    // 兜底必须显式记 WARN（与真探测区分）——此前两条路同打一条 INFO
    // "bayer 排列探测"，用户把静默兜底误读成确认成功
    let probed = match detect_bayer_layout(read, r.w, r.h) {
        Some(name) => {
            tracing::info!("bayer 排列探测: {} ({}x{})", name, r.w, r.h);
            name
        }
        None => {
            tracing::warn!(
                "bayer 排列探测置信不足（帧过小/数据不足/纯灰数据），\
                 按 bayer_rggb16le 兜底 ({}x{})",
                r.w,
                r.h
            );
            "bayer_rggb16le"
        }
    };
    r.pixfmt = probed.to_string();
}

// ---------------------------------------------------------------------------
// 帧字节 → isp 入口像素（纯函数；不做任何像素运算，位深归一在 isp 站）
// ---------------------------------------------------------------------------

/// 整帧字节 → isp 入口像素格式（§23.4：容器已解、bit_shift 未做、一个
/// 像素运算都没发生）。`bits = 16 − bit_shift`，数据保持**存储原值**，
/// 位深归一由 `bayer::demosaic` 站按 bits 一次完成（mpv 路径的位移
/// workaround 不进软解路径）。nv12 交错 UV 拆为 U/V 独立平面；
/// gray16le 位深归一在构造 Yuv400 时完成（容器 u8，§23.4 决议 #7）。
/// 返回 (PixelData, 入口格式)
pub(crate) fn pixel_data_from_frame(
    info: &RawFrameInfo,
    data: &[u8],
) -> Result<(crate::isp::PixelData, crate::isp::PixelFormat), String> {
    use crate::isp::plane::{Bayer16, Cfa, Plane, Rgb8, Yuv400, Yuv420};
    let (w, h) = (info.w, info.h);
    let (wu, hu) = (w as usize, h as usize);
    let bits = 16u32.saturating_sub(info.bit_shift);
    let need = |n: usize| -> Result<(), String> {
        if data.len() < n {
            Err(format!(
                "{} 数据不足：需 {n} 字节，实得 {}",
                info.pixfmt,
                data.len()
            ))
        } else {
            Ok(())
        }
    };
    let p = info.pixfmt.to_ascii_lowercase();
    let px = match p.as_str() {
        "gray" => {
            need(wu * hu)?;
            crate::isp::PixelData::Yuv400(Yuv400 { w, h, y: Plane::new(w, h, data[..wu * hu].to_vec()) })
        }
        "gray16le" => {
            need(wu * hu * 2)?;
            let y: Vec<u8> = data[..wu * hu * 2]
                .chunks_exact(2)
                .map(|c| crate::isp::csc::up400_to_444::gray16_to_y8(u16::from_le_bytes([c[0], c[1]]), bits))
                .collect();
            crate::isp::PixelData::Yuv400(Yuv400 { w, h, y: Plane::new(w, h, y) })
        }
        "nv12" | "yuv420p" => {
            let yp = wu * hu;
            let cw = (wu / 2).max(1);
            let ch = (hu / 2).max(1);
            let cp = cw * ch;
            need(yp + cp * 2)?;
            let (y, rest) = data.split_at(yp);
            // nv12：UV 交错（行宽 w 字节，U 偶 V 奇）；yuv420p：U/V 独立平面
            let (u, v): (Vec<u8>, Vec<u8>) = if p == "nv12" {
                let mut u = Vec::with_capacity(cp);
                let mut v = Vec::with_capacity(cp);
                for row in 0..ch {
                    let uvrow = &rest[row * wu..row * wu + cw * 2];
                    for pair in uvrow.chunks_exact(2) {
                        u.push(pair[0]);
                        v.push(pair[1]);
                    }
                }
                (u, v)
            } else {
                let (u, v) = rest.split_at(cp);
                (u[..cp].to_vec(), v[..cp].to_vec())
            };
            crate::isp::PixelData::Yuv420(Yuv420 {
                w,
                h,
                y: Plane::new(w, h, y[..yp].to_vec()),
                u: Plane::new(cw as u32, ch as u32, u),
                v: Plane::new(cw as u32, ch as u32, v),
            })
        }
        // rgb24 = 逐像素 R,G,B 字节序，与 egui::Color32::from_rgb 同序——直通
        "rgb24" => {
            need(wu * hu * 3)?;
            crate::isp::PixelData::Rgb8(Rgb8::new(w, h, data[..wu * hu * 3].to_vec()))
        }
        p if p.starts_with("bayer_") && p.ends_with("16le") => {
            let name = &p["bayer_".len()..p.len() - "16le".len()];
            let layout = Cfa::parse(name).ok_or_else(|| format!("未知 bayer 排列: {name}"))?;
            need(wu * hu * 2)?;
            let s: Vec<u16> = data[..wu * hu * 2]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            crate::isp::PixelData::Bayer16(Bayer16 { w, h, layout, bits, data: Plane::new(w, h, s) })
        }
        _ => {
            return Err(format!(
                "暂不支持软解该格式：{}（支持 nv12 / yuv420p / rgb24 / gray / \
                 gray16le / bayer*_16le）",
                info.pixfmt
            ))
        }
    };
    let fmt = px.format();
    Ok((px, fmt))
}

// ---------------------------------------------------------------------------
// 帧参数与软解服务（每请求 spawn 线程，mpsc 回 UI 上传纹理）
// ---------------------------------------------------------------------------

/// 软解支持的格式判定（预设命中即可见可对比；冷门 pixfmt 入栏显示占位
/// 错误，播放路径不受影响）。
/// **新增格式约束**：此处新增支持时，必须同步扩展 `probe_raw_pixel` 的
/// 格式分派（探针集 = 软解集，两处 match 逐条对应），否则新格式栏可看
/// 不可探针。
pub(crate) fn soft_decodable(pixfmt: &str, auto_bayer: bool) -> bool {
    let p = pixfmt.to_ascii_lowercase();
    auto_bayer
        || p == "gray"
        || p == "gray16le"
        || p == "nv12"
        || p == "yuv420p"
        || p == "rgb24"
        || (p.starts_with("bayer_") && p.ends_with("16le"))
}

/// 路由判定（§23.7，决议 #27）：raw dump 命中预设后是否走软解纹理路径
/// 而非 mpv rawvideo。四条件 AND：`[isp] raw_pipe` 总开关 && 格式软解
/// 支持 && 分辨率 ≤ `raw_max_pixels`（软解吞吐硬约束：24MP 一帧
/// 百 ms 级，实时不可达）。调用方（play / load_extracted）在
/// `raw_demux_opts` 返回 `Some(rl)` 后调用；`rl.w/h` 已含文件名兜底解析
pub(crate) fn raw_soft_route(cfg: &Config, rl: &RawLoad) -> bool {
    cfg.isp.raw_pipe
        && soft_decodable(&rl.pixfmt, rl.auto_bayer)
        && u64::from(rl.w) * u64::from(rl.h) <= cfg.isp.raw_max_pixels
}

/// raw dump 栏的帧参数（raw_demux_opts 校验通过后派生；播放路径不受影响）
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RawFrameInfo {
    pub(crate) w: u32,
    pub(crate) h: u32,
    pub(crate) pixfmt: String,
    pub(crate) fps: f64,
    pub(crate) bit_shift: u32,
    pub(crate) auto_bayer: bool,
    pub(crate) frame_bytes: u64,
    pub(crate) frame_count: usize,
}

impl RawFrameInfo {
    fn to_raw_load(&self) -> RawLoad {
        RawLoad {
            w: self.w,
            h: self.h,
            pixfmt: self.pixfmt.clone(),
            fps: self.fps,
            bit_shift: self.bit_shift,
            auto_bayer: self.auto_bayer,
        }
    }
}

/// raw_demux_opts 校验结果 → 帧参数（含帧数 = size/frame_bytes，整除校验
/// 已由 raw_demux_opts 前置保证）
pub(crate) fn raw_frame_info(rl: &RawLoad, size: u64) -> Result<RawFrameInfo, String> {
    if !soft_decodable(&rl.pixfmt, rl.auto_bayer) {
        return Err(format!(
            "暂不支持软解该格式：{}（支持 nv12 / yuv420p / rgb24 / gray / \
             gray16le / bayer*_16le；播放不受影响）",
            rl.pixfmt
        ));
    }
    let bits = crate::config::raw_pixfmt_bits(&rl.pixfmt)
        .ok_or_else(|| format!("raw 格式位宽未知: {}", rl.pixfmt))?;
    let frame_bytes = rl.w as u64 * rl.h as u64 * bits as u64 / 8;
    if frame_bytes == 0 {
        return Err("raw 帧字节为 0（宽高为 0？）".into());
    }
    Ok(RawFrameInfo {
        w: rl.w,
        h: rl.h,
        pixfmt: rl.pixfmt.clone(),
        fps: rl.fps,
        bit_shift: rl.bit_shift,
        auto_bayer: rl.auto_bayer,
        frame_bytes,
        frame_count: (size / frame_bytes).max(1) as usize,
    })
}

pub(crate) struct RawFrameTex {
    pub(crate) idx: usize,
    /// 本帧显示对比度（per-file 步数 n，0=原值）：缓存随 contrast 陈旧判定——
    /// W/S 调对比度后同帧按新 contrast 重发重解（raw 无熵编码重解几十 ms）
    pub(crate) contrast: i32,
    /// 全局 `[isp]` 参数哈希（§23.9，`IspConfig::hash_key`）：同帧同对比度
    /// 但 demosaic 算法 / BLC / WB 等参数变更 → 视为不同产物重解
    pub(crate) isp_hash: u64,
    pub(crate) tex: egui::TextureHandle,
    /// 本帧直方图（软解线程顺手算，与纹理同源同帧）：对比模式 Ctrl+H
    /// 直方图覆盖层用，显示帧与直方图永远一致（保留旧帧时直方图同旧）
    pub(crate) hist: Histogram,
    /// pipe 出口 Rgb8 checkpoint（决议 #35 上下车模型）：上游哈希不变时
    /// 跨 contrast 复用，W/S 仅末端重放（replay_contrast），不重跑读源+pipe
    pub(crate) checkpoint: Arc<RawCheckpoint>,
}

struct RawFrameDone {
    key: ImgKey,
    idx: usize,
    contrast: i32,
    /// 提交代次（= 提交序号）：poll 落终态前校验——旧 worker 迟到失败不得
    /// 吃掉重发请求的占位/污染 errs（errs 无代次键，误写会永久封死重试）
    gen: u64,
    /// Ok = (显示帧, native 尺寸, 直方图, 出口 checkpoint)：checkpoint 随
    /// 产物落帧表，供 contrast 变更时末端重放（决议 #35）
    res: Result<(egui::ColorImage, [u32; 2], Histogram, Arc<RawCheckpoint>), String>,
}

/// raw 探针读数（各内建格式各自的"真实值"，全部为**文件存储原值**——
/// 未做 bit_shift 位移、未转换色彩空间；显示 RGB 是转换产物，探针要的是
/// 传感器/编码前的原始采样值）
#[derive(Clone, Debug)]
pub(crate) enum RawProbe {
    /// gray/gray16le：单点亮度存储值 + 有效位深（gray=8；gray16le 位移后
    /// = 16-bit_shift，如 12bit 数据）
    Gray { v: u16, bits: u32 },
    /// nv12/yuv420p：该点 Y + 覆盖它的 2×2 块共享的 U/V（4:2:0 色度半采样，
    /// UV 按 (x/2, y/2) 取——两种 4:2:0 的差别只在平面组织，取样语义相同）
    Nv12 { y: u8, u: u8, v: u8 },
    /// rgb24：该点 RGB 三分量存储原值（逐像素 3 字节，R,G,B 字节序）
    Rgb { r: u8, g: u8, b: u8 },
    /// bayer*_16le：采样点对齐 2×2 块的 4 个存储原值（CFA 排列位序）+ 排列
    /// 名 + 有效位深
    Bayer {
        layout: String,
        block: [[u16; 2]; 2],
        bits: u32,
    },
}

struct RawProbeDone {
    key: ImgKey,
    idx: usize,
    uv: egui::Vec2,
    res: Result<RawProbe, String>,
    /// bayer_auto16le 预解析结果（resolved pixfmt）：首请求解析后 UI 线程
    /// 按 key 缓存，后续探针/帧解码直接复用不再重跑整帧探测
    resolved: Option<String>,
}

enum RawMsg {
    /// 读毕回执（调度器读线程 work 闭包直投，设计 §19 D3）：data = 整帧
    /// 字节，info = read_frame_bytes 改写后的副本（bayer 排列解析写回
    /// pixfmt/auto_bayer），resolved = 预解析排列名（首请求回传供缓存）
    FrameBuffer {
        key: ImgKey,
        idx: usize,
        contrast: i32,
        /// 提交代次（= 提交序号）：poll 校验占位归属，迟到/被剔请求丢弃
        gen: u64,
        data: Vec<u8>,
        info: RawFrameInfo,
        resolved: Option<String>,
    },
    /// 解码段产物（Buffer 投回后 spawn 的纯 CPU worker 回执）/ 读段失败
    Frame(RawFrameDone),
    Probe(RawProbeDone),
}

/// raw 帧链路 pending 条目（设计 §19 D6：pending 语义 = "已提交等产物"）
#[derive(Clone)]
struct RawPend {
    /// 发起时刻（读段计时起点；Buffer 投回后转入解码段计时）
    at: Instant,
    /// 解码段计时起点（None = 仍在排队/读段）
    decode_at: Option<Instant>,
    /// 提交代次（= 提交序号）：回执校验占位归属
    gen: u64,
    /// 调度器提交令牌（读段超时剔除时 cancel_token 摘队）
    token: u64,
    /// 提交时的全局 `[isp]` 哈希（`IspConfig::hash_key`）：产物落地时
    /// 写进 RawFrameTex 供后续幂等守卫比对
    isp_hash: u64,
}

/// raw 帧解码服务（与 ImageService 并列，同一数据源不同消费者）
pub(crate) struct RawFrameService {
    /// 统一 IO 发牌调度器（帧软解走 Decode 类；探针豁免不碰调度器）
    sched: Arc<IoScheduler>,
    tx: Sender<RawMsg>,
    rx: Receiver<RawMsg>,
    /// (key, 帧号, contrast) → 在途条目（防重复 spawn；contrast 入键——调
    /// 对比度后同帧按新 contrast 重发，旧请求在途不阻塞新请求）。
    /// 看门狗分段计时；剔除 cancel_token 摘队，迟到回执按代次校验丢弃
    pending: HashMap<(ImgKey, usize, i32), RawPend>,
    /// 提交序号发生器（gen 与 token 同源，0 = 无令牌哨兵，从 1 起发）
    sub_seq: u64,
    /// 每栏已就绪帧（保留上一帧直到新帧就绪，切换无闪烁）
    frames: HashMap<ImgKey, RawFrameTex>,
    /// 确定性失败（格式不支持/数据坏）：不再重试
    errs: HashMap<ImgKey, String>,
    /// 像素探针取数状态（key → 最近一次请求；res None = 在途）。不做缓存
    /// 语义——帧游标或取样点变化由 UI 重发（request_probe 幂等），读源
    /// 直接按字节偏移取所需几个字节，无解码成本
    probes: HashMap<ImgKey, ProbeEntry>,
    /// 已解析的 bayer_auto16le 排列（key → 落定 pixfmt）：解析 = 整帧读 +
    /// 全图统计（24MP 16bit 一帧 48MB），排列只依赖数据内容整包不变——
    /// 不缓存则每次探针点击 / 每帧解码都重跑一遍（多栏对比一次点击 ×N 份）。
    /// 探针与帧解码两条链共用；retain 随窗口清理。守卫式应用：预设为
    /// auto 才生效，预设改显式格式时忽略（改回 auto 复用）
    resolved: HashMap<ImgKey, String>,
    /// 全局 ISP 参数（config `[isp]`，热重载经 [`Self::set_isp`] 同步）：
    /// raw 软解与 imgview 共用同一份（决议 #14），worker 按 clone 跑 pipe
    isp: crate::isp::IspConfig,
    ctx: egui::Context,
}

/// 探针取数条目：请求时的 (帧号, 取样点 uv)；res None = 在途
pub(crate) struct ProbeEntry {
    pub(crate) idx: usize,
    pub(crate) uv: egui::Vec2,
    pub(crate) res: Option<Result<RawProbe, String>>,
}

impl RawFrameService {
    pub(crate) fn new(ctx: egui::Context, sched: Arc<crate::iosched::IoScheduler>) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        Self {
            sched,
            tx,
            rx,
            pending: HashMap::new(),
            sub_seq: 1,
            frames: HashMap::new(),
            errs: HashMap::new(),
            probes: HashMap::new(),
            resolved: HashMap::new(),
            isp: crate::isp::IspConfig::default(),
            ctx,
        }
    }

    /// 热重载 ISP 参数（config 变更时 UI 层调用）：在途请求按旧参数完成
    /// 并落缓存，下一帧请求按新参数重解
    pub(crate) fn set_isp(&mut self, isp: crate::isp::IspConfig) {
        self.isp = isp;
    }

    pub(crate) fn with_isp(mut self, isp: crate::isp::IspConfig) -> Self {
        self.isp = isp;
        self
    }

    /// 请求解码第 idx 帧（幂等；idx 按栏帧数钳制）。contrast = per-file 显示
    /// 对比度（步数 n）：worker 解码后 LUT，直方图在 LUT 后像素上统计
    /// （显示帧与直方图一致，与 imgview poll 期语义同源）。
    /// 读段 = Decode 类代理读（整帧读，NAS 流式源与图片解码同介质，设计
    /// §19）：IoJob 入调度器队列，读毕直投 FrameBuffer，poll 收到 spawn
    /// 纯 CPU 解码 worker
    pub(crate) fn request(
        &mut self,
        key: ImgKey,
        source: &ImageSource,
        info: &RawFrameInfo,
        frame_idx: usize,
        contrast: i32,
    ) {
        let fi = frame_idx.min(info.frame_count.saturating_sub(1));
        // 全局 `[isp]` 参数哈希（§23.9；BLC / AWB / WBC / demosaic 都在
        // `[isp.*]` 全局节，RawFrameInfo 不再携带预设级参数）
        let hash = self.isp.hash_key();
        // 幂等守卫三要素：帧号 + contrast + ISP 哈希（§23.9）——任一变更即
        // 视为不同产物重发；在途同键 / 确定性失败不再重发
        if self
            .frames
            .get(&key)
            .is_some_and(|t| t.idx == fi && t.contrast == contrast && t.isp_hash == hash)
            || self.pending.contains_key(&(key, fi, contrast))
            || self.errs.contains_key(&key)
        {
            return;
        }
        // checkpoint 再上车（决议 #35 上下车模型）：帧表已有同帧同上游哈希
        // 产物（仅 contrast 陈旧）→ 免读源+pipe，直接末端重放 worker（LUT +
        // 直方图，O(像素)）
        if let Some(t) = self.frames.get(&key) {
            if t.idx == fi && t.isp_hash == hash && t.contrast != contrast {
                return self.request_replay(key, fi, contrast, hash, t.checkpoint.clone());
            }
        }
        let seq = self.sub_seq;
        self.sub_seq += 1;
        self.pending.insert(
            (key, fi, contrast),
            RawPend {
                at: Instant::now(),
                decode_at: None,
                gen: seq,
                token: seq,
                isp_hash: hash,
            },
        );
        let work_source = source.clone();
        let mut work_info = info.clone();
        // 排列缓存命中且预设仍为 bayer_auto16le：pixfmt 落定 + auto_bayer
        // 清位，worker 直接按已解析格式解码（resolve_info_bayer 见
        // auto_bayer=false 即直通）；预设改显式格式则忽略缓存（守卫式，
        // 改回 auto 复用——排列只依赖数据内容）
        if work_info.auto_bayer {
            if let Some(name) = self.resolved.get(&key) {
                work_info.pixfmt = name.clone();
                work_info.auto_bayer = false;
            }
        }
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let gen = seq;
        let work = Box::new(move || {
            let mut info = work_info;
            match read_frame_bytes(&work_source, &mut info, fi) {
                Ok((data, resolved)) => {
                    let _ = tx.send(RawMsg::FrameBuffer {
                        key,
                        idx: fi,
                        contrast,
                        gen,
                        data,
                        info,
                        resolved,
                    });
                    Ok(Vec::new())
                }
                Err(e) => Err(e),
            }
        });
        let tx_done = self.tx.clone();
        let on_done = Box::new(move |r: Result<Vec<u8>, String>| {
            if let Err(e) = r {
                // 读段失败（含读线程 panic 转 Err）：直投解码失败收尾（代次
                // 随行，poll 校验占位归属）
                let _ = tx_done.send(RawMsg::Frame(RawFrameDone {
                    key,
                    idx: fi,
                    contrast,
                    gen,
                    res: Err(e),
                }));
            }
            ctx.request_repaint();
        });
        self.sched.submit(IoJob {
            name: format!("raw帧 {key:?} f{fi}"),
            class: IoClass::Decode,
            // 整帧 24~48MB 级：heavy 标记——调度器看门狗宽限 3×READ_STALL
            //（NAS 慢盘大读 >10s 是常态，不分级会被误判卡死破坏串行）
            token: seq,
            heavy: true,
            work,
            on_done,
        });
    }

    /// checkpoint 末端重放请求（决议 #35 再上车）：不发读段 IoJob，直接
    /// spawn rawcvt 重放 worker（checkpoint → LUT → 直方图）。占位照常登记
    /// 且 decode_at 即时置位（无读段，直接解码段计时，看门狗口径不变），
    /// 回执走 RawMsg::Frame 同一落表口
    fn request_replay(
        &mut self,
        key: ImgKey,
        fi: usize,
        contrast: i32,
        hash: u64,
        cp: Arc<RawCheckpoint>,
    ) {
        let seq = self.sub_seq;
        self.sub_seq += 1;
        self.pending.insert(
            (key, fi, contrast),
            RawPend {
                at: Instant::now(),
                decode_at: Some(Instant::now()),
                gen: seq,
                token: seq,
                isp_hash: hash,
            },
        );
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let r = std::thread::Builder::new()
            .name("rawcvt".into())
            .spawn(move || {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    replay_contrast(&cp, contrast)
                        .map(move |(img, hist)| (img, [cp.rgb.w, cp.rgb.h], hist, cp))
                }))
                .map_err(|_| "raw 重放线程 panic".to_string())
                .and_then(|r| r);
                let _ = tx.send(RawMsg::Frame(RawFrameDone {
                    key,
                    idx: fi,
                    contrast,
                    gen: seq,
                    res,
                }));
                ctx.request_repaint();
            });
        if r.is_err() {
            tracing::error!("raw 重放线程创建失败，落 errs 终态: {key:?} f{fi}");
            self.pending.remove(&(key, fi, contrast));
            self.errs.insert(key, "raw 重放线程创建失败".into());
        }
    }

    /// 像素探针取数（Alt+点击 raw 栏）：异步读源解析单点/2×2 块存储原值。
    /// 幂等——同 key 同帧同点不重发；帧游标或取样点变化由 UI 重发覆盖。
    /// **调度器豁免**：读源按字节偏移直取所需几个字节（3~8B 直读），无解码
    /// 成本，纳管只会徒增交互延迟
    pub(crate) fn request_probe(
        &mut self,
        key: ImgKey,
        source: &ImageSource,
        info: &RawFrameInfo,
        frame_idx: usize,
        uv: egui::Vec2,
    ) {
        let fi = frame_idx.min(info.frame_count.saturating_sub(1));
        if self
            .probes
            .get(&key)
            .is_some_and(|e| e.idx == fi && e.uv == uv)
        {
            return;
        }
        self.probes.insert(
            key,
            ProbeEntry {
                idx: fi,
                uv,
                res: None,
            },
        );
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        let mut info = info.clone();
        // 排列缓存命中且预设仍为 bayer_auto16le：pixfmt 落定 + auto_bayer
        // 清位（同 request 帧解码链，守卫式语义一致）
        if info.auto_bayer {
            if let Some(name) = self.resolved.get(&key) {
                info.pixfmt = name.clone();
                info.auto_bayer = false;
            }
        }
        let source = source.clone();
        std::thread::Builder::new()
            .name("rawprobe".into())
            .spawn(move || {
                let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let resolved = resolve_info_bayer(&source, &mut info)?;
                    probe_raw_pixel(&source, &info, fi, uv).map(|p| (p, resolved))
                }))
                .map_err(|_| "raw 探针线程 panic".to_string())
                .and_then(|r| r);
                let (res, resolved) = match out {
                    Ok((v, r)) => (Ok(v), r),
                    Err(e) => (Err(e), None),
                };
                let _ = tx.send(RawMsg::Probe(RawProbeDone {
                    key,
                    idx: fi,
                    uv,
                    res,
                    resolved,
                }));
                ctx.request_repaint();
            })
            .ok();
    }

    /// 探针取数状态（None = 无请求；res None = 在途）
    pub(crate) fn probe(&self, key: ImgKey) -> Option<&ProbeEntry> {
        self.probes.get(&key)
    }

    /// UI 线程每帧排空结果并上传纹理
    pub(crate) fn poll(&mut self) {
        let mut repaint = false;
        while let Ok(m) = self.rx.try_recv() {
            match m {
                RawMsg::FrameBuffer { key, idx, contrast, gen, data, info, resolved } => {
                    // 排列解析结果入缓存（无论占位是否在途——解析值是 per-file
                    // 事实，迟到/被剔请求的探测结果同样有效，丢弃即丢掉整帧
                    // 探测成本）
                    if let Some(name) = resolved {
                        self.resolved.insert(key, name);
                    }
                    // 在途占位校验（代次）：已剔除（看门狗/retain）或已被重发
                    // 覆盖（旧代次）的请求迟到回执丢弃（取消语义，设计 §19 D3）；
                    // 命中即切换看门狗到解码段计时
                    if let Some(p) = self.pending.get_mut(&(key, idx, contrast)) {
                        if p.gen != gen {
                            tracing::debug!("迟到 FrameBuffer 丢弃（代次不符）{key:?} f{idx}");
                            continue;
                        }
                        p.decode_at = Some(Instant::now());
                    } else {
                        tracing::debug!("迟到 FrameBuffer 丢弃（已剔除）{key:?} f{idx}");
                        continue;
                    }
                    // 解码段纯 CPU worker spawn（设计 §19 D3）：isp pipe
                    // （结构站 + 增强站 + contrast LUT）+ 直方图（O(像素)）
                    let tx = self.tx.clone();
                    let ctx2 = self.ctx.clone();
                    let isp = self.isp.clone();
                    let r = std::thread::Builder::new()
                        .name("rawcvt".into())
                        .spawn(move || {
                            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                || {
                                    // 上游全量段（出口 checkpoint）→ 末端重放：
                                    // checkpoint 随产物回传落帧表（决议 #35）
                                    decode_checkpoint(&info, &data, &isp).and_then(|cp| {
                                        replay_contrast(&cp, contrast).map(
                                            move |(img, hist)| (img, [info.w, info.h], hist, Arc::new(cp)),
                                        )
                                    })
                                },
                            ))
                            .map_err(|_| "raw 帧解码线程 panic".to_string())
                            .and_then(|r| r);
                            let _ = tx.send(RawMsg::Frame(RawFrameDone {
                                key,
                                idx,
                                contrast,
                                gen,
                                res,
                            }));
                            ctx2.request_repaint();
                        });
                    if r.is_err() {
                        // error 级确认分支：线程起不来（极端）落 errs 终态
                        tracing::error!("raw 解码线程创建失败，落 errs 终态: {key:?} f{idx}");
                        self.pending.remove(&(key, idx, contrast));
                        self.errs.insert(key, "raw 解码线程创建失败".into());
                    }
                }
                RawMsg::Frame(m) => {
                    // 代次校验（先验再 remove）：旧 worker 迟到产物不得吃掉
                    // 重发请求的占位、不得污染 errs（errs 仅按 key 键控，
                    // 陈旧失败误写会永久封死重试）
                    let gen_ok = self
                        .pending
                        .get(&(m.key, m.idx, m.contrast))
                        .is_some_and(|p| p.gen == m.gen);
                    if !gen_ok {
                        tracing::debug!(
                            "迟到 Frame 丢弃（代次不符）{:?} f{}",
                            m.key,
                            m.idx
                        );
                        continue;
                    }
                    // 占位出队时取走提交期哈希（产物元数据：后续幂等守卫比对）
                    let isp_hash = self
                        .pending
                        .remove(&(m.key, m.idx, m.contrast))
                        .map(|p| p.isp_hash)
                        .unwrap_or(0);
                    match m.res {
                        Ok((img, _native, hist, cp)) => {
                            let tex = self.ctx.load_texture(
                                format!("raw-{}-{}-f{}", m.key.0, m.key.1, m.idx),
                                img,
                                egui::TextureOptions::LINEAR,
                            );
                            self.frames.insert(
                                m.key,
                                RawFrameTex {
                                    idx: m.idx,
                                    contrast: m.contrast,
                                    isp_hash,
                                    tex,
                                    hist,
                                    checkpoint: cp,
                                },
                            );
                        }
                        Err(e) => {
                            // error 级确认失败分支（当代次真实失败 → errs 终态）
                            tracing::error!("raw 帧解码失败 [{:?} f{}]: {e}", m.key, m.idx);
                            self.errs.insert(m.key, e);
                        }
                    }
                }
                RawMsg::Probe(m) => {
                    if let Some(name) = m.resolved {
                        self.resolved.insert(m.key, name);
                    }
                    // 只收当前请求的 (帧号, 点)：UI 已换请求后迟到的结果丢弃
                    if let Some(e) = self.probes.get_mut(&m.key) {
                        if e.idx == m.idx && e.uv == m.uv {
                            e.res = Some(m.res);
                        }
                    }
                }
            }
            repaint = true;
        }
        // 看门狗（与 imgview 同款分段计时）：读段超时（排队+读，raw 整帧
        // 大，放宽 FULL_READ_TIMEOUT）= cancel_token 摘队 + 剔除可重试；
        // 解码段超时 = 剔除可重试。不写 errs：超时≠解码失败，剔除后 UI
        // 重发即可重试（与 imgview 看门狗口径一致）
        let now = Instant::now();
        let expired: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, p)| match p.decode_at {
                Some(t0) => now.duration_since(t0) > crate::imgview::PENDING_TIMEOUT,
                None => now.duration_since(p.at) > crate::imgview::FULL_READ_TIMEOUT,
            })
            .map(|(k, _)| *k)
            .collect();
        for k in expired {
            if let Some(p) = self.pending.remove(&k) {
                let dropped = self.sched.cancel_token(IoClass::Decode, p.token);
                // error 级确认超时剔除分支
                tracing::error!(
                    "raw 帧解码超时剔除 [{:?} f{}]（可重试，摘队 {dropped}）",
                    k.0,
                    k.1
                );
            }
        }
        if repaint {
            self.ctx.request_repaint();
        }
    }

    /// 已就绪帧（不问帧号是否最新——新帧在途时保留旧帧绘制，无闪烁）
    pub(crate) fn frame(&self, key: ImgKey) -> Option<&RawFrameTex> {
        self.frames.get(&key)
    }

    pub(crate) fn err(&self, key: ImgKey) -> Option<&String> {
        self.errs.get(&key)
    }

    /// 请求在途判定（预留：等待文案区分用）
    #[allow(dead_code)]
    pub(crate) fn is_pending(&self, key: ImgKey) -> bool {
        self.pending.keys().any(|(k, _, _)| *k == key)
    }

    /// 退出对比/滑动后清理不在当前窗口的栏
    pub(crate) fn retain(&mut self, keys: &[ImgKey]) {
        self.frames.retain(|k, _| keys.contains(k));
        self.errs.retain(|k, _| keys.contains(k));
        // 在途条目随窗口剔除：只清占位（新调度器无记账，在途读跑完的
        // 迟到回执按占位校验自然丢弃，设计 §19 D6）
        let before = self.pending.len();
        self.pending.retain(|(k, _, _), _| keys.contains(k));
        let dropped = before - self.pending.len();
        if dropped > 0 {
            tracing::warn!("raw 帧在途条目随窗口剔除 {dropped} 路（可重试）");
        }
        self.probes.retain(|k, _| keys.contains(k));
        self.resolved.retain(|k, _| keys.contains(k));
    }

    /// 重载指定 key：清帧缓存/确定性失败/在途占位（对比模式重播 ↺ 用）。
    /// 与 retain 的窗口剔除同款取消纪律——在途读段不取消，迟到回执按占位
    /// 校验丢弃（设计 §19 D6）；清掉的 key 下一次 request 守卫必失效，
    /// compare_request_raw_frames 每帧幂等补发即按当前配置重解码。
    /// resolved（排列解析事实缓存）与解码配置无关，保留
    pub(crate) fn invalidate(&mut self, keys: &[ImgKey]) {
        for k in keys {
            self.frames.remove(k);
            self.errs.remove(k);
            self.pending.retain(|(key, _, _), _| key != k);
        }
        self.ctx.request_repaint();
    }
}

// ---------------------------------------------------------------------------
// mpv 直方图旁路服务（决议 #36，Tier::Hist 专用 pipe）
// ---------------------------------------------------------------------------

enum HistMsg {
    Done(HistDone),
}

struct HistDone {
    key: ImgKey,
    contrast: i32,
    /// 提交代次（= 提交序号）：poll 落终态前校验占位归属
    gen: u64,
    res: Result<Histogram, String>,
}

struct HistPend {
    /// 提交时刻：看门狗计时起点（hist 链路无 Buffer 中间消息，读段+解码
    /// 合并计时——worker 在读线程内 spawn，无独立 decode 段）
    at: Instant,
    /// 提交代次（= 提交序号）：poll 落终态前校验占位归属
    gen: u64,
}

/// 直方图结果条目（contrast 记录在案：W/S 调对比度后同 key 重算）
struct HistEntry {
    contrast: i32,
    res: Result<Histogram, String>,
}

/// mpv 播放路径（raw dump）Ctrl+H 直方图软解服务：**Tier::Hist 专用 pipe**
/// （仅格式转换结构站 + contrast，增强站全 bypass——mpv 画面未经 ISP 增强，
/// 直方图必须与所见同源，决议 #36）。独立于 RawFrameService 帧链路（那是
/// 全量 pipe 产物，服务软解显示路径）；不产纹理/checkpoint
pub(crate) struct HistService {
    tx: Sender<HistMsg>,
    rx: Receiver<HistMsg>,
    pending: HashMap<ImgKey, HistPend>,
    done: HashMap<ImgKey, HistEntry>,
    sub_seq: u64,
    sched: Arc<IoScheduler>,
    ctx: egui::Context,
    isp: Arc<crate::isp::IspConfig>,
}

impl HistService {
    pub(crate) fn new(ctx: egui::Context, sched: Arc<IoScheduler>) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        Self {
            tx,
            rx,
            pending: HashMap::new(),
            done: HashMap::new(),
            sub_seq: 0,
            sched,
            ctx,
            isp: Arc::new(crate::isp::IspConfig::default()),
        }
    }

    /// 与 imgview / RawFrameService 同份 ISP 参数（决议 #14）
    pub(crate) fn with_isp(mut self, isp: crate::isp::IspConfig) -> Self {
        self.isp = Arc::new(isp);
        self
    }

    pub(crate) fn set_isp(&mut self, isp: crate::isp::IspConfig) {
        self.isp = Arc::new(isp);
    }

    /// 直方图产物（None = 软解中/未请求；Some(Err) = 终态失败文案）
    pub(crate) fn histogram(&self, key: ImgKey) -> Option<Result<&Histogram, &String>> {
        self.done
            .get(&key)
            .map(|e| e.res.as_ref().map_err(|m| m as &String))
    }

    pub(crate) fn retain(&mut self, keys: &[ImgKey]) {
        self.pending.retain(|k, _| keys.contains(k));
        self.done.retain(|k, _| keys.contains(k));
    }

    /// Ctrl+H 按需请求（幂等）：预设未命中/配置错误直落 Err 终态（不发线程）；
    /// 命中则排队读段 → rawhist worker 跑 [`hist_frame`]（Tier::Hist pipe）
    pub(crate) fn request(
        &mut self,
        key: ImgKey,
        source: &ImageSource,
        name: &str,
        size: Option<u64>,
        cfg: &Config,
        contrast: i32,
    ) {
        if self.pending.contains_key(&key)
            || self.done.get(&key).is_some_and(|e| e.contrast == contrast)
        {
            return;
        }
        let rl = match crate::rawdec::raw_demux_opts(cfg, name, size) {
            Ok(Some(rl)) => rl,
            Ok(None) => {
                self.done.insert(
                    key,
                    HistEntry {
                        contrast,
                        res: Err("非 raw 裸数据（标准视频不支持直方图）".into()),
                    },
                );
                return;
            }
            Err(e) => {
                self.done
                    .insert(key, HistEntry { contrast, res: Err(format!("raw 预设错误: {e}")) });
                return;
            }
        };
        let info = match crate::rawdec::raw_frame_info(&rl, size.unwrap_or(0)) {
            Ok(info) => info,
            Err(e) => {
                self.done
                    .insert(key, HistEntry { contrast, res: Err(format!("raw 帧参数错误: {e}")) });
                return;
            }
        };
        let seq = self.sub_seq;
        self.sub_seq += 1;
        let token = seq; // 仅 IoJob 取消令牌（占位不存——hist 无 cancel 需求）
        let class = IoClass::Decode;
        self.pending.insert(
            key,
            HistPend { at: Instant::now(), gen: seq },
        );
        // 读段走 iosched 统一发牌（与帧链路同预算池）；读线程里 spawn
        // rawhist worker 跑 hist_frame（panic 捕获防 UI 死局）
        let work_source = source.clone();
        let work_info = info;
        let tx_w = self.tx.clone();
        let tx_d = self.tx.clone();
        let ctx_w = self.ctx.clone();
        let ctx = self.ctx.clone();
        let isp = self.isp.clone();
        let gen = seq;
        let work = Box::new(move || {
            let mut info = work_info;
            match read_frame_bytes(&work_source, &mut info, 0) {
                Ok((data, _resolved)) => {
                    let r = std::thread::Builder::new()
                        .name("rawhist".into())
                        .spawn({
                            let tx_w = tx_w.clone();
                            let ctx_w = ctx_w.clone();
                            move || {
                            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                || hist_frame(&info, &data, contrast, &isp),
                            ))
                            .map_err(|_| "raw 直方图线程 panic".to_string())
                            .and_then(|r| r);
                            let _ = tx_w.send(HistMsg::Done(HistDone { key, contrast, gen, res }));
                            ctx_w.request_repaint();
                        }
                        });
                    if r.is_err() {
                        let _ = tx_w.send(HistMsg::Done(HistDone {
                            key,
                            contrast,
                            gen,
                            res: Err("直方图线程创建失败".into()),
                        }));
                    }
                    Ok(Vec::new())
                }
                Err(e) => Err(e),
            }
        });
        let on_done = Box::new(move |r: Result<Vec<u8>, String>| {
            if let Err(e) = r {
                // 读段失败（含读线程 panic 转 Err）：直投 Err 终态
                let _ = tx_d.send(HistMsg::Done(HistDone {
                    key,
                    contrast,
                    gen,
                    res: Err(e),
                }));
            }
            ctx.request_repaint();
        });
        self.sched.submit(IoJob {
            name: format!("hist {key:?}"),
            class,
            token,
            heavy: true,
            work,
            on_done,
        });
        self.ctx.request_repaint();
    }

    /// UI 线程每帧排空结果 + 解码段看门狗（与 RawFrameService 同节奏）
    pub(crate) fn poll(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            let HistMsg::Done(m) = m;
            let Some(p) = self.pending.get(&m.key) else {
                continue; // retain 已剔除：迟到回执丢弃
            };
            if p.gen != m.gen {
                continue; // 旧代次失败不得吃掉重发占位
            }
            self.pending.remove(&m.key);
            self.done.insert(
                m.key,
                HistEntry { contrast: m.contrast, res: m.res },
            );
            self.ctx.request_repaint();
        }
        // 看门狗：hist 链路读段+解码合并计时（worker 在读线程内 spawn，
        // 无独立 decode 段），超时落 Err 终态可重试
        let mut timed_out = Vec::new();
        let now = Instant::now();
        for (k, p) in &self.pending {
            if now.duration_since(p.at) > crate::imgview::PENDING_TIMEOUT {
                timed_out.push(*k);
            }
        }
        for k in timed_out {
            self.pending.remove(&k);
            self.done.insert(
                k,
                HistEntry {
                    contrast: i32::MAX,
                    res: Err("直方图解码超时".into()),
                },
            );
            self.ctx.request_repaint();
        }
    }
}

/// 帧读取器：VFS 条目（压缩包流式）或缓存文件（非流式已落盘）统一
/// Read+Seek 抽象（decode_raw_frame / probe_raw_pixel 共用）
enum FrameReader {
    V(Box<dyn crate::vfs::VirtualFile>),
    F(std::fs::File),
}

impl std::io::Read for FrameReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            FrameReader::V(v) => v.read(buf),
            FrameReader::F(f) => f.read(buf),
        }
    }
}

impl std::io::Seek for FrameReader {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        match self {
            FrameReader::V(v) => v.seek(pos),
            FrameReader::F(f) => f.seek(pos),
        }
    }
}

fn open_frame_reader(source: &ImageSource) -> Result<FrameReader, String> {
    match source {
        ImageSource::Stream(vfs, e) => Ok(FrameReader::V(
            vfs.open_entry(e)
                .map_err(|er| format!("打开条目失败: {er}"))?,
        )),
        ImageSource::File(p) => Ok(FrameReader::F(
            std::fs::File::open(p).map_err(|er| format!("打开缓存文件失败: {er}"))?,
        )),
        // 序列载荷：解包到内层读源（递归一层即到底——RawSeqInfo.source 只
        // 会是 Stream/File，Raw 变体不再嵌套 Raw）
        ImageSource::Raw(seq) => open_frame_reader(&seq.source),
    }
}

/// 读段（调度器读线程调用，设计 §19）：打开读取器 + bayer_auto16le
/// 首帧排列探测（探测结果改写 info 且回传名供 UI 缓存）+ 目标帧整帧字节
/// 读取（第 k 帧 = k×frame_bytes 精确寻址）。纯 IO，不做任何像素转换。
/// pub(crate)：单栏 raw 软解（ImageService::Raw 变体）与对比视图共用同一读段
pub(crate) fn read_frame_bytes(
    source: &ImageSource,
    info: &mut RawFrameInfo,
    frame_idx: usize,
) -> Result<(Vec<u8>, Option<String>), String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut r = open_frame_reader(source)?;
    let mut resolved = None;
    if info.auto_bayer {
        // 伪格式 bayer_auto16le：读首帧探测排列（先探测后转换，encode 侧
        // "拒绝伪格式"约束不涉及本路径）
        r.seek(SeekFrom::Start(0))
            .map_err(|e| format!("seek 失败: {e}"))?;
        let mut rl = info.to_raw_load();
        resolve_auto_bayer(&mut rl, &mut r);
        info.pixfmt = rl.pixfmt.clone();
        info.auto_bayer = false;
        resolved = Some(info.pixfmt.clone());
    }
    // 帧字节寻址：第 k 帧 = k×frame_bytes（raw 的 seek 是精确乘法）
    let off = frame_idx as u64 * info.frame_bytes;
    r.seek(SeekFrom::Start(off))
        .map_err(|e| format!("seek 第 {frame_idx} 帧失败: {e}"))?;
    let mut data = vec![0u8; info.frame_bytes as usize];
    r.read_exact(&mut data)
        .map_err(|e| format!("读帧数据失败: {e}"))?;
    Ok((data, resolved))
}

/// 解码段（纯 CPU，源字节已在内存）：帧字节 → isp 入口像素 →
/// `build_pipe(entry, Rgb8, cfg, tier).run`（tier 按 `raw_pipe` 路由，见下）
/// + 直方图统计（显示帧与直方图同源）。
/// raw 帧软解与直方图两个消费者共用同一 pipe 同一份参数（决议 #14）。
/// 不做 bit_shift 位移——`bits = 16 − bit_shift` 元数据交 isp 站（§23.4）。
/// 全部算法参数来自 `isp: &IspConfig`（`[isp.*]` 全局节）。
///
/// **tier 路由（决议 #37）**：`raw_pipe = true` → `Tier::Raw` 全量 pipe
/// （Bayer 域四站 + `[isp.*]` 增强站）；`raw_pipe = false` → `Tier::Hist`
/// 最小通路（仅结构站 + contrast，demosaic 强制 bilinear）——单图态此刻
/// 走 mpv rawvideo 原始数据直出，对比模式若仍跑全量增强，两种模态画面
/// 体验不一致；最小通路与 mpv 直出同源（同一判定复用 [`hist_frame`] 的
/// 语义）。单图态软解链路本就要求 raw_pipe = true 才路由（§23.7），故
/// 该切换只影响对比视图
/// pub(crate)：单栏 raw 软解（ImageService::Raw 变体）共用本段
/// pipe 出口 Rgb8 checkpoint（决议 #35 上下车模型，§23.5.4）：上游 ISP 全量
/// 段跑完后的出口像素。纯函数前提保证跨 contrast 复用——相同 checkpoint +
/// 相同 contrast 必得相同显示产物；上游哈希（`IspConfig::hash_key`）不变时
/// 永不失效，contrast 变更不触发上游重跑。24MP 一帧 ~72MB，随帧表条目
/// 共存亡（逐出即 drop）
pub(crate) struct RawCheckpoint {
    pub(crate) rgb: crate::isp::plane::Rgb8,
}

/// 上游全量段（下车点 = pipe 出口）：帧字节 → isp 入口像素 →
/// `build_pipe(entry, Rgb8, cfg, tier).run`——tier 按 `raw_pipe` 路由
/// （决议 #37，见 [`decode_checkpoint`] 文档）：true = `Tier::Raw` 全量
/// （Bayer 域四站 + `[isp.*]` 增强站），false = `Tier::Hist` 最小通路。
/// contrast LUT **不注入** → contrast 站 run 期 skip → 出口 Rgb8
/// checkpoint。对比度无关——W/S 调参免重跑上游重负载站（读源/Bayer 解码/
/// demosaic/降噪/锐化）。
/// pub(crate)：单图软解（ImageService::Raw）与对比视图共用本段
pub(crate) fn decode_checkpoint(
    info: &RawFrameInfo,
    data: &[u8],
    isp: &crate::isp::IspConfig,
) -> Result<RawCheckpoint, String> {
    use crate::isp::{build_pipe, Frame, PixelFormat, Tier};
    use std::borrow::Cow;
    // tier 路由（决议 #37）：raw_pipe=0 时单图态走 mpv 直出，对比模式跟随
    // 走最小通路（Tier::Hist），两种模态画面体验一致；demosaic 强制线性
    // 内核与 [`hist_frame`] 同款（最小通路下 gradient 重计算是纯浪费）
    let (tier, isp): (Tier, Cow<crate::isp::IspConfig>) = if isp.raw_pipe {
        (Tier::Raw, Cow::Borrowed(isp))
    } else {
        let mut minimal = isp.clone();
        minimal.demosaic.algo_str = "bilinear".into();
        (Tier::Hist, Cow::Owned(minimal))
    };
    let (px, entry) = pixel_data_from_frame(info, data)?;
    let pipe = build_pipe(entry, PixelFormat::Rgb8, &isp, tier)?;
    let mut frame = Frame::new(px);
    pipe.run(&mut frame, &isp)?;
    let rgb = frame.take_px().into_rgb8()?;
    Ok(RawCheckpoint { rgb })
}

/// 末端重放（再上车，决议 #35）：checkpoint Rgb8 → contrast LUT → 显示
/// ColorImage + 直方图（显示帧与直方图同源不变量，§23.5.3）。O(像素) 单遍
/// 查表，24MP ~30ms 级——raw W/S 从数百 ms（整链重解）降到此量级
pub(crate) fn replay_contrast(
    cp: &RawCheckpoint,
    contrast: i32,
) -> Result<(egui::ColorImage, Histogram), String> {
    let rgb = &cp.rgb;
    let mut data = rgb.data.clone();
    if let Some(lut) = crate::imgview::contrast_lut(contrast) {
        crate::isp::rgb::contrast::apply_lut_rgb8(&mut data, &lut);
    }
    let pixels: Vec<egui::Color32> = data
        .chunks_exact(3)
        .map(|c| egui::Color32::from_rgb(c[0], c[1], c[2]))
        .collect();
    let img = egui::ColorImage::new([rgb.w as usize, rgb.h as usize], pixels);
    let hist = Histogram::compute(&img);
    Ok((img, hist))
}

/// 读源字节 → 上游全量段 → 末端重放的便捷组合（纯测试路径用；生产
/// checkpoint 链路直接拆用 [`decode_checkpoint`] / [`replay_contrast`]，
/// mpv 直方图走 [`hist_frame`] Tier::Hist 专用 pipe）
#[cfg(test)]
pub(crate) fn convert_frame(
    info: &RawFrameInfo,
    data: &[u8],
    contrast: i32,
    isp: &crate::isp::IspConfig,
) -> Result<(egui::ColorImage, [u32; 2], Histogram), String> {
    let cp = decode_checkpoint(info, data, isp)?;
    let (img, hist) = replay_contrast(&cp, contrast)?;
    Ok((img, [info.w, info.h], hist))
}

/// mpv 直方图旁路帧计算（决议 #36，Tier::Hist）：pipe 只含格式转换结构站 +
/// contrast（增强站 ccm/gamma/denoise/sharpen 与 resize/antiring 全 bypass
/// ——mpv 画面是原始数据直出未经 ISP 增强，直方图必须与所见同源）。
/// demosaic **强制线性内核**：仅 Bayer 入口登记 demosaic 站（NV12/yuv/gray
/// 等走 up→csc 直转，根本无 demosaic）；bayer 命中时直方图统计只需够用的
/// 色彩还原，gradient 内核的重计算是纯浪费。contrast LUT 注入 pipe 末端站
/// 执行；不产纹理/checkpoint（mpv 分支无末端重放消费者，contrast 变更重算）
pub(crate) fn hist_frame(
    info: &RawFrameInfo,
    data: &[u8],
    contrast: i32,
    isp: &crate::isp::IspConfig,
) -> Result<Histogram, String> {
    use crate::isp::{build_pipe, Frame, PixelFormat, Tier};
    let mut isp = isp.clone();
    isp.demosaic.algo_str = "bilinear".into();
    let (px, entry) = pixel_data_from_frame(info, data)?;
    let pipe = build_pipe(entry, PixelFormat::Rgb8, &isp, Tier::Hist)?;
    let mut frame = Frame::new(px);
    frame.contrast_lut = crate::imgview::contrast_lut(contrast);
    pipe.run(&mut frame, &isp)?;
    let rgb = frame.take_px().into_rgb8()?;
    let pixels: Vec<egui::Color32> = rgb
        .data
        .chunks_exact(3)
        .map(|c| egui::Color32::from_rgb(c[0], c[1], c[2]))
        .collect();
    let img = egui::ColorImage::new([rgb.w as usize, rgb.h as usize], pixels);
    Ok(Histogram::compute(&img))
}

/// 读段 + 解码段串接（测试等非发牌路径用；生产 worker 走两段分离
/// ——读毕回账后解码不占槽，见 spawn_frame/spawn_hist）
#[cfg(test)]
fn decode_raw_frame(
    source: &ImageSource,
    info: &RawFrameInfo,
    frame_idx: usize,
) -> Result<(egui::ColorImage, [u32; 2]), String> {
    let mut info = info.clone();
    let (data, _) = read_frame_bytes(source, &mut info, frame_idx)?;
    convert_frame(&info, &data, 0, &crate::isp::IspConfig::OFF).map(|(img, native, _)| (img, native))
}

/// 像素探针读数（Alt+点击 raw 栏）：按格式解析采样点的**存储原值**——
/// 不做 bit_shift 位移、不转换色彩空间（显示 RGB 是转换产物，探针要原始
/// 采样值）。按字节偏移直读所需几个字节（auto_bayer 需先读首帧探测排列），
/// 无整帧读取/转换成本：
/// - gray/gray16le：单点亮度值；
/// - nv12/yuv420p：该点 Y + 覆盖 2×2 块共享的 U/V（4:2:0 半采样，按
///   (x/2, y/2) 取；差别只在平面组织，取样语义相同）；
/// - rgb24：该点 RGB 三分量；
/// - bayer*_16le：采样点对齐 2×2 块的 4 个 u16 原值（CFA 排列位序）。
///
/// **新增格式约束**：与 `soft_decodable`/`decode_raw_frame` 的格式分派
/// 逐条对应（探针集 = 软解集），软解新增支持时此处必须同步加分支。
fn probe_raw_pixel(
    source: &ImageSource,
    info: &RawFrameInfo,
    frame_idx: usize,
    uv: egui::Vec2,
) -> Result<RawProbe, String> {
    use std::io::{Read, Seek, SeekFrom};
    let (w, h) = (info.w as usize, info.h as usize);
    let x = ((uv.x * w as f32) as usize).clamp(0, w.saturating_sub(1));
    let y = ((uv.y * h as f32) as usize).clamp(0, h.saturating_sub(1));
    let mut r = open_frame_reader(source)?;
    let mut rl = info.to_raw_load();
    if rl.auto_bayer {
        r.seek(SeekFrom::Start(0))
            .map_err(|e| format!("seek 失败: {e}"))?;
        resolve_auto_bayer(&mut rl, &mut r);
    }
    let pixfmt = rl.pixfmt.to_ascii_lowercase();
    // 帧内按字节偏移直读（帧寻址同 decode：第 k 帧 = k×frame_bytes）
    let frame_off = frame_idx as u64 * info.frame_bytes;
    let mut read_at = |off: u64, len: usize| -> Result<Vec<u8>, String> {
        r.seek(SeekFrom::Start(frame_off + off))
            .map_err(|e| format!("seek 失败: {e}"))?;
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf)
            .map_err(|e| format!("读探针数据失败: {e}"))?;
        Ok(buf)
    };
    let bits = 16u32.saturating_sub(info.bit_shift);
    match pixfmt.as_str() {
        "gray" => {
            let b = read_at((y * w + x) as u64, 1)?;
            Ok(RawProbe::Gray {
                v: u16::from(b[0]),
                bits: 8,
            })
        }
        "gray16le" => {
            let b = read_at(((y * w + x) * 2) as u64, 2)?;
            Ok(RawProbe::Gray {
                v: u16::from_le_bytes([b[0], b[1]]),
                bits,
            })
        }
        "nv12" => {
            let yp = w * h;
            let cw = (w / 2).max(1);
            let ch = (h / 2).max(1);
            let (cx, cy) = ((x / 2).min(cw - 1), (y / 2).min(ch - 1));
            let yb = read_at((y * w + x) as u64, 1)?;
            let ub = read_at((yp + cy * cw + cx) as u64, 1)?;
            let vb = read_at((yp + yp / 4 + cy * cw + cx) as u64, 1)?;
            Ok(RawProbe::Nv12 {
                y: yb[0],
                u: ub[0],
                v: vb[0],
            })
        }
        // yuv420p = nv12 的取样语义 + 独立 UV 平面（V 平面在 U 平面之后）
        "yuv420p" => {
            let yp = w * h;
            let cw = (w / 2).max(1);
            let ch = (h / 2).max(1);
            let cp = cw * ch;
            let (cx, cy) = ((x / 2).min(cw - 1), (y / 2).min(ch - 1));
            let yb = read_at((y * w + x) as u64, 1)?;
            let ub = read_at((yp + cy * cw + cx) as u64, 1)?;
            let vb = read_at((yp + cp + cy * cw + cx) as u64, 1)?;
            Ok(RawProbe::Nv12 {
                y: yb[0],
                u: ub[0],
                v: vb[0],
            })
        }
        // rgb24 = 逐像素 R,G,B 字节序，单点直读 3 字节
        "rgb24" => {
            let b = read_at(((y * w + x) * 3) as u64, 3)?;
            Ok(RawProbe::Rgb {
                r: b[0],
                g: b[1],
                b: b[2],
            })
        }
        p if p.starts_with("bayer_") && p.ends_with("16le") => {
            let name = &p["bayer_".len()..p.len() - "16le".len()];
            crate::isp::plane::Cfa::parse(name).ok_or_else(|| format!("未知 bayer 排列: {name}"))?;
            let (bx, by) = (x & !1, y & !1);
            let row0 = read_at(((by * w + bx) * 2) as u64, 4)?;
            let row1 = read_at((((by + 1) * w + bx) * 2) as u64, 4)?;
            let at = |b: &[u8], i: usize| u16::from_le_bytes([b[i * 2], b[i * 2 + 1]]);
            Ok(RawProbe::Bayer {
                layout: name.to_ascii_uppercase(),
                block: [[at(&row0, 0), at(&row0, 1)], [at(&row1, 0), at(&row1, 1)]],
                bits,
            })
        }
        _ => Err(format!(
            "暂不支持探针该格式：{}（支持 nv12 / gray / gray16le / bayer*_16le）",
            rl.pixfmt
        )),
    }
}

/// worker 侧 bayer_auto16le 预解析：读首帧探测排列并改写 info（pixfmt
/// 落定 + auto_bayer 清位），解析结果随消息回传供 UI 线程按 key 缓存。
/// 非 auto 伪格式（含缓存命中已落定的）直通 None——bayer 排列只依赖
/// 数据内容整包不变，缓存后探针点击/帧解码零探测成本
fn resolve_info_bayer(
    source: &ImageSource,
    info: &mut RawFrameInfo,
) -> Result<Option<String>, String> {
    use std::io::{Seek, SeekFrom};
    if !info.auto_bayer {
        return Ok(None);
    }
    let mut r = open_frame_reader(source)?;
    r.seek(SeekFrom::Start(0))
        .map_err(|e| format!("seek 失败: {e}"))?;
    let mut rl = info.to_raw_load();
    resolve_auto_bayer(&mut rl, &mut r);
    info.pixfmt = rl.pixfmt.clone();
    info.auto_bayer = false;
    Ok(Some(info.pixfmt.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用：RawFrameInfo 字面量省略帧元数据（生产侧由 raw_frame_info 派生）
    impl Default for RawFrameInfo {
        fn default() -> Self {
            Self {
                w: 0,
                h: 0,
                pixfmt: String::new(),
                fps: 0.0,
                bit_shift: 0,
                auto_bayer: false,
                frame_bytes: 0,
                frame_count: 1,
            }
        }
    }
    /// 决议 #36：hist_frame 走 Tier::Hist 专用 pipe（仅结构站 + contrast），
    /// 增强站不参与——增强开关 on/off 的 hist 结果必须逐位一致（与
    /// convert_frame 全量 pipe 形成对照：后者增强开关会改变直方图）
    #[test]
    fn hist_frame_增强站不参与_与全量pipe可区分() {
        let (w, h) = (32u32, 24u32);
        let mut info = RawFrameInfo { w, h, pixfmt: "gray16le".into(), ..Default::default() };
        info.frame_bytes = u64::from(w) * u64::from(h) * 2;
        let data: Vec<u8> = (0..(w * h * 2) as usize)
            .map(|i| ((i * 37 + (i / 2) as usize * 11) % 256) as u8)
            .collect();
        let mut cfg = crate::isp::IspConfig::default();
        cfg.denoise.bypass = false;
        cfg.sharpen.bypass = false;
        let mut off = cfg.clone();
        off.denoise.bypass = true;
        off.sharpen.bypass = true;
        // hist pipe：增强开关不影响结果（增强站根本不登记）
        let h_on = hist_frame(&info, &data, 0, &cfg).unwrap();
        let h_off = hist_frame(&info, &data, 0, &off).unwrap();
        assert_eq!(h_on.ch, h_off.ch, "hist pipe 不应受增强开关影响");
        // 对照：全量 pipe（convert_frame）增强开关改变直方图（证明两 pipe 可区分）
        let (img_on, _, hist_on) = convert_frame(&info, &data, 0, &cfg).unwrap();
        let (img_off, _, hist_off) = convert_frame(&info, &data, 0, &off).unwrap();
        assert_ne!(hist_on.ch, hist_off.ch, "全量 pipe 增强开关应改变直方图");
        assert_ne!(img_on.pixels, img_off.pixels);
        // contrast LUT 生效：contrast=100 与 0 的 hist 直方图不同
        let h_c = hist_frame(&info, &data, 100, &cfg).unwrap();
        assert_ne!(h_c.ch, h_on.ch, "hist pipe 的 contrast 站应生效");
    }
    /// 决议 #36 补充：bayer 入口的 hist pipe **强制线性 demosaic**（配置的
    /// gradient 内核被调用侧覆盖）；非 bayer 入口（yuv420，NV12 同族）结构
    /// 上无 demosaic 站——up420→csc 直转，若误登记 demosaic 会因入口格式
    /// 不符直接报错，能跑通即证明分流正确
    #[test]
    fn hist_frame_bayer强制线性demosaic_非bayer无demosaic站() {
        let (w, h) = (16u32, 16u32);
        // bayer：配置 gradient（默认），hist 结果与显式 bilinear 配置一致
        let mut info =
            RawFrameInfo { w, h, pixfmt: "bayer_rggb16le".into(), ..Default::default() };
        info.frame_bytes = u64::from(w) * u64::from(h) * 2;
        let data: Vec<u8> = (0..(w * h * 2) as usize)
            .map(|i| ((i * 53 + (i / 2) * 29) % 4096).min(255) as u8)
            .collect();
        let cfg = crate::isp::IspConfig::default(); // demosaic algo 默认 gradient
        let mut lin = cfg.clone();
        lin.demosaic.algo_str = "bilinear".into();
        let hg = hist_frame(&info, &data, 0, &cfg).unwrap();
        let hb = hist_frame(&info, &data, 0, &lin).unwrap();
        assert_eq!(hg.ch, hb.ch, "hist pipe 应强制 bilinear，配置内核不影响");
        // 对照：全量 pipe（convert_frame）内核配置生效——gradient ≠ bilinear
        let (_, _, g) = convert_frame(&info, &data, 0, &cfg).unwrap();
        let (_, _, b) = convert_frame(&info, &data, 0, &lin).unwrap();
        assert_ne!(g.ch, b.ch, "全量 pipe 的 demosaic 内核应生效（对照）");
        // yuv420（NV12 同族）：无 demosaic 站，gradient 配置下也能正常出直方图
        let mut y = RawFrameInfo { w, h, pixfmt: "yuv420p".into(), ..Default::default() };
        y.frame_bytes = u64::from(w) * u64::from(h) * 3 / 2;
        let ydata: Vec<u8> = (0..y.frame_bytes as usize).map(|i| (i % 251) as u8).collect();
        let hy = hist_frame(&y, &ydata, 0, &cfg).unwrap();
        assert!(hy.ch[3].iter().any(|&v| v > 0), "yuv420 直方图应有亮度分布");
    }
    /// 决议 #37：raw_pipe=0 时 decode_checkpoint 走 Tier::Hist 最小通路
    /// （对比模式软解与 mpv 直出同源）——Bayer 域 BLC/AWB/WBC 像素校正与
    /// RGB 域增强站全部 bypass，产物不受这些开关影响；raw_pipe=1 同配置
    /// 走 Tier::Raw 全量 pipe，开关生效（对照可区分）
    #[test]
    fn decode_checkpoint_raw_pipe0_最小通路不受校正增强开关影响() {
        let (w, h) = (16u32, 16u32);
        let mut info = RawFrameInfo { w, h, pixfmt: "bayer_rggb16le".into(), ..Default::default() };
        info.frame_bytes = u64::from(w) * u64::from(h) * 2;
        // 12bit 值（真实 dump 量级）直接打包 LE——u16 全域随机值会让 gradient
        // 内核 Q48 权重×色差乘积超 i64（内核定点域按 ≤16bit 位深设计，实测
        // 数据位深以预设为准）
        let data: Vec<u8> = (0..(w * h) as usize)
            .flat_map(|i| (((i * 53 + (i / 2) * 29) % 4096) as u16).to_le_bytes())
            .collect();
        // 校正/增强全开（auto_blc 会真实扣像素、AWB 接管 WBC）
        let mut cfg = crate::isp::IspConfig::default();
        cfg.awb.bypass = false;
        cfg.blc.auto_blc = true;
        // raw_pipe=0：开关 on/off 产物逐位一致（算法站根本不登记）
        let mut p0 = cfg.clone();
        p0.raw_pipe = false;
        let mut p0_off = p0.clone();
        p0_off.awb.bypass = true;
        p0_off.blc.auto_blc = false;
        p0_off.denoise.bypass = true;
        p0_off.sharpen.bypass = true;
        let a = decode_checkpoint(&info, &data, &p0).unwrap().rgb;
        let b = decode_checkpoint(&info, &data, &p0_off).unwrap().rgb;
        assert_eq!(a.data, b.data, "raw_pipe=0 最小通路不应受校正/增强开关影响");
        // raw_pipe=1：同配置产物不同（全量 pipe 校正/增强生效，对照）
        let mut p1 = cfg.clone();
        p1.raw_pipe = true;
        let c = decode_checkpoint(&info, &data, &p1).unwrap().rgb;
        assert_ne!(a.data, c.data, "raw_pipe=1 全量 pipe 应与最小通路可区分");
    }
    /// 均值统计版探测对噪声/纹理稳健（旧逐像素差分版在这两类数据上会误判
    /// 不可靠）+ 门限无量纲（位深/对齐缩放不变）
    #[test]
    fn detect_bayer_layout_均值统计对噪声纹理稳健() {
        let (w, h) = (64u32, 64u32);
        let mut st = 0x2545F4914F6CDD1Du64;
        let mut rnd = move || {
            st ^= st << 13;
            st ^= st >> 7;
            st ^= st << 17;
            st
        };
        let ch = |r: usize, c: usize| match (r % 2, c % 2) {
            (0, 0) => 3000u64,
            (0, 1) | (1, 0) => 2000,
            _ => 1000,
        };
        let pack = |vals: Vec<u64>| -> Vec<u8> {
            vals.iter()
                .flat_map(|&v| (v.min(65535) as u16).to_le_bytes())
                .collect()
        };

        // ① 高噪声：通道基值 + 每像素 ±900 均匀噪声（逐像素差分被噪声
        //    淹没，均值差不受影响 → 仍判 rggb）
        let buf = pack(
            (0..h as usize)
                .flat_map(|r| (0..w as usize).map(move |c| (r, c)))
                .map(|(r, c)| ch(r, c) + rnd() % 1800)
                .collect(),
        );
        assert_eq!(
            detect_bayer_layout(&mut buf.as_slice(), w, h),
            Some("bayer_rggb16le")
        );

        // ② 高纹理：跨通道均值差(100)远小于逐像素纹理涨落(±1500)——旧算法
        //    两对角逐像素差分比≈1 会返回 None，均值法纹理无关 → rggb
        let buf = pack(
            (0..h as usize)
                .flat_map(|r| (0..w as usize).map(move |c| (r, c)))
                .map(|(r, c)| {
                    // 基值抬高避免贴地
                    ch(r, c) / 10 + rnd() % 3000
                })
                .collect(),
        );
        assert_eq!(
            detect_bayer_layout(&mut buf.as_slice(), w, h),
            Some("bayer_rggb16le")
        );

        // ③ 干净 GBRG：G 在主对角、(0,1)=B 暗 / (1,0)=R 亮 → gbrg
        let buf = pack(
            (0..h as usize)
                .flat_map(|r| (0..w as usize).map(move |c| (r, c)))
                .map(|(r, c)| match (r % 2, c % 2) {
                    (0, 1) => 1000u64,
                    (1, 0) => 3000,
                    _ => 2000,
                })
                .collect(),
        );
        assert_eq!(
            detect_bayer_layout(&mut buf.as_slice(), w, h),
            Some("bayer_gbrg16le")
        );

        // ④ 纯灰：结构性门限拦截 → None
        let buf = pack(vec![2048; (w * h) as usize]);
        assert_eq!(detect_bayer_layout(&mut buf.as_slice(), w, h), None);

        // ⑤ 位深/对齐不变量：同排列整体 ×16（如 12bit 高对齐存 16bit 容器）
        //    → 比值统计不变，判别结果不变
        let buf = pack(
            (0..h as usize)
                .flat_map(|r| (0..w as usize).map(move |c| (r, c)))
                .map(|(r, c)| ch(r, c) * 16)
                .collect(),
        );
        assert_eq!(
            detect_bayer_layout(&mut buf.as_slice(), w, h),
            Some("bayer_rggb16le")
        );
    }

    #[test]
    fn raw帧解码_缺失文件落errs() {
        // 失败链路回归：request 占在途占位 → 读线程读毕失败 on_done 直投
        // Frame(Err) → poll 消费落 errs（新调度器无记账，读毕即释放读线程）
        let ctx = egui::Context::default();
        let sched = crate::iosched::IoScheduler::new(&crate::config::IoConfig::default());
        let mut svc = RawFrameService::new(ctx, sched);
        let key: ImgKey = (0, 0);
        let info = RawFrameInfo {
            w: 4,
            h: 4,
            pixfmt: "rgb24".into(),
            fps: 3.0,
            bit_shift: 0,
            auto_bayer: false,
            frame_bytes: 48,
            frame_count: 1,
            ..Default::default()
        };
        let src = ImageSource::File(std::path::PathBuf::from("nonexistent.bin"));
        svc.request(key, &src, &info, 0, 0);
        assert!(svc.is_pending(key), "发起即占在途占位");
        // worker 很快回报 Err（文件缺失），poll 排空后落 errs
        for _ in 0..200 {
            svc.poll();
            if svc.errs.contains_key(&key) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(svc.errs.contains_key(&key), "解码失败应落 errs");
        assert!(!svc.is_pending(key), "失败收尾必须清占位");
        assert_eq!(svc.sched.queued(IoClass::Decode), 0, "调度器无遗留任务");
    }

    /// 帧字节 → isp 入口像素：位深元数据 bits = 16 − bit_shift，数据保持
    /// 存储原值（12bit 低对齐 0x0ABC 原样进 Bayer16，不做位移——位深
    /// 归一在 demosaic 站）
    #[test]
    fn pixel_data_from_frame_bayer原值与bits() {
        let info = RawFrameInfo {
            w: 2,
            h: 1,
            pixfmt: "bayer_rggb16le".into(),
            fps: 10.0,
            bit_shift: 4,
            auto_bayer: false,
            frame_bytes: 8,
            frame_count: 1,
            ..Default::default()
        };
        let d: Vec<u8> = [0x0ABCu16, 0x1234].iter().flat_map(|v| v.to_le_bytes()).collect();
        let (px, fmt) = pixel_data_from_frame(&info, &d).unwrap();
        assert_eq!(fmt, crate::isp::PixelFormat::Bayer16);
        match px {
            crate::isp::PixelData::Bayer16(b) => {
                assert_eq!(b.bits, 12);
                assert_eq!(b.layout, crate::isp::plane::Cfa::Rggb);
                assert_eq!(b.data.data, vec![0x0ABC, 0x1234], "存储原值不位移");
            }
            o => panic!("应 Bayer16，实得 {:?}", o.format()),
        }
        // 数据不足报错（需 4 字节只给 2）
        assert!(pixel_data_from_frame(&info, &d[..2]).is_err());
        // 未知排列
        let bad = RawFrameInfo { pixfmt: "bayer_xyzw16le".into(), ..info };
        assert!(pixel_data_from_frame(&bad, &d).is_err());
    }

    /// gray / gray16le → Yuv400：8bit 原值直通；16bit 按 bits 归一取高 8 位
    #[test]
    fn pixel_data_from_frame_gray400() {
        let info = RawFrameInfo {
            w: 3,
            h: 1,
            pixfmt: "gray".into(),
            fps: 10.0,
            bit_shift: 0,
            auto_bayer: false,
            frame_bytes: 3,
            frame_count: 1,
            ..Default::default()
        };
        let (px, fmt) = pixel_data_from_frame(&info, &[0u8, 128, 255]).unwrap();
        assert_eq!(fmt, crate::isp::PixelFormat::Yuv400);
        match px {
            crate::isp::PixelData::Yuv400(g) => assert_eq!(g.y.data, vec![0, 128, 255]),
            o => panic!("应 Yuv400，实得 {:?}", o.format()),
        }
        // gray16le 16bit：0xABCD → 0xAB
        let g16 = RawFrameInfo { pixfmt: "gray16le".into(), frame_bytes: 6, ..info };
        let d: Vec<u8> = [0xABCDu16, 0x0ABC, 0xFFFF].iter().flat_map(|v| v.to_le_bytes()).collect();
        let (px, _) = pixel_data_from_frame(&g16, &d).unwrap();
        match px {
            crate::isp::PixelData::Yuv400(g) => assert_eq!(g.y.data, vec![0xAB, 0x0A, 0xFF]),
            o => panic!("应 Yuv400，实得 {:?}", o.format()),
        }
        // gray16le 12bit（bit_shift=4）：0x0ABC << 4 >> 8 = 0xAB（修 §23.4 的旧 shift 丢失）
        let g12 = RawFrameInfo { bit_shift: 4, ..g16 };
        let (px, _) = pixel_data_from_frame(&g12, &d).unwrap();
        match px {
            crate::isp::PixelData::Yuv400(g) => assert_eq!(g.y.data, vec![0xFF, 0xAB, 0xFF]),
            o => panic!("应 Yuv400，实得 {:?}", o.format()),
        }
    }

    /// 探针读数 = 文件存储原值（未位移未转换）+ 按格式取数位置正确：
    /// nv12 取 Y(x,y) + (x/2,y/2) 共享 U/V；bayer 取对齐 2×2 块 4 原值
    /// （bit_shift=4 时读出的是低 12bit 原值而非位移后的显示值）；帧寻址
    /// = k×frame_bytes
    #[test]
    fn probe_raw_pixel_按格式取存储原值() {
        let dir = std::env::temp_dir().join(format!(
            "rawdec_probe_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // ---- nv12：2 帧 4×4，第 1 帧 Y(3,2)=77、色度块 (1,1) U/V=(66,88) ----
        let (w, h) = (4u32, 4u32);
        let mk_nv12 = |yv: u8, u: u8, v: u8| {
            let (yp, cw) = ((w * h) as usize, (w / 2) as usize);
            let mut d = vec![0u8; yp + yp / 2];
            d[2 * w as usize + 3] = yv; // Y(3,2)
            let cc = 1 * cw + 1; // 色度坐标 (1,1)（覆盖 (3,2) 的 2×2 块）
            d[yp + cc] = u;
            d[yp + yp / 4 + cc] = v;
            d
        };
        let mut data = mk_nv12(11, 22, 33);
        data.extend(mk_nv12(77, 66, 88));
        let p = dir.join("t.nv12");
        std::fs::write(&p, &data).unwrap();
        let info = RawFrameInfo {
            w,
            h,
            pixfmt: "nv12".into(),
            fps: 10.0,
            bit_shift: 0,
            auto_bayer: false,
            frame_bytes: (w * h * 3 / 2) as u64,
            frame_count: 2,
            ..Default::default()
        };
        let src = ImageSource::File(p.clone());
        let uv = egui::vec2(3.0 / 4.0, 2.0 / 4.0);
        match probe_raw_pixel(&src, &info, 0, uv).unwrap() {
            RawProbe::Nv12 { y, u, v } => assert_eq!((y, u, v), (11, 22, 33), "第 0 帧"),
            o => panic!("应 Nv12，实际 {o:?}"),
        }
        match probe_raw_pixel(&src, &info, 1, uv).unwrap() {
            RawProbe::Nv12 { y, u, v } => {
                assert_eq!((y, u, v), (77, 66, 88), "第 1 帧帧寻址正确")
            }
            o => panic!("应 Nv12，实际 {o:?}"),
        }

        // ---- bayer_rggb16le + bit_shift=4：读存储原值（低 12bit）非显示值 ----
        // 4×2 图（frame_bytes=16B=8 样本），RGGB：行 0 = R G R G、行 1 = G B G B
        let raw16 = |v: u16| v.to_le_bytes();
        let mut d = Vec::new();
        for v in [100u16, 200, 101, 201, 300, 400, 301, 401] {
            d.extend(raw16(v));
        }
        let p = dir.join("t.raw");
        std::fs::write(&p, &d).unwrap();
        let info = RawFrameInfo {
            w: 4,
            h: 2,
            pixfmt: "bayer_rggb16le".into(),
            fps: 10.0,
            bit_shift: 4,
            auto_bayer: false,
            frame_bytes: 16,
            frame_count: 1,
            ..Default::default()
        };
        let src = ImageSource::File(p);
        // 采样 (3,1) → 对齐 2×2 块起点 (2,0)：行 0 [101,201]、行 1 [301,401]
        let uv = egui::vec2(3.0 / 4.0, 1.0 / 2.0);
        match probe_raw_pixel(&src, &info, 0, uv).unwrap() {
            RawProbe::Bayer {
                layout,
                block,
                bits,
            } => {
                assert_eq!(layout, "RGGB");
                assert_eq!(bits, 12, "bit_shift=4 → 有效位深 12");
                assert_eq!(block, [[101, 201], [301, 401]], "对齐块 4 个存储原值");
            }
            o => panic!("应 Bayer，实际 {o:?}"),
        }

        // 采样 (0,0)：块 = 前 4 个样本（未位移——bit_shift=4 不影响读数）
        let uv = egui::vec2(0.0, 0.0);
        match probe_raw_pixel(&src, &info, 0, uv).unwrap() {
            RawProbe::Bayer { block, .. } => assert_eq!(block, [[100, 200], [300, 400]]),
            o => panic!("应 Bayer，实际 {o:?}"),
        }

        // ---- gray16le：单点原值 ----
        let mut d = Vec::new();
        d.extend(raw16(1234));
        d.extend(raw16(5678));
        let p = dir.join("t.g16");
        std::fs::write(&p, &d).unwrap();
        let info = RawFrameInfo {
            w: 2,
            h: 1,
            pixfmt: "gray16le".into(),
            fps: 10.0,
            bit_shift: 0,
            auto_bayer: false,
            frame_bytes: 4,
            frame_count: 1,
            ..Default::default()
        };
        let src = ImageSource::File(p);
        match probe_raw_pixel(&src, &info, 0, egui::vec2(0.5, 0.0)).unwrap() {
            RawProbe::Gray { v, bits } => {
                assert_eq!((v, bits), (5678, 16));
            }
            o => panic!("应 Gray，实际 {o:?}"),
        }

        // ---- yuv420p：独立 UV 平面（V 平面紧跟 U 平面之后，区别于 nv12 交错）----
        // 4×2（frame_bytes=12B：Y 8B + U 2B + V 2B），Y(3,0)=77、U[1]=66、V[1]=88
        let mut d = vec![0u8; 12];
        d[3] = 77; // Y(3,0)
        d[8 + 1] = 66; // U 平面 (1,0)
        d[8 + 2 + 1] = 88; // V 平面 (1,0)
        let p = dir.join("t.yuv420");
        std::fs::write(&p, &d).unwrap();
        let info = RawFrameInfo {
            w: 4,
            h: 2,
            pixfmt: "yuv420p".into(),
            fps: 10.0,
            bit_shift: 0,
            auto_bayer: false,
            frame_bytes: 12,
            frame_count: 1,
            ..Default::default()
        };
        let src = ImageSource::File(p);
        // 采样 (3,0) → 色度 (1,0)：Y=77、U=66、V=88
        match probe_raw_pixel(&src, &info, 0, egui::vec2(3.0 / 4.0, 0.0)).unwrap() {
            RawProbe::Nv12 { y, u, v } => assert_eq!((y, u, v), (77, 66, 88)),
            o => panic!("应 Nv12（yuv420p 共用取样语义），实际 {o:?}"),
        }

        // ---- rgb24：单点 RGB 三分量（逐像素 3 字节，R,G,B 字节序）----
        // 2×1（frame_bytes=6B），像素 (1,0) = (10, 20, 30)
        let d = vec![0u8, 0, 0, 10, 20, 30];
        let p = dir.join("t.rgb");
        std::fs::write(&p, &d).unwrap();
        let info = RawFrameInfo {
            w: 2,
            h: 1,
            pixfmt: "rgb24".into(),
            fps: 10.0,
            bit_shift: 0,
            auto_bayer: false,
            frame_bytes: 6,
            frame_count: 1,
            ..Default::default()
        };
        let src = ImageSource::File(p);
        match probe_raw_pixel(&src, &info, 0, egui::vec2(0.75, 0.0)).unwrap() {
            RawProbe::Rgb { r, g, b } => assert_eq!((r, g, b), (10, 20, 30), "R,G,B 字节序"),
            o => panic!("应 Rgb，实际 {o:?}"),
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    /// yuv420p 软解：独立 UV 平面取样正确（4×2，Y/U/V 平面偏移与色度
    /// 半采样索引）；中性色无色偏（Y=128, U=V=128 → 灰）
    /// yuv420p / nv12 → Yuv420：独立 UV 平面 vs 交错 UV 拆分，取样语义相同
    #[test]
    fn pixel_data_from_frame_420两种布局() {
        // 4×2：Y 8B + U 2B + V 2B；U=[128,200]、V=[128,128]
        let info = RawFrameInfo {
            w: 4,
            h: 2,
            pixfmt: "yuv420p".into(),
            fps: 10.0,
            bit_shift: 0,
            auto_bayer: false,
            frame_bytes: 12,
            frame_count: 1,
            ..Default::default()
        };
        let mut d = vec![0u8; 12];
        d[2] = 255;
        d[8] = 128;
        d[9] = 200;
        d[10] = 128;
        d[11] = 128;
        let (px, fmt) = pixel_data_from_frame(&info, &d).unwrap();
        assert_eq!(fmt, crate::isp::PixelFormat::Yuv420);
        let yuv = match px {
            crate::isp::PixelData::Yuv420(y) => y,
            o => panic!("应 Yuv420，实得 {:?}", o.format()),
        };
        assert_eq!((yuv.u.w, yuv.u.h), (2, 1));
        assert_eq!(yuv.u.data, vec![128, 200], "yuv420p U 独立平面");
        assert_eq!(yuv.v.data, vec![128, 128]);
        // 数据不足
        assert!(pixel_data_from_frame(&info, &d[..11]).is_err());
        // nv12：同一字节流按交错解读 [U0 V0 U1 V1] = [128,200,128,128]
        // → U=[128,128]、V=[200,128]（偶位进 U、奇位进 V）
        let nv = RawFrameInfo { pixfmt: "nv12".into(), ..info };
        let (px, _) = pixel_data_from_frame(&nv, &d).unwrap();
        let yuv = match px {
            crate::isp::PixelData::Yuv420(y) => y,
            o => panic!("应 Yuv420，实得 {:?}", o.format()),
        };
        assert_eq!(yuv.u.data, vec![128, 128], "nv12 交错拆 U（偶位）");
        assert_eq!(yuv.v.data, vec![200, 128], "nv12 交错拆 V（奇位）");
        assert_eq!(yuv.y.data[2], 255);
    }

    /// rgb24 → Rgb8 零拷贝直通（R,G,B 字节序）
    #[test]
    fn pixel_data_from_frame_rgb24直通() {
        let info = RawFrameInfo {
            w: 2,
            h: 1,
            pixfmt: "rgb24".into(),
            fps: 10.0,
            bit_shift: 0,
            auto_bayer: false,
            frame_bytes: 6,
            frame_count: 1,
            ..Default::default()
        };
        let (px, fmt) = pixel_data_from_frame(&info, &[10, 20, 30, 1, 2, 3]).unwrap();
        assert_eq!(fmt, crate::isp::PixelFormat::Rgb8);
        match px {
            crate::isp::PixelData::Rgb8(r) => assert_eq!(r.data, vec![10, 20, 30, 1, 2, 3]),
            o => panic!("应 Rgb8，实得 {:?}", o.format()),
        }
        assert!(pixel_data_from_frame(&info, &[1, 2, 3]).is_err());
    }

    /// convert_frame 走 isp pipe（全关配置 = 仅结构站）：各格式 → ColorImage
    /// 中性灰零色偏、尺寸正确；bayer 12bit 低对齐 2000 → 125 灰
    #[test]
    fn convert_frame_四格式经pipe出灰() {
        let cfg = crate::isp::IspConfig::OFF;
        let mk = |pixfmt: &str, w: u32, h: u32, fb: u64| RawFrameInfo {
            w,
            h,
            pixfmt: pixfmt.into(),
            fps: 10.0,
            bit_shift: if pixfmt.contains("16le") { 4 } else { 0 },
            auto_bayer: false,
            frame_bytes: fb,
            frame_count: 1,
            ..Default::default()
        };
        // bayer_rggb16le 12bit：16×16 全 2000 → (125,125,125)（默认 [isp]：
        // BLC 不扣 / AWB 关 / 增益恒等，结构站直通）
        let d: Vec<u8> = vec![2000u16; 256].iter().flat_map(|v| v.to_le_bytes()).collect();
        let (img, native, _) = convert_frame(&mk("bayer_rggb16le", 16, 16, 512), &d, 0, &cfg).unwrap();
        assert_eq!(native, [16, 16]);
        assert_eq!(img.size, [16, 16]);
        assert!(img.pixels.iter().all(|p| p.to_array() == [125, 125, 125, 255]));
        // nv12 2×2 中性灰 → 128
        let d = vec![128u8; 6];
        let (img, _, _) = convert_frame(&mk("nv12", 2, 2, 6), &d, 0, &cfg).unwrap();
        assert!(img.pixels.iter().all(|p| p.to_array() == [128, 128, 128, 255]));
        // yuv420p 4×2：(2,0) Y=255 U=200 V=128 → 白偏蓝（与旧 yuv420p_to_rgb 断言一致）
        let mut d = vec![0u8; 12];
        d[2] = 255;
        d[9] = 200;
        d[10] = 128;
        d[11] = 128;
        let (img, _, _) = convert_frame(&mk("yuv420p", 4, 2, 12), &d, 0, &cfg).unwrap();
        let p = img.pixels[2].to_array();
        assert!(p[0] >= 254 && (225..=235).contains(&p[1]) && p[2] >= 254, "(2,0) 应白偏蓝: {p:?}");
        // gray16le 12bit 低对齐（mk 对 16le 设 bit_shift=4）：0x0ABC << 4 >> 8 = 0xAB
        // （修 §23.4 指出的旧路径 shift 丢失：同文件 mpv/软解两侧显示一致）
        let d = 0x0ABCu16.to_le_bytes().to_vec();
        let (img, _, _) = convert_frame(&mk("gray16le", 1, 1, 2), &d, 0, &cfg).unwrap();
        assert_eq!(img.pixels[0].to_array(), [0xAB, 0xAB, 0xAB, 255]);
        // contrast LUT 经 pipe 末端 contrast 站生效（n=1 增强对比：128 锚点不动）
        let d = vec![128u8; 6];
        let (img, _, _) = convert_frame(&mk("nv12", 2, 2, 6), &d, 1, &cfg).unwrap();
        assert!(img.pixels.iter().all(|p| p.to_array()[1] == 128), "锚点 128 不动");
    }

    /// 冒烟（决议 #35 上下车模型）：末端重放与整解逐位一致 + checkpoint 跨
    /// contrast 复用——同一 checkpoint 重放不同 contrast，产物互异且各自与
    /// 整解一致（上游段不随 contrast 重跑，纯函数前提保证确定性）
    #[test]
    fn checkpoint_末端重放与整解一致且跨contrast复用() {
        let cfg = crate::isp::IspConfig::OFF;
        let info = RawFrameInfo {
            w: 4,
            h: 4,
            pixfmt: "nv12".into(),
            fps: 10.0,
            bit_shift: 0,
            auto_bayer: false,
            frame_bytes: 24,
            frame_count: 1,
            ..Default::default()
        };
        // 4×4 nv12（Y 16B + UV 8B = 24B）：Y 渐变灰阶、UV 中性
        let mut d = vec![0u8; 24];
        for (i, b) in d.iter_mut().take(16).enumerate() {
            *b = (i * 16) as u8;
        }
        for b in &mut d[16..] {
            *b = 128;
        }
        // 整解 vs 上游段+末端重放：同 contrast 逐位一致
        let (img_full, _, _) = convert_frame(&info, &d, 2, &cfg).unwrap();
        let cp = decode_checkpoint(&info, &d, &cfg).unwrap();
        let (img_re, hist_re) = replay_contrast(&cp, 2).unwrap();
        assert_eq!(img_full.size, img_re.size);
        assert_eq!(img_full.pixels, img_re.pixels, "重放应与整解逐位一致");
        assert!(
            hist_re.ch.iter().flatten().all(|&v| v <= 16),
            "4×4 直方图计数不越界"
        );
        // 跨 contrast 复用：同一 checkpoint 重放 n=6，与整解 n=6 一致且互异
        let (img_full6, _, _) = convert_frame(&info, &d, 6, &cfg).unwrap();
        let (img_re6, _) = replay_contrast(&cp, 6).unwrap();
        assert_eq!(img_full6.pixels, img_re6.pixels, "重放 n=6 与整解一致");
        assert_ne!(img_re.pixels, img_re6.pixels, "不同 contrast 产物应互异");
    }

    #[test]
    fn raw_frame_info_帧数与软解判定() {
        let rl = RawLoad {
            w: 1920,
            h: 1080,
            pixfmt: "nv12".into(),
            fps: 25.0,
            bit_shift: 0,
            auto_bayer: false,
        };
        let size = 1920 * 1080 * 3 / 2 * 100;
        let info = raw_frame_info(&rl, size).unwrap();
        assert_eq!(info.frame_bytes, (1920 * 1080 * 3 / 2) as u64);
        assert_eq!(info.frame_count, 100);
        assert!(!info.to_raw_load().auto_bayer);
        // yuv420p 在软解支持名单内（独立 UV 平面，见 yuv420p_to_rgb）
        let rl2 = RawLoad {
            pixfmt: "yuv420p".into(),
            ..rl.clone()
        };
        let info2 = raw_frame_info(&rl2, size).unwrap();
        assert_eq!(info2.frame_bytes, (1920 * 1080 * 12 / 8) as u64);
        // 真正不在名单的格式 → RawErr
        let rl3 = RawLoad {
            pixfmt: "yuv444p".into(),
            ..rl
        };
        assert!(raw_frame_info(&rl3, size).is_err());
    }

    /// 路由判定矩阵（§23.7，决议 #27）：`raw_pipe` 总开关 × 格式软解支持
    /// × `raw_max_pixels` 阈值边界（恰等于上限 = 放行；超 1 像素 = 回 mpv）
    #[test]
    fn raw_soft_route_路由矩阵() {
        let mut cfg = Config::default();
        let mk = |pixfmt: &str, w: u32, h: u32, auto: bool| RawLoad {
            w,
            h,
            pixfmt: pixfmt.into(),
            fps: 25.0,
            bit_shift: 0,
            auto_bayer: auto,
        };
        // 默认：raw_pipe=true，上限 24M
        assert!(cfg.isp.raw_pipe);
        // 三入口全放行：bayer / nv12 / gray
        assert!(raw_soft_route(&cfg, &mk("bayer_auto16le", 4000, 3000, true)));
        assert!(raw_soft_route(&cfg, &mk("nv12", 1920, 1080, false)));
        assert!(raw_soft_route(&cfg, &mk("gray", 7680, 3120, false)));
        // 总开关关：全部回 mpv（ISP on/off 对比总闸）
        cfg.isp.raw_pipe = false;
        assert!(!raw_soft_route(&cfg, &mk("bayer_auto16le", 4000, 3000, true)));
        assert!(!raw_soft_route(&cfg, &mk("nv12", 1920, 1080, false)));
        cfg.isp.raw_pipe = true;
        // 不支持软解的格式（yuv444p / bayer_rggb8）：回 mpv
        assert!(!raw_soft_route(&cfg, &mk("yuv444p", 1920, 1080, false)));
        assert!(!raw_soft_route(&cfg, &mk("bayer_rggb8", 1920, 1080, false)));
        // 阈值边界：6000×4000 = 24,000,000 恰等于上限 → 放行；6001×4000 超 → 回 mpv
        assert!(raw_soft_route(&cfg, &mk("bayer_auto16le", 6000, 4000, true)));
        assert!(!raw_soft_route(&cfg, &mk("bayer_auto16le", 6001, 4000, true)));
        // 阈值可调：调大后同一文件放行
        cfg.isp.raw_max_pixels = 25_000_000;
        assert!(raw_soft_route(&cfg, &mk("bayer_auto16le", 6001, 4000, true)));
        // 调小到 0：全部回 mpv
        cfg.isp.raw_max_pixels = 0;
        assert!(!raw_soft_route(&cfg, &mk("gray", 1, 1, false)));
    }

    fn test_sched() -> Arc<crate::iosched::IoScheduler> {
        crate::iosched::IoScheduler::new(&crate::config::IoConfig::default())
    }

    /// retain 剔除在途占位：新模型无记账（读毕即释放读线程），剔除只清
    /// pending 占位，已剔除请求的迟到回执按占位校验丢弃（取消语义）。
    /// 帧服务与直方图服务同口径
    #[test]
    fn retain_剔除在途占位() {
        let mut svc = RawFrameService::new(egui::Context::default(), test_sched());
        // 直塞 pending 模拟在途（worker 卡死读段场景：回执不会到来）
        let now = Instant::now();
        svc.pending.insert(
            ((9, 0), 3, 0),
            RawPend { at: now, decode_at: None, gen: 1, token: 1, isp_hash: 0 },
        );
        // 窗口内保留：条目不动
        svc.retain(&[(9, 0)]);
        assert!(svc.pending.contains_key(&((9, 0), 3, 0)), "窗口内条目不得误剔除");
        // 栏关闭：占位清掉（迟到回执将被丢弃）
        svc.retain(&[]);
        assert!(!svc.pending.contains_key(&((9, 0), 3, 0)), "在途占位必须随 retain 清掉");
    }

}
