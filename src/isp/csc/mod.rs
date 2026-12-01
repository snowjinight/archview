//! 色彩空间转换（每变换一文件，架构设计 §23.2）。
//! 本期（阶段 0）：RGB8 ↔ YUV444 无损定点对。阶段 1 补 up420_to_444 /
//! up400_to_444（Yuv420 / Yuv400 入口）。

pub mod rgb8_to_yuv444;
pub mod yuv444_to_rgb8;
