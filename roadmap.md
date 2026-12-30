# Rigili Roadmap

> 用 Rust + CPUI 重写 `bilibili-linux`，做一个原生、GPU 加速的 Linux 哔哩哔哩桌面客户端。
>
> 本文记录阶段性目标和已确认的架构决策；具体实现以代码、`Cargo.toml` 和 `flake.nix` 为准。
> 最后更新：2026-12-28

## 当前状态

- `crates/cpui` 是唯一的桌面前端和 Nix 打包目标。它使用 `rigili_bilibili` 访问站点，使用 `rigili_player` 播放视频，负责 Wayland 视频呈现及 Vulkan 弹幕渲染。
- 关闭主页会同时停止前台和后台播放并退出应用。只关闭播放器时保留主页。
- 已接入浏览、搜索、扫码登录、个人空间、动态、收藏、消息、播放标签、弹幕、字幕和评论。下一步在真实账号和不同合成器上回归验证，并比较完整客户端的内存与 CPU 开销。
- 旧 GPUI 前端及专用依赖补丁已移除。下文有关 GPUI、libmpv 和旧工作区结构的内容仅作历史记录。

## 历史里程碑

- Rust workspace 已建立：`crates/macro`、`crates/app`、`crates/bilibili`、`crates/player`
- M0 已完成：`rigili_player` 通过 raw libmpv FFI 做 software render，`rigili_app` 能把帧显示为 `RenderImage` 并提供基础播放控件
- 开发环境由 `flake.nix` / `.envrc` 提供
- 已有 `AGENTS.md`、内置 GPUI Kit skills 和 `module-setup` 规范
- 尚未实现：动态/收藏/评论等浏览功能、弹幕
- M1 已完成：`rigili_bilibili` 有 async HTTP client（Tokio 桥）、WBI 签名、热门接口、二维码登录、会话持久化和风控/未登录恢复路径
- M2 已完成：app 有首页、封面网格和「首页/播放器」侧边栏，点击卡片可直接播放；列表已虚拟化，播放页有信息侧栏和多 P 选集
- M3 进行中：首页分类导航（直播/推荐/热门/追番/影视）已接入真实数据；推荐流、直播列表、番剧/影视索引、直播播放和 PGC 剧集播放（PGC 季/集身份、续播、进度上报与选集）已可用；搜索已接入主窗口顶部搜索栏（WBI 签名、关键词搜索、排序、无限翻页、空/错误状态，结果在主内容区就地显示并复用虚拟卡片网格）；「我的」页面已接入个人信息、历史记录、收藏夹和稍后再看；动态、评论待实现

## 目标与非目标

### 目标

- 以 `bilibili-linux` 为行为参考，实现核心功能对等
- 原生 Rust 实现，不复刻 Electron / 网页注入架构
- Linux 优先，UI 使用 CPUI，视频使用系统原生媒体能力
- 默认安全、合规：不打包 B 站专有资源，不绕过付费/会员内容

### 非目标

- 不做 Electron 套壳或网页客户端
- 不绕过 DRM、付费内容或会员限制
- 不在日志、仓库或网络中泄露用户 Cookie/观看数据
- 不在 v1 追求所有增强功能；按里程碑逐步覆盖

## 参考项目

