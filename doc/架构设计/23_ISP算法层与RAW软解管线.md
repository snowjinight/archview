# 23. ISP 算法层与 RAW/YUV 软解管线

> 状态：**设计定稿（2026-12-01 讨论定案，决议 #1~#28；2026-12-02 追加
> #29~#35）；阶段 0 / 1 / 2 已实施，阶段 3 的 ① demosaic 配置 ④ BLC/AWB/WBC
> ⑤ pipe 日志 ⑥ config 归属修正（Bayer 域四站归 `[isp.*]`）已实施、② 外部
> CFA 算法接入被梯度内核取代、③ encode 接入按需未做**（实施状态见 23.11）。
> 2026-12-02 追加落地：`[isp.blc] auto_blc`（#33）、`rgb::gamma` 站（#34）。本节
> 回答三个问题：raw 软解像素算法放哪、
> 什么时候绕开 mpv 走软解、imgview 的观感增强链如何与 raw 共享一份算法实现。
> 前置阅读：[§13.6](13_渲染架构迁移.md)（RAW 媒体链路）、[§13.4](13_渲染架构迁移.md)
> （图片纹理浏览器 + 观感增强链）、[§16](16_多图对比视图.md)（raw 软解入栏）。

## 23.1 动机与边界

### 现状

raw dump 有三条消费链路，像素所在的域各不相同：

| 链路 | 像素位置 | 位深处理 | 能否插算法 |
|---|---|---|---|
| mpv rawvideo demuxer（单图/视频态，[§13.6](13_渲染架构迁移.md)） | ffmpeg 内部（GPU） | bayer16→RGB 写死 `>>8`；低对齐数据靠流层 `bit_shift` 左移补救 | 否 |
| `rawdec::convert_frame`（对比视图软解 + 直方图） | CPU `Vec<u8>` | 转换器内 `>>8` | 是，但无插入点 |
| encode 引擎（[§15](15_encode引擎.md)） | mpv 原样 rawvideo → 编码器 | 同 mpv | 否 |

`convert_frame` 的结构是 `shift_u16_le → {格式 match → RGB8} → contrast LUT → Histogram`，
其中 `bayer16le_to_rgb` 一步到位出 RGB8：位深归一、去马赛克、色彩变换压在
一个函数里，中间没有可插入点；nv12 / yuv420p 同样一步到 RGB8。想对 raw 做
任何图像处理（黑电平、白平衡、Y 域锐化、色度降噪…），目前没有落点。

另一边，imgview 的观感增强链（[§13.4](13_渲染架构迁移.md)：降噪 / unsharp /
白边抑制 / antiring）已经是**按域隔离的纯函数**（Y 平面单通道算法 → RGB 域
回写），但散在 `imgview.rs` 内，以 `image::GrayImage` / `RgbaImage` 为载体，
rawdec 无法复用。

### 目标

1. **rawdec 退为纯输入源**：只负责"从容器/文件取出一帧的原始采样 + 布局
   元数据"，不做任何像素运算（含位深归一）；
2. **算法层独立、按输入像素格式分目录**：`bayer` / `yuv444` / `rgb` / `yuv420`
   各自成模块，每个算法只声明一种输入格式；pipe 任意进任意出、每站独立 bypass；
3. **算法启用时 raw 走软解**：config 中为某预设启用了任何像素算法 ⇒ 该类文件
   不再走 mpv，走软解纹理路径；
4. **imgview 与 raw 共享同一份算法实现**：锐化 / 降噪 / antiring 只有一份代码，
   两条链路调用同一函数。

### 非目标（本节不做）

- 不做**用户可重排**的管线顺序 / 插件注册机制——站之间有硬依赖（见 23.3.3
  固定拓扑）；但 `Stage` trait + 任意 entry/exit + 每站独立 bypass **是**本方案
  的核心（用户决议：pipe 概念是灵活性前提）；
- 不做 16bit 全链路（HDR / tone mapping）：demosaic 直接输出 Rgb8 进 RGB 域
  （用户提供的 CFA 算法即以此签名为准），与现有 imgview 链路对齐；16bit 只
  存在于 Bayer16 入口平面；
- 不改 mpv 路径与 encode 引擎（它们继续吃 ffmpeg 的 `>>8`，`bit_shift` 继续
  服务于它们）。

## 23.2 分层与模块边界

```mermaid
flowchart LR
    subgraph src["src/"]
        direction TB
        rawdec["rawdec.rs<br/>（输入源）<br/>预设校验 · 帧寻址 · CFA 探测<br/>→ PixelData"]
        isp["isp/<br/>（算法层：无 IO、无 UI、无 config 依赖）<br/>Stage trait · build_pipe"]
        imgview["imgview.rs<br/>（图片服务：解码调度 · LRU · 看门狗）"]
        ui["ui/compare.rs · extract.rs<br/>（消费者：路由 · 参数注入 · 帧游标）"]
    end
    rawdec -->|"PixelData::Bayer16 / Yuv420 / Rgb8"| isp
    imgview -->|"PixelData::Rgb8（entry）"| isp
    isp -->|"ColorImage + Histogram"| imgview
    ui --> imgview
```

| 模块 | 职责 | 依赖 |
|---|---|---|
| `rawdec.rs` | 预设解析 / 整除校验 / 文件名兜底 / CFA 探测 / `read_frame_bytes` / 探针 / 服务状态机 | config、vfs、iosched |
| `isp/` | 全部像素算法。**纯函数**：输入平面 + 参数，输出平面。不读文件、不读 config、不依赖 egui（`ColorImage` 转换放 imgview 侧） | 仅内部 `Plane<T>` |
| `imgview.rs` | 解码调度 / 两档纹理 / LRU / 看门狗 / 预取；从 config 组装 `IspConfig`；调用 isp | config、isp、iosched |
| `ui/` | 路由决策（走 mpv 还是软解）、per-file 参数注入、帧游标驱动 | — |

**算法层目录结构**（按**输入格式**分目录，不按"域"分——见 23.3）：

```text
isp/
  mod.rs        PixelFormat / PixelData / IspConfig + DemosaicAlgo / DenoiseAlgo + build_pipe（站序列组装）
  plane.rs      平面类型：Bayer16 / Rgb8 / Yuv444 / Yuv420 / Yuv400 + Cfa（四排列，px_type 与
                bayer_mode^pos 约定等价）+ PxType（Gr/R/B/Gb）+ 桥接 image crate 的转换
  csc/          色彩空间转换（每变换一文件）
    rgb8_to_yuv444.rs    无损正变换（23.3.2 方案 A）
    yuv444_to_rgb8.rs    无损逆变换
    up420_to_444.rs      色度上采样（Yuv420 → Yuv444，有损方向；MPEG-2 type-1 位置双线性）
    up400_to_444.rs      Yuv400 → Yuv444（U=V=128 填充，无损；gray16le 位深归一在此）
  bayer/        Bayer16 输入（pipe 拓扑序）
    black_level.rs       黑电平站 BLC + BlackLevelConfig（[isp.blc]）：手动扣减；默认不扣，INFO 报 1% 分位估计供推荐；`auto_blc` 用估计覆盖手动（23.6.3）
    awb.rs               自动白平衡站 + AwbConfig（[isp.awb]）：灰世界逐帧 rgain/bgain，开时接管 WBC（不改像素，产边车）
    wbc.rs               白平衡校正站 + WbcConfig（[isp.wbc]）：R 位 × rgain、B 位 × bgain（Q16 定点）
    demosaic.rs          去马赛克站 + DemosaicConfig（[isp.demosaic]，按 algo 分派内核；位深归一并入）
    demosaic_bilinear.rs 内核：双线性（占位 / 对照）
    demosaic_gradient.rs 内核：梯度导向（ICIP 2010 定点移植，默认）
  yuv444/       Yuv444 输入——全部只改目标平面（默认 Y），其余平面直通
    denoise_guided.rs
    denoise_bilateral.rs
    sharpen.rs
  rgb/          Rgb8 输入
    contrast.rs
    antiring.rs
    resize.rs
    ccm.rs
    gamma.rs              gamma 亮度调节 + GammaConfig（[isp.gamma]）：RGB 域中间调搬移，γ=1 不登记（23.6.4）
  yuv420/       Yuv420 输入：色度降噪（后续）；Y 平面算法经 Yuv444 适配层复用 yuv444/
```

**文件粒度约定**（用户决议 2026-12-01）：**每个算法一个 rs 文件**，按输入格式
分目录；一个文件 = 一个 Stage 实现，站名即文件名。新增算法 = 新增一个文件 +
在 `build_pipe` 拓扑表登记一行，不动其他文件。

**依赖方向不变量**：`isp` 不依赖 `config` / `egui` / `imgview` / `rawdec`。
参数以 `IspConfig` 值传入，由 imgview 从 config 组装一次。算法层可以在没有 UI
的测试里直接跑；encode 引擎未来接入也零改动。

## 23.3 算法层的 pipe 模型

### 23.3.1 五种输入格式，一个 pipe

算法不按"域"分类，按**输入像素格式**分类。isp 层认识五种像素格式：

| 格式 | 来源 | 平面构成 | 可无损转到 |
|---|---|---|---|
| `Bayer16` | raw dump（CFA 排列 + 有效位深） | 单平面 u16 | 仅经 demosaic → `Rgb8`（有损：插值 + 位深归一） |
| `Rgb8` | demosaic 输出、image crate 解码、rgb24 dump | 三通道交织 | `Yuv444`（**无损**，23.3.2） |
| `Yuv444` | RGB 经 CSC；Yuv420/Yuv400 经入口转换 | Y / U / V 三平面同尺寸 | `Rgb8`（**无损**） |
| `Yuv420` | nv12 / yuv420p dump | Y 全尺寸 + U/V 半尺寸 | `Yuv444`（有损方向不可逆：色度已丢） |
| `Yuv400` | gray / gray16le dump（纯灰度，Y 通道 8bit） | 单平面 Y | `Yuv444`（**无损**：U=V=128 填充；逆变换 R=G=B=Y 精确） |

**Gray 与 luma 都是 Yuv444 的子集**：Gray = `Yuv444 { U=V=128 }`；imgview 的"Y 平面"
= `Yuv444` 的 Y 通道。所以 `bilateral` / `guided` / `unsharp` 不需要"luma 域"概念
——它们是 **Yuv444 输入、只改 Y 平面、输出 Yuv444** 的算法，对 Gray 和 RGB 来的
Y 一视同仁。

**pipe 语义**：

```rust
pub trait Stage: Send + Sync {
    fn name(&self) -> &'static str;
    /// 本站消费的像素格式（pipe 组装时按此匹配前级输出）
    fn input(&self) -> PixelFormat;
    /// 本站产出的像素格式（通常 = input；csc / demosaic 是例外）
    fn output(&self) -> PixelFormat;
    /// **build 期** bypass：仅看 config（参数关闭 / 该档位不适用）→ 不登记进 pipe
    fn bypass(&self, cfg: &IspConfig, tier: Tier) -> bool;
    /// **run 期** skip：前级数据缺失即直通（数据依赖，非开关联动）
    fn skip(&self, frame: &Frame) -> bool { false }
    /// 原地改写帧上下文（全链路零站间拷贝，格式切换时整块替换 frame.px）
    fn run(&self, frame: &mut Frame, cfg: &IspConfig) -> Result<(), String>;
}
pub enum PixelData {
    Bayer16(Bayer16), Rgb8(Rgb8), Yuv444(Yuv444), Yuv420(Yuv420), Yuv400(Yuv400),
}
```

**帧上下文 [`Frame`] = 管道里的水**（阶段 0 落地）：像素 `px: PixelData` +
站间边车（`shoot_mask`：sharpen 产出 → antiring 消费；`pre_resize`：resize
产出 → antiring 消费）+ 调用上下文（`resize: Option<ResizeSpec>`：屏幕 DPI ×
档位倍率 / 尺寸封顶 / 像素预算，imgview 按档位组装；`contrast_lut`：W/S 快捷键
per-file LUT）。站签名 `run(&mut Frame)` **原地改写**，站间零拷贝。

- **前级输出 = 后级输入**：pipe 是 `Vec<Box<dyn Stage>>` 顺序执行，组装时校验
  相邻站的 `output == input`（编译期不保证，运行时 debug_assert；实际由
  `build_pipe(entry: PixelFormat, exit: PixelFormat, params)` 按固定拓扑生成，
  见 23.3.3）；
- **任意进、任意出**：调用方指定 entry 格式和 exit 格式，pipe 只包含两者之间
  路径上的站。raw bayer 从 `Bayer16` 进，imgview 从 `Rgb8` 进，直方图从 `Yuv444`
  出，显示从 `Rgb8` 出；
