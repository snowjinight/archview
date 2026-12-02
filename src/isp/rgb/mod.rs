//! Rgb8 输入算法目录（架构设计 §23.2）：ccm / gamma / resize / antiring / contrast。
//! 每站自带 config struct（`[isp.ccm]` 等）；resize 的倍率/封顶与 contrast
//! 的 LUT 是运行期调用上下文（经 [`Frame`] 注入），不是 config 参数。

pub mod antiring;
pub mod ccm;
pub mod contrast;
pub mod gamma;
pub mod resize;
