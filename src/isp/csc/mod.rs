//! 色彩空间转换（每变换一文件，架构设计 §23.2）。
//!
//! - RGB8 ↔ YUV444 无损定点对（阶段 0）；
//! - up420_to_444 / up400_to_444（阶段 1）：Yuv420 / Yuv400 入口的结构站，
//!   转进 Yuv444 域后与 Rgb8 入口共用 denoise / sharpen。

pub mod rgb8_to_yuv444;
pub mod up400_to_444;
pub mod up420_to_444;
pub mod yuv444_to_rgb8;