- **每站独立 bypass**：参数关闭或输入不适用即跳过，零开销。唯一联动：
  `antiring` 依赖 `sharpen` 产出的 shoot 掩码（现有设计），sharpen 关则 antiring
  无掩码直通——这是数据依赖不是开关联动，在 `rgb::antiring` 的 `bypass` 里
  读前级掩码是否存在。

### 23.3.2 无损 RGB8 ↔ YUV444（pipe 可信中转的前提）

imgview 的放大链要在 `Yuv444` 里只动 Y，然后**无损**回到 RGB——如果往返有
取整损失，每过一次 pipe 画面就漂一次，"从中间进"就不可信。现有两套系数
（`luma_plane` 整数正变换有取整、`nv12_to_rgb` 浮点逆变换）**不互逆**，不能
直接复用。

定义（BT.601 full-range，8bit）：

```text
正变换（RGB → YUV）:   Y = ( 299·R + 587·G + 114·B) / 1000                （整数除，舍位丢失）
                       U = Cb − 128, V = Cr − 128                           （有符号，范围 −128..127）
逆变换（YUV → RGB）:   R = Y + 1.402·V
                       G = Y − 0.344136·U − 0.714136·V
                       B = Y + 1.772·U
```

整数正变换不可逆的根源是 `/1000` 的舍位。**改为可逆整数变换**（YUV 使用
16bit 中间精度或定点 8.8）即可往返无损：

| 方案 | 做法 | 往返 | 成本 |
|---|---|---|---|
| **A. 定点 8bit + 带余数**（推荐） | 正变换保留除法余数 `rem ∈ 0..999`，与 Y 一起存储（Y 平面 u16：高 8 位 Y、低 10 位余数）；逆变换用余数精确还原 | 无损 | Y 平面 u16（内存 ×2），算法只读高 8 位 |
| B. 浮点 f32 平面 | Yuv444 三平面全 f32 | 无损（f32 精度足够） | 内存 ×4，luma 算法需 f32 变体 |
| C. 接受 ±1 损失 | 现有整数正变换 + 浮点逆变换 | ±1 级 | 零改动 |

**推荐 A**：luma 算法读 Y 的高 8 位（与现有 8bit 语义完全一致，`shoot_v`、
strength 量纲不变），写回时只改高 8 位、保留余数——**算法改了 Y 值后，余数
对应的是旧 Y，逆变换用新 Y + 旧余数**，这不影响无损性：余数只用于把"被算法
改过的 Y"还原成 RGB，改过的 Y 本身就是新值，RGB 侧按新 Y 重建即可。真正需要
无损的是"Y 没被改的像素"（算法 bypass 或 Δ=0），这些像素余数与 Y 配对原样
往返。方案 A 对 U/V 同理（U/V 范围 −128..127 整数已精确，无需余数——U/V 由
整数矩阵直接得出，正变换时无除法）。

> 这段是设计意图，具体定点格式（余数位宽、U/V 的舍入）在阶段 0 实现时以
> `rgb8 → yuv444 → rgb8` 逐像素相等的单测钉死，测试即规格。

### 23.3.3 pipe 拓扑（固定，不开放配置）

虽然每站可独立 bypass，但**站的顺序是固定的**——没有需求支持用户重排：

```text
Bayer16 ─→ [black_level] ─→ [awb] ─→ [wbc] ─→ [demosaic] ─→ Rgb8
                                                           │
Yuv420 ─→ [chroma_denoise] ─→ [up420→444] ──────────────→ Yuv444
                                                           │
Yuv400 ─→ [up400→444（U=V=128 填充）] ──────────────────→ Yuv444
                                                           │
Rgb8 ─→ [csc: rgb8→yuv444] ──────────────────────────────→ Yuv444
                                                           │
                                     ┌────────────────────────────────────────┐
                                     ▼
                   Yuv444 ─→ [denoise] ─→ [sharpen] ─→ [csc: yuv444→rgb8] ─→ Rgb8
                                                                              │
                                     ┌────────────────────────────────────────┐
                                     ▼
                   Rgb8 ─→ [ccm] ─→ [gamma] ─→ [resize] ─→ [antiring] ─→ [contrast] ─→ Rgb8（出口）
```

demosaic 站**直接输出 Rgb8**（插值 + 位深归一一体，签名 `Bayer16 → Rgb8`）——
这是为对齐后续替换的外部 CFA 算法（用户决议 2026-12-01：用户提供输入 bayer
raw、输出 RGB888 的 demosaic），pipe 其余部分对该替换零感知。

Bayer 入口四站（black_level / awb / wbc / demosaic）在 Bayer16 域**原地改写
或只产边车**，顺序固定：先扣黑电平（AWB 的灰世界统计必须在扣完 OB 的数据上
算，否则底噪被当成"灰色"拉低增益），再 AWB 统计增益，再 WBC 施加（23.6.3），
最后 demosaic 转域。四站都是 `[isp.*]` 标准算法模块，build 期 `bypass` 过滤
（AWB 登记则 WBC 强制登记）；demosaic `bypass = true` 时 build 报错——Bayer16
入口不插值无法出 Rgb8，对照效果切 `algo`。

`build_pipe(entry, exit, params)` 按这张图取 entry→exit 路径上的站，过滤掉
bypass 站。三个消费者的路径：

| 消费者 | entry | exit | 经过站 |
|---|---|---|---|
| raw dump 软解 | `Bayer16` / `Yuv420` / `Yuv400` / `Rgb8`（按 dump 格式） | `Rgb8` | 全路径 |
| imgview 图片基础档 | `Rgb8`（image crate 解码后） | `Rgb8` | resize（增强链不登记，保留原图风味，13 章「仅高清档」决议） |
| imgview 图片高清档 | `Rgb8`（image crate 解码后） | `Rgb8` | csc → denoise → sharpen → csc → resize → antiring |
| 直方图 | 任意 | `Yuv444`（取 Y 算亮度直方图；R/G/B 直方图从 Rgb8 出） | 至 csc 止 |
| encode 引擎（未来） | `Bayer16` | `Rgb8` → 编码器 | 全路径，不做 resize/antiring |

### 23.3.4 平面类型（`isp::plane`）

```rust
pub struct Plane<T> { pub w: u32, pub h: u32, pub stride: u32, pub data: Vec<T> }
pub struct Bayer16 { pub w: u32, pub h: u32, pub layout: Cfa, pub bits: u32, pub data: Plane<u16> }
pub struct Rgb8    { pub w: u32, pub h: u32, pub data: Vec<u8> }    // RGBRGB… 紧凑
pub struct Yuv444  { pub w: u32, pub h: u32, pub y: Plane<u16>, /* 高 8 位 Y + 低 10 位余数 */ pub u: Plane<i16>, pub v: Plane<i16> }
pub struct Yuv420  { pub w: u32, pub h: u32, pub y: Plane<u8>, pub u: Plane<u8>, pub v: Plane<u8> }
pub struct Yuv400  { pub w: u32, pub h: u32, pub y: Plane<u8> }   // 纯灰度（gray/gray16le dump）
pub enum Cfa { Rggb, Bggr, Grbg, Gbrg }
```

**与 `image` crate 的桥接**（imgview 侧）：

| 方向 | 转换 | 成本 |
|---|---|---|
| `RgbaImage` → `Rgb8` | 剥 alpha，`Vec<u8>` 3 通道交织 | O(n) |
| `Rgb8` → `ColorImage` | `Color32::from_rgb` 逐像素（现有 `convert_frame` 末尾） | O(n) |
| `Plane<u8>` ↔ `GrayImage` | `into_raw` / `from_raw` 零拷贝 | 0 |

**为什么 Y 平面算法不泛型到 u16 精度**：sharpen 的 `shoot_v` 与白边抑制 LUT 是
256 项 8bit 查表，`bilateral` / `guided` 的 strength 量纲是"8bit 亮度级"。算法读
Yuv444.y 的**高 8 位**、写回高 8 位——精度语义与现有 imgview 完全一致。16bit
只存在于 Bayer16（RAW 入口）和 Y 的余数位（CSC 无损中转），不进算法。

## 23.4 rawdec 的终点：直接产出 isp 的入口像素格式

rawdec 对算法层的全部接口就是 `isp::PixelData` 的一个变体——**容器已解、
bit_shift 未做、一个像素运算都没发生**。rawdec 不定义自己的平面类型，直接
构造 isp 的 `Bayer16` / `Yuv420` / `Rgb8`：

| dump pixfmt | rawdec 产出 | 说明 |
|---|---|---|
| `bayer_*16le`（含 auto 已落定） | `PixelData::Bayer16` | `bits = 16 − bit_shift`，layout 由 pixfmt 映射 |
| `nv12` / `yuv420p` | `PixelData::Yuv420` | 两种布局统一为 Y / U / V 三平面（nv12 的交错 UV 拆开） |
| `rgb24` | `PixelData::Rgb8` | 字节序已是 R,G,B，零拷贝直通 |
| `gray` / `gray16le` | `PixelData::Yuv400`（单平面 Y，8bit；gray16le 的位深归一在入口站 `up400→444` 顺带完成） | 决议 #7：新增 Yuv400 类型，语义精确（Yuv444 的 U=V=128 子集），不做 Rgb8 三通道复制 |

**位深语义决策**：`bits = 容器位数 − bit_shift`（12bit 低对齐存 16bit 容器 →
`bits = 12`），数据保持**存储原值**，位移由 `bayer::demosaic` 站在位深归一时按
`(v << (16 − bits)) >> 8` 一次完成。理由：

1. `bit_shift` 的存在是因为 ffmpeg bayer16→RGB 写死 `>>8`——它是 **mpv 路径的
   workaround**（流层 `ShiftReader`），软解路径知道 `bits` 后不需要它；
2. 探针 `probe_raw_pixel` 读的就是未位移原值且 `bits = 16 − bit_shift`，软解
   路径对齐后两条路径对"原值"的定义统一；
3. 顺手修一个现存不一致：`convert_frame` 对 `gray16le` 调 `gray16le_to_rgb(&data, 0)`
   把 shift 丢了（mpv 路径生效、软解路径不生效，同一文件两处显示不同）。

位深归一并入 `bayer::demosaic` 站（插值 + 归一一体，与外部 CFA 算法签名对齐）。

## 23.5 三条消费路径（同一 pipe，不同 entry/exit）

### 23.5.1 图片路径（imgview，entry = Rgb8，exit = Rgb8）

```mermaid
flowchart LR
    dyn["image::DynamicImage"] -->|"剥 alpha"| r0["Rgb8"]
    r0 --> c1["csc::rgb8→yuv444<br/>（无损）"]
    c1 --> dn["yuv444::denoise<br/>（只改 Y）"]
    dn --> sh["yuv444::sharpen<br/>（只改 Y，产 shoot 掩码）"]
    sh --> c2["csc::yuv444→rgb8<br/>（无损）"]
    c2 --> rs["rgb::resize<br/>Lanczos ×factor"]
    sh -.->|"shoot 掩码"| ar
    c2 -.->|"src"| ar["rgb::antiring"]
    rs --> ar
    ar --> out["Rgb8 → ColorImage"]
```

与现状的结构差别：`sharpen_full` 的"整数 Y 提取 + Δ 回写"被无损 CSC 替代
——像素值层面结果**不再保证逐位相等**（现有正变换有取整，新路径没有），
但观感等价或更优（少一次舍入）。现有 imgview 单测中依赖"Δ 回写"精确数值的
断言需按新路径重写，行为类断言（压噪、保边、白边抑制方向）保留。

### 23.5.2 raw 路径（entry = dump 格式，exit = Rgb8）

**两个消费者共用本节 pipe 与同一份参数**（用户决议 2026-12-01）：分栏对比视图
软解（`convert_frame` 路径）与单栏软解（`ImageSource::Raw`，23.8）只是请求
入口不同，算法层完全同一条 pipe、同一份 `IspConfig`——
否则同一帧在两个视图里观感不同。**tier 按路由分流**（决议 #37，2026-12-02）：
`raw_pipe = true` 两路同走 `Tier::Raw` 全量 pipe；`raw_pipe = false` 时单栏
软解不可达（路由判据不命中）、对比软解降级 `Tier::Hist` 最小通路（见 23.7），
与 mpv 单图直出观感一致。Hist 档对 **Bayer 域同样生效**：BLC/AWB/WBC 是
像素校正算法（mpv rawvideo 直出画面未经这些处理），build 期强制 bypass
（站名进 `bypassed`）——Bayer16 入口最小通路 = `bayer::demosaic` 转域结构站
+ `rgb::contrast`，配置里 `auto_blc` / AWB 开着也不登记。

