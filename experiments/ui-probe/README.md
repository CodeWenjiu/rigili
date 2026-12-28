# CPUI 离线网格测试

这是独立的 Cargo 工作区，使用 CPUI 0.4.3 测量网格渲染开销。实验不登录、不联网、不读取用户数据。
构建使用 mimalloc、`opt-level = "s"`、关闭 LTO 和 16 个 codegen units，以限制构建开销。
正式客户端使用 thin LTO 和 1 个 codegen unit。

## 复现

在仓库根目录、可见的 Wayland 会话下运行。先确认有足够可用内存；这里通过 systemd
限制**进程组**，不包括编辑器等其他程序。
以下命令假定依赖已缓存，首次需要在同样限额下用 `cargo fetch --locked --manifest-path experiments/ui-probe/Cargo.toml` 获取依赖。

```sh
systemd-run --user --scope --quiet -p MemoryHigh=4G -p MemoryMax=6G -p MemorySwapMax=0 -p TasksMax=160 \
  nix develop --command env RUSTC_WRAPPER= CARGO_BUILD_JOBS=1 CARGO_TARGET_DIR="$PWD/target/ui-probe" sh -ec '
    cargo build --manifest-path experiments/ui-probe/Cargo.toml --locked --offline --release
  '
python3 -B -m unittest discover -s experiments/ui-probe
```

保持窗口可见、尺寸和缩放不变、不要输入或切换工作区。脚本依次打开 4 个窗口，约一分钟，
可用内存低于 6 GiB 时停止。每个进程最长 25 秒。成功后写入 `target/ui-probe/results.json`。

```sh
systemd-run --user --scope --quiet -p MemoryHigh=1G -p MemoryMax=2G -p MemorySwapMax=0 -p TasksMax=160 \
  nix develop --command python3 -B experiments/ui-probe/compare.py
```

手动交互：在 dev shell 中单独运行 `target/ui-probe/release/cpui-grid`（不带 `--bench`）。
检查中文和图片是否显示、滚轮能否滚动、`i` 能否进入和退出选择模式、`h/j/k/l` 移动时是否跨行误跳、点击能否选中卡片。
这只是导航原型，没有修改客户端快捷键。

## 测量口径

- 空窗口含标题栏，等待 2 秒后后台生成 300 张不同的 224×126 RGBA 封面（合计约 32.3 MiB）及相同中文文本。
  所有封面保留在内存，使用三列定高虚拟列表。静置 3 秒，再按时间往返滚动 10 秒，单程目标 7200 逻辑像素。
  检查最高滚动位置、耗时、窗口尺寸和缩放；滚动更新间隔达到 500 ms 时拒收该轮，可能是遮挡、锁屏或应用停顿。
- 先用一轮 `WAYLAND_DEBUG=client` 统计中间 8 秒最活跃 surface 的 `attach(wl_buffer…)` 次数及间隔 P95。
  这是客户端提交缓冲区的近似指标，不是合成器实际显示帧率。`update_hz` 是程序滚动逻辑调用频率，可能一帧多次，不能当作 FPS。
- 然后连续跑三轮，不开协议日志。约每 150 ms 读取子进程 `/proc`，每阶段去掉前 0.6 秒与后 0.2 秒。
  CPU 是进程 CPU 时间增量除以墙钟时间，100% 等于占满一个逻辑核；短时间的 0 不意味着绝对无开销。
  内存取阶段中位数，各指标再取三轮中位数。DRM 按设备和 client ID 去重，只统计进程可见的 resident；
  没有 DRM 客户端记 0，驱动没有提供计数时为 null。**不能和 PSS 相加**，也不包括合成器的 GPU 资源和功耗。

## 迁移前的本机对比记录

Core Ultra 5 125H，Intel 核显，Niri / Wayland，逻辑窗口 781×997，缩放 1.75。
以下数据来自移除 GPUI 实验前的三轮资源采样及独立协议跟踪，内存单位为 MiB。当前脚本只测量 CPUI。

| 场景 | GPUI RSS / PSS | CPUI RSS / PSS | GPUI / CPUI DRM resident | GPUI / CPUI 单核 CPU |
|---|---:|---:|---:|---:|
| 空窗口 | 90.12 / 82.37 | 42.16 / 29.86 | 58.75 / 0 | 0% / 0% |
| 网格静置 | 130.06 / 121.19 | 91.91 / 72.85 | 70.79 / 0 | 0% / 0% |
| 连续滚动 | 134.75 / 125.93 | 91.41 / 72.35 | 86.90 / 0 | 10.76% / 83.09% |

协议跟踪：GPUI 120 次/s、间隔 P95 9.41 ms；CPUI 42.875 次/s、间隔 P95 30.58 ms。
另在 CPU 构建命令的 `cargo` 后加入 `--config profile.release.package.cpui-render.opt-level=3 --config profile.release.package.cpui.opt-level=3 --config profile.release.package.ui-probe.opt-level=3` 做敏感性检查。
仅一轮有效跟踪为 67.25 次/s、P95 19.55 ms，一轮有效资源采样为单核 71.47%、PSS 72.09 MiB；另有窗口停顿，未完成三轮，不作为主对照。

该实验只覆盖定高网格，不含真实图片缓存、异高评论、网络、视频或弹幕。