| 项目 | 许可 | 用途 |
| --- | --- | --- |
| [`msojocs/bilibili-linux`](https://github.com/msojocs/bilibili-linux) | MIT | 桌面端行为、增强功能、设置/托盘/更新等参考；submodule 已移除，摘要见 `docs/reference/bilibili-linux.md` |
| [`xfangfang/wiliwili`](https://github.com/xfangfang/wiliwili) | GPL-3.0 | 原生 API 端点、WBI、扫码登录、mpv/弹幕/直播的数据与行为参考 |
| [`longbridge/gpui-kit`](https://github.com/longbridge/gpui-kit) | Apache-2.0 | UI 框架、组件、主题、测试能力；项目内已内置 skills |
| [`jlvihv/biliguga`](https://github.com/jlvihv/biliguga) | MIT | GPUI + raw libmpv 的 B 站客户端；`sw` render → `RenderImage` 播放器参考 |
| [`iamd3vil/jellyui`](https://github.com/iamd3vil/jellyui) | AGPL-3.0 | gpui-kit + `libmpv2`；`sw` render → `RenderImage` 集成参考 |
| [`giantpand2000/GPP`](https://github.com/giantpand2000/GPP) | MIT | GPUI + GStreamer（playbin/appsink，macOS 为主）的备选播放路线 |
| [`singh-ps/rs-wgpu-video-player`](https://github.com/singh-ps/rs-wgpu-video-player) | MIT | FFmpeg + GPUI 的备选播放路线 |
| [Zed GPUI](https://github.com/zed-industries/zed) | Apache-2.0 | `RenderImage`、窗口、元素与测试 API |

> 参考 GPL/AGPL 项目时只参考协议、接口和行为；除非本项目也采用兼容许可证，不要直接复制代码。

## 架构决策

| 决策 | 状态 | 说明 |
| --- | --- | --- |
| UI 框架 | 已定 | Rust edition 2024 + `gpui-kit` 0.9.x + `gpui-fast` |
| 模块声明 | 已定 | 通过项目统一宏声明，禁止裸 `mod` / `pub mod`；见 `module-setup` skill |
| 视频后端 | 已验证（M0） | libmpv + software render（`sw`）→ GPUI `RenderImage` |
| 视频帧合成 | 已验证（M0） | CPU BGRA 帧 → `img(frame)`；控件和弹幕作为 GPUI 元素叠加 |
| 网络传输 | 规避中 | 关闭 mpv 的 curl 流后端，回退到 lavf HTTP/1.1；原因和复测方法见“视频播放 → 网络传输” |
| API 层 | 已定 | 所有 B 站请求集中在 `rigili_bilibili`，统一认证、请求头、WBI、限速和错误 |
| 异步运行时 | 已定（M1） | app 持有 2 worker Tokio runtime，按 Zed `gpui_tokio` 模式桥接 GPUI `Task`；API 使用 async reqwest |
| 登录 | 已验证（M1） | Web 二维码登录 + 本地 Cookie/会话持久化；`-101` 自动清除会话 |
| 许可证 | 待定 | 影响 libmpv、wiliwili 代码参考和发行方式；见“开放问题” |

### 视频播放

选择 libmpv 的原因：

- B 站 DASH 通常音视频分离，libmpv 可以用 `audio-add` 接独立音频
- 硬解、字幕/ASS、多音轨、seek、倍速、音量、网络缓存都是现成的
- 已有 GPUI + libmpv 的可行实现（`biliguga`、`jellyui`）
- 弹幕和控件可以直接叠在 GPUI 的 `img` 上，不需要原生子窗口的 z-order 处理

首版渲染路径：

```text
libmpv worker thread
  → MPV_RENDER_PARAM_SW_* / bgr0
  → 单槽帧通道（UI 落后时丢弃旧帧）
  → RenderImage
  → img(frame).object_fit(ObjectFit::Contain)
  → GPUI 控件 / 弹幕叠加
```

关键参数和行为：

- `vo=libmpv`
- `hwdec=auto-safe`，验证 `hwdec-current` 实际启用了 VA-API/NVDEC
- 渲染尺寸取 `min(源尺寸, 视口尺寸)`，避免无意义放大
- 旧帧通过 `window.drop_image(...)` 释放，避免纹理泄漏
- 后台线程运行 mpv，UI 线程只取帧、更新状态和 `cx.notify()`
- 目标：1080p60 流畅；如果软件帧路线不够，再评估备选方案

M0 实测（2026-11-09，开发机）：

- 1280×720 与 1920×1080 本地视频均可播放，`hwdec-current` 为 `vaapi-copy`
- 真实 B 站 DASH（匿名 480p playurl）已验证：视频 + 独立音频、`vaapi-copy`、`aac`
- 1080p60 release 构建约 1 核 CPU（15s 播放 user 13.9s + sys 0.7s）
- 播放/暂停、seek、音量、倍速、窗口内全屏可用；resize 后按新视口重渲染
- 纯视频 + 独立音频文件通过 `audio-add` 接入，`audio-codec-name` 为 `aac`，命令与视频同步生效
- 匿名访问只能拿到 480p；更高清晰度需要登录态，留到 M1 验证

备选方案（按优先级）：

1. 降低渲染分辨率或帧率
2. 独立 mpv 窗口/子窗口（零拷贝，但弹幕/控件叠加更难）
3. GStreamer（LGPL，`gpui-video-player` 可参考）
4. 扩展 GPUI 的外部纹理入口（成本高，暂不计划）

#### 网络传输

mpv 0.42 新增了自己的 libcurl 流后端（`stream/stream_curl.c`，配合 `demux_lavf` 的
`io_open` 钩子把嵌套请求也接过去），默认开启，能带来 h2/h3 多路复用、跨文件连接复用、
HSTS 和基于 `Content-Range` 的中途续传。这套后端在我们这里会空转，所以显式关掉了：

- 现象：暂停后 mpv 的 `curl` 线程占满一个核（18 核机器上整进程约 5.6%），换一个视频
  即恢复。触发态是「传输已被背压暂停 + 连接已断」，此时 `curl_multi_poll` 立即返回，
  线程在 `multi_perform` / `multi_wait` 之间空转。
- 判据（下次复测直接用）：两次 `grep voluntary /proc/<pid>/task/<tid>/status` 数值
  完全不变（说明从未阻塞），`/proc/<tid>/schedstat` 的 wait 几乎不涨，`/proc/<tid>/io`
  的 `syscr` 每秒涨上百万而 `rchar` 不动。
- 对策：`crates/player/src/mpv/handle.rs` 的 `OPTIONS` 里 `curl-enabled=no`。代价是
  失去多路复用、跨文件连接复用和 curl 的区间续传；单流播放基本无感。
- 复测：必须用真实应用（本地 libmpv 脚本试过本地文件、大文件、服务端断连、公网 h2
  片源，都没复现）。播放 → 暂停放着 → `top -H -p <pid>` 看 `curl` 线程应接近 0%。
- 何时打开：升级 mpv 后先按上面复测，通过就删掉那一行。0.42 周期里这个文件还在连续
  修补（空文件/416、断点续传、retry 重置等），说明该状态机尚未稳定。
- 截至 2026-11-21：mpv 最新发布就是 0.42.0（master 的 `stream_curl.c` 自 11-02 起没有
  新提交，那段 `curl_multi_poll(..., 1000, NULL)` 循环也仍然没有兜底），libcurl 最新发布
  是 8.23.0；两边都没有可升级的修复。

### API 层

`rigili_bilibili` 负责：

- 统一 `User-Agent`、`Referer`、Cookie、超时、重试和并发限制
- WBI 签名
- 二维码登录和会话持久化
- 风控错误（如 `-352`、`-412`）的可恢复提示
- 带类型的响应模型和 fixture 测试
- 不在单元测试中访问真实 B 站接口

参考入口：`wiliwili/include/api/bilibili/api.h`、`wiliwili/include/api/bilibili/util/wbi.hpp`、
`wiliwili/include/api/bilibili/result/*.h`。

### 应用结构

- `rigili_app`：GPUI 入口、导航、主题、i18n、设置
  - `platform/`：与 GPUI、系统、Nix 打交道的胶水（资源、主题、Tokio、图片 HTTP）
  - `shell/`：主窗口外壳与播放窗口的生命周期
  - `home/`、`playback/`：按功能拆分的界面
- `rigili_bilibili`：B 站 API 和认证，不依赖 UI
- `rigili_player`：播放器抽象和 libmpv 封装，不直接发 HTTP
- `rigili_macro`：模块声明宏

新增 crate 时保持边界清晰，不要把所有功能堆进 `rigili_app`。

## 里程碑

M0 和 M1 可以并行；M2 依赖两者完成。

### M0：播放器 spike

状态：已完成（2026-11-09）。

目标：验证 libmpv + GPUI 是否满足基本播放需求。

- 接入 libmpv（`libmpv2` / `libmpv2-sys` 或 raw FFI）
- 实现 `MpvPlayer` worker：初始化、software render、帧通道、状态
- 播放本地文件
- 用独立视频/音频文件验证 DASH 式加载（`loadfile` + `audio-add`）
- 实现播放/暂停、seek、音量、倍速、窗口内全屏
- 验证硬解、resize、帧释放
- 记录 1080p60 下的 CPU 占用

验收结果：

- 本地文件、独立音频和真实 B 站 DASH（480p）均可播放
- `hwdec-current` 显示 `vaapi-copy`
- 1080p60 release 构建约 1 核 CPU，可连续播放
- seek/暂停/倍速/全屏可用
- 旧帧通过 `window.drop_image` 释放，未观察到泄漏
- 结论：软件帧路线对单个 1080p60 足够；4K/高帧率尚未验证

### M1：API 核心

目标：建立可测试、可复用的 B 站 API 基础。

- HTTP client、Cookie、UA/Referer、超时/重试
- WBI 签名
- 先接一个公开接口（热门/推荐）
- 带类型的响应模型和 fixture 测试
- 二维码登录 + 会话持久化
- 风控/未登录/网络失败路径
- 限速和并发上限

当前进度（2026-11-10）：

- 已完成：async reqwest client（UA/Referer/Cookie/超时/重试/限速/并发上限）、WBI 签名、热门接口和 fixture 测试
- GPUI 侧已有 2 worker Tokio runtime 和 `Tokio::spawn` 桥接；API 调用不会占用 UI/后台执行器线程
- 手动验证：热门接口返回真实数据，WBI 签名被 `wbi/index/top/feed/rcmd` 接受
- 已完成：会话文件（XDG 数据目录、`0600`、临时文件 + rename）及 `Client` 的加载/保存/清除接口
- 已完成：二维码登录（生成/轮询/凭据解析，含 cookie jar 回退）与侧边栏登录入口
- 已完成：风控/未登录恢复路径（`-101` 清除会话并回到未登录态，`-352`/`-412` 提示稍后再试），过期会话手动验证通过
- 待完成：登录后刷新首页列表（当前首页仍复用启动时创建的匿名 client）、按接口细化限速

验收标准：

- `cargo test` 不访问真实接口
- 手动测试可以获取真实推荐流
- 登录后重启应用能恢复会话
- 风控错误有明确提示，不静默高频重试

### M2：最小闭环

目标：完成“浏览 → 详情 → 播放”的主路径。

- App shell：侧边栏、标题栏、路由
- 首页视频卡片网格（封面、标题、UP 主、播放量）
- 加载/空/错误状态
- 视频详情页
- 获取 playurl 并交给 M0 播放器
- 基本键盘/鼠标操作

当前进度（2026-11-10）：

- 已完成：侧边栏与热门页真实数据、封面/标题/UP 主/播放量、加载/错误/空状态
- 已完成：点击卡片直接打开播放器窗口（playurl 与 DASH 选流在窗口内完成，带加载/错误/重试）
- 已完成：播放器独立窗口（自绘标题栏 + 回到主界面），复用同一窗口加载新视频，关闭后释放播放器
- 播放只从界面触发，不解析命令行参数
- 封面通过 GPUI `HttpClient` + Tokio 桥加载，图片并发上限 8
- 已完成：热门列表分页与虚拟化（滚动接近底部自动加载下一页，追加时按 BV 号去重，失败可重试；卡片按最小宽度分列并均分剩余宽度）
- 已完成：播放页信息侧栏与多 P 选集（UP 主、标题、发布时间、播放/弹幕/点赞、简介；分 P 列表切换；窄窗口和全屏自动收起）

验收标准：

- 首页加载真实数据
- 点击卡片可以进入详情并播放
- 切换页面不影响播放器状态（或明确停止）
- UI 不阻塞，列表使用虚拟化

### M3：浏览与社交功能

- 搜索（关键词、类型筛选）
- 历史记录、收藏夹、稍后再看
- 动态
- 评论
- 点赞、投币、收藏
- 直播列表与直播播放，支持切换清晰度、备用线路和收发直播弹幕
- PGC/番剧/影视基础浏览

当前进度（2026-11-10）：

- 已完成：首页分类导航（直播、推荐、热门、追番、影视）。各分类独立分页、去重、滚动位置和加载/错误状态；推荐流走 WBI 签名接口，直播列表与播放地址、番剧/影视索引走公开接口
- 已完成：直播卡片进入独立播放窗口并显示「直播中」控件；番剧/影视卡片按季/集身份打开，走 PGC playurl、上次观看剧集/集内位置续播与 PGC 心跳，剧集选集复用现有分 P 面板
- 播放中可切换杜比音轨与 Hi-Res 无损音轨并记住偏好。多声道下混为立体声，暂不支持 Atmos 对象渲染或源码直通。
- 已完成：视频搜索（WBI 签名、读取排序、无限翻页、BV 去重、空/错误状态）；结果复用首页的虚拟卡片网格并就地替换内容区
- 已完成：app 内共享同一个 `Client`，登录态、限速和 Cookie 不再按页面重复创建
- 已完成：「我的」页面（侧边栏入口、个人信息卡、历史记录、我的收藏与收藏夹管理、我的收藏与订阅、我的追番/追剧、稍后再看；离线缓存暂为占位）
- 已完成：收藏夹新建、收藏夹排序，以及搜索历史、热搜与实时联想（含键盘上下选择）
- 待完成：动态、评论、互动、收藏夹内容搜索与批量播放
- 待完成：直播和 PGC 浏览页

### M4：播放增强

- 弹幕拉取、显示、发送
- 弹幕设置（速度、透明度、屏蔽词、层级）
- 字幕和多音轨
- 清晰度切换
- 直播弹幕 WebSocket
- 播放进度上报和续播

### M5：bilibili-linux 特色功能

参考线索见 `docs/reference/bilibili-linux.md`。

- 漫游 / 区域限制
- 外区搜索
- 弹幕共享
- 空降助手 / SponsorBlock / AI 转写
- 托盘菜单
- 检查更新
- 无边框窗口和小分辨率全屏
- 多语言切换

增强功能默认关闭或明确提示，由用户主动启用。

### M6：打包与发布

- Nix package / AppImage / deb/rpm（按需要）
- 桌面文件、图标、MIME
- CI 构建和测试
- 发布流程与更新检查
- 第三方许可证清单

## 横切关注点

- 测试：纯逻辑单测；UI 使用 gpui-kit 无头测试；真实窗口手动验证
- 性能：大列表虚拟化；视频帧不阻塞 UI；避免每帧重建整棵元素树
- 安全：Cookie 只存本地安全位置；日志脱敏；不上传用户数据
- 合规：遵守接口频率限制；不绕过付费/会员内容
- 文档：命令、目录、依赖变化同步更新 `AGENTS.md` 和本文件
- 许可证：新增依赖前确认许可证和 Nix 构建可行性

## 开放问题

1. **项目许可证**：保持 MIT/Apache，还是采用 GPL-3.0？
   - 影响是否能直接参考/移植 wiliwili（GPL-3.0）
   - `libmpv2` / `libmpv2-sys` 是 LGPL-2.1；mpv 本体默认 GPLv2+，LGPL 模式需确认构建选项
2. **wiliwili 是否作为只读 submodule** 加入仓库，方便 agent 查 API/播放器实现？
3. **播放器性能兜底**：如果软件帧路线在 4K/60 不够，优先 GStreamer 还是独立 mpv 窗口？
4. **v1 功能边界**：哪些 bilibili-linux 特色功能必须首版覆盖？

## 下一步

M2 已完成，M3 已开始。首页已有直播/推荐/热门/追番/影视五个分类，搜索与「我的」（历史、收藏夹管理与排序、订阅、追番/追剧、稍后再看）已可用；下一步优先做动态和评论，再补收藏夹内容搜索、批量播放和 PGC 选集。