```mermaid
flowchart LR
    subgraph bayer["Bayer16 入口"]
        b1["bayer::black_level"] --> b2["bayer::wb"] --> b3["bayer::demosaic<br/>→ Rgb8（bilinear 占位）"]
    end
    subgraph yuv["Yuv420 / Yuv400 入口"]
        y1["csc::up420→444"]
        g1["csc::up400→444<br/>（U=V=128 填充）"]
    end
    subgraph rgbin["Rgb8 入口"]
        p0["直通"]
    end
    b3 --> j["Rgb8"]
    p0 --> j
    j --> c1["csc::rgb8→yuv444"]
    c1 --> dn["yuv444::denoise"]
    y1 --> dn
    g1 --> dn
    dn --> sh["yuv444::sharpen"] --> c2["csc::yuv444→rgb8"] --> ct["rgb::contrast → Rgb8"]
```

Yuv420 入口经 `up420→444` 后**直接进 denoise**（不经 rgb8 中转——Yuv444 →
Rgb8 → Yuv444 往返虽无损但白付两次 CSC）；Yuv400 入口同理经 `up400→444`
（U=V=128 填充，无损）直达 denoise；`build_pipe` 按"格式相同即跳过
转换站"规则自动省掉。Bayer 与 Rgb8 入口在 `Rgb8` 汇合后走 csc → denoise →
sharpen → csc。

**Y 定义一致性**：图片路径的 Y 由 `csc::rgb8→yuv444` 算出，raw Yuv420 路径的 Y
是文件原值——两者都是 BT.601 full-range 8bit 亮度，`yuv444::*` 算法对二者
一视同仁。这是 pipe 模型的自然结果，不再需要单独的"不变量"条款；但仍需单测
钉死 `csc` 的 Y 与 `nv12_to_rgb` 老路径的 Y 在中性灰上一致。

**demosaic 实现（阶段 1 落地，2026-12-01）**：`bayer::demosaic` 站按
`[isp.demosaic] algo` 分派到两内核，站签名 `Bayer16 → Rgb8`、位深
归一并入本站（`(v << (16−bits)) >> 8`）：

| 内核 | config 值 | 算法 | 说明 |
|---|---|---|---|
| `demosaic_bilinear` | `"bilinear"` | 每相位 1/d² 加权邻点 | 占位 / 对照 |
| `demosaic_gradient` | `"gradient"`（默认） | Pekkucuksen & Altunbasak, *Gradient Based Threshold Free CFA Interpolation*, ICIP 2010 的 Rust 定点移植 | 用户提供 C 复刻（`demosaic/demosaic.c`）为参考，按论文修正 |

gradient 内核：全图 HA 色差图 Δh/Δv 一次预算（式 1–4）→ 每 R/B 位四方向
梯度加权 Δ（式 5–8，权重 `1/(Σ|∇D|)²` Q48 定点、全程整数无浮点）→
Ĝ = R + Δ；R/B 通道用对角色差双线性（R@B/B@R）+ 四邻色差平均（R@G/B@G，
式 10）。**与用户 C 代码的差异**（均为修正）：`sum_grad[0]` 漏加 / N·S 同桶
→ 分开；HA 二阶项 `4c` → 论文 `2c`（C 版平坦场不恒等）；`(int)(x+0.5)` 负数
向零取整 → 四舍五入；单趟 linebuf 状态机（右/下邻用上一行陈旧值）→ 两遍
（先全图 Ĝ 再对偶估计）。**式 (9) 的 7×7 prb 滤波器未实现**（论文矩阵提取
不确定、C 复刻的 13 点系数在平坦区不满足色差恒定），用对角双线性替代，
后续可按需加回。Malvar 不预留。

性能（release 单线程）：24MP bayer gradient ≈ **0.9s**（§23.10 红线内）、
bilinear ≈ 0.8s。优化历程：逐位重算色差图 17.5s → 全图预算一次 2.8s →
**积分图 + 分段查表 0.9s**。后者的局部性设计（`DeltaSums`）：式 (7) 的
两张梯度图 Gv/Gh 每行做水平前缀和（u32），三个二维前缀和累加器 CN/CS/CH
按 5 行窗逐行"减离开行、加进入行"滑动（O(pw)/行），每像素四方向 sum
各 O(1)（列区间差）；环形缓冲 11 行 ≈ 0.6MB（24MP 宽 6000），L2 友好。
权重 `2⁴⁸/sum²` 用 16KB 编译期 LUT（`sum = 2^k(1+f)`，f 量化 12 位，
相对误差 ≤ 0.05%）替代 u64 除法。**等价性由单测钉死**：积分图版四方向
sum 与逐点累加参考实现逐像素相等；端到端与"参考 cal_delta + 除法权重"
差 ≤ 1。

### 23.5.3 直方图（exit = Yuv444）

现有 `Histogram::compute` 从 `ColorImage` 算 R/G/B + 整数 BT.601 亮度。pipe 下
亮度直方图直接从 `Yuv444.y` 高 8 位统计（零计算）；R/G/B 直方图仍需 Rgb8。
决策：**直方图继续从出口 Rgb8 算**（现有 `Histogram::compute` 不动），不从
Yuv444 出——省一条 pipe 路径，亮度 bin 与 R/G/B bin 来源一致。对比视图
"直方图与显示帧同源"不变量保持。

### 23.5.4 pipe 上下车模型（checkpoint / resume）（2026-12-02，决议 #35）

用户提出的核心模型：**ISP 算法 pipe 是条加工流水线——数据可以从任意位置上车，
也可以在任意位置下车送 UI 显示；末端参数变更时，只需从上次下车的位置重新上车
处理再送上去，不必从头把整条流水线重跑一遍。**

| 概念 | 定义 | 实例 |
|---|---|---|
| 上车点（entry） | 数据进入 pipe 的位置，由**入口像素格式**决定，不由参数决定 | Bayer16 从 blc 上车；Yuv420 从 up420 上车；Rgb8 直通位上车（23.5.2 图） |
| 下车点（exit） | 任意站之后都可截取中间产物送显示，同时缓存为 **checkpoint** | 标准图片 Base 档下车；raw 出口 Rgb8 下车 |
| 再上车（resume） | 末端参数（如 W/S 对比度）变更时，从最近 checkpoint 恢复，只重跑 checkpoint 之后的站，上游重负载站不重跑 | raw：出口 Rgb8 checkpoint → LUT → 直方图 → 纹理 |

**纯函数前提**：每站 `run(&mut Frame, cfg)` 是确定性纯像素变换——相同输入 +
相同参数必得相同输出。checkpoint 恢复后重跑下游与整条重跑逐位一致，这是模型
正确性的唯一前提（无损 CSC 已由全 256³ 采样单测钉死，23.3.2）。

**哈希分层（支撑 resume）**：全量 `isp_hash`（§23.9）拆两层——**上游哈希**
= `IspConfig::hash_key()` 全量，管控 checkpoint 陈旧；**下游哈希** = 仅末端
显示参数（per-file contrast LUT），只使显示纹理陈旧、不使 checkpoint 失效。
W/S 只动下游哈希 ⇒ checkpoint 命中，末端重放几十 ms；上游参数变化动上游哈希
⇒ checkpoint 失效，整条重跑。

**两个消费路径实例对照**：

| | 标准图片（jpg/png…） | 非标 raw（bayer/nv12/yuv420…） |
|---|---|---|
| 上车点 | Rgb8（natives 熵解码原图） | dump 格式入口（23.5.2） |
| checkpoint | 熵解码原图 CPU 缓存（`image_orig_cache_mb`） | pipe 出口 Rgb8 checkpoint |
| W/S 再上车 | UI 线程从原图缓存查表毫秒级重建纹理，不二次熵解码 | 末端重放 worker：checkpoint → LUT → 直方图 |
| 上游参数变更 | Tier 编排重跑（不变量） | checkpoint 失效整条重跑 |

**边界决议**：标准图片路径**不迁移**到统一代码层——它已是本模型的实例
（原图缓存 = checkpoint、UI 查表 = 末端重放），重构无收益高风险；raw 路径
checkpoint 重放是第二个实例。二者语义同构、实现分离，共享同一份
`contrast_lut` / `apply_lut_rgb8` 自由函数。落地落点：`rgb::contrast` 站
常驻登记（决议 #35）；raw W/S 在 `refresh_contrast` 做 checkpoint 命中判定，
命中走 imgview / rawdec 的末端重放 worker，未命中回退整帧重解。

## 23.6 配置

**原则**：config 是算法层参数的唯一来源；`IspConfig` 由 config 段直接 serde
映射，消费者只负责"组装一次 + 透传"。

> **实施状态（阶段 0，2026-12-01 落地）**：config 结构为**每算法一个子节**
> （`[isp.sharpen]` / `[isp.denoise]` / `[isp.antiring]` / `[isp.ccm]`，
> 2026-12-02 追加 `[isp.blc]` / `[isp.awb]` / `[isp.wbc]` / `[isp.demosaic]`），
> 每个子节映射一个独立 struct（`SharpenConfig` / `DenoiseConfig` /
> `AntiringConfig` / `CcmConfig` / `BlackLevelConfig` / `AwbConfig` / `WbcConfig` /
> `DemosaicConfig`，站文件直接持有，config 编辑器按节跳转直达算法）；总 struct
> 命名 `IspConfig`（原设计稿写作 `IspParams`）。
> **`resize` 不是 config 键**：尺寸编排是运行期档位上下文（`Tier::Base/Full/Raw`
> × ppp × `ResizeSpec`），由 UI 层组装，见 23.3.3。

### 23.6.1 `[isp]` 全局一张表；`[[raw.demux]]` 只管容器解析

**算法参数只在 `[isp.*]` 全局节，一份**（用户决议 2026-12-02，三轮收敛）：
Yuv444 / Rgb8 入口算法（锐化 / 降噪 / 白边抑制 / antiring）与 Bayer16 入口算法
（BLC / AWB / WBC / demosaic）**一视同仁**都是 isp 层标准算法模块，各自独立
子节。imgview 与 raw 两条链必须用同一份（否则同一张图走两条链锐化程度不同，
对比视图失效）。

**`[[raw.demux]]` 预设不承载任何算法参数**——它只回答"这个文件是什么容器"
（pixfmt / 宽高 / fps / bit_shift），用于命中预设后交给软解管线。首版设计曾把
demosaic / BLC / WB 作为 `[raw.demux.isp]` 表内嵌表挂在预设下（理由是"传感器
物理参数随机型走"），用户否决：预设与算法混在一起职责不清，且 BLC / WB 的真实
取值来自**标定**（`[isp.blc] black_level` 手填、`[isp.wbc] rgain/bgain` 手填）
或**逐帧统计**（`[isp.awb]` 灰世界），都不需要按预设切换。

