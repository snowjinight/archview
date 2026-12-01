//! isp 平面类型（架构设计 §23.3.4）：五种像素格式各一个结构体，`PixelData`
//! 枚举是 pipe 站之间的流通货币。纯数据，无算法。
//!
//! - `Plane<T>`：带 stride 的单通道平面（本期算法全部按 stride == w 紧凑
//!   布局使用，stride 字段为后续对齐/SIMD 预留）；
//! - `Yuv444` 三平面存 **BT.601 整数矩阵的未缩放原积**（csc 正变换无除法
//!   无舍位，§23.3.2 无损中转——"测试即规格"的定点实现）：
//!   `n_y = 299R+587G+114B ∈ 0..255000`（u32）、`n_u = −169R−331G+500B`、
//!   `n_v = 500R−419G−81B ∈ −127500..127500`（i32）。算法读 Y 的 8bit 亮度
//!   = `(n_y+500)/1000`（与旧 luma_plane 同舍入），写回 = `n_y += Δ·1000`
//!   （余数保留）——逆变换按伴随矩阵解线性方程组，Δ 为整数的像素 RGB
//!   精确 = 原值 + Δ，Δ=0 像素逐位无损（见 csc 模块单测）；

/// 单通道平面：w×h 像素，stride ≥ w（本期恒 == w）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plane<T> {
    pub w: u32,
    pub h: u32,
    pub stride: u32,
    pub data: Vec<T>,
}

impl<T> Plane<T> {
    pub fn new(w: u32, h: u32, data: Vec<T>) -> Self {
        debug_assert_eq!(data.len(), w as usize * h as usize);
        Self { w, h, stride: w, data }
    }
}

impl Plane<u8> {
    /// 逐像素索引
    #[inline(always)]
    pub fn get(&self, x: usize, y: usize) -> u8 {
        self.data[y * self.stride as usize + x]
    }
}

/// CFA 排列（2×2 块左上/右上/左下/右下的通道分布）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cfa {
    Rggb,
    Bggr,
    Grbg,
    Gbrg,
}

/// Bayer 单平面 16bit 容器（raw dump 入口）：`bits` = 有效位深（容器 16 −
/// bit_shift），`data` 保持**存储原值**（未位移），位深归一在 demosaic 站
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bayer16 {
    pub w: u32,
    pub h: u32,
    pub layout: Cfa,
    pub bits: u32,
    pub data: Plane<u16>,
}

/// RGB888 紧凑交织（R,G,B 字节序，与 image crate / egui::Color32::from_rgb 同序）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rgb8 {
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

impl Rgb8 {
    pub fn new(w: u32, h: u32, data: Vec<u8>) -> Self {
        debug_assert_eq!(data.len(), w as usize * h as usize * 3);
        Self { w, h, data }
    }

    #[inline(always)]
    pub fn px(&self, i: usize) -> [u8; 3] {
        let b = &self.data[i * 3..i * 3 + 3];
        [b[0], b[1], b[2]]
    }

    #[inline(always)]
    pub fn px_mut(&mut self, i: usize) -> &mut [u8] {
        &mut self.data[i * 3..i * 3 + 3]
    }
}

/// YUV444：三平面存 BT.601 整数矩阵未缩放原积（见模块文档）。y 为 u32
/// （0..255000），u/v 为 i32（−127500..127500）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Yuv444 {
    pub w: u32,
    pub h: u32,
    pub y: Plane<u32>,
    pub u: Plane<i32>,
    pub v: Plane<i32>,
}

impl Yuv444 {
    /// 8bit 亮度视图（算法读）：`(n_y + 500) / 1000`，与旧 `luma_plane`
    /// 的四舍五入一致。长度 = w×h
    pub fn luma8(&self) -> Vec<u8> {
        self.y
            .data
            .iter()
            .map(|&n| ((n + 500) / 1000) as u8)
            .collect()
    }

    /// 按 8bit 亮度写回（算法写）：逐像素 Δ = new − old，`n_y += Δ·1000`
    /// （余数保留——Δ=0 像素逐位不变）
    pub fn set_luma8(&mut self, new: &[u8]) {
        debug_assert_eq!(new.len(), self.y.data.len());
        for (n, &v) in self.y.data.iter_mut().zip(new) {
            let old = ((*n + 500) / 1000) as u8;
            // Δ ∈ −255..255；n_y − 255000 下界 0、上界 255000 不会越 i32
            *n = (*n as i32 + (i32::from(v) - i32::from(old)) * 1000).max(0) as u32;
        }
    }
}

/// YUV420：Y 全尺寸 + U/V 半尺寸（nv12 / yuv420p dump 入口）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Yuv420 {
    pub w: u32,
    pub h: u32,
    pub y: Plane<u8>,
    pub u: Plane<u8>,
    pub v: Plane<u8>,
}

/// YUV400：纯灰度单平面（gray / gray16le dump 入口；Yuv444 的 U=V=128 子集）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Yuv400 {
    pub w: u32,
    pub h: u32,
    pub y: Plane<u8>,
}

/// 像素格式（pipe 组装时按此匹配前级 output == 后级 input）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    Bayer16,
    Rgb8,
    Yuv444,
    Yuv420,
    Yuv400,
}

/// 像素容器：pipe 站之间流转的数据（某一时刻只承载一种格式）
pub enum PixelData {
    Bayer16(Bayer16),
    Rgb8(Rgb8),
    Yuv444(Yuv444),
    Yuv420(Yuv420),
    Yuv400(Yuv400),
}

impl PixelData {
    pub fn format(&self) -> PixelFormat {
        match self {
            PixelData::Bayer16(_) => PixelFormat::Bayer16,
            PixelData::Rgb8(_) => PixelFormat::Rgb8,
            PixelData::Yuv444(_) => PixelFormat::Yuv444,
            PixelData::Yuv420(_) => PixelFormat::Yuv420,
            PixelData::Yuv400(_) => PixelFormat::Yuv400,
        }
    }

    pub fn size(&self) -> (u32, u32) {
        match self {
            PixelData::Bayer16(p) => (p.w, p.h),
            PixelData::Rgb8(p) => (p.w, p.h),
            PixelData::Yuv444(p) => (p.w, p.h),
            PixelData::Yuv420(p) => (p.w, p.h),
            PixelData::Yuv400(p) => (p.w, p.h),
        }
    }

    pub fn into_rgb8(self) -> Result<Rgb8, String> {
        match self {
            PixelData::Rgb8(p) => Ok(p),
            other => Err(format!(
                "pipe 出口格式不符：期望 Rgb8，实得 {:?}",
                other.format()
            )),
        }
    }

    pub fn into_yuv444(self) -> Result<Yuv444, String> {
        match self {
            PixelData::Yuv444(p) => Ok(p),
            other => Err(format!(
                "pipe 出口格式不符：期望 Yuv444，实得 {:?}",
                other.format()
            )),
        }
    }
}
