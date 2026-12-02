//! Bayer16 输入算法目录（架构设计 §23.2）：去马赛克。
//! black_level / wb 站阶段 3 接入（用户决议：本阶段只做 demosaic）。
//!
//! 一文件 = 一个 Stage 实现（`demosaic.rs`），内核按算法各一文件
//! （`demosaic_bilinear.rs` / `demosaic_gradient.rs`），站按预设级参数
//! `RawIspParams::demosaic` 分派。

pub mod demosaic;
pub mod demosaic_bilinear;
pub mod demosaic_gradient;

pub use demosaic::Demosaic;