```toml
[isp]                                 # 全局算法参数（imgview 与 raw 共享）
raw_pipe = true                       # RAW dump 总开关（决议 #27）：false = 全部 RAW 回 mpv rawvideo（bayer 伪色直读），
                                      # 用户切换 ISP on/off 对比；true = 命中预设 && soft_decodable && ≤ 上限 → 软解
raw_max_pixels = 24_000_000           # 软解分辨率上限，超过走 mpv（23.7）

[isp.blc]                             # bayer::black_level 站（黑电平，扣在位深归一前）
bypass = false                        # true = 不登记（也不算估计）
black_level = 0                       # 存储原值单位；0 = 不扣（默认），每帧 INFO 报 CFA 四相位 1% 分位估计供推荐；>0 = 全帧统一减
auto_blc = false                      # true = 逐帧估计（per-CFA）覆盖 black_level；平坦场会扣黑整幅图，显式 opt-in

[isp.awb]                             # bayer::awb 站（灰世界统计，只产边车）
bypass = true                         # 默认关（自动接管型模块显式 opt-in）；false = 逐帧算 rgain/bgain 并接管 WBC

[isp.wbc]                             # bayer::wbc 站（施加 R/B 增益，Q16 定点）
bypass = false                        # AWB 登记时强制登记（边车要有消费者）
rgain = 1.0                           # 手动 R 增益（AWB 开时被逐帧值替代）
bgain = 1.0                           # 手动 B 增益（AWB 开时被逐帧值替代）

[isp.demosaic]                        # bayer::demosaic 站（Bayer16 → Rgb8）
bypass = false                        # true = build 报错（Bayer16 入口不插值无法出 Rgb8；对照效果切 algo）
algo = "gradient"                     # "gradient"（默认，ICIP 2010 定点移植）/ "bilinear"（对照）；非法值回退 gradient + WARN

[isp.sharpen]                         # yuv444::sharpen 站（unsharp + 白边抑制）；每站开关都是显式 bypass（决议 #28）
bypass = false                        # true = 该站不登记进 pipe，直通——逐站关闭单独对比效果
amount = 1.0                          # 增强强度（沿用代码现值；>0.8 光晕明显，控噪优先调 σ/降噪）
sigma = 1.5                           # 半径 σ（决定强化频带）
white_edge_curve = [[100.0, 1.0], [150.0, 0.9], [200.0, 0.6], [240.0, 0.3], [255.0, 0.05]]
white_edge_gain = 1.0
white_edge_dilate = 1
dump_shoot = false                    # shoot 掩码 / 曲线 / Y / 增强图 dump 调试开关
dump_curve = false
dump_y = false
dump_enhance = false

[isp.denoise]                         # yuv444::denoise 站（两算法参数独立，algo 二选一）
bypass = false                        # 独立于锐化
algo = "guided"                       # "guided" / "bilateral"；非法回退导向 + WARN
bilateral_strength = 10.0             # 双边颜色容忍度 σc
guided_strength = 10.0                # 导向结构容忍度 D（内部 ε = D²）
guided_radius = 1                     # 导向窗口半径（1 = 3×3）

[isp.antiring]                        # rgb::antiring 站
bypass = false                        # 锐化 bypass / 白边曲线关 → 本站随之强制 bypass（build 期依赖编码）

[isp.ccm]                             # rgb::ccm 站（3×3 矩阵 + 偏移，12 参数可配）
bypass = true                         # 显式 bypass，不用"单位阵 = 恒等即跳过"的隐式约定（决议 #28）：
                                      # 矩阵内容与登记与否正交，默认不参与管线
matrix = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
offset = [0.0, 0.0, 0.0]

[isp.gamma]                           # rgb::gamma 站（RGB 域中间调搬移，CCM 后 / 放大前）
bypass = false                        # true = 不登记直通
gamma = 1.0                           # out = 255·(in/255)^(1/γ)：>1 提亮中间调、<1 压暗；1.0（默认）= 恒等即不登记

[[raw.demux]]                         # 预设 = 容器解析，无算法参数
match = "*.raw"
pixfmt = "bayer_auto16le"
bit_shift = 4
```

> **bool 键通用别名（2026-12-02）**：config 中所有 bool 键（`raw_pipe`、各站
> `bypass`、`dump_*`，以及 `[cache]` / `[player]` / `[image]` /
> `[ui]` 的 bool）均可写 `true` / `false` 或 `1` / `0`；其它数字与字符串
>（`2` / `"yes"`）报错。`white_level` 暂未实现（config 不收该键）。

**键名迁移（已完成，2026-12-01）**：原 `[image]` 段 12 个 `image_full_*` 键是
算法参数而非图片服务参数，已搬到 `[isp]` 子节并去掉前缀。**决策：直接迁移，
不保留旧键 alias**——加载时检测旧键打一次性 WARN "检测到旧版 image_full_* 键，
请迁移到 [isp] 段（见 config.toml 模板）"，旧键随后从 config 结构体删除（serde
忽略未知字段）。`config_edit` 编辑器模板同步更新。`image_full_threshold` 是
"何时触发 full 档"的服务参数，**留在 `[image]`**。

### 23.6.2 每算法独立 config struct（已落地）

每个算法站持有专属 struct（站文件即 struct 定义处，config 编辑器按节跳转
直达算法）；站 `bypass()` 只读自己那个 struct：

| 站 | struct（`[isp.*]` 子节） | 关键字段 | 类型 | 范围 / 枚举 | 默认 |
|---|---|---|---|---|---|
| `yuv444::sharpen` | `SharpenConfig`（`[isp.sharpen]`） | `bypass` | bool | true = 不登记直通 | false |
| | | `amount` / `sigma` | f32 | 0~2 / 0.1~4 | **1.0** / 1.5（勘误：原设计稿 amount=0.5，落地沿代码现值 1.0） |
| | | `white_edge_curve` | `Vec<(f32,f32)>` | x∈(0,255] 递增、y∈[0,1]；空 = 关 | 现有默认曲线 |
| | | `white_edge_gain` / `white_edge_dilate` | f32 / u32 | clamp [1,1024] / [0,4] | 1.0 / 1 |
| | | `dump_shoot` / `dump_curve` / `dump_y` / `dump_enhance` | bool ×4 | — | false |
| `yuv444::denoise` | `DenoiseConfig`（`[isp.denoise]`） | `bypass` | bool | true = 不登记直通（独立于锐化） | false |
| | | `algo` | enum | guided / bilateral（非法回退 guided + WARN） | guided |
| | | `guided_strength` / `guided_radius` | f32 / u32 | 0~100 / 1~8 | **10.0** / 1（勘误：原设计稿 guided=5，落地沿代码现值 10） |
| | | `bilateral_strength` | f32 | 0~100 | **10.0** |
| `rgb::antiring` | `AntiringConfig`（`[isp.antiring]`） | `bypass` | bool | 锐化 bypass / 曲线关 → 强制 bypass | false |
| `rgb::ccm` | `CcmConfig`（`[isp.ccm]`） | `bypass` | bool | **显式开关**，不用单位阵隐式约定（决议 #28） | true |
| | | `matrix` / `offset` | f32 3×3 + [f32;3] | 12 参数可配 | 单位阵 / 零偏移 |
| `rgb::gamma` | `GammaConfig`（`[isp.gamma]`） | `bypass` | bool | true = 不登记直通 | false |
| | | `gamma` | f32 | 0.1~4.0；`out = 255·(in/255)^(1/γ)`，>1 提亮中间调 / <1 压暗；**1.0 = 恒等即不登记**（隐式判据仅此一站：值即恒等映射，无歧义） | 1.0 |
| `rgb::resize` | **无 config** | `ResizeSpec`（factor/cap/max_pixels） | 运行期 | 由 UI 层按 `Tier` × ppp 组装 | —（不进 config） |
| —（转域 csc） | **无 config** | — | — | 按 RAW 类别自动启用：Yuv420/400 必过上采样；不开放 bypass | — |
| —（路由） | `IspConfig` 顶层（`[isp]`） | `raw_pipe` | bool | RAW 走软解总开关（决议 #27） | true |
| | | `raw_max_pixels` | u64 | — | 24M |
| `bayer::black_level` | `BlackLevelConfig`（`[isp.blc]`） | `bypass` | bool | true = 不登记（也不算估计） | false |
| | | `black_level` | u32 | 存储原值单位；0 = 不扣（INFO 报估计推荐）；`auto_blc` 开时忽略 | 0 |
| | | `auto_blc` | bool | true = 逐帧 1% 分位估计（per-CFA）**覆盖** `black_level`（决议 #33） | false |
| `bayer::awb` | `AwbConfig`（`[isp.awb]`） | `bypass` | bool | false = 灰世界逐帧接管 WBC（登记则 WBC 强制登记） | **true**（自动接管型显式 opt-in） |
| `bayer::wbc` | `WbcConfig`（`[isp.wbc]`） | `bypass` | bool | true = 不登记；AWB 登记时忽略本键强制登记 | false |
| | | `rgain` / `bgain` | f32 / f32 | R / B 增益；AWB 开时被逐帧值替代 | 1.0 / 1.0 |
| `bayer::demosaic` | `DemosaicConfig`（`[isp.demosaic]`） | `bypass` | bool | true = build 报错（转域必需） | false |
| | | `algo` | String | "gradient"（默认）/ "bilinear"；非法回退 gradient + WARN（`DemosaicAlgo::parse`） | gradient |

全部子 struct 均 `Hash`（f32 用 `to_bits()`），经 `IspConfig::hash_key()` 汇总参与
缓存键（23.9）——Bayer 域参数与锐化参数同一口径，任一变更即哈希变。

### 23.6.3 Bayer 域四站：BLC / AWB / WBC / demosaic（2026-12-02 落地）

**问题起点**：640x360 cmodel dump 走完软解 pipe 后仍整体偏绿。用真实数据统计
CFA 四位置均值 R=788 **G=1108** B=672，demosaic 后 RGB 均值 R=48 G=68 B=41
——demosaic 只插值不改变通道比例，绿色来自**传感器原始响应 G 显著高于 R/B**
（量子效率 + CFA 滤色片透射率差异），mpv rawvideo 伪色直读同样偏绿。
缺的是 Bayer 域两个 ISP 前端站：黑电平扣减、白平衡。

**用户决议（2026-12-02）**：
1. **BLC 只信手动**——sensor OB 需标定，逐帧估计不可靠（同一份数据估计
   152~216，而用户预期 ~60：该 dump 无光学黑区，最暗 1% 已是信号）。默认
   `black_level = 0` **不扣**；每帧 INFO 报全帧 CFA 四相位 1% 分位估计
   （"BLC 未配置…推荐填入"）供参考，用户按需手填；
2. **WB 拆两站**：`awb.rs`（灰世界，只算 rgain/bgain 不改像素）+ `wbc.rs`
   （rgain / bgain 两个参数施加）。**AWB 开时接管 WBC**——用户配的 rgain /
   bgain 无效，由 AWB 逐帧值替代；AWB 关（默认）用 WBC 手动值；
3. **config 归属 `[isp.*]`**——BLC / AWB / WBC / demosaic 都是 isp 层标准算法
   模块（与 `[isp.denoise]` 平级），各自独立 struct；**`[[raw.demux]]` 只管
   容器解析，不承载算法参数**（三轮递进否决 `[raw.demux.isp]` 表内嵌表设计，
   见 23.6.1）。

| 站 | 输入 → 输出 | 作用 | 开关（`[isp.*]`） | 产出边车 |
|---|---|---|---|---|
| `bayer::black_level` | Bayer16 → Bayer16 | 全帧统一减 `black_level`（saturating，存储原值单位，位深归一前）；`auto_blc` 开时改为 per-CFA 各减各自 1% 分位估计（覆盖手动值） | `[isp.blc] bypass` / `black_level = 0` 不扣 / `auto_blc` | `black_level`（施加值 `[Gr,R,B,Gb]`）/ `blc_estimate`（1% 分位估计） |
| `bayer::awb` | Bayer16 → Bayer16（**不改像素**） | 灰世界：R / G(Gr+Gb) / B 三通道均值 → `[g/r, 1, g/b]` | `[isp.awb] bypass`（默认 true） | `awb_gains`（f32 三元） |
| `bayer::wbc` | Bayer16 → Bayer16 | R 位 × rgain、B 位 × bgain、G 位不动；Q16 定点 `(v×k)>>16`，clamp 到 bits 满量程 | `[isp.wbc] bypass`（AWB 登记时强制登记） | `wb_gains`（Q16 三元） |
| `bayer::demosaic` | Bayer16 → Rgb8 | 插值 + 位深归一一体（HA 色差 + 四方向梯度加权） | `[isp.demosaic] bypass`（true → build Err）/ `algo` | — |

**估计为何取 1% 分位而非 min**：min 受单像素坏点支配（一个 0 就把估计拉到底）；
5% 又会把真实暗部细节算进底噪。直方图桶数 = `1 << min(bits, 14)`，O(n) 两趟
无浮点。**为何默认不自动施加**：首版曾做"自动扣 + 护栏（≤ 中位数 25%）"，
在平坦场（灰卡/纯色背景）上 1% 分位 = 全帧亮度，护栏只能缓解不能根治；
且真实 dump 上估计值与标定值差一个量级——估计本身就是不可信的，不应作用像素。

**`auto_blc`（2026-12-02 追加，决议 #33）——估计覆盖手动，但显式 opt-in**：
`[isp.blc] auto_blc = true` 时忽略 `black_level`，按 CFA 四相位**各扣各自的**
1% 分位估计（per-CFA，比统一值多一层相位底噪差异的校正）。与 #29 "只信手动"
不矛盾：#29 否决的是"默认自动施加"，`auto_blc` 把同一估计器降为**用户可选的
开关**——用户看过 INFO 推荐值、判断本场景估计可信（有真实暗部的自然图像）
再开。平坦场退化的风险由文档与注释明示，不再加护栏。形态与 AWB 接管 WBC
（#30）同构：**自动开 = 自动值，自动关 = 手动值，二选一不相乘**。

