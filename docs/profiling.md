# 性能分析：用 profile 数据指导源码重构

这套流程一次运行同时采集三类数据：LLVM 插桩计数（函数/行执行次数）、perf 采样（时间、线程归因）和每秒帧率日志。它用来回答“哪里热、哪里从未执行、时间花在哪个线程/函数”，不改变发布构建的编译选项。

首次使用或改动 `flake.nix` 后，重新进入 dev shell（`direnv reload`），确保 `llvm-profdata` / `llvm-cov` 可用。

## 为什么用覆盖率插桩而不是 PGO 编译

`-Cinstrument-coverage` 和 PGO 的 `-Cprofile-generate` 都是 LLVM 插桩，但前者额外生成源码映射，能直接得到函数计数、行计数和逐行注解；后者主要供编译器做内联和代码布局，人工读 CFG 计数不方便。当前 stable Rust 不生成分支覆盖数据（`BRF: 0`），分支预测和缓存行为用 `perf stat` / `cachegrind` 补。

发布构建不启用任何插桩。分析构建单独放在 `target/profile`，不会污染普通 `target/release`。

## 流程

```bash
# 一次完成：增量构建、采集覆盖率/perf/帧率、生成全部报告
# 正常关闭主窗口后自动生成报告
just profile

# 想清掉插桩构建和 profile 数据时：
just clean          # 会删除整个 target
rm -rf target/profile  # 或只删除 profile 数据
```

`profile` 每次都是独立会话：开始前清掉上一次的 raw/perf/帧率/报告，所以不会混入旧二进制或旧数据。构建走 Cargo 的增量检查，没有额外的 build 步骤。

如果某类功能很重要，直接用同样的场景再跑一次 `just profile` 即可。

### 自动滚动采集

需要无人值守、可重复的首页滚动数据时：

```bash
RIGILI_PROFILE_AUTOSCROLL=1 just profile
```

应用会等首页加载，然后在首页上下往返滚动约 8 秒后自动退出并生成报告。它只派发指针滚动事件，不点击、不翻页，适合对比滚动路径的改前/改后。`RIGILI_PROFILE_AUTOSCROLL=fast` 用更大的滚动步长，`=deep` 持续向下滚动以覆盖分页加载；其余场景仍按下面的脚本手动采集。

要看真实掉帧而不只是帧率日志时，用 `profiler` feature 构建，并把 `RIGILI_FRAME_LOG=1` 与自动滚动一起打开：每秒额外输出 `frame:` 行，含 draw 时长 p50/p95/p99/max 和呈现间隔。

```bash
RIGILI_FRAME_LOG=1 RIGILI_PROFILE_AUTOSCROLL=fast \
    cargo run --release -p rigili_app --features profiler
```

## 建议的采集场景

按固定脚本操作，尽量覆盖你真实的使用方式：

- 启动到首页，等图片和推荐流加载完；
- 滚动首页/热门/搜索页，打开几个详情页；
- 播放一个视频：播放、暂停、倍速、清晰度、全屏、弹幕开关；
- 打开评论、回复、表情面板；
- 搜索、切换搜索类型、进入用户空间/动态/历史/收藏；
- 最小化/恢复、调整窗口大小；
- 正常关闭窗口。

一次 3–10 分钟即可。不要只采集“空闲”状态，也不要让空闲时间占满整个会话。

## 报告怎么读

`target/profile/report/`：

- `summary.txt`：按文件的 region/function/line 覆盖汇总，先看整体分布；
- `hot-functions.tsv`：执行次数最多的 200 个函数，含 `文件:行`；次数不等于耗时，必须和 `perf` 对照；
- `cold-functions.tsv`：workspace crate 里执行次数为 0 的函数，用来找热模块中的冷路径（很多是合法的错误处理，不要机械删除）；
- `hot-lines.tsv`：执行次数最多的 200 行；循环体行会被放大，回到 `annotated/` 看上下文；
- `hot-files.tsv`：按累计行执行次数排序的文件；
- `annotated/`：热文件前 10 名的逐行计数注解；
- `coverage.lcov`：原始 LCOV，可用于自定义查询；
- `profdata.txt`：`llvm-profdata show` 输出，包含每个函数的内部 block 计数；
- `perf-symbols.txt`：perf 采样的函数自耗时排行；
- `perf-threads.txt`：perf 采样按线程/命令的分布，用来区分 UI 线程和后台解码线程；
- `perf-children.txt`：perf 的包含子树耗时；
- `perf-summary.txt`：perf 事件计数和采样时长；
- `flamegraph.svg`：perf 火焰图（dev shell 有 `stackcollapse-perf.pl` 和 `flamegraph.pl` 时生成）；
- `fps-summary.txt`：每秒帧率的最小/中位/平均/最大值；
- `fps-values.txt`：原始每秒帧率；
- `info.txt`：构建、git revision、会话数量。

报告只统计 `crates/` 下的项目代码；依赖的计数仍在 `coverage.lcov` 和 `profdata.txt` 里。需要看不在前 10 名的文件时，可以直接用 `coverage.lcov` 或 `profdata.txt` 查询，不需要额外命令。

## 和 perf / 堆剖析配合

`profile` 已经在 perf 下启动应用，因此 `perf-symbols.txt`、`perf-threads.txt` 和 `fps-summary.txt` 会随一次采集一起生成，不需要再手动跑 perf。

插桩会改变内联和代码布局，所以这份 perf/帧率数据适合做**相对比较**（改前 vs 改后），不适合当作绝对帧率。需要绝对时间时，再用未插桩的 release + perf：

```bash
cargo build --release -p rigili_app
perf record -e cycles:u --user-callchains -g -F 999 -o /tmp/rigili.perf -- ./target/release/rigili
perf report --stdio -i /tmp/rigili.perf -g none --no-children --sort symbol
```

分配热点用 `just run-heap-profile` 或 `heaptrack`。把“调用次数多”和“耗时/分配多”交叉，再决定改哪里。

## 注意

- `cold-functions.tsv` 只包含被优化后仍保留并插桩的函数；被内联或彻底删除的代码不会出现。
- 插桩会改变内联和代码布局：计数可信，时间适合相对比较；绝对时间用未插桩的 release + perf。
- 插桩版运行会明显变慢，属于正常现象；`fps-summary.txt` 只用于同构建下的前后对比。
- workload 决定结论。只按固定脚本操作才能在不同版本之间比较。
- 必须正常关闭窗口；`kill -9` 会丢掉未落盘的计数。
- `llvm-profdata` 必须和 rustc 的 LLVM 版本匹配；dev shell 通过 `llvm-tools` 提供，不要换成系统里的另一份 LLVM。
- 发布构建、Nix 包和 CI 都不受这套流程影响。

## 相关文件

- `justfile`：`profile` 命令
- `scripts/profile.sh`：一次采集入口（增量构建、perf、帧率、报告）
- `scripts/profile-report.sh`：合并、导出和报告生成
- `scripts/profile-lcov.awk`：LCOV 解析和 workspace 过滤
