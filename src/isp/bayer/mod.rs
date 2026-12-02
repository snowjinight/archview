//! Bayer16 输入算法目录（架构设计 §23.2）：黑电平 → 自动白平衡 → 白平衡
//! 校正 → 去马赛克（pipe 拓扑序）。一文件 = 一个 Stage 实现 + 它专属的
//! config struct，demosaic 内核按算法各一文件（`demosaic_bilinear.rs` /
//! `demosaic_gradient.rs`）。
//!
//! - **四站都是 isp 层标准算法模块**（用户决议 2026-12-02）：config 在
//!   `[isp.blc]` / `[isp.awb]` / `[isp.wbc]` / `[isp.demosaic]` 全局节（与
//!   `[isp.denoise]` 平级），build 期 `bypass` 过滤（决议 #28 同款）。
//!   **与 `[[raw.demux]]` 预设无关**——预设只管容器解析（pixfmt / 宽高 /
//!   fps / bit_shift），不承载任何算法参数；
//! - BLC 只信手动 + INFO 报估计推荐；AWB 开时接管 WBC 的 rgain/bgain
//!   （AWB 登记则 WBC 强制登记——边车要有消费者）；
//! - demosaic `bypass = true` 时 build 报错（Bayer16 入口不插值无法出
//!   Rgb8），对照效果切 `algo`。

pub mod awb;
pub mod black_level;
pub mod demosaic;
pub mod demosaic_bilinear;
pub mod demosaic_gradient;
pub mod wbc;

pub use awb::{Awb, AwbConfig};
pub use black_level::{BlackLevel, BlackLevelConfig};
pub use demosaic::{Demosaic, DemosaicConfig};
pub use wbc::{Wbc, WbcConfig};
