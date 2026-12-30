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
- 关闭主窗口会停止所有播放并退出应用。单独关闭播放器会保留主窗口。用 `--file` 单独播放本地视频时，关闭最后一个窗口即退出。
- 播放列表：单击选中，双击或按 `O` 播放；主窗口和播放器均可按 `?` 查看快捷键
- 按 `B` 逐层返回，优先关闭弹窗或退出选择，最后退出全屏。输入框内可正常输入 `b`，按 `Esc` 退出编辑。
- 视频播放：清晰度/音质选择、多 P、PGC 剧集、可拖动的字幕、弹幕、全屏
- 简介中的合集按视频分组，多 P 视频可展开。按 `I` 开启导航，用 `J` / `K` 选中合集卡片，按 `L` 进入合集，再按 `L` 进入分 P。`H` 或 `B` 返回上一级，`O` 播放选中项。
- 播放连续性：切换倍速或长按临时加速时不跳段、不断音
- 每条评论都可以点右箭头进入讨论，包括还没有回复的评论。按 `I` 开启导航，`J` / `K` 选择评论，`L` 进入讨论，`/` 回复当前讨论的发起人，`H` 或 `B` 返回上一层并恢复浏览位置。
- 评论图片支持 `Ctrl+滚轮` 缩放，拖动或滚动平移，`H` / `L` 切图，`J` / `K` 切换带图评论，`Ctrl+C` 复制图片，`B` 关闭预览。
- 个人空间、合集与系列、动态、关注和消息
- 原生 GPU 呈现：Wayland DMA-BUF 零拷贝，软件回读作为兜底
- 点播标签可在后台继续播放音频，音量分别保存。最近切出的播放标签保留画面解码状态 8 秒，方便快速切回。更早的标签只播放音频。暂停的视频保持暂停。
- 桌面集成：`.desktop` 与 hicolor 图标

## 安装（NixOS / Nix）

需要启用 flakes。

界面和弹幕跟随系统字体。请确保系统已安装中文字体，例如 Noto Sans CJK SC。

试用：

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

首次安装会从源码构建客户端及依赖，耗时较长。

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
