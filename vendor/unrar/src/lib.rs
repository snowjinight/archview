#![doc = include_str!("../README.md")]
#![warn(missing_docs)]

// archview 本地补丁：unrar_sys 的 pathfn/system/crypt/extinfo 依赖 advapi32
// （注册表 / 令牌 / CryptGenRandom），但 crate 自身未声明链接库——独立测试
// 与任何不带 windows-sys 的下游都会 LNK2019。主项目靠 windows-sys 间接带入，
// 这里显式声明消除对下游的隐式依赖
#[cfg(windows)]
#[link(name = "advapi32")]
extern "C" {}

pub use archive::Archive;
use unrar_sys as native;
mod archive;
pub mod error;
mod pathed;
mod open_archive;
pub use error::UnrarResult;
pub use open_archive::{
    CursorBeforeFile, CursorBeforeHeader, FileHeader, List, ListSplit, OpenArchive, Process,
    VolumeInfo,
};
