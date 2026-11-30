> [返回目录](README.md)

## 12. VarTidy：var 资源包增量整理（CLI 子命令）

> 形态：`archview tidy` 命令行子命令，与播放器 GUI 共享同一个 exe 和 VFS 引擎，互不干扰
> （无参数启动 = GUI 播放器，行为完全不变）。var 文件本身不可播放不可预览，
> 整理功能与播放器 UI 无交集，因此走 CLI 而非塞进 GUI。
>
> 定位：替代手动五步流程——「解压整个包 → class_var.py 归类 → deal_invaild_files.py 搬运无效文件
> → rm_empty_dir.py 清理 → 手动并入仓库再人工去重」，实现零临时全量落盘的原地整理
> （50G 包手动流程需额外 ~100G 磁盘与两次全量搬运；新流程磁盘增量 ≈ 仓库确实缺少的 var 体积）。

### 12.1 核心原则（不可违反的约束）

1. **var_repo 对整理器只读 + 增量**：仓库是用户多年整理的资产。已有 var 文件与已有文件夹
   一律不动——不修改、不移动、不删除、不复写。整理器仅允许两个写动作：
   创建尚不存在的新作者子文件夹、向其中写入仓库没有的新 var。
2. **同名冲突仓库版胜出**：待合入 var 与仓库已有 var 同名时一律跳过、记入报告，
   代码中不存在任何"覆盖/替换"路径。
3. **无效文件不落盘**：包内非 var / 命名非法条目只进报告，不解压不落盘。
   对比手动流程"全部落盘 → 再搬进错误目录"：仓库零垃圾，也无需事后清理空目录。
4. **零临时全量落盘**：不整包解压，按 entry 直写仓库目标路径。

### 12.2 流水线

```mermaid
%%{init: {"theme": "base", "look": "classic", "themeVariables": {"fontFamily": "Segoe UI, Microsoft YaHei, sans-serif", "fontSize": "14px", "primaryColor": "#cfe3f7", "primaryBorderColor": "#5b8cc4", "primaryTextColor": "#1f2937", "lineColor": "#9aa7b4", "secondaryColor": "#cfe3f7", "tertiaryColor": "#2d333b", "background": "#1e242b", "mainBkg": "#cfe3f7", "nodeBkg": "#cfe3f7", "nodeBorder": "#5b8cc4", "nodeTextColor": "#1f2937", "textColor": "#d7dde3", "titleColor": "#d7dde3", "clusterTitleColor": "#d7dde3", "secondaryTextColor": "#1f2937", "tertiaryTextColor": "#d7dde3", "clusterBkg": "#2d333b", "clusterBorder": "#59636e", "edgeLabelBackground": "#2d333b", "edgeLabelColor": "#d7dde3", "noteBkgColor": "#3a3a2a", "noteBorderColor": "#b5a44a", "noteTextColor": "#e8e2c0", "actorBkg": "#cfe3f7", "actorBorder": "#5b8cc4", "actorTextColor": "#1f2937", "actorLineColor": "#9aa7b4", "signalColor": "#d7dde3", "signalTextColor": "#d7dde3", "labelBoxBkgColor": "#2d333b", "labelBoxBorderColor": "#59636e", "labelTextColor": "#d7dde3", "loopTextColor": "#d7dde3", "activationBkgColor": "#9ec5ea", "activationBorderColor": "#5b8cc4", "sequenceNumberColor": "#1f2937", "useGradient": false, "dropShadow": "none", "radius": 12}, "themeCSS": ".cluster rect, .cluster path, .swimlane.cluster rect.swimlane-title, .swimlane.cluster rect.swimlane-body { fill: #2d333b !important; stroke: #59636e !important; rx: 12px; ry: 12px; } .cluster-label span, .cluster-label span p, .cluster text { color: #d7dde3 !important; fill: #d7dde3 !important; background-color: transparent !important; } .nodeLabel, .node .label span, .node .label span p { color: #1f2937 !important; } .edgeLabel, .edgeLabel span, .edgeLabel p, .labelBkg { color: #d7dde3 !important; background-color: #2d333b !important; padding: 1px 4px !important; border-radius: 3px !important; } .node, .node * { filter: none !important; } .node rect, .node .basic.label-container rect, .node .label-container rect { rx: 12px !important; ry: 12px !important; border-radius: 12px !important; } .edgeLabels { pointer-events: none; }"}}%%
flowchart TD
    in["输入（单个包 / 目录递归扫描 / 多个包）"]
    open["逐包打开<br/>复用 VFS 全部格式实现、加密密码候选链路、分卷 RAR"]
    list["list() 平铺全部 entry<br/>（多级子目录天然覆盖）"]
    cls{"分类（class_var.py 规则移植为 classify.rs）<br/>作者.内容.版本.var 四段校验"}
    ok["合法：版本号纯数字、作者/内容非空"]
    bad["无效：非 var / 格式错误 / 版本号错误 /<br/>作者缺失 / 内容缺失 → 仅记报告"]
    dedup1["包内去重（12.3）"]
    dedup2{"仓库去重：<br/>仓库/作者/文件名 已存在？"}
    skip["跳过（仓库版胜出）"]
    disk{"磁盘余量预检：<br/>累计新增量 + 64MB 余量"}
    err["不足 → 直接报错（不做自动回退）"]
    extract["按压缩包内部顺序批量抽取<br/>复用 extract_batch / prefetch / 取消机制"]
    write["直写 仓库/作者名/文件名<br/>（.part 临时名 + 原子 rename）"]
    report["汇总报告：新增 / 仓库已有 / 包内重复 /<br/>同名不同内容警告 / 无效 / 失败"]

    in --> open --> list --> cls
    cls --> ok --> dedup1
    cls --> bad --> report
    dedup1 --> dedup2
    dedup2 -->|"是"| skip --> report
    dedup2 -->|"否"| disk
    disk -->|"不足"| err
    disk -->|"充足"| extract --> write --> report
```

