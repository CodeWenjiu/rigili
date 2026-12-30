# Rigili

原生 Linux 哔哩哔哩桌面客户端。界面使用 Rust + [CPUI](https://crates.io/crates/cpui)，由 CPU 绘制。视频使用 FFmpeg，视频和弹幕可通过 Vulkan 与 Wayland DMA-BUF 独立呈现。

> 非官方客户端，与哔哩哔哩官方无关。不提供付费/会员内容绕过，请遵守平台服务条款。

## 状态

当前为早期公开测试版（0.1.x）。

建议在 Wayland 会话下使用，以获得 DMA-BUF 零拷贝视频呈现；X11 会话会退回软件回读，4K 性能较低。

## 功能

- 首页分类：直播、推荐、热门、追番、影视
- 搜索：关键词搜索、排序、无限翻页
- 二维码登录；Cookie 仅保存在本地
- 「我的」：历史记录、收藏夹、稍后再看、订阅、追番/追剧
- 独立播放窗口：点击视频或按 `O` 播放，`Shift+O` 在播放器中新建标签，`S` 切换主窗口和播放器，`Ctrl+W` 关闭当前播放标签
- 播放器新窗口自动全屏。按 `F` 切换全屏，切换视频、标签或重新加载时保留当前窗口状态。
- 关闭主窗口会停止所有播放并退出应用。单独关闭播放器会保留主窗口。用 `--file` 单独播放本地视频时，关闭最后一个窗口即退出。
- 播放列表：单击选中，双击或按 `O` 播放；主窗口和播放器均可按 `?` 查看快捷键
- 按 `B` 关闭弹窗、退出选择或返回上一级。没有可返回的层级时，按 `B` 不会改变播放器状态。输入框内可正常输入 `b`，按 `Esc` 退出编辑。
- 视频播放：清晰度/音质选择、多 P、PGC 剧集、可拖动的字幕、弹幕、全屏
- 简介中的合集按视频分组，多 P 视频可展开。按 `I` 开启导航，用 `J` / `K` 选中合集卡片，按 `L` 进入合集，再按 `L` 进入分 P。`H` 或 `B` 返回上一级，`O` 播放选中项。
- 点播按分 P、合集顺序连播，番剧按集连播。按 `Shift+[` / `Shift+]` 沿相同顺序切换。最后一项播完时画面和弹幕停在片尾，向回拖动或按 `←` 后保持暂停，按空格继续播放。在片尾直接按空格可重播。独立播放列表用 `<` / `>` 手动切换。
- 直播按正常速度播放，清晰度按直播间提供的档位显示，选择与点播分开记忆。
- 点播和直播都可按 `D` 显示或隐藏弹幕，点击播放栏的「弹幕设置」调整样式。登录后按 `/` 聚焦弹幕输入框，按回车发送。在评论区使用键盘导航时，`/` 聚焦评论输入框。
- 播放连续性：切换倍速或长按临时加速时不跳段、不断音
- 每条评论都可以点右箭头进入讨论，包括还没有回复的评论。按 `I` 开启导航，`J` / `K` 选择评论，`L` 进入讨论，`/` 回复当前讨论的发起人，`H` 或 `B` 返回上一层并恢复浏览位置。
- 评论图片支持 `Ctrl+滚轮` 缩放，拖动或滚动平移，`H` / `L` 切图，`J` / `K` 切换带图评论，`Ctrl+C` 复制图片，`B` 关闭预览。
- 个人空间、合集与系列、动态、关注和消息
- 原生 GPU 呈现：Wayland DMA-BUF 零拷贝，软件回读作为兜底
- 点播标签可在后台继续播放音频，音量分别保存。最近切出的播放标签保留画面解码状态 8 秒，方便快速切回。更早的标签只播放音频。暂停的视频保持暂停。
- 桌面集成：`.desktop` 与 hicolor 图标

## 画质和音质

播放器的画质、音质菜单可以分别选「自动」或固定档位。可选项取决于视频和账号权限。
自动模式优先选 HDR 和 Hi-Res 无损音轨。遇到加载或解码失败时，先尝试备用地址，再尝试其他可用档位。手动偏好会保留。

在播放窗口按 `?` 可查看视频编码、分辨率、HDR 处理方式、音轨格式和应用输出。

- HDR10（PQ）和 HLG 可通过 Vulkan 输出 10 位画面。Wayland 合成器无法接收相应的 HDR 信号时，播放器将画面映射到 SDR。杜比视界只播放兼容的基础层，不处理动态元数据。
- Hi-Res FLAC 优先保留原采样率，支持 44.1、48、88.2、96、176.4 和 192 kHz。无法打开对应的音频输出时尝试 48 kHz。系统混音器和设备仍可能重采样。
- 杜比音轨由 FFmpeg 解码。多声道内容下混为立体声，不提供 Atmos 对象渲染或外接功放源码直通。

## 安装（NixOS / Nix）

需要启用 flakes。

界面和弹幕跟随系统字体。请确保系统已安装中文字体，例如 Noto Sans CJK SC。

### 预编译版（x86_64 Linux）

从 [GitHub Releases](https://github.com/CodeWenjiu/rigili/releases) 选择版本，复制 `rigili-x86_64-linux.tar.gz` 的下载地址。Nix 会复用本机已有的相同依赖，补齐缺少的运行库并生成启动器，无需编译 Rust。

以下命令以 v0.2.0 为例，分别用于试用和安装。

```bash
nix run https://github.com/CodeWenjiu/rigili/releases/download/v0.2.0/rigili-x86_64-linux.tar.gz
nix profile install https://github.com/CodeWenjiu/rigili/releases/download/v0.2.0/rigili-x86_64-linux.tar.gz
```

### 源码版（x86_64 和 aarch64 Linux）

下列命令跟随仓库默认分支，首次构建需要编译客户端。

```bash
nix run github:CodeWenjiu/rigili
```

用户级安装：

```bash
nix profile install github:CodeWenjiu/rigili
```

NixOS 系统级安装（flake input + overlay）：

```nix
{
  inputs.rigili.url = "github:CodeWenjiu/rigili";

  outputs = { self, nixpkgs, rigili, ... }: {
    nixosConfigurations.myhost = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        ./configuration.nix
        { nixpkgs.overlays = [ rigili.overlays.default ]; }
      ];
    };
  };
}
```

然后在 `configuration.nix` 中：

```nix
{ pkgs, ... }: {
  environment.systemPackages = [ pkgs.rigili ];
}
```

在 x86_64 Linux 上使用预编译版时，将上面的 `inputs.rigili.url` 换成所选版本的压缩包地址即可。

## 运行要求

- Linux x86_64 或 aarch64
- Wayland 合成器（推荐）；X11 可用但会退回软件渲染
- 支持 Vulkan 的 GPU 与驱动
- PipeWire / PulseAudio / ALSA 之一
- `wl-clipboard`（Nix 包已包含；用于复制评论图片）

## 从源码构建

```bash
git clone https://github.com/CodeWenjiu/rigili
cd rigili
nix develop .#
cargo build --release -p rigili_cpui
cargo run --release                         # 启动客户端
cargo run --release -- --file video.mp4     # 不访问站点，验证本地播放
```

日常使用请优先通过 Nix 安装。在 dev shell 中直接构建的二进制会链接 `/nix/store`，不保证在 GC 后仍可用。

## 隐私与合规

- Cookie 仅保存在本机 XDG 数据目录，文件权限 0600。
- 日志不记录 Cookie、观看记录或弹幕内容。
- 无遥测、无自动上传。
- 本项目不打包或分发哔哩哔哩专有资源，不绕过 DRM、付费或会员限制。
- 使用本项目产生的账号与合规风险由使用者自行承担。

## 已知限制

- 仅支持 Linux。
- Wayland 下使用 DMA-BUF 零拷贝；X11 会退回软件回读，4K 性能较低。
- 非 Nix 发行版的独立安装包暂未提供，建议使用 Nix 或从源码构建。
- 部分页面和交互仍在完善，接口变化可能导致临时不可用。

## 开发

```bash
nix develop .#
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

发版前检查：

```bash
just release-check
```

常用命令见 `justfile`。

## 许可证

GPL-3.0-or-later。详见 [`LICENSE`](LICENSE)。

## 致谢

- [CPUI](https://crates.io/crates/cpui)
- [FFmpeg](https://ffmpeg.org/)
- [bilibili-linux](https://github.com/msojocs/bilibili-linux)（行为参考，摘要见 [`docs/reference/bilibili-linux.md`](docs/reference/bilibili-linux.md)）