**AWB 接管而非相乘**：首版设计"final = manual × auto"——用户填了标定值再开
AWB 会双重校正。改为二选一：AWB 开就是 AWB 的值，关就是手动值，语义唯一。
灰世界在大面积单色主体（草地/肤色特写）会偏，INFO 日志报出本帧增益，用户
据此切手动填固定值。逐帧独立统计（与相机逐帧 AWB 一致；帧间光照突变时各帧
各自中性）。

**顺序约束**：black_level → awb → wbc → demosaic——AWB 的灰世界统计必须在扣完
OB 的数据上算，否则底噪被当成"灰色"拉低增益。四站 build 期 `bypass` 过滤
（AWB 登记则 WBC 强制登记——边车要有消费者）；demosaic `bypass = true` 时
`build_pipe` 返回 Err（Bayer16 入口不插值无法出 Rgb8）。

**CFA 自动探测的 R/B 判别是启发式，不是保证**（2026-12-02 实测踩坑）：
`bayer_auto16le`（[§13.6](13_渲染架构迁移.md)）的 ① G 对角判别稳健（同通道均值
差只剩统计涨落），但 ② 组内 R/B 判别只凭"均值大者判 R"——假设自然图像 R>B。
无标定 RAW 的传感器原始响应不满足该假设时（实测 cmodel dump G=1108 > R=788 >
B=672，B 位反而比 R 位亮的场景）会判反：**BGGR 判成 RGGB，R/B 位置互换**——
demosaic 后整幅图 R↔B 对调，灰世界 AWB 又把错位通道拉成中性，肤色 R 高变 B 高，
表现为"人脸发蓝、黄蓝颠倒"。判反后 BLC 估计与 AWB 增益全部跟着错位（日志
`rgain=1.600 bgain=2.044` 即真实 R/B 增益比例 1.40/1.65 的对调）。**对策**：
已知机型的 dump 预设**显式写 `pixfmt = "bayer_bggr16le"`**，不用 auto；
`bayer_auto16le` 只给排列未知、且画面 R>B 假设大致成立的场景。探测置信不足
兜底 RGGB 同理——是兜底不是确认。

### 23.6.4 RGB 域 gamma 亮度调节（2026-12-02 落地，决议 #34）

**动机**：raw 软解做完 BLC / AWB 后，用户还缺一个"整体偏暗 / 偏灰"的调节
手段——改 WBC 增益会动色彩平衡，contrast（W/S）只拉斜率不动中间调。

**定义**：`out = 255 × (in/255)^(1/γ)`，三通道同一条 256 项 LUT。`γ > 1`
提亮中间调（暗部细节出来，画面发灰时用）、`γ < 1` 压暗中间调（对比感增强）；
端点 0 / 255 恒不动。

**与 `rgb::contrast` 的分工**（两者都在 RGB 域、都是逐通道 LUT，语义不重叠）：

| | `rgb::contrast` | `rgb::gamma` |
|---|---|---|
| 曲线 | 绕 127.5 锚点的线性斜率 `(v−127.5)×s+127.5` | 幂律 `(v/255)^(1/γ)` |
| 中间调 128 | 不动 | 随 γ 搬移 |
| 参数来源 | 运行期 per-file（W/S 快捷键，`Frame::contrast_lut` 注入，**不进 config**） | config 全局 `[isp.gamma] gamma` |
| 恒等判据 | 无 LUT → run 期 skip | `γ = 1` → build 期不登记 |

**位置：CCM 后、resize 前**。gamma 是像素值变换，与分辨率无关，放在放大前
O(源像素) 更省；放在 CCM 后是因为 CCM 是"传感器 → sRGB 的线性校正"，gamma
是在校正后的显示空间里调观感——顺序反了会把 gamma 的非线性混进 CCM 的线性
假设。

**`γ = 1` 即不登记——决议 #28 "全部用 bypass" 的唯一例外**：CCM 用显式
`bypass` 是因为"矩阵内容与登记与否正交"（单位阵 ≠ 用户想跳过）；gamma 只有一个
标量，`γ = 1` 在数学上就是恒等映射、没有"配了 1.0 却想让它生效"的语义空间，
隐式判据无歧义。`bypass = true` 仍保留（与其它站同构、便于逐站对比时直接
置位）。非法 γ（NaN / ≤0）LUT 回落恒等，不报错。

## 23.7 路由：什么时候绕开 mpv

在 `play()` 顶部按扩展名分流的同一位置（[§13.4 路由](13_渲染架构迁移.md)）
增加条件：

```text
raw dump 命中预设
  && soft_decodable(pixfmt)
  && isp.raw_pipe                                  // 用户总开关（决议 #27）：ISP on/off 对比总闸
  && w × h ≤ isp.raw_max_pixels                    // 默认 24MP
  → 软解纹理路径（走 ImageService，见 23.8）
否则 → mpv rawvideo（现状）
```

**判据是显式总开关，不是 pipe 站数**（决议 #27，2026-12-01）：曾设计
`!build_pipe(...).is_empty()` 判据，否决——pipe 站数只在 Rgb8 入口下精确；
Yuv420/Yuv400 入口的色度上采样 CSC 是"能显示的前提"（结构站），永远非
bypass，全关增强时站数仍非零会把 nv12/gray 吸进软解。改为用户显式决定：
`raw_pipe = true` 即走软解（增强站全 bypass 时仍过转域 CSC，O(n) 代价极小，
换来语义可预期"开关开 = 走 ISP 管线"）；`false` 全部回 mpv 现状路径（bayer
即 mpv/ffmpeg rawvideo 的无插值伪色直读）——这就是"RAW 图切换 ISP on/off
对比效果"的总闸。转域站（csc / demosaic）**无 config、不开放 bypass**，按
RAW 类别自动启用（bayer 必过 demosaic，Yuv420/400 必过上采样）：

| 入口 | 转域站（自动启用，无 config） | 增强站（`[isp.*]` bypass 可逐站关） |
|---|---|---|
| Bayer16 | `demosaic`（不去马赛克无法显示；mpv 无插值伪色） | denoise / sharpen / ccm / antiring |
| Yuv420 | `csc::up420→444` | 同上 |
| Yuv400 | `csc::up400→444` | 同上 |
| Rgb8 | 无需转域 | 同上 |

> ⚠️ 默认 `raw_pipe = true` 下 24MP 以内的 RAW dump **全部**走软解（现状走
> mpv）。行为变化：mpv 实时播放变为**逐帧翻页浏览**（多帧图片模型，见
> 23.8）。用户决议（2026-12-01）："多帧 raw 少，主要是看"。若需恢复 mpv
> 实时播放或做 ISP on/off 对比，把 `raw_pipe` 置 false 即可（也可调小
> `raw_max_pixels`）。

**分辨率阈值 `raw_max_pixels`（默认 24MP）**：软解吞吐是硬约束——24MP 16bit
一帧 48MB 读 + 百 ms 级计算（23.10），实时播放不可能；软解路径的语义是
**逐帧翻页浏览**（N 帧 = N 张图片），不是视频。阈值以上的文件继续走 mpv。

**软解失败回退**：与图片纹理解码失败回退 mpv 同款（`img_fallback` 机制，
[§13.4](13_渲染架构迁移.md)）——软解 Err 落 `ImgEvent::Failed` → UI 把该 key
记入 `img_fallback`（后续 `raw_soft_route_of` 查到即回 None，不再反复尝试）→
清空 raw 序列表 → 重新走 `play()`：此时路由判定不命中，自然落到 mpv rawvideo
分支（预设 opts / auto_bayer / bit_shift 流层全部复用，无需第二条装载路径）。
两侧互为兜底；回退瞬间"路由即模态"判定随 `img_fallback` 翻转为视频类，
标签页与显隐判据在下一次 `rebuild_view` 时跟随。

**模态归属：路由即模态**（用户决议 2026-12-01）：走软解的 raw **整个归入图片
域，不留在视频栏**。现状 raw dump 命中预设被 `is_video_ext` 归视频类（视频
标签页、mpv 渲染、seekbar/音量组、视频键位、`play_adjacent` 视频序列）；软解
产物走 ImageService → tex-lru → ImgView（图片渲染管线），若分类仍留视频栏，
会出现"视频页条目打开后无 seekbar、显示帧角标"的割裂状态。规则：

- **分类谓词升级为 routing-aware**：底层 `is_video_ext`（纯扩展名/预设匹配）
  不动；UI 分类层（标签页归类 `rebuild_view`、`play_adjacent` 导航序列、
  `is_video_playing` 显隐）增加路由判定——raw 预设命中 **且** 软解条件成立
  （`raw_pipe` + `raw_max_pixels` 内）⇒ 按图片类处理，否则维持视频类；
- **动态归类**：同一 raw 文件，开算法 → 图片标签页、与图片同序列翻页；关算法
  或超阈值 → 回视频标签页走 mpv。归类随 config 变化，在 config 加载/修改时
  重算一次（与现有"预设命中"同级别），不是逐帧抖动；
- **回退跟随实际渲染域**：软解失败回退 mpv 的瞬间模态切回视频态——与现有
  mpv 兜底图"渲染域跟随实际后端"模式一致；
- **对比模式入口不受影响，软解档位跟随路由**（决议 #37，2026-12-02）：raw
  预设命中本就参与对比（标准视频不参与），入口资格与路由结果无关；但
  `raw_pipe = false` 时单图态走 mpv 原始数据直出（未经 ISP 增强），对比
  模式若仍跑全量 pipe，同一条目两种模态画面体验不一致——此时对比软解
  降级为 **Tier::Hist 最小通路**（仅格式转换结构站 + contrast，demosaic
  强制 bilinear），与 mpv 直出同源（复用决议 #36 的 `Tier::Hist` 语义；
  Bayer 域 BLC/AWB/WBC 像素校正站 build 期强制 bypass，见 23.3.3）；
  `raw_pipe = true` 时对比软解维持 `Tier::Raw` 全量 pipe。`raw_pipe` 因此
  入 `IspConfig::hash_key`（23.9）——热重载切换后帧表/checkpoint 按哈希
  陈旧重解。单图态软解链路本就要求 `raw_pipe = true` 才路由（本节判据），
  故该切换只影响对比视图。

**探针不受影响**：Alt+点击读存储原值（`probe_raw_pixel`）与是否软解无关，
继续直读源文件。

## 23.8 软解结果进 imgview 缓存体系

软解产物不另起缓存，而是**作为一张普通解码图片**交给 ImageService：

```mermaid
sequenceDiagram
    participant P as App::play（extract.rs）
    participant I as ImageService（imgview.rs）
    participant Q as iosched 读线程
    participant D as isp worker（imgdec 线程）
    participant U as UI poll()

    P->>P: raw_demux_opts → RawLoad → raw_frame_info（容器参数；算法参数走全局 [isp]）
    P->>I: request(key, ImageSource::Raw(Arc<RawSeqInfo>), …)
    I->>Q: submit(IoJob)  read_frame_bytes（Decode 类；邻帧 Prefetch 类）
    Q-->>I: RawMsg::Buffer{key, frame, px}
    I->>D: spawn "rawcvt" → build_pipe(entry, Rgb8, params).run(px) → Rgb8 + Histogram
    D-->>U: ImgMsg::RawReady → raw_lru 上传 → 换画
```

- `ImageSource` 增加变体 `Raw(Arc<RawSeqInfo>)`：携带帧参数（w/h/pixfmt/bits/
  frame_bytes/frame_count）+ 两份 ISP 参数。ImageService 对这个 source 的"解码"
  就是 `read_frame_bytes` + `build_pipe(...).run(...)`；
- **单栏 raw = 多帧图片模型**（用户决议 2026-12-01，修正前一版"复用对比模式
  路径"的写法——那只是比喻，不真复用）：rawdump 的 N 帧视为 **N 张独立图片**，
  不当视频处理（mpv 路径当年当视频是因为只有它能实时；软解实时不可达，视频
  语义没有意义）。因此：**无播放时钟、无跳帧/降帧语义**，`ImgView` 不加任何
  播放状态；方向键 = 图片翻页——游标 ±1 → 新 key（key 含帧 idx）→ 走与图片
  翻页同构的 ±1 帧预取链；产物按帧索引进 tex-lru（决议 #5），来回翻帧即命中
  缓存。分栏对比视图那边维持自己的 `compare_request_raw_frames` 路径不动；
- **缓存键**：`(archive_id, entry_idx)` 不再够用——同一文件不同帧、不同 ISP
  参数是不同产物。ImageService 内部二级表 `HashMap<ImgKey, RawSeqState>`
  按帧索引（对现有 LRU 代码扰动小，优于扩 ImgKey 元组）。RawSeqState 持有游标、
  `resolved` CFA 排列缓存、per-seq 的 frames 表；