**解压顺序与落盘位置解耦**：抽取按包内顺序进行（固态包 folder 定位成本最低，
prefetch 顺带解出同 folder 后续目标摊薄成本），落盘按 `作者名/文件名` 定位。

**命名兼容**：作者名 = 按点切分第一段（strip 首尾空格），段内字符原样保留——
中文、空格、`&[]#%` 等 Windows 合法字符不影响分类与落盘（与 class_var.py 行为逐条对齐，
回归测试钉死；含中文/空格的压缩包文件名亦全链路支持）。
已知微小差异：Python `isdigit()` 接受全角数字而 Rust 用 `is_ascii_digit()` 更严格，
全角数字版本号会被判"版本号错误"——VaM 生态中不存在此形态，严格校验更安全。

### 12.3 两级去重

| 层级 | 场景 | 判据 | 处理 |
|---|---|---|---|
| 包内去重 | 同一包的不同子目录出现同名 var | 文件名 + CRC32（entry 元数据自带，零解压成本） | 同名同 CRC → 保留首个，其余记「包内重复」；同名不同 CRC → 跳过后续并记警告，交人工确认，绝不自动挑选（可能挑错版本） |
| 仓库去重 | 仓库/作者/文件名 已存在 | 文件名存在 | 跳过，保留仓库版（核心原则 2） |

### 12.4 写入安全

- `.part` 临时文件（文件名含 pid，防多实例踩踏）+ 原子 rename；
  rename 前二次检查目标存在性，已存在则丢弃 `.part` 保留仓库文件（防并发写入窗口）。
- 超长路径（>260 字符）走 `\\?\` 前缀。
- 逐包隔离：单个包打开/解压失败不中断批次，记入报告，最终汇总。
- 只读属性/权限导致的写失败：报错并记录，不静默跳过。

### 12.5 CLI 用法与「发送到」快捷方式

```
archview.exe tidy <包或目录> [更多包...] [选项]

  -o, --repo <dir>    目标仓库目录（缺省读 config.toml 的 vartidy.repo_dir）
  -n, --dry-run       预演：仅做分类与两级去重检查（纯元数据操作，不解压），
                      输出完整报告（新增 N / 仓库已有 M / 包内重复 K / 无效 J + 明细）
  -p, --password <pw> 加密包密码（可多次指定，按序尝试；config 顶层 passwords 兜底）
  -q, --quiet         静默：无控制台时结束不弹结果窗（脚本/计划任务防阻塞）
  --report <path>     报告输出目录（默认 stdout 摘要 + 报告文件，见 vartidy.report_dir）
