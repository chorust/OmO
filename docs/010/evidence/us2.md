# US2 evidence（批量序列、T032 并发与范围合并调优、SC-002 复测）

- 日期：2026-12-24
- 主机/工具链：`lizhan-spark`，Linux `aarch64`（kernel `6.17.0-1029-nvidia`），Rust `1.100.0`（`rustc 1.100.0 (0ef1bc386 2026-11-09)`）。
- 固定数据集与请求：`res_0p1`，固定起报 `2026-12-22T00:00:00Z`，`temperature_2m` `mean`，50 站 S0–S49 窗口 1–360h；对照组与复跑均使用发布版 `target/release/omo-worker` 和真实在线用户 ADC（凭据不落盘、不打印）。

## 1. 前置根因修正（T032 对照前的阻塞）

最初 6 组基线显示并发 4/6/8 的 series 中位都约 56.6–58.6 s、`range_requests` 恒为 64：根因是 `read_zarr_series` 逐块同步发起内块 HTTP 读取，内块拉取串行执行，`Scheduler` 并发槽位未被使用。修正为有界并行内块拉取（并行度取自 `store.concurrency_limit()`）并接入持久块缓存后，才进行下文有区分度的 4/6/8 对照。范围合并默认实现位于 `crates/omo-worker/src/zarr/reader.rs:27`（`OMOBENCH_ZARR_MERGE_RANGES` 不为 `"0"` 时默认开启）。

## 2. T032 六组对照（50 站 1–360h，固定输入、发布版 worker、同模式 `--mode sc002`）

每组通过 `OMOBENCH_ZARR_MERGE_RANGES`（`1`/`0`）与 `OMOBENCH_ZARR_CONCURRENCY`（`4`/`6`/`8`）显式传给 harness 并由子 worker 继承（worker `Scheduler::default()` 读取 `OMOBENCH_ZARR_CONCURRENCY` 并限制在 `1..=MAX_CONCURRENCY=8`）。每组 20 次尝试，摘要记录对应 `concurrency_limit` 与 `range_merge_enabled`。

| 范围合并 | 并发 `concurrency_limit` | 样本 JSONL（`/tmp/verify-logs/t032/`） | 成功/尝试（成功率） | 真值核对 | 最大下载 `bytes_read` / 上限 | 重试合计 | 进程峰值 RSS (KB) | Series 中位 (ms) | Series P95 (ms) | 合格（eligible） |
| --- | ---: | --- | --- | --- | --- | ---: | ---: | ---: | ---: | --- |
| 开 | 4 | `m1-c4.jsonl` | 20/20（100%） | 18,000 值/次全符，0 不符 | 6,331,620 B ≤ 8,000,000 B | 0 | 359,172 | 12,290 | 12,843 | ✓ |
| 开 | 6 | `m1-c6.jsonl` | 20/20（100%） | 0 不符 | 6,331,620 B ≤ 8,000,000 B | 0 | 389,012 | 8,856 | 9,546 | ✓ |
| **开** | **8** | `m1-c8.jsonl` | **20/20（100%）** | **0 不符** | **6,331,620 B ≤ 8,000,000 B** | **0** | **399,300** | **6,776** | **6,999** | **✓（胜者）** |
| 关 | 4 | `m0-c4.jsonl` | 20/20（100%） | 0 不符 | 6,331,620 B ≤ 8,000,000 B | 0 | 334,028 | 12,558 | 13,032 | ✓ |
| 关 | 6 | `m0-c6.jsonl` | 20/20（100%） | 0 不符 | 6,331,620 B ≤ 8,000,000 B | 0 | 408,980 | 8,513 | 18,567 | ✓ |
| 关 | 8 | `m0-c8.jsonl` | 20/20（100%） | 0 不符 | 6,331,620 B ≤ 8,000,000 B | 0 | 404,760 | 6,832 | 7,234 | ✓ |