- **LRU 容量语义**：raw 帧纹理**共享 `image_cache_count` 配额但走独立的
  `raw_lru` 队列**（全局帧数上限，跨序列统一计），不扩 ImgKey 元组、对图片
  tex-lru 零扰动；24MP RGBA = 96MB 显存/张，默认容量下可接受；**raw 帧不进
  full-slot**（没有"原图"可升级，`is_static` 对 raw 返回 false），也不进
  orig-lru；逐出时保护各序列当前显示帧；切换到 mpv 路径时序列表整体清空
  （`retain_raw_seqs(&[])`），对比模式同理防止跨模态泄漏；
- **RawFrameService 去向（落地修正）**：设计稿写"被 ImageService 的 Raw 变体
  吸收"，实际**保留**服务对比模式（`compare_request_raw_frames` 路径不动，见
  23.5.2 "两个消费者"），只加 `isp_hash` 入幂等守卫与帧陈旧判定。
  `HistService` 曾按决议 #35 短暂并入帧链路，**决议 #36（2026-12-02）恢复
  独立并定型**：mpv 路径画面是原始数据直出（未经 ISP 增强），帧链路的
  全量 pipe 产物直方图与所见**不同源**——直方图旁路必须走**专用 pipe**
  （`Tier::Hist`：仅格式转换结构站 + contrast，增强站/resize/antiring 全
  bypass）。恢复为瘦版 HistService（无 checkpoint/纹理，`hist_frame` 单函数
  计算），mpv Ctrl+H 直方图与 mpv 显示同源。三条链路（imgview worker /
  RawFrameService 帧链路 / HistService）共用 `read_frame_bytes` 与
  `build_pipe(...)`，Tier 各取所需（Raw 全量增强 / Hist 仅末端）。

**per-file contrast 与 ISP 参数的关系**：现有 `contrast_map`（W/S 键）是 RGB 域
后处理，是 pipe 末端的 `rgb::contrast` 站。它继续走 `RawFrameTex.contrast`
陈旧判定（哈希入键后自然覆盖），不与 ISP 参数混在一起。

### 23.8.1 单栏态 UI 与快捷键（统一交互模型：←/→=帧、PgUp/PgDn=文件、Space=自动播放）

**用户决议（2026-12-01）：单图态与对比模式共用一套键位模型**，三个键各管一层，
两个模态同规则：

| 键 | 统一语义 | 单帧 / 无帧时 |
|---|---|---|
| ← / → | **帧/序列步进**（手动，细粒度） | **失效**（不再翻文件） |
| PgUp / PgDn | **翻文件/组**（手动，粗粒度） | — |
| Space | **自动播放当前上下文最细的活跃序列**（幻灯片/自动翻页开关） | 自动翻文件/组 |

**逐模态展开**：

| 键 | 单图态：多帧 raw 软解 | 单图态：单帧 raw / 普通图片 | 对比模式：含多帧 raw 栏 | 对比模式：纯静态 |
|---|---|---|---|---|
| ← / → | **翻帧** | **失效**（行为变化，见下） | 翻帧（现状） | 失效（现状） |
| PgUp / PgDn | 翻文件 | 翻文件（原 ←/→ 语义迁移至此） | 组滑动（现状） | 组滑动（现状） |
| Space | **幻灯片逐帧** | 幻灯片翻文件（现状） | **翻帧**（行为变化，见下） | 整组自动翻页（现状） |

> ⚠️ **全局行为变化**（统一模型的直接代价，影响超出 raw）：
> ① 单图态普通图片浏览时 ←/→ **不再翻文件**（翻图片改用 PgUp/PgDn）；
> ② 对比模式含多帧 raw 栏时 Space 从"整组自动滑动"变为"翻帧"。两处都是
> 用户决议换取"所有模态一套心智"的明确取舍；PgUp/PgDn 通道在所有场景恒
> 可用，粗步进能力无损失。

**←/→ 帧步进语义**：与图片翻页同款按键处理（按下即步进，无 mpv 式 tap/hold
手势判别）——游标 ±1 → 新 key（key 含帧 idx）→ 命中 tex-lru 即时换画，未命中
走解码链并触发 ±1 帧预取；钳制 `0..frame_count-1`（与对比模式 `cursor` 钳制
一致）。按住连发行为与 egui 键盘 repeat 现状一致，不另做手势系统。

**触发条件（确定性，非启发式）**：查当前上下文的帧序列存在性——单图态查
`RawSeqState.frame_count > 1`（且走软解）；对比模式沿用 `has_multi_frame_raw()`。
决定 ←/→ 是"翻帧"还是"失效"、Space 的自动播放对象。

**Space 自动播放的尾端行为**：沿用现有幻灯片/自动翻页语义（停止或回卷以
现有实现为准），不因帧序列另立规则。

**混合会话（部分栏多帧、部分栏单帧）**：Space 与 ←/→ 推进的都是**共享帧
游标**，各栏按自己的 `frame_count` 钳制（现有机制，[compare.rs](../../src/ui/compare.rs)
"各栏钳制到 frame_count−1"）——多帧栏逐帧换图，单帧栏钳到 0 恒定显示唯一帧
（静止，作参考图）。Space 的对象只看会话级判定（≥1 栏多帧 → 翻帧；全单帧 →
组滑动），单帧栏的存在不改变语义，只是它自己不动。

**UI 呈现**：多帧序列时显示帧位置角标 "帧 3/12"（复用对比模式 badge 心智，
放单图态现有角标/状态栏位置）；快捷键帮助表显示 "← / → 多帧 raw 帧步进"
（与 [panels.rs](../../src/ui/panels.rs) 对比模式帮助条目同文案）。帧未解码
就绪时保持当前帧不闪黑，与图片解码占位同款。

**翻文件语义迁移说明**：所有模态翻文件/组一律 PgUp/PgDn——对比模式本就
如此；单图态 PgUp/PgDn 本就冗余绑定翻文件，语义零新增，只是 ←/→ 退场后
升为唯一通道。

## 23.9 缓存键与参数哈希

所有影响像素的参数都必须进缓存键，否则调参后看到的是旧纹理：

```rust
// 参与：IspConfig.hash_key()（raw_pipe + 全字段：锐化 / 降噪 / CCM + Bayer 域 blc / awb / wbc / demosaic，f32 to_bits；
//      raw_pipe 是路由开关但决定软解 pipe 的 tier（决议 #37），像素产物随其变化，必须入哈希）
//      + contrast + frame_idx；CFA 排列（auto 探测结果）随序列缓存，不进哈希：
fn raw_hash(&self, _info: &RawFrameInfo) -> u64 { self.isp.hash_key() }   // ImageService 方法
// RawFrameTex / RawPend 各持 isp_hash: u64；帧陈旧判定三要素 = 帧号 + contrast + isp_hash
```

