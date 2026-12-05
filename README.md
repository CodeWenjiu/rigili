# Rigili

原生、GPU 加速的 Linux 哔哩哔哩桌面客户端，使用 Rust + [GPUI Kit](https://gpui-kit.com) 构建，视频播放基于 libmpv。

> 非官方客户端，与哔哩哔哩官方无关。不提供付费/会员内容绕过，请遵守平台服务条款。

## 状态

当前为早期公开测试版（0.1.x）。核心浏览、登录、播放、弹幕与评论已可用，部分功能仍在完善。

建议在 Wayland 会话下使用，以获得 DMA-BUF 零拷贝视频呈现；X11 会话会退回软件回读，4K 性能较低。

## 功能

- 首页分类：直播、推荐、热门、追番、影视
- 搜索：关键词搜索、排序、无限翻页
- 二维码登录；Cookie 仅保存在本地
- 「我的」：历史记录、收藏夹、稍后再看、订阅、追番/追剧
- 视频播放：清晰度/音质选择、多 P、PGC 剧集、字幕、弹幕、全屏
- 播放连续性：切换倍速或长按临时加速时不跳段、不断音
- 评论：展开/收起、楼中楼、图片、IP 属地
- 原生 GPU 呈现：Wayland DMA-BUF 零拷贝，软件回读作为兜底
- 后台音频与按标签页音量
- 桌面集成：`.desktop` 与 hicolor 图标

## 安装（NixOS / Nix）

需要启用 flakes。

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

首次安装会从源码构建 GPUI 及其依赖，耗时较长。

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
cargo build --release -p rigili_app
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

- [GPUI Kit](https://github.com/longbridge/gpui-kit)
- [mpv](https://mpv.io/)
- [bilibili-linux](https://github.com/msojocs/bilibili-linux)（行为参考，摘要见 [`docs/reference/bilibili-linux.md`](docs/reference/bilibili-linux.md)）