要点：
- **正确性**：6 组共 120 次尝试全部成功返回完整结果（120/120，100% ≥95%），每组每次 `rows=18,000`，`truth_ok=true`，0 值不符、0 缺测差；`verify-010-zarr.py` 与固定参考核对。
- **传输量**：`bytes_read` 最大值各组同为 **6,331,620 B**（`index_bytes=18,496`、`payload_bytes=6,313,124`、`extra_bytes=0`），均远低于 8,000,000 B 下载上限。不同合并设置下 `bytes_read` 相同，说明合并只改变请求聚合方式而不改变载荷字节量。
- **内存与尾部延迟权衡**：c=8 峰值 RSS 约 399–405 MB，比 c=4（334–359 MB）高约 40–65 MB，但在 c=8 处取得最低中位（开合并 6,776 ms vs 6,832 ms 关合并；6,832 与 6,776 差 56 ms 不构成并列最小，最小值唯一）。关合并 c=6 的 P95 为 18,567 ms，尾部明显劣化。
- **胜者选择规则**：在 `eligible`（`truth_ok`、`success_at_least_95`、`downloads_within_limit`、`sc002_worker_precondition_met` 全为真）集合中按 `(median_series_ms, concurrency_limit)` 升序取最小，实现“合格配置中延迟最低者，同分取较低并发”。唯一胜者 = **范围合并开启 + 并发 8**（中位 6,776 ms、P95 6,999 ms，满足 50×360h ≤8,000 ms 目标）。

## 3. 胜者应用与代码一致性核对

- `crates/omo-worker/src/zarr/scheduler.rs:14`：`const INITIAL_CONCURRENCY: usize = 8;`（`MAX_CONCURRENCY` 亦为 8），`Scheduler::default()` 未设环境变量时使用 `INITIAL_CONCURRENCY`。
- 范围合并保持默认开启（`crates/omo-worker/src/zarr/reader.rs:27` 默认非 `"0"` 即开启）。
- 验证脚本内置一致性检查：`scripts/verify-010-zarr.py` 新增 `--scope t032`，直接读取 `scheduler.rs` 的 `INITIAL_CONCURRENCY` 与 `omo-harness.rs` 的 `PROFILE_SCHEDULER_DEFAULT_CONCURRENCY`，要求二者均等于胜者并发数且合并默认值等于胜者合并开关，同时核对胜者满足 SC-002 50×360h 中位目标。另外修复了 harness `profile_concurrency_value(None)` 原先硬编码把 `scheduler_default` 显示为 6 的标签偏差（改为常量 `PROFILE_SCHEDULER_DEFAULT_CONCURRENCY=8` 并由单测覆盖）。

验证命令（实际执行退出码 **0**，`t032_met=true`）：

```bash
python3 scripts/verify-010-zarr.py --scope t032 \
  --reference-json /tmp/omo-zarr-profile-input/oracle.json \
  --series-jsonl /tmp/verify-logs/t032/m1-c4.jsonl \
  --series-jsonl /tmp/verify-logs/t032/m1-c6.jsonl \
  --series-jsonl /tmp/verify-logs/t032/m1-c8.jsonl \
  --series-jsonl /tmp/verify-logs/t032/m0-c4.jsonl \
  --series-jsonl /tmp/verify-logs/t032/m0-c6.jsonl \
  --series-jsonl /tmp/verify-logs/t032/m0-c8.jsonl \
  --evidence-out /tmp/verify-logs/formal/verifier-t032-final.json
```

归档输出：[verifier-t032-20261224.json](verifier-t032-20261224.json)（SHA-256 `da6e7b6ebd97b3f3cfabfe8fd3e08fe0d97d515746a5ec4c2165292d40ea8863`）。其中 `all_six_groups_eligible=true`、`winner={"concurrency":8,"range_merge_enabled":true,"median_series_ms":6776,"p95_series_ms":6999, ...}`、`applied_scheduler_initial_concurrency=8`、`harness_scheduler_default_concurrency=8`、`applied_range_merge_default_enabled=true`、`applied_matches_winner=true`、`winner_sc002_50x360_median_met=true`。

T032 原始 JSONL SHA-256（位于采集机 `/tmp/verify-logs/t032/`）：

| 文件 | SHA-256 |
| --- | --- |
| `m1-c4.jsonl` | `27c18603bca858409283abe34fb8b6bd3a5f06c861ac76ae2a6d587af8fc139b` |
| `m1-c6.jsonl` | `a8e4139596f9eccf75b73a3c556d29d3cd867bba3ee4893002baab3fafa53ea0` |
| `m1-c8.jsonl` | `5cb198bcc8b38887d1766aff2bfc9a78dd0373ec5a052c03d0878d5ea4090dc4` |
| `m0-c4.jsonl` | `f55e9d76403beee997674bf754339f4c2c80753e1f71e11d8c1cbbdb75208f75` |
| `m0-c6.jsonl` | `672ed704655913191d04a68114026aa9116b49a3e1a42916d46f000d6567c7fc` |
| `m0-c8.jsonl` | `da61ecb069d6a34bf1c493c998235f0534405a22f6ae2d1f6352cb1d1cf2f6f9` |

