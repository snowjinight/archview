//! Yuv444 输入算法目录（架构设计 §23.2）：全部只改 Y 平面（8bit 亮度视图，
//! 经 `Yuv444::luma8` / `set_luma8` 读写，余数保留），U/V 直通。对 Gray / RGB
//! 来源的 Y 一视同仁（§23.3.1）。
//!
//! 本期：denoise_guided / denoise_bilateral（`[isp.denoise].algo` 二选一，
//! 共用 `DenoiseConfig`）、sharpen（自带 `SharpenConfig`）。色度降噪（后续）
//! 归 yuv420/ 目录。

pub mod denoise_bilateral;
pub mod denoise_guided;
pub mod sharpen;