```

`repo_dir` 收进 config.toml 后，资源管理器「发送到」菜单即可承载整理入口——零注册表写入、零管理员权限、
卸载无残留（SendTo 本就是 `%APPDATA%\Microsoft\Windows\SendTo` 文件夹的快捷方式枚举）。`install.bat`
一键创建两个菜单项：放在 archview.exe 同目录（package.bat 打包后即如此）双击即可，exe 路径自动检测
（bat 顶部 `EXE_PATH` 可覆盖；同名覆盖重建，换 exe 位置重跑即可）；bat 内嵌 PowerShell `WScript.Shell`
COM 调用创建 .lnk（bat 无原生建快捷方式能力）。手动创建等价：`shell:sendto` 里新建快捷方式，目标填
`"<archview.exe 全路径>"`（播放器）或 `"<archview.exe 全路径>" tidy`（整理器）——不带 `"%1"`（注册表
shell 命令语法，快捷方式里不替换；选中文件由 Windows 自动追加为参数，多选天然支持）。工作目录设为
exe 所在目录，保证 config.toml 相对路径解析稳定。

- **Archview player**：GUI 模式启动时解析命令行参数（main.rs `initial_archive`）——压缩包文件
  直接打开；**单媒体文件走 4.2 单媒体文件入口分流（打开父目录媒体集合 + 跳转播放该文件）**；
  目录即媒体集合（递归收集图片/视频，跳过压缩包，见 4.2）。混合多选（目录+压缩包+媒体文件
  同时选中）按参数顺序取第一个有效项，其余忽略。首帧经 `open_path` 触发，与拖放同链路
  （目录走 DirVFS、压缩包走密码探测/弹窗/播放全复用）；非路径参数忽略，无参数启动行为不变。
  该入口同样覆盖拖到 exe 上、文件关联等一切「带路径启动」场景
- **Archview tidy**：对任意压缩包右键（可多选）→ 发送 → 即按配置的仓库执行整理。多包/目录批量场景用命令行或 bat

**加密包密码（CLI/SendTo 无交互输入的解法）**：尝试序列 = `[无密码] → CLI -p（按指定顺序）→ config 顶层 passwords`（与播放器公用同一列表）。
密码在**打开阶段即探测并锁定**（`vfs::open_with_password_probe`），不等到解压才暴露错误：
加密头包（7z/RAR）open 即验；内容加密包打开恒成功，故对包内**最小的加密条目**做密码校验——
ZIP 读 1 字节触发密码校验值、RAR5 头带 PswCheck（RAR4 无校验值，解压最小条目按 CRC 判定）、
7z 无校验值（解压最小加密条目到内存 sink + CRC 判定；条目加密与否由所在 folder 是否含
AES coder 检测）。探测命中后带锁定密码执行，执行期不再换候选重开；候选耗尽整包记失败、零痕迹回收。
选列表而非交互输入的原因：SendTo 无 stdin；N 个包批量逐个提示体验差；包密码来源固定（几个站点各一个），
小列表即真实心智模型。密码仅用于解压，不写入日志与报告。

**冒烟测试**：`run_tests.bat` 第 3 段（夹具由第 1 段 `cargo run --bin smoke_setup`
生成于 `smoke/vartidy/`，目录已 gitignore）——dry-run → 实际整理（含加密包打开期
密码锁定）→ 幂等重跑，测试源为 6 个测试包（明文/AES zip/明文/内容加密 7z +
特殊字符密码 + 既有仓库）。

### 12.6 配置（config.toml 新增节，代码零硬编码）

```toml
# 加密包密码候选（播放器与 VarTidy 公用，按序尝试；打开阶段自动探测）
passwords = ["site-a 的密码", "site-b 的密码"]

[vartidy]
repo_dir = "D:/var_repo"   # var 仓库根目录（必须已存在；整理器只增量合入，绝不改动已有内容）
report_dir = "auto"        # 报告目录；"auto" = 首个输入包所在目录（不写入仓库）
```

### 12.7 复用清单（并入本仓库而非独立项目的理由）

| 复用能力 | 来源 | 对 var 整理的意义 |
|---|---|---|
| ZIP/7Z/RAR 读取、加密、分卷、密码候选 | `vfs/` 全部 | 下载包格式全覆盖，含 GBK 密码 |
| 7z 固态包 folder 直达（BlockDecoder） | 11.1 节优化 | 50G 级固态包定位目标秒级，否则分钟级全包解压——原地整理的前提 |
| extract_batch + prefetch + 取消 | 播放器慢路径同款 | 批量抽取摊薄固态定位成本 |
| .part + 原子 rename、余量预检、pid 临时名 | `cache.rs` 机制 | 仓库写入安全（12.4） |
| 后台任务 + 代际号模型 | OpenJob/ExtractJob | 多包排队处理的任务框架 |

### 12.8 实施状态与后续阶段

| 阶段 | 内容 | 状态 |
|---|---|---|
| 1 | `src/vartidy/classify.rs` 移植 class_var.py 全部规则 | ✅ 完成（单测覆盖 5 类非法 + 合法 + 特殊字符命名） |
| 2 | 流水线：两级去重（CRC 判重）、余量预检、批量抽取直写、报告、dry-run | ✅ 完成（含仓库只读三道闸、密码耗尽零痕迹回收） |
| 3 | CLI 分发入口 + config `vartidy` 节 + 「发送到」（`install.bat` 一键创建）+ `-q` 防脚本阻塞 | ✅ 完成（34/34 测试 + setup.bat 6 包冒烟全链路） |
| 3.5 | 密码打开期锁定：`open_with_password_probe`（三格式 verify_password，7z folder 级 AES 检测）+ passwords 提为播放器/CLI 公用顶层配置 | ✅ 完成（CLI 删执行期重开循环；播放器 OpenJob 探测链，弹框降级为兜底） |
| 4（可选） | 失败续跑（记录已完成包清单，重跑跳过） | 按需 |
| 5（可选） | hash 级去重（防"同名不同内容"漏判）、多包并发 | 按需 |
