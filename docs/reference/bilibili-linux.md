# bilibili-linux 参考资料

`msojocs/bilibili-linux` 曾是本仓库的只读 submodule，用于对照桌面端行为。
submodule 已于 2026-12-05 移除，本文件保留仍未实现的 M5 特色功能线索。

- 上游：<https://github.com/msojocs/bilibili-linux>
- 许可：MIT
- 移除时的 pin：`3c1e49885d836107ac03da111224081c5cc02d67`
- 移除时的上游 `master`：`61aa4fab`。领先的提交均为 CI、Electron 和客户端版本同步，没有新增功能文档。

只参考行为、接口和字段语义。Electron/asar 注入、DOM 翻译器、LoongArch 打包、
Chromium GPU flags 和客户端版本钉扎不再参考。

## 漫游 / 区域限制

原始资料：

- [`docs/区域限制.MD`](https://github.com/msojocs/bilibili-linux/blob/3c1e49885d836107ac03da111224081c5cc02d67/docs/%E5%8C%BA%E5%9F%9F%E9%99%90%E5%88%B6.MD)
- [`src/extension/document/response-replace.ts`](https://github.com/msojocs/bilibili-linux/blob/3c1e49885d836107ac03da111224081c5cc02d67/src/extension/document/response-replace.ts)
- [`src/extension/common/bilibili-api.ts`](https://github.com/msojocs/bilibili-linux/blob/3c1e49885d836107ac03da111224081c5cc02d67/src/extension/common/bilibili-api.ts)

关键行为：

- 季/集响应里把 `ep.rights.area_limit`、`badge_info.text` 等区域限制字段清掉，
  并置 `ep.rights.allow_dm = 1`。
- PGC playurl 返回地区不可观看时，按 `hk` / `tw` / `th` 轮询配置的区域服务器，
  请求 `pgc/player/web/playurl`，带 `access_key` 和 `area` 参数；泰国线路需要单独处理
  Referer。成功的区域按 `ep_id` 缓存。
- 东南亚字幕接口：`/intl/gateway/v2/app/subtitle`。

协议细节以上游 [BiliRoaming](https://github.com/yujincheng08/BiliRoaming) 为准；
参考实现里的第三方代理地址不要照搬。

## 弹幕共享

原始资料：

- [`docs/help/弹幕共享.MD`](https://github.com/msojocs/bilibili-linux/blob/3c1e49885d836107ac03da111224081c5cc02d67/docs/help/%E5%BC%B9%E5%B9%95%E5%85%B1%E4%BA%AB.MD)
- [`src/extension/common/dandan-api.ts`](https://github.com/msojocs/bilibili-linux/blob/3c1e49885d836107ac03da111224081c5cc02d67/src/extension/common/dandan-api.ts)

用 dandanplay 补齐其他区域缺失的弹幕：

- 拉取：`GET https://api.dandanplay.net/api/v2/comment/{epId}?withRelated={bool}`，
  取响应里的 `comments`。
- 搜索：`GET https://api.dandanplay.net/api/v2/search/episodes?anime={keyword}`，
  取 `animes` 做剧集匹配。
- 弹幕格式转换和跨区域匹配逻辑参考 dandanplay API 文档。

## 空降 / SponsorBlock / AI 转写

原始资料：

- [`src/extension/common/sponsor-block/`](https://github.com/msojocs/bilibili-linux/tree/3c1e49885d836107ac03da111224081c5cc02d67/src/extension/common/sponsor-block)
- [`src/extension/document/sponsor-block.ts`](https://github.com/msojocs/bilibili-linux/blob/3c1e49885d836107ac03da111224081c5cc02d67/src/extension/document/sponsor-block.ts)
- [`src/inject/common/electron-tool.ts`](https://github.com/msojocs/bilibili-linux/blob/3c1e49885d836107ac03da111224081c5cc02d67/src/inject/common/electron-tool.ts)
- [`res/scripts/transcribe.py`](https://github.com/msojocs/bilibili-linux/blob/3c1e49885d836107ac03da111224081c5cc02d67/res/scripts/transcribe.py)
- [`docs/AiTranscribe.MD`](https://github.com/msojocs/bilibili-linux/blob/3c1e49885d836107ac03da111224081c5cc02d67/docs/AiTranscribe.MD)

SponsorBlock：

- API 基址 `https://bsbsb.top/api`，端点 `skipSegments`、`voteOnSponsorTime`、
  `viewedVideoSponsorTime`、`userInfo`；请求带 `clientName: BilibiliSponsorBlock`。
- 按 `videoID`（bvid）和 `categories` 拉分段，再映射进播放器的 `view_points`
  （`type: 1`、`from`、`to`、`content`、`sponsor_info`）。

AI 兜底识别：

- 下载音频到临时文件（带 B 站 Referer）。
- `faster-whisper` 转写，默认模型 `large-v3-turbo`，有 CUDA 用 fp16，否则 CPU int8。
- 转写文本发给智谱 `https://open.bigmodel.cn/api/paas/v4/chat/completions`，
  模型 `glm-4.5-flash`，要求输出 `start,end,desc` 行。
- 设置项：`enable`、`isSponsorAIDetect`、`bigmodelToken`、`whisperProxy`、`libPath`。

行为与分类以 [BilibiliSponsorBlock](https://github.com/hanydd/BilibiliSponsorBlock)
为准；AI 转写链路可作为本地/远程转写的实现参考。

## 动态番剧

原始资料：[`docs/DynamicAnime.md`](https://github.com/msojocs/bilibili-linux/blob/3c1e49885d836107ac03da111224081c5cc02d67/docs/DynamicAnime.md)

- 直接用 bvid 查番剧详情会失败。
- 读动态时记录 `bvid -> dynamic_id`。
- 用 `https://api.vc.bilibili.com/dynamic_svr/v1/dynamic_svr/get_dynamic_detail?dynamic_id=...`
  取动态详情，`card` 里有 `ep_id`。

## 托盘 / 更新 / 多语言

- 托盘菜单：`src/inject/common/electron-tool.ts`。点击「首页」「设置」时先唤醒并等待
  主窗口就绪再切页；参考 `CHANGELOG` 里休眠后托盘无响应的修复。
- 更新检查：`src/inject/common/update.ts` 用 GitHub Release 替换 Electron 自动更新。
  Rigili 通过 Nix flake 发布，流程不适用，只参考「手动检查 + 提示新版本」的行为。
- 多语言：`docs/Translation.md`、`src/extension/ui/locales/en.ts`、
  `src/extension/common/translation/en.ts`。支持 `zh-CN` / `en`，`zhCn` 归一化为
  `zh-CN`，缺失翻译回退中文；术语表可复用。

## 行为坑

[`CHANGELOG.MD`](https://github.com/msojocs/bilibili-linux/blob/3c1e49885d836107ac03da111224081c5cc02d67/CHANGELOG.MD)
记录了托盘、设置持久化、片尾空降跳转、代理白屏等历史修复，遇到对应问题时再查。