## 4. 应用胜者后的单站与多站复跑（纯代码默认，不设任何覆盖环境变量）

复跑前以 `cargo +1.100.0 build --release --locked -p omo-worker`（21:08 完成，晚于 20:20 的 `scheduler.rs` 修改）构建发布版 worker，并在清除 `OMOBENCH_ZARR_CONCURRENCY` 与 `OMOBENCH_ZARR_MERGE_RANGES` 的环境下用 `./target/release/omo-harness zarr-profile ... --mode sc002 --iterations 20` 依次串行运行（期间不并行任何编译或测试）。三份摘要均实测记录 `concurrency_limit=8`、`concurrency_source="scheduler_default"`、`range_merge_enabled=true`、`range_merge_source="default_enabled"`、`sc002_worker_precondition_met=true`。

| 复跑场景 | JSONL | 成功/尝试 | 真值 | 中位 / P95 (ms)（SC-002 上限） | 最大下载 B / 上限 B | 重试 | 验证器判定 |
| --- | --- | --- | --- | --- | --- | ---: | --- |
| 单站 1–48h | `sc002-default-c8-s1-48.jsonl` | 20/20 | 0 不符（48 值/次） | **1,371 / 1,421**（≤2,000） | 211,044 / 300,000 | 0 | `sc002_worker_series_met=true` |
| 单站 1–360h | `sc002-default-c8-s1-360.jsonl` | 20/20 | 0 不符（360 值/次） | **3,276 / 3,619**（≤4,000） | 1,587,865 / 2,000,000 | 0 | `sc002_worker_series_met=true` |
| 陕西 50 站 1–360h | `sc002-default-c8-50-360.jsonl` | 20/20 | 0 不符（18,000 值/次） | **6,791 / 7,248**（`end_to_end_ms` P95 7,249；≤8,000） | 6,331,620 / 8,000,000 | 0 | `sc002_worker_series_met=true` |
| 陕西区域 24h 首图（同步复跑确认） | `sc002-default-c8-map24.jsonl` | 20/20 | `map_inspect` 抽查 20/20 相符 | submit-to-rendered **1,863 / 2,053**（≤4,000） | 1,260,756 / 2,000,000 | 0 | `sc002_worker_map_met=true` |

复跑官方核验：`verify-010-zarr.py --scope profiles` 对上述三份序列 + `sc003-first.jsonl` + 三份地图 JSONL + `live_v2_v4_results.json` 加 `--require-sc002 --require-map-gates` 运行，退出码 **0**，`all_sc002_worker_series_met=true`、`all_sc002_worker_map_met=true`、`all_series_truth_ok=true`、`all_map_truth_ok=true`（命令全文和归档 JSON 见 [performance.md](performance.md)）。

## 5. 测试与边界

- `cargo +1.100.0 test --locked -p omo-worker zarr`（含 `zarr_batch`、`zarr_single`、`zarr_cache` 与调度器并发测试）在合并 `zarr` 过滤运行中全部通过（worker 包匹配 124 项）；harness `zarr_profile` 相关单测在 `--features in-process-engine --bin omo-harness` 全套 **13 passed, 0 failed** 中全部通过（含并发边界与来源标签、默认并发常量断言）。
- 串行内块基线时延（约 58.5 s）在引入有界并行内块读取后消除；`bytes_read` 始终等于载荷+定位索引字节，`extra_bytes=0`，调度器有界重试与取消策略未放宽（`zarr_scheduler_retries_at_most_three_times` 等测试通过）。
- **范围外限制**：上述 SC-002 数据为 worker 协议与地图加载/渲染耗时（目录/坐标预热、目标预报值每样本前清除），不含桌面窗口合成与像素呈现。桌面 UI submit-to-presentation 未测，因此 US2 的产品级交互延迟不在此宣称通过（详见 [README.md](README.md) SC-002 行）。
