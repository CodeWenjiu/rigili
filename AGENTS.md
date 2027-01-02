# AGENTS.md

本文件是给在此仓库工作的 AI 编码代理（以及人类贡献者）的入门说明。

## 基础宪法

- **提交必须经过用户同意。** 完成改动后先汇报，不要自行 `git commit`；也不要自动推送或创建 PR。
- **几乎不要写注释（参考 Firefox 的工程惯例）。** 代码应当自解释：优先用清晰的
  命名、类型、模块边界和小函数表达意图。注释只用于解释“为什么”，例如非显然的
  约束、兼容性原因、安全前提或上游 API 的坑；不要写复述代码的注释、分隔线、
  注释掉的代码，也不要用注释掩盖本应重构的结构。
  例外：公开 API 的 `///` 文档、`unsafe` 的安全前提、生成代码标记和许可证头。

## 项目目标

用 Rust + [CPUI](https://crates.io/crates/cpui) 重写
[`msojocs/bilibili-linux`](https://github.com/msojocs/bilibili-linux)，
做一个原生、GPU 加速的 Linux 哔哩哔哩桌面客户端。

- 目标是功能对等；具体功能以参考实现为准。
- 不照搬 Electron / 网页注入架构，用原生 Rust 重新设计实现。
- Linux 优先。唯一桌面前端是 `crates/cpui`，使用 CPUI 绘制界面，负责 Wayland 视频呈现和 Vulkan 弹幕渲染。FFmpeg 播放引擎位于 `crates/player`。
- 技术栈和依赖以 `Cargo.toml`、`flake.nix` 为准；目录结构以实际代码为准。


## 参考实现

`msojocs/bilibili-linux` 的行为参考摘要见 `docs/reference/bilibili-linux.md`。
原 submodule 已移除；需要原始文件时直接查上游链接。

- 摘要覆盖仍未实现的 M5 功能：漫游、弹幕共享、空降/SponsorBlock、托盘、多语言等。
- 参考项目是 Electron / 网页注入实现，不要照搬其架构。

## 开发环境

环境由 Nix flake 提供，`flake.nix` 是系统依赖的单一来源：

```bash
direnv allow      # 首次使用；之后进入目录自动加载
# 或者
nix develop
```

常用命令：

```bash
cargo build
cargo run                   # CPUI 客户端 rigili
cargo run -- --file video.mp4  # 离线本地视频验证
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
nix develop .#ci -c cargo test --workspace  # 使用与 CI 相同的 Noto Sans CJK 字体配置
just release-check          # fmt-check + lint + test + Nix 源码包和预编译包验证
```

桌面图标与启动器入口（用户级安装，不改系统文件）：

```bash
just install-desktop        # 安装 .desktop 与 hicolor 图标到 $XDG_DATA_HOME
nix build .#default         # 构建包含 .desktop 与图标的 Nix 包
nix build .#release -o result-release  # 构建当前架构的预编译 Flake 压缩包
bash scripts/check-release.sh result-release  # 解包后验证 Nix 包装、桌面资源和程序启动
```

发布渠道是 Nix flake：`nix run github:CodeWenjiu/rigili`、
`nix profile install github:CodeWenjiu/rigili`，NixOS 可用 flake overlay。

版本号只在 `Cargo.toml` 的 `[workspace.package]` 维护，`flake.nix` 自动读取。
推送与版本一致的 `v*` 标签会触发 `.github/workflows/release.yml` 创建 GitHub Release。
工作流上传 `rigili-x86_64-linux.tar.gz` 及 SHA-256 校验文件，`v0.*` 标为预发布。
压缩包包含已编译的客户端和固定 nixpkgs 的 Flake，可直接用 `nix run` 加附件 URL 运行。
`packaging/linux/runtime.nix` 供源码包和预编译包共用，维护运行库和启动器配置。
发布前运行 `just release-check` 并手动验证登录、播放、倍速、评论、剪贴板和全屏。

视频流排障（编译期开关，关闭时零开销）：

```bash
cargo run --features video-monitor                        # API 请求、选流、播放事件与缓存快照
RIGILI_AV_LOG=debug cargo run --features video-monitor    # 同时提高 FFmpeg 日志级别
just run-monitor                                          # 同上，等价于第一条
just run-heap-profile                                     # dhat 堆剖析，退出后写 dhat-heap.json
```

所有构建都在后台每秒采样一次。在主界面或播放器按 `?` 查看内存，单位为 MiB。
播放器的 `?` 面板另列出解码格式、渲染器输出和送往 PipeWire 或 ALSA 的采样率。显示器和声卡的实际工作模式由系统决定。
评估进程占用优先看 PSS，它按比例分摊共享页。私有内存只计独占页，RSS 全额计入共享页。
RSS 峰值结合内核高水位和实测值，PSS 和 GPU 峰值只覆盖采样点。
GPU 驻留与共享缓冲按 DRM 设备和客户端汇总，可能包含系统内存。同一缓冲可能被多个客户端引用，
共享缓冲也可能未驻留。不要把 GPU 数据与进程内存相加，也不要相减推算独占显存。

monitor 构建异步写入 `$XDG_DATA_HOME/rigili/monitor.log`（`RIGILI_DATA_DIR` 可改），权限 0600。
每 30 秒一行 `mem:`，另记录 swap、线程数、mimalloc 提交量与峰值。Linux 上的提交量是估计值，
可能高于 RSS，不要直接用 RSS 减 mimalloc 归因。
`heap-profile` 构建用 dhat 替换全局分配器，快捷键界面会标注 dhat，属正常；
正常关闭窗口后堆剖析写入 `$XDG_DATA_HOME/rigili/dhat-heap.json`，不要用 `kill` 结束进程。

性能分析（dev shell 内，`perf` 需要以子进程方式启动应用）：

```bash
cargo build --release
perf record -e cycles:u --user-callchains -g -F 999 -o /tmp/rigili.perf -- ./target/release/rigili
perf report --stdio -i /tmp/rigili.perf -g none --no-children --sort symbol
perf script -i /tmp/rigili.perf | flamegraph.pl > /tmp/rigili.svg
heaptrack ./target/release/rigili
```

代码级 profile（LLVM 插桩构建，独立于发布构建；一次运行采集计数和 perf 归因）：

```bash
just profile                # 自动增量构建、在 perf 下运行、生成全部报告
```

详见 `docs/profiling.md`。

独立的 CPUI 离线网格测试见 `experiments/ui-probe/README.md`。实验不属于主工作区，
请单独构建并限制内存，勿把实验的编译选项用于正式发布。

- 在 NixOS 上始终使用 dev shell 内的 Rust 和系统库，不要依赖系统 `rustc`。
- 首次构建和检查整个 workspace 较慢，内存紧张时使用 `CARGO_BUILD_JOBS=1`；原生视频与弹幕需要 Wayland 和 Vulkan。
- 新增系统依赖时同步更新 `flake.nix`。

## 代码约定

- 模块声明遵循 `.agents/skills/module-setup/SKILL.md`：通过项目统一的模块声明宏
  完成，禁止裸 `mod` / `pub mod` 作为模块管道。
- 提交前格式化、lint 和测试必须通过。
- 错误类型：lib crate 用 `thiserror` 定义领域错误，bin 在边界用 `anyhow` 汇总；避免
  `unwrap()` / `expect()`（启动期不变量除外）。
- 不要无理由引入新依赖；新增前确认许可证、维护状态和 Nix 构建可行性。
- 不要提交 `target/`、`.direnv/`、日志、Cookie、下载内容或缓存。
- 一个提交 / PR 只做一件事，不要顺手重构无关代码。

## UI 约定

- 使用当前锁定版本的 CPUI 接口，优先复用主题和虚拟列表。异步工作不要阻塞 UI 线程。
- 前端异步请求由 `crates/cpui/src/request.rs` 管理。页面内单次读取用 `Load`，参数改变时需要替换请求用 `Resource`。显式提交和追加分页用 `ApiAction`，分阶段结果与持续推送用有界 `Stream`。状态由页面持有，刷新时显式失效。
- 主页管理应用生命周期。关闭主页时停止所有播放并退出，单独关闭播放器时保留主页。`--file` 可直接启动播放器。
- `B` 只用于逐层返回、关闭弹窗或退出选择。已有专用切换键的状态由该键控制，例如用 `F` 进入和退出全屏。没有可返回的层级时，`B` 不执行操作。
- 播放器指针与控制栏共用空闲计时。`crates/cpui/src/cursor.rs` 负责 Wayland 和 X11 指针显隐，在播放器窗口关闭前释放。
- `video.rs` 通过 CPUI 的 `custom_area().damage()` 标记字幕和 CPU 弹幕的重绘范围。坐标相对视频面板，字幕以实际画面为准，弹幕可覆盖黑边。新软件帧和画幅变化通过 `revision` 重绘整个面板。
- `crates/cpui/src/player/progress.rs` 复用当前分 P 的 `player_info`，在常规和迷你进度条上绘制章节分隔线。常规进度条悬停或拖动时按需读取当前分 P 的 `videoshot` 索引，通过 `Covers` 加载预览拼图并裁出对应画面。无图时仍显示时间和可用的章节名。单击或拖动按指针位置定位，保留暂停状态。
- UP 主合集收藏由 `crates/cpui/src/subscriptions.rs` 按账号和合集 ID 在窗口间共享。用 `Z` 操作选中的合集卡片。UGC 合集、系列、番剧与普通收藏夹的 ID 分属不同类型。单稿收藏与三连独立于合集收藏。
- 界面和弹幕使用 Fontconfig 选择的系统字体，测试环境需有中文字体。Wayland DMA-BUF 呈现和弹幕渲染分别位于 `crates/cpui/src/native.rs` 和 `crates/cpui/src/danmaku/`。
- 评论正文用 `unicode-linebreak` 选择换行位置，按 CPUI 的实际字体和表情宽度为末行的展开按钮留出空间。
- 封面、头像、横幅、表情和评论图片共用两级内存缓存。`covers.rs` 管理解码位图和在途任务，`image_cache.rs` 按实际请求地址保留压缩图片。评论列表和预览共用原图地址与在途任务，列表缩略图从原图在后台生成。
- 评论图片按原始尺寸下载和解码，缓存预算只控制驻留和回收。`covers/animation.rs` 通过 `gif` 在后台逐帧合成可见动图，评论缩略图与预览共享播放进度。图片离开可视区域时释放解码器，压缩数据由二级缓存回收。
- `clipboard.rs` 使用 CPUI 处理文本复制回执与静态图片复制。预览中按 `Ctrl+C` 在后台编码原尺寸 PNG。复制 GIF 动图时复用动画持有的原始字节，`clipboard/wayland.rs` 通过 `ext-data-control` 同时提供 `image/gif` 和当前帧 `image/png`，协议不可用时由 CPUI 复制当前帧。播放器持有复制任务，切图、关闭预览或切换标签时保留任务。

## API 与数据约定

- 所有 B 站请求集中在 API 层，统一处理认证、请求头、Cookie、风控、限速和错误。
- 凭据只保存在本地安全位置，日志中必须脱敏。
- 时效性数据不要长期缓存，使用前刷新。
- 网络请求设置超时、重试上限和并发上限；优先批量接口。

## 测试与验证

- 纯逻辑必须有单元测试；网络请求在测试中使用 fixture，不要访问真实接口。
- CPUI 交互优先通过 `cpui::Offscreen` 测试。需要真实窗口的功能手动验证，包括两个窗口的关闭顺序。
- 音视频换轨测试使用本机片源。`RIGILI_TEST_HDR_VIDEO` 指向 PQ 配 96 kHz、24 位双声道 FLAC 的文件，`RIGILI_TEST_HLG_VIDEO` 指向 HLG 配 48 kHz、5.1 声道 E-AC-3 的文件。在能接收这两种采样率的环境中运行 `cargo test -p rigili_player switching_hdr_media -- --ignored`。

## 安全与合规

- 本项目是非官方客户端；不要打包或分发 B 站专有资源，不绕过付费/会员内容。
- 漫游、空降等增强功能默认关闭或明确提示，由用户主动启用。
- 不记录、不上传用户 Cookie、观看记录或弹幕内容；联网共享功能要显式同意。
- 遵守 B 站接口频率限制；批量请求要限速并缓存。

## 代理工作流

1. 动手前先阅读相关参考实现和已有 Rust 代码，明确要复刻的行为。
2. 优先做最小可验证切片，不要一次铺开全部功能。
3. 改完运行相关检查；GUI 改动说明如何手动验证。
4. 目录、命令或依赖变化时同步更新本文件；系统依赖变化同步 `flake.nix`。
5. 不要随意升级核心 UI 依赖；需要升级时作为独立变更并说明迁移。
6. 批量检索、机械性修改、整理测试结果等繁琐任务，可以委派给 OpenCode Go 订阅中的
   DeepSeek V4.1 Flash（`opencode/go/deepseek-v4.1-flash`）。主代理负责明确范围、审查结果并验证。

## 参考资料

- 参考实现摘要：`docs/reference/bilibili-linux.md`
- 代码级 profile 流程：`docs/profiling.md`
- 参考实现上游：<https://github.com/msojocs/bilibili-linux>
- 模块声明规范：`.agents/skills/module-setup/SKILL.md`
- 路线图：`roadmap.md`