组装点唯一：imgview `raw_hash()` 入口按当前 `IspConfig` 计算一次（Bayer 域参数
2026-12-02 起归 `[isp.*]` 全局节，哈希单源；首版"全局 ∘ 预设级 `RawFrameInfo::
isp_hash()`"两段合成随 `[raw.demux.isp]` 删除）。对比视图 `RawFrameService`
的 `RawPend` 同样持 `isp_hash`，幂等守卫含哈希——参数变化即重解。

**哈希分层（2026-12-02，决议 #35 上下车模型）**：上述全量哈希即**上游哈希**，
管控 checkpoint 陈旧；另设**下游哈希**仅覆盖末端显示参数（per-file contrast
LUT 参数），只使显示纹理陈旧、不使 checkpoint 失效。raw 帧陈旧判定改走
「帧号 + 下游哈希 + checkpoint 存在性」：上游哈希不变且 checkpoint 在 ⇒
末端重放（23.5.4）；上游哈希变 ⇒ checkpoint 失效整帧重解。

## 23.10 性能预算

24MP 16bit Bayer 一帧（单线程，标量实现）：

| 站 | 估算 | 说明 |
|---|---|---|
| 读源 | 介质决定 | 48MB；走 iosched Decode 类（现有） |
| bayer::black_level + awb + wbc | ~20ms | 1% 分位直方图 + 三通道均值 + Q16 乘，各 O(n) |
| bayer::demosaic (bilinear) | ~110-210ms | 含位深归一 O(n) ~10ms；每像素 2 个插值通道 × ~12 邻点 f32；按相位分 4 趟行处理可 SIMD 化到 ~40ms，本期不做 |
| csc::rgb8→yuv444 + 逆 | ~30ms | 两次 O(n) 整数矩阵（无损定点版比浮点版略贵） |
| yuv444::denoise (guided) | ~30ms | 现有 imgview 2K 图实测 ~50ms 含锐化 |
| yuv444::sharpen | ~50ms | 含 shoot 多尺度方差（积分图 O(n)） |
| rgb::contrast + Histogram | ~20ms | O(n) |
| **合计** | **~255-355ms/帧** | 实时不可达，逐帧翻页浏览是设计语义（23.8 多帧图片模型） |

**性能红线**：软解路径不承诺帧率，只承诺"24MP 单帧 ≤ 1s 出图"；超过
`raw_max_pixels` 的文件自动走 mpv。Yuv420 路径无 demosaic、且 up420→444 后直接
进 denoise（省一次 CSC），合计 ~130ms，是软解收益最大、成本最低的入口。

## 23.11 实施路线

### 阶段 0：pipe 骨架 + 无损 CSC + 搬算法 —— **已完成（2026-12-01）**

- ✅ 新建 isp 骨架：`mod.rs`（`Stage` trait / `PixelFormat` / `PixelData` /
  `Frame` 帧上下文 / `Pipe` / `build_pipe`，Rgb8 → Rgb8 路径）+ `plane.rs` +
  `csc/` 两文件 + `yuv444/`、`rgb/` 各算法文件（目录结构见 23.2）；
- ✅ **无损 CSC**（23.3.2 方案 A）：`csc::rgb8_to_yuv444` / `yuv444_to_rgb8`，
  定点"高 8 位 + 余数"实现；单测 `rgb8 → yuv444 → rgb8` 全 256³ 采样逐像素相等；
- ✅ imgview 的 `denoise_step` / `sharpen_step` / `shoot_*` / `bilateral_3x3` /
  `guided_denoise` / `box_filter` / `max_dilate` / `antiring*` / `contrast_lut` /
  `apply_contrast` / `resample` 族搬入对应站，算法读 `Yuv444.y` 高 8 位；
  新增 `rgb::ccm` 站（12 参数可配矩阵，默认单位阵）；
- ✅ `SharpenCfg` → `IspConfig`（每算法子节 struct；旧键 `image_full_*` 从
  `ImageConfig` 删除，加载时检测旧键打 WARN）；
- ✅ imgview 的 `finish_static` / `build_full` 改调 `build_pipe`，按
  `Tier::Base / Tier::Full` 编排两次放大（基础档 ×ppp 预放大，full 档完整链
  ×ppp×3 + antiring）；
- ✅ 单测：行为类断言保留（压噪 / 保边 / 白边抑制方向），依赖 Δ 回写精确数值的
  断言按新路径重写；`cargo test` 296 passed / 0 failed，阶段完成。

**落地偏差记录（相对设计稿）**：①总 struct 命名 `IspConfig`；②`resize` 不进
config（`ResizeConfig` 已删，尺寸编排归 UI 层 `Tier` × `ResizeSpec`，`IspConfig::OFF`
下 Base/Full 档仍登记 resize 保证预放大生效，仅 Raw 档 pipe 为空）；③默认值
amount=1.0 / guided_strength=10.0（沿代码现值，非设计稿的 0.5 / 5）。

### 阶段 1：Bayer16 / Yuv420 入口 + rawdec 接入 —— **已完成（2026-12-01）**

- ✅ `bayer/demosaic.rs`（站）+ `demosaic_bilinear.rs` + `demosaic_gradient.rs`
  （ICIP 2010 定点移植，见 23.5.2）；WB / black_level 按用户决议本阶段不做；
- ✅ `csc/up420_to_444.rs`（MPEG-2 type-1 位置的双线性色度上采样：偶数像素
  直取样本、奇数像素取两样本中点）+ `csc/up400_to_444.rs`（U=V=128 填充 +
  `gray16_to_y8` 位深归一）；输出三平面按 pipe 原积约定（`Y×1000`、
  `(U−128)×1000`），逆变换整数精确；
- ✅ rawdec 新增 `pixel_data_from_frame`：帧字节 → `PixelData::Bayer16 /
  Yuv420 / Rgb8 / Yuv400`（存储原值不位移，`bits = 16 − bit_shift`；nv12
  交错 UV 拆 U/V 平面；gray16le 按 bits 归一——修 §23.4 的 shift 丢失）；
  `convert_frame` 改为 `build_pipe(entry, Rgb8, &isp, Tier::Raw).run`，
  contrast LUT 经 `Frame::contrast_lut` 注入 pipe 末端 contrast 站；
  `shift_u16_le` 与五个旧转换器删除（mpv 路径的 `stream_cb::ShiftReader`
  独立保留）；
- ✅ `RawFrameService` / `HistService` 持有 `IspConfig`（`with_isp` / `set_isp`，
  与 imgview 同一份参数——决议 #14），UI 热重载同步三处；
  HistService 的 pipe 用 `Tier::Hist` 档（决议 #36），增强站不参与；
- ✅ `build_pipe` 四入口（Bayer16 → demosaic → Rgb8 汇合；Yuv420/Yuv400 →
  上采样 → Yuv444 直进 denoise，省一次正 CSC）；结构站恒登记、增强站按
  `[isp.*]` bypass；
- ✅ 单测：`Cfa::px_type` 与用户约定 `mode ^ pos` 逐位等价（四排列 × 4×4）、
  四排列 × 两内核平坦场恒等、阶跃无伪色、位深归一 8/12/16bit、
  `build_pipe` 四入口 × 两出口 × 全开/全关站序快照、四入口端到端、
  `pixel_data_from_frame` 五格式 + 旧断言（yuv420p (2,0) 白偏蓝）迁移、
  `convert_frame` 四格式经 pipe 出灰 + contrast LUT 生效；
  `cargo test` 311 passed / 0 failed。

**落地偏差记录**：①demosaic 内核阶段 1 直接落地（原计划 bilinear 占位 +
阶段 3 替换），因用户同步提供了 C 复刻与论文；②式 (9) prb 滤波器未实现
（对角双线性替代，见 23.5.2）；③24MP gradient 经积分图 + 分段查表优化
至 ≈ 0.9s，进入 §23.10 红线（首版 17.5s）；④demosaic 算法选择的 config
接线留阶段 3，当前 rawdec 用默认值（gradient）——阶段 3 ① 落地为
`[isp.demosaic] algo`（非首版设计的预设级，见 23.6.1）。

### 阶段 2：路由切换 + 软解进 ImageService —— **已完成（2026-12-02）**

- ✅ `ImageSource::Raw(Arc<RawSeqInfo>)` + `RawSeqState`（游标 / resolved /
  per-seq frames 表）+ 帧游标驱动（`raw_step` 钳制 `0..frame_count-1`）+
  `isp_hash` 入幂等守卫与陈旧判定（23.9）；请求 `[cursor-1, cursor, cursor+1]`，
  当前帧 Decode 类、邻帧 Prefetch 类；读段经 iosched，poll 时 spawn `rawcvt`
  worker（`convert_frame`：pipe + contrast + 直方图同源）；raw 帧进独立
  `raw_lru`（全局帧数 ≤ `image_cache_count`，保护当前显示帧）；
- ✅ `play()` 路由：`raw_soft_route_of()` 为**路由即模态的唯一真源**（预设
  命中 + `raw_pipe` + `soft_decodable` + ≤ `raw_max_pixels` + 不在
  `img_fallback`），`rebuild_view` / `play_adjacent` / `playing_is_image` /
  `prefetch_images` / `tex_image_key` 全部查它，不再各自判 `is_video_ext`；
  软解失败 → `img_fallback` 记负缓存 + `retain_raw_seqs(&[])` + `play()`
  重路由到 mpv（复用既有 rawvideo 装载含 auto_bayer 探测）；走 mpv 前清空
  序列表（模态不残留）；
- ✅ 对比视图：`RawFrameService` 的 `RawPend` 加 `isp_hash`，幂等守卫三要素；
- ✅ 统一键位模型（23.8.1）：单图态 ←/→ = `raw_frame_step`（多帧 raw 才消费，
  否则失效不翻文件）、PgUp/PgDn 翻文件、Space 幻灯片对多帧 raw 逐帧；对比
  模式含多帧 raw 栏时 Space 翻帧；帧角标 "帧 N/M"；
- ✅ 单测：`raw_soft_route_路由矩阵`（三入口 × 开关 × 阈值边界 24M 恰放行 /
  24M+1 像素回 mpv）、`rawseq_哈希敏感度`（全局 / 预设 / contrast 任一变更
  → 重解）、`rawseq_游标与预取链`、`rawseq_容量逐出与失效`、
  `rawseq_失败事件`（游标帧报 Failed / 预取帧静默）、端到端
  `raw_soft_route_is_modal`（目录模式 nv12 三帧 + jpg：默认归图片页 → play
  走软解 → 帧步进 → 关 `raw_pipe` 归视频页）。

**落地偏差记录（相对设计稿）**：①`RawFrameService` **保留**服务对比模式而非
被吸收（只加 `isp_hash`），见 23.8；②读与算合为一个 `rawcvt` worker（读段
仍是 iosched `IoJob`），而非"读线程出 PixelData → 再 spawn imgdec"两跳；
③raw 帧走独立 `raw_lru` 队列而非直接进图片 tex-lru（配额共享、代码零扰动）；
④`IspHash` newtype 未引入，直接用 `u64` 两段哈希；⑤soft-decode 失败回退
走 `play()` **重路由**而非直接 `load_path`——mpv raw 装载（预设 opts /
auto_bayer / bit_shift 流层）本就分散在 `play()` 内，重路由零重复代码；
⑥`refresh_contrast` 对 raw 走"重发请求"而非 native 重建（contrast 在 worker
内进 pipe，直方图同源）。

### 阶段 3（按需）：Bayer 域参数 + 外部 CFA 算法接入 —— ①④⑤⑥ 已完成，② 被 1 取代，③ 未做

- ✅ ① demosaic 算法选择配置（2026-12-02）：`[isp.demosaic] algo`（小写名，
  非法回退 gradient + `IspConfig::validate` 加载期 WARN，不让整份 config
  失败）。**首版落地为 `[[raw.demux]]` 内嵌 `[raw.demux.isp]` 预设级表
  （`RawIspParams`），同日被 ⑥ 否决并整体删除**——预设只管容器解析；
- ⏭ ② "用户提供的 demosaic 替换 bilinear 占位"——阶段 1 已直接落地梯度
  导向内核（23.5.2），不再有占位站需要替换；外部 CFA 算法若日后接入仍是
  `DemosaicAlgo` 新变体 + `build_pipe` 登记一行；
- ⏳ ③ encode 引擎"软解后编码"接入（第三个消费者，pipe 复用）——按需未做；
- ✅ ④ Bayer 域三站 BLC / AWB / WBC（2026-12-02，设计见 23.6.3）：拓扑
  `Bayer16 → black_level → awb → wbc → demosaic`，四站 build 期 `bypass`
  过滤（AWB 登记则 WBC 强制登记；demosaic bypass → build Err）；`Frame`
  新增边车 `black_level` / `blc_estimate` / `awb_gains` / `wb_gains`。单测：
  `estimate_ob_四相位分位数`、`black_level_默认不扣` / `手动扣减` /
  `bypass不登记`、`gray_world_四排列同增益`、`awb_站开关`、`wbc_awb接管` /
  `手动与直通` / `钳满量程` / `bypass与awb依赖`、端到端
  `run_bayer_黑电平与白平衡链路`（默认偏绿 + 估计推荐 / AWB 接管中性 /
  手动 BLC+WBC 中性）。真实 640x360 cmodel dump 验证：AWB 后 RGB 均值
  R=53 G=54 B=52（中性）；
- ✅ ⑤ **pipe 日志口径**（用户决议 2026-12-02）：`Pipe::run` 每次运行 INFO
  一行报全站去留——登记站序 `→` 连接、`｜ run 期 skip [...]`、`｜ bypass [...]`
  （build 期被过滤的站名进 `Pipe::bypassed`）；每个登记站执行完 INFO 一行
  耗时 + 边车摘录（BLC 估计 / AWB 增益 / WBC 增益 / demosaic 算法）；合计
  一行。站内细节 DEBUG。各站原有分散的 debug 耗时日志删除，统一口径。
- ✅ ⑥ **config 归属修正：删 `RawIspParams` / `[raw.demux.isp]`，demosaic 迁
  `[isp.demosaic]`**（2026-12-02，用户三轮递进否决首版设计）：
  `IspConfig` 新增 `demosaic: DemosaicConfig` / `blc: BlackLevelConfig` /
  `awb: AwbConfig` / `wbc: WbcConfig` 四子节，各自 struct 定义在站文件
  （与 `DenoiseConfig` 平级）；`RawDemux.isp` / `RawLoad.raw_isp` /
  `RawFrameInfo.raw_isp` / `RawFrameInfo::isp_hash()` / `Frame::raw_isp` 全部
  删除；imgview `raw_hash()` 单源 = `IspConfig::hash_key()`；模板 `[raw.demux.isp]`
  段删除、`[isp.blc]` / `[isp.awb]` / `[isp.wbc]` / `[isp.demosaic]` 四节加
  入 `[isp]` 块（按管线序排在 sharpen 前）。单测：`isp_bayer_sections_parse`
  （四节解析 / 非法 algo 回退 + validate WARN / 大小写不敏感 / 往返）、
  `demosaic_解析与bayer哈希`（四站字段进哈希）、`hash_key_参数敏感` 加
  demosaic、`rawseq_哈希敏感度` ③ 改 `set_isp` 改 demosaic 验证重发、
  `bool_alias_0_1` 加四站。`cargo test` 333 passed / 0 failed。

**bool 键 0/1 别名（随 ① 落地）**：config 全部 bool 键（`[cache]` /
`[player]` / `[image]` / `[ui]` / `[isp]` 各站含 blc / awb / wbc / demosaic）统一经
`config::de_bool` 反序列化：接受 `true` / `false` / `0` / `1` / `"0"` / `"1"`，
其它数字与字符串报错（不学 TOML 的 `yes/no`——§7 格式选型明文规避的裸标量陷阱）。

### 阶段 1 偏差追记

阶段 1 偏差 ④ "demosaic 算法选择的 config 接线留阶段 3" 已由阶段 3 ① 关闭
（落地形态经 ⑥ 修正为 `[isp.demosaic]`）。
"WB / black_level 按用户决议本阶段不做" 已由阶段 3 ④ 关闭。

## 23.12 备选方案与否决理由

| 备选 | 结论 / 否决理由 |
|---|---|
| **A. 可配置管线顺序**（config 写 `pipeline = [...]` 用户重排站） | **部分采纳**：`Stage` trait + 任意 entry/exit 采纳（用户决议：pipe 概念是灵活性前提）；**用户重排顺序**否决——站之间有硬依赖（demosaic 必在 wb 后、resize 必在 sharpen 后、antiring 吃 sharpen 掩码），开放顺序等于开放把依赖搞坏。拓扑固定（23.3.3），bypass 独立 |
| **B. 算法原地放进 rawdec.rs**（扩展 `convert_frame`） | rawdec 已 2200 行、四种职责混合；imgview 无法复用；违背"rawdec 只做输入源" |
| **C. 16bit 全链路**（算法泛型 `Plane<T>` 全精度） | 参数量纲（strength = 8bit 亮度级）与 256 项 LUT 绑定 8bit；泛型后参数语义随位深漂移。无损 CSC 用"高 8 位 + 余数"绕开：算法只碰 8bit，精度靠余数保住 |
| **D. 按"域"分目录（luma.rs / yuv.rs 分家）** | **已否决**（用户决议）：Gray 和 luma 都是 Yuv444 子集，分家会让同一算法（如 bilateral）出现 luma 和 yuv 两份入口。按输入格式分目录，一个算法只声明一种输入 |
| **E. YUV 直接到显示**（GPU shader 做 YUV→RGB） | egui 纹理只吃 RGBA；shader 要自写 PaintCallback 且与 mpv 路径不一致。CSC 是 O(n) 一遍，不是瓶颈 |
| **F. 软解结果独立缓存**（不进 tex-lru） | 预取 / LRU / 看门狗 / hold 快照全部重写；raw 帧与图片在 UI 层是同一消费者（ImgView 缩放平移），分两套会让"翻页"逻辑分叉 |
| **G. GPU demosaic**（Bayer 上传单通道 16bit 纹理，GLSL 去马赛克） | 性能最优，但与 mpv render API 共享 GL 上下文、自写 shader 要接管纹理布局；算法迭代（调参）在 GLSL 里远不如 Rust 纯函数可测。CPU 先落地，GPU 版作后续性能项 |

## 23.13 决策记录与待决策点

### 已决（2026-12-01 讨论）

| # | 问题 | 决议 |
|---|---|---|
| 1 | 软解路径废弃 `bit_shift` 位移，改 `bits` 元数据 | 同意（23.4） |
| 2 | `raw_max_pixels` 默认 24MP，大帧 bayer 走软解、翻页浏览 | 同意："多帧 raw 少，主要是看" |
| 3 | 放大算法（resize / antiring）进 isp，各站独立 bypass | 同意（23.3.3 拓扑含 resize / antiring） |
| 4 | `[isp]` 键名迁移 | 直接迁移，**不保留 alias**（23.6.1） |
| 6 | 算法层不按域分、按输入格式分，pipe 任意进任意出 | 采纳（23.3 全节重写） |
| 13 | 非对比单栏 raw 软解的交互模型 | **多帧图片模型**（用户修正："一栏的对比模式"只是比喻，**不真复用对比模式代码路径**）：rawdump 的 N 帧视为 N 张独立图片，不当视频——无播放时钟、无跳帧/降帧；方向键 = 图片翻页（±1 帧预取同构），帧产物进 tex-lru（23.8） |
| 14 | 分栏对比与单栏是否同一算法路径 | 是：两个消费入口共用同一 pipe、同一份 `IspConfig`（23.5.2） |
| 15 | demosaic 实现来源 | **占位**：bilinear 先行，站签名 `Bayer16 → Rgb8`（插值 + 位深归一一体）；后续整体替换为用户提供的 CFA 算法（输入 bayer raw、输出 RGB888），pipe 其余零改动；Malvar 不再预留（23.3.3 / 23.5.2）。**实施追记**：阶段 1 用户同步提供 C 复刻与论文，梯度导向内核直接落地为默认、bilinear 转为对照（不再有"占位替换"步骤）；算法选择经 `[isp.demosaic] algo` 配置（阶段 3 ①，形态经 #32 修正） |
| 16 | isp 层文件粒度 | **每个算法一个 rs 文件**：按输入格式分目录，目录内一文件 = 一个 Stage 实现，站名即文件名（23.2） |
| 17 | 单栏态 UI 层与快捷键 | **统一交互模型**（单图态与对比模式同规则）：←/→ = 帧步进（**单帧/无帧失效，不再翻文件**）；PgUp/PgDn = 翻文件/组（所有模态）；Space = 自动播放当前上下文最细的活跃序列（单图多帧 raw 逐帧、对比含多帧 raw 栏翻帧、纯静态组滑动；混合会话推进共享游标、单帧栏钳 0 静止）。已标注两处全局行为变化（23.8.1） |
| 18 | 走软解的 raw 的模态归属 | **路由即模态**：软解 raw 整个归入图片域（标签页 / `play_adjacent` 序列 / 显隐判据），不留在视频栏；底层 `is_video_ext` 不动，UI 分类层升级 routing-aware；归类随 config 动态变（加载时重算）；软解失败回退 mpv 时模态切回视频态（23.7） |
| 19 | raw 帧是否共享图片 tex-lru（原待决策 #5） | **是**：raw 已归图片域（决议 #18），自然走 tex-lru 与图片共享 `image_cache_count`（23.8） |
| 20 | gray dump 的入口类型（原待决策 #7） | **新增 `Yuv400` 类型**（纯灰度，Y 通道 8bit，Yuv444 的 U=V=128 真子集）：语义精确、U=V=128 填充无损、逆变换 R=G=B=Y 精确；不做 Rgb8 三通道复制也不做"4:4:4 的 Yuv420"退化（23.3.1 / 23.3.4 / 23.4） |
| 21 | 无损 CSC 方案（原待决策 #8） | **必须无损**（用户：内存不在乎）：方案 A（定点余数）——无损满足且算法读高 8 位语义不变，无需 f32 重写全部 luma 算法（23.3.2） |
| 22 | `SharpenCfg` 改名 `IspParams` 是否同 PR（原待决策 #11） | **是**：改名与搬家同 PR（23.11 阶段 0） |
| 23 | 直方图出口（原待决策 #12） | **从 Rgb8 出**：现有 `Histogram::compute` 不动，R/G/B 与亮度 bin 来源一致（23.5.3） |
| 24 | 帧数据在站间怎么传（阶段 0 实施决议） | **公用帧上下文 `Frame`**：像素 `px` + 站间边车（shoot 掩码 / 放大前源）+ 调用上下文（`ResizeSpec` / per-file LUT）；站签名 `run(&mut Frame)` **原地改写**，全链路零站间拷贝（23.3.1） |
| 25 | 每算法 config 组织（阶段 0 实施决议） | **每算法一个子节 + 独立 struct**（`[isp.sharpen]` → `SharpenConfig` 等，站文件持有）；总 struct `IspConfig`；`SharpenCfg` → `IspConfig` 而非 `IspParams`（23.6） |
| 26 | `resize` 是否为 config 键（阶段 0 实施决议） | **不是**：尺寸编排属 UI 层职责（两次放大 = `Tier::Base` ×ppp / `Tier::Full` ×ppp×3），运行期以 `ResizeSpec` 注入 `Frame`，不受 config 开关控制；`ResizeConfig` 删除，`IspConfig::OFF` 下 Base/Full 仍登记 resize（仅 Raw 档 pipe 为空）（23.3.3 / 23.6.2） |
| 27 | RAW 软解路由判据（2026-12-01 讨论） | **显式总开关 `[isp] raw_pipe`**（默认 true）：`命中预设 && soft_decodable && raw_pipe && ≤ raw_max_pixels` → 软解。否决 `pipe.is_empty()` 判据——站数对 Yuv420/400 入口不精确（结构 CSC 站恒非 bypass）；用户要的是"RAW 图切换 ISP on/off 对比"总闸，显式开关语义最直白：true = 走 ISP 管线（增强全 bypass 时仍过转域 CSC，O(n) 极小），false = 全部回 mpv 现状（bayer 伪色直读）（23.7） |
| 28 | 站开关语义统一（2026-12-01 讨论） | **全部用 `bypass`**（true = 不登记直通），弃用 `enable`（语义双关：enable=false 与 bypass=true 混用易错极性）；**CCM 显式 `bypass`**，弃用"单位阵 = 恒等即跳过"的隐式 trick——矩阵内容与登记与否正交，默认 bypass=true 不参与管线；**转域站 csc 无 config、不开放 bypass**，按 RAW 类别自动启用（Yuv420/400 必过上采样）。**实施修正（#32）**：demosaic 转为标准 `[isp.demosaic]` 模块带 `bypass` 键，但 `bypass = true` 时 `build_pipe` 返回 Err——Bayer16 入口不插值无法出 Rgb8，键存在只为与其余站同构、不允许真正跳过（23.6.1 / 23.6.2） |
| 29 | 黑电平是否自动估计并施加（2026-12-02 讨论） | **只信手动，估计仅推荐**：sensor OB 需标定，逐帧估计不可靠（真实 dump 估计 152~216 vs 预期 ~60）。`black_level = 0` 默认不扣，每帧 INFO 报 CFA 四相位 1% 分位估计供用户手填。首版"自动扣 + 中位数 25% 护栏"否决——平坦场上估计 = 全帧亮度，护栏只能缓解不能根治（23.6.3） |
| 30 | 白平衡站形态（2026-12-02 讨论） | **拆两站 awb / wbc，AWB 开时接管而非相乘**：`awb.rs` 灰世界只算 rgain/bgain 产边车、`wbc.rs` 施加 `rgain` / `bgain`；`[isp.awb] bypass = false` 时用户配的手动增益无效，由 AWB 逐帧值替代。否决首版"final = manual × auto"——用户填了标定值再开 AWB 会双重校正（23.6.3） |
| 31 | pipe 日志口径（2026-12-02 讨论） | **INFO 报每站去留与耗时，DEBUG 报站内细节**：`Pipe::run` 每次运行一行 INFO（登记站序 / run 期 skip / build 期 bypass），每站执行完一行 INFO 耗时 + 边车摘录，合计一行；各站分散的 debug 耗时日志删除统一口径（23.11 阶段 3 ⑤） |
| 32 | Bayer 域算法参数的 config 归属（2026-12-02 讨论，三轮递进） | **全部归 `[isp.*]` 全局节，`[[raw.demux]]` 只管容器解析**：demosaic / BLC / AWB / WBC 与 denoise / sharpen 平级，各自独立 struct 定义在站文件。否决首版 `[raw.demux.isp]` 表内嵌表（预设级 `RawIspParams`）——用户："raw demux 不是只是用来判断预设的吗？raw.demux 和 ISP 算法不要混在一起"。否决理由：①职责混淆（容器解析 vs 算法参数）；②BLC / WB 真实取值来自标定（手填）或逐帧统计（AWB），不需要按预设切换；③每算法独立 struct 才能让 config 编辑器按节直达站文件（#25 同款）。随删 `RawIspParams` / `RawLoad.raw_isp` / `RawFrameInfo.raw_isp` / `Frame::raw_isp` / `isp_hash()`，缓存键哈希单源 `IspConfig::hash_key()`（23.6.1 / 23.11 阶段 3 ⑥） |
| 33 | BLC 自动估计是否可用（2026-12-02 追加） | **`[isp.blc] auto_blc` 显式开关，开 = 估计覆盖手动，关 = 手动**：与 #29 "只信手动"不矛盾——#29 否决的是**默认**自动施加；用户看过 INFO 推荐值、判断本场景可信后可开 `auto_blc`，按 CFA 四相位各扣各自 1% 分位估计（per-CFA）。形态与 #30 AWB 接管 WBC 同构（二选一不相乘）。平坦场扣黑风险由文档明示，不加护栏（#29 已证护栏无效）（23.6.3） |
| 34 | RGB 域亮度调节形态（2026-12-02 追加） | **新增 `rgb::gamma` 站，`[isp.gamma] gamma` 全局 config，位置 CCM 后 / resize 前**：幂律 `out = 255·(in/255)^(1/γ)`，与 contrast（W/S per-file、线性斜率、不动中间调）分工明确——gamma 搬中间调、不动色彩平衡。**`γ = 1` 即不登记是 #28 "全部用 bypass" 的唯一例外**：单标量值即恒等映射，无"配了 1.0 却想生效"的语义空间；`bypass` 键仍保留同构（23.6.4） |
| 35 | W/S 调 raw 对比度是否整帧重解（2026-12-02 讨论） | **末端 checkpoint 重放，不整帧重解**（用户提出 pipe 上下车模型，23.5.4）：pipe 出口 Rgb8 缓存为 checkpoint，W/S 仅末端 LUT + 直方图重放（数百 ms → 几十 ms）；`rgb::contrast` 站从恒 bypass 死接线改为**常驻登记**（仅无 LUT 时 run 期 skip）——修正此前 W/S LUT 注入 `Frame` 后因站未登记实际不执行的静默失效；标准图片路径不迁移（已是模型实例），二者语义同构实现分离 |
| 36 | mpv 路径直方图是否与帧链路同 pipe（2026-12-02 讨论） | **独立 `Tier::Hist` 专用 pipe**：mpv 画面是原始数据直出未经 ISP 增强，全量 pipe 产物直方图与所见不同源；hist 档仅结构站 + contrast，增强站 / resize / antiring 全 bypass，恢复独立 HistService（23.5.2 / 23.11） |
| 37 | `raw_pipe = 0` 时对比模式软解档位（2026-12-03 讨论） | **降级 `Tier::Hist` 最小通路**（用户提出）：raw_pipe=0 时单图态走 mpv 原始数据直出，对比模式若仍跑全量 pipe（Tier::Raw + `[isp.*]` 增强），同一条目两种模态画面体验不一致——此时对比软解仅结构站 + contrast、demosaic 强制 bilinear（复用 #36 的 hist 语义），与 mpv 直出同源；`raw_pipe` 入 `hash_key`，热重载切换后帧表 / checkpoint 按哈希陈旧重解。单图态软解链路要求 raw_pipe=true 才路由，切换只影响对比视图（23.5.2 / 23.7 / 23.9） |

### 待决策

无——2026-12-01 讨论全部定案，文档定稿；2026-12-02 追加决议 #29~#36，
2026-12-03 追加 #37（raw_pipe=0 对比软解最小通路）。
实施按 23.11 四阶段推进，阶段 0~2 与阶段 3 ①④⑤⑥ 已全部落地，
`[isp.blc] auto_blc`（#33）与 `rgb::gamma`（#34）已落地，剩余仅
阶段 3 ③ encode 接入按需启动。
