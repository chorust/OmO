# T058 性能与真值汇合证据

## 结论摘要（2026-12-24 基线复测 + 2026-12-25 SC-003/UI/T059 增补更新）

- **SC-001 独立源真值**：默认 `python3 scripts/verify-010-zarr.py`（不带 `--reference-json`，现场重跑 `docs/spikes/wn3-zarr/oracle.py` 生成固定基准）退出码 **0**：18,000 个多站气温 + 360 个锚点气温 + 48 个锚点风速 + 6,461 个区域气温（`91×71`）= **24,869 个位置**全部匹配（区域缺测 0），`res_0p1` 与 `res_0p05` 两组已发布分位数（`p10`/`p90`）首末 8 个端点独立在线读取全部 `ok`。归档输出：[verifier-reference-20261224.json](verifier-reference-20261224.json)（SHA-256 `510c1db62a4239620e444f2b445c51acfd06ce9cb100f70fcf530d247e4e5e46`）。
- **SC-002（worker/产品逻辑层，最终应用默认并发 `c=8` + 默认范围合并开启，无任何环境变量覆盖）**：四个场景（单站 48h、单站 360h、50×360h、陕西区域第 24h 首图）均 20/20 成功（100% ≥ 95%）、逐值真值 0 不符、0 重试、最大下载量全部低于上限、中位时延全部达标。`verify-010-zarr.py --scope profiles --require-sc002 --require-map-gates` 严格模式退出码 **0**，`all_sc002_worker_series_met=true`、`all_sc002_worker_map_met=true`。
- **SC-003（首次 ≤6s 中位临界波动 + 窗口全链路未达标；复用零重下达标）**：worker 层首次查询（每样本全新 `omo-worker` 进程 + 全新空 `data_dir`）在 **2026-12-24 轮** 20/20 成功、真值 0 差异，中位 **5,578.847 ms ≤ 6,000 ms**（官方验证 `all_sc003_first_met=true`、退出码 0）；但在 **2026-12-25 当前代码（含 `ActivePermit` 修复）重测轮** 20/20 成功、真值 0 差异下，因公网 GCS 时延整体上移，最近秩中位为 **6,263.772 ms > 6,000 ms**（P95 6,707.0 ms，官方验证 `all_sc003_first_met=false`、`all_series_truth_ok=true`、退出码 1）——两轮均如实归档保留，证明 worker 首次链路处于 6s 门槛临界并随网络波动。**真实桌面窗口 20 次全新空数据目录冷启动补测**（2026-12-25 在专用 Xvfb `:146` 顺序完成）20/20 成功、独立 Python Zarr 真值 0 差异，但从切到 Zarr（计入权限核验与目录发现）到界面呈现的最近秩中位为 **20,025.769 ms**（P95 27,110.701 ms），**未达到 SC-003 全链路 6s 门槛**（其中 Zarr 目录发现本身中位 13,214 ms；仅提交按钮到界面呈现中位 1,744.8 ms，但按 SC-003 原文不计入该子区间口径）。热查询/复用零重复下载保持全部达标：warm 单站 48h 20/20 `bytes_read=0`（中位 272 ms）；地图重复加载第 2、3 轮 `bytes_read=0`、`validation_bytes=0`（15 ms）；重开 worker 进程后同版本重查 `bytes_read=0` 且结果完全相等（既有复用与缓存代码未变）。
- **SC-004（worker 地图加载+渲染层）**：20 条 48 帧序列共 **960 次**逐时切换中 **960 次（100.0%）< 100 ms**（每条序列均满足 ≥95% 且 ≥46/48），中位 25 ms、P95 25 ms；48→49 跨块切换中位 **25 ms**；错误时间标签 **0**；原值抽查 `truth_checked_total=960`、`truth_mismatches_total=0`。`any_sc004_worker_met=true`。
- **分层边界说明**：本节上方 SC-002/SC-003 及 SC-004 worker 序列的时延均为 **worker IPC / `map_load_field`+`map_render_tiles` 耗时**（摘要 `scope` 注明 *excludes desktop UI compositing*）。**桌面窗口真实 UI 时延**另于 2026-12-25 在 Xvfb `:128` 真实窗口上实测：SC-004 48 次热切换 **48/48 画面与时间同步 ≤100 ms**（中位 65.96 ms、P95 83.81 ms）、未预热 48→49 错误标签 0、23 条 SQL 预览 UI 单调计时中位 12 ms（P95 13 ms），全部通过官方验证器门控（见 [us3.md](us3.md) §1 与 [verifier-us3-ui-20261225.json](verifier-us3-ui-20261225.json)），`README.md` 的 **SC-004 已更新为达标**。**SC-003 桌面窗口 20 次冷启动**已按每轮全新空数据目录在专用 Xvfb `:146` 实测完成（全链路口径中位 20,025.769 ms，未达 6s，见下方补测小节）；SC-002 四场景完整窗口 20 次冷启动中位仍未做窗口门槛复测，SC-003 与 SC-002 均保持“部分达标”如实标注。

## 运行环境与数据版本

- 日期：2026-12-24；主机 `lizhan-spark`（参考机），Linux `aarch64`（kernel `6.17.0-1029-nvidia`）。
- 工具链：Rust `1.100.0`（`rustc 1.100.0 (0ef1bc386 2026-11-09)`）、Python `3.13`、zarr-python `3.4.2`、NumPy `2.5.2`、requests `2.33.1`。
- 固定样本：`res_0p1` 基准起报 `2026-12-22T00:00:00Z`（`init_time` 固定小时 `26064`），锚点 `(34.3°N, 108.9°E)`，50 站样本 S0–S49，指标 `temperature_2m` `mean`（导出侧另验 `p90`）。
- 发布版被测二进制：`target/release/omo-worker`（`cargo +1.100.0 build --release --locked -p omo-worker`，`scheduler.rs` 默认并发修改时间 20:20，二进制构建 21:08，全部默认并发复跑在二进制构建之后执行）与 `target/release/omo-harness`（`--no-default-features --features in-process-engine`）。在线 bootstrap 使用本机用户 ADC（不打印、不复制凭据）。
- 统计规则（与 spec 一致）：失败样本排在成功样本之后；20 次时最近秩中位取第 `⌈20×0.50⌉=10` 项、P95 取第 `⌈20×0.95⌉=19` 项，若落入失败项即未达标；下载上限按成功任务 `scan_metrics.bytes_read`（= `index_bytes + payload_bytes`，含重试与额外字节 `extra_bytes`，身份/版本校验 `validation_bytes` 单列报告）核对；1 MB = 1,000,000 B。

## 独立真值核对（SC-001，T023/T058）

命令（现场重新执行 `oracle.py` 在线读取固定参考源，不复用本地参考 JSON；另用无缓存 `zarr-python` 正交读取区域、独立读取两组分位数首末端点）：

```bash
python3 scripts/verify-010-zarr.py
```

退出码 `0`。输出核对项：

| 核对项 | 实际结果 |
| --- | --- |
| `station_temperature_positions`（50×360） | 18,000，位置集合 `verify_series_positions` 校验通过 |
| `anchor_temperature_positions`（1×360） | 360，通过 |
| `anchor_wind_positions`（百米风速前 48h） | 48，通过 |
| `native_region_source_check`（`temperature_2m_mean`，lead index 23，bbox `[31,40,105,112]`，北向上行序） | shape `[91,71]`，`matched_values: 6461`，`missing_values: 0` |
| `quantile_endpoint_checks`（`res_0p1` `temperature_2m_p10/p90` 与 `res_0p05` `station_head_temperature_2m_p10/p90` 各 first/last） | 8/8 `status: "ok"`（不同组数组独立读取，未拿 0.1° 温度当 0.05° 对照） |
| 四项位置数合计 | 18,000 + 360 + 6,461 + 48 = **24,869** |

注：默认 `reference` scope 的输出 JSON 中 `timing_evidence` 与 `fault_evidence` 字段为该 scope 源码内固定的 `"not_run"` 声明（附 `live_only_skips` 说明该 scope 只读源、不驱动产品会话），其真实计时与故障证据由下方 `profiles` scope 与离线/T057 运行给出并记录于本文、`us1.md` 与 [faults.md](faults.md)。

## SC-002 目录与坐标就绪场景（最终应用默认并发 c=8、merge on、零环境变量覆盖）

运行环境变量显式清除：`env -u OMOBENCH_ZARR_CONCURRENCY -u OMOBENCH_ZARR_MERGE_RANGES`。三份序列摘要均记录 `concurrency_limit=8`、`concurrency_source="scheduler_default"`、`range_merge_enabled=true`、`range_merge_source="default_enabled"`、`sc002_worker_precondition_met=true`、`group_cache_hit_samples=20`、`uncached_target_samples=20`（会话目录/坐标已预热，每样本测前清内块缓存，目标预报值未在本地持有）。

命令形状（`--iterations 20 --mode sc002`，分别配 `--start-h/--end-h` 与站点 CSV）：

```bash
env -u OMOBENCH_ZARR_CONCURRENCY -u OMOBENCH_ZARR_MERGE_RANGES \
  ./target/release/omo-harness zarr-profile \
  --worker ./target/release/omo-worker \
  --config /tmp/omo-zarr-live-probe-9s7019sw/bootstrap.json \
  --live-input /tmp/omo-zarr-live-probe-9s7019sw/live-input.json \
  --station-file /tmp/omo-zarr-profile-input/anchor.csv \
  --reference-file /tmp/omo-zarr-profile-input/oracle.json \
  --mode sc002 --start-h 1 --end-h 48 --iterations 20
```

| 场景 | 成功/尝试（完整率） | 重试（`scheduler_retries`） | 原值真值 | Series roundtrip 中位 / P95 (ms) | `end_to_end_ms` 中位 / P95 (ms) | 分项字节 `index / payload / extra / validation`（每次，B） | 最大 `bytes_read` vs 上限 (B) | 判定（worker） |
| --- | --- | ---: | --- | --- | --- | --- | --- | --- |
| 单站 1–48h（`sc002-default-c8-s1-48.jsonl`） | 20/20（100%） | 0 | 48 值/次 × 20，0 不符、0 缺测差 | **1,371 / 1,421**（上限 2,000） | 1,371 / 1,421 | 1,156 / 209,888 / 0 / 1,104 | **211,044 ≤ 300,000** | `sc002_worker_series_met=true` ✓ |
| 单站 1–360h（`sc002-default-c8-s1-360.jsonl`） | 20/20（100%） | 0 | 360 值/次 × 20，0 不符、0 缺测差 | **3,276 / 3,619**（上限 4,000） | 3,276 / 3,619 | 9,248 / 1,578,617 / 0 / 8,831 | **1,587,865 ≤ 2,000,000** | `sc002_worker_series_met=true` ✓ |
| 陕西 50 站 1–360h（`sc002-default-c8-50-360.jsonl`） | 20/20（100%） | 0 | 18,000 值/次 × 20，0 不符、0 缺测差 | **6,791 / 7,248**（上限 8,000） | 6,791 / **7,249** | 18,496 / 6,313,124 / 0 / 17,662 | **6,331,620 ≤ 8,000,000** | `sc002_worker_series_met=true` ✓ |
| 陕西区域第 24h 首图（`sc002-default-c8-map24.jsonl`） | 20/20（100%） | 0 | `map_inspect` 抽查 `truth_checked=20`、0 不符（全区域 6,461 值另在 SC-001 独立核对） | `load_ms` 中位/P95 = **1,858 / 2,047**；`render_ms` = 5 / 5 | `submit_to_rendered_ms` 中位/P95 = **1,863 / 2,053**（上限 4,000） | 每样本最大 `bytes_read` 1,260,756（`all_downloads_within_limit=true`） | **1,260,756 ≤ 2,000,000** | `sc002_worker_map_met=true`、`sc002_median_4s_met=true` ✓ |

口径说明：
- 序列 `--mode sc002` 下 `discovery_ms` 记为 0（会话目录与坐标已在会话内预热），`end_to_end_ms` 与 `series_roundtrip_ms` 同口径测量 worker `series` 请求到本地 Arrow 结果发布；50×360 的 `p95_e2e_ms`（7,249）与 `p95_series_roundtrip_ms`（7,248）相差 1 ms 来自样本中 `end_to_end_ms` 浮点毫秒与整数毫秒序列的原值差异，两列均按验证器原始输出列出。
- 地图首图为 worker `map_load_field` + `map_render_tiles` 墙钟时间，**不含桌面合成器与窗口呈现**。

## SC-003 首次查询与数据就绪复用

### 首次单站 48h（每样本全新 worker 进程 + 全新空 `data_dir`，20 次）

样本来自真实产品协议序列（`zarr_discover` 权限与目录核验 + `series` 含坐标加载、`load_group`、分片索引与数据下载、Arrow 结果生成）在 20 个隔离进程中的测量，导出为标准 profile JSONL `sc003-first.jsonl`（摘要 `mode="sc003_first"`、`requested_window_h={start_h:1,end_h:48}`），由 `verify-010-zarr.py` 按参考真值逐样本核对 `rows=48`、`truth_checked_values=48`、`missing_values` 与参考一致：

| 指标 | 实测值 | 门槛 | 判定 |
| --- | ---: | --- | --- |
| 成功/尝试 | 20/20（100%） | ≥95% | ✓ |
| Series（含权限/目录/坐标/数据）中位 | **5,578.847 ms** | ≤ 6,000 ms | ✓ `sc003_first_met=true` |
| P95 | 6,017.781 ms | 报告项（规格门槛为中位 ≤6 s） | 如实报告 |
| 最大下载 `bytes_read` | 211,044 B（index 1,156 + payload 209,888；`extra_bytes=0`；`validation_bytes=1,104` 另列） | 上限 300,000 B | ✓ |
| 重试 | 0 | 报告项 | ✓ |
| 真值核对 | 每样本 48 值 × 20，0 不符、0 缺测差 | 全符 | ✓ |

边界说明：该口径覆盖 worker 进程内从请求进入到结果发布的完整权限/目录/坐标/下载链路（同 worker 内权限核验计入），但**不含桌面窗口首帧绘制与 UI 合成**；若把进程冷启动 `hello` bootstrap 也叠加（`process_to_result_ms`），耗时另高于 5,578.85 ms 的系列口径。该 2026-12-24 原始 JSONL 已永久归档进仓库为 [sc003-first-worker-20261224.jsonl](sc003-first-worker-20261224.jsonl)（`/tmp` 清理后仍可复核）。

### 2026-12-25 SC-003 补测：当前代码 worker 重测 + 真实桌面窗口 20 次冷启动

#### A. worker 层两轮同口径对比（每样本全新 `omo-worker` 进程 + 全新空 `data_dir`，20 次）

两轮请求口径完全一致（`mode="sc003_first"`、窗口 `{start_h:1,end_h:48}`、指标 `temperature_2m_mean`、锚点单站 `34.3,108.9`），均计入 worker 内权限核验、`load_group` 目录与坐标加载、分片索引与数据下载、Arrow 结果写入。2026-12-25 重测时 `omo-worker` 已包含本轮新增的 `scheduler.rs` `ActivePermit` 取消许可 RAII 修复（与 SC-003 首次串行路径无交互），不含任何并发计时任务（测量时主机 CPU 占用实测约 2.6%）：

| 指标 | 2026-12-24 轮（[sc003-first-worker-20261224.jsonl](sc003-first-worker-20261224.jsonl)） | 2026-12-25 当前代码重测轮（[sc003-first-worker-20261225.jsonl](sc003-first-worker-20261225.jsonl)） |
| --- | --- | --- |
| 成功/尝试 | 20/20（100%） | **20/20（100%）** |
| 逐样本真值核对 | 48 值/次全对（总不符 0） | **48 值/次全对（总不符 0）** |
| 冷下载字节 | 每样本 211,044 B | **每样本 211,044 B** |
| Series 最近秩中位（官方 `_nearest_rank`） | **5,578.847 ms（≤6,000 达标）** | **6,263.772 ms（>6,000 超标）** |
| P95（第 19 项） | 6,017.781 ms | **6,707.0 ms** |
| 最小 / 异常样本 | 常规约 5.4–5.6 s | 第 1–7 次约 5.48–5.75 s，第 8 次出现一次 **141,063.7 ms** 公网传输/重试异常样本，第 9–20 次集中在约 **6.26–6.71 s** |
| 官方 `verify-010-zarr.py` 结果 | `all_sc003_first_met=true`、`all_series_truth_ok=true`，**退出码 0**（[verifier-sc003-worker-20261224.json](verifier-sc003-worker-20261224.json)） | `all_sc003_first_met=false`、`all_series_truth_ok=true`，**退出码 1**（[verifier-sc003-worker-20261225.json](verifier-sc003-worker-20261225.json)） |

复测命令（两轮均用同一官方验证器、同一 `oracle.json` 基准，退出码与上表完全对应）：
```bash
python3 scripts/verify-010-zarr.py --scope profiles \
  --reference-json /tmp/omo-zarr-profile-input/oracle.json \
  --sc003-first-jsonl docs/010/evidence/sc003-first-worker-20261224.jsonl \
  --evidence-out docs/010/evidence/verifier-sc003-worker-20261224.json   # rc=0
python3 scripts/verify-010-zarr.py --scope profiles \
  --reference-json /tmp/omo-zarr-profile-input/oracle.json \
  --sc003-first-jsonl docs/010/evidence/sc003-first-worker-20261225.jsonl \
  --evidence-out docs/010/evidence/verifier-sc003-worker-20261225.json   # rc=1（all_sc003_first_met=false）
```
正反两退出码证明验证器如实区分时延达标与超标，且两轮全部数值真值核验均通过。worker 层 SC-003 首次 ≤6s 结论因此为 **网络敏感、临界波动（一轮达标、一轮超标）**，不再无条件宣称 worker 层当前必过 6s。

#### B. 真实桌面窗口 20 次全新空数据目录冷启动首开（SC-003 UI 补测，未达 6s）

- **环境与隔离**：专用 Xvfb `:146`（`1440×960`）+ 独立私有 `dbus-daemon`/AT-SPI 总线（不串其他窗口）；release `omo-app`（含本轮修复）+ release `omo-worker`。串行跑 20 轮，**每轮**均使用**全新空 `OMOBENCH_APP_DATA_DIR`** 与**全新空 worker `data_dir`**（启动前断言目录为空、无任何本地预测数据或草稿），全新 `omo-app` 与 `omo-worker` 进程，保留合法 ADC 登录（`CLOUDSDK_CONFIG`）。目录使用两条真实条目（默认 OM `ecmwf_ifs.temperature_2m` + `wn3_zarr.res_0p1`）以避免启动 `check_all` 拖慢后台检查；每轮在计时开始前先等到 `ENGINE READY` 与持续 2s 的 `Stage: idle`（预查询启动到空闲中位 **64,896.3 ms**，作为环境准备单独记录、不计入查询区间，站点 CSV 在 `t0` 前已预导入确认，另有把 CSV 导入也算入的次口径一并报告）。
- **计时区间**：外部单调时钟 `time.monotonic()`。主口径 `t0` 为用户在界面激活 `Entry:` 切换到 `wn3_zarr.res_0p1`（触发权限核验与目录发现 `discover_zarr`）的瞬前，`t1` 为 UI 出现 `Series received` 结果状态的瞬后；中间包含真实 UI 窗口设置（`Window (h)` 设为 `1`–`48`，导出侧车核验 `requested=[1,48]`）与点击 `Submit station batch`。
- **真值核验（计时区间外）**：每次 `t1` 后通过 `Export` 导出 CSV 及 `.csv.omo.json` 侧车，读取实际 `zarr.reference_time_utc`、实际指标与 CSV 网格坐标，用**独立的 Python `zarr-python` + HTTPS GCS**（复用 `docs/spikes/wn3-zarr/oracle.py` 的 `GcsHttpStore`）独立读取对应 1–48 时效点值逐点核对；导出和独立读取均发生在 `t1` 之后，不占计时。

| 口径 / 指标（20 次） | 最近秩中位（第 10 项） | P95（第 19 项） | 范围 / 说明 | 是否满足 SC-003 ≤6s |
| --- | ---: | ---: | --- | --- |
| **主口径：切到 Zarr（含权限核验+目录发现）→ 窗口 1–48 设置与提交 → UI 呈现 48 行** | **20,025.769 ms**（普通中位 20,094.6 ms） | **27,110.701 ms** | 单次范围 19,382.455 – 35,332.713 ms | **未满足（`sc003_median_met=false`）** |
| 次口径：连 `t0` 前的站点 CSV 路径输入/导入确认也一并算入 | 27,814.583 ms | 34,555.572 ms | 比主口径再多约 6s CSV 导入准备 | 未满足 |
| 拆解项：仅 `Submit station batch` 按钮动作 → UI 呈现（**不属于 SC-003 全链路口径**） | 1,744.798 ms | 2,179.993 ms | 仅供定位瓶颈拆解；SC-003 原文明确计入权限/目录/坐标准备，**不以该子区间宣称达标** | 不适用（不纳入达标判定） |
| Zarr 目录发现阶段本身耗时（`t0` → `Group res_0p1`/`Zarr ready`） | **13,214 ms** | — | min 12,816 ms / max 28,145 ms | 仅发现阶段已超 6s |

- **成功率与真值/下载核验**：20/20 全部 `status=ok`（100%），每轮 `ui_reported_rows = rows = 48`、`leads_complete_1_48 = true`（1–48 时效无缺口），使用默认选中的单指标 `dewpoint_temperature_2m_mean`（discovery 后 `zarr_selected_metrics=[0]`），20 份导出 CSV 与独立 Python Zarr 真值对比**总差异 = 0**。每轮 `Last scan` 冷下载字节恒为 **217,361 B**（20 轮集合 `{217,361}`），证明每轮确实从零本地缓存冷下载、没有跨轮缓存复用。
- **过程透明说明**：20 个样本每次都记录了 1 次脚本的 `Refresh Zarr access` 重试（脚本规则在 8s 未见到完成文本或读到 `Zarr access unavailable` 标签时触发一次重试）；该重试等待**完整计入**上述主口径 ~20.0s 中位内，未被剔除。即便完全不看重试叠加，单 Zarr 目录发现中位本身已达 **13.2s**，加上窗口准备与约 1.7s 提交呈现，也显著高于 6s 上限，因此未达标结论稳健。
- **完整逐样本与汇总证据**：[sc003-ui-cold-20261225.json](sc003-ui-cold-20261225.json)（含全部 20 条原始记录、每轮阶段耗时、冷下载字节、侧车窗口/指标、真值差异数及方法说明）。

### 热查询、缩窗/重复查询与缓存复用（已持有内块零重复下载）

| 场景 | 样本数与成功 | 时延（实测） | 已覆盖值与定位索引重下字节 | 核验结论 |
| --- | --- | --- | --- | --- |
| 单站 48h warm 重复查询（同一 worker 预热后测量） | 20/20（`warm-s1-48.jsonl`，`mode=warm`） | `series` 往返中位 **272 ms** / P95 **336 ms**；`end_to_end_ms`（含重复目录发现 `discovery_ms`）中位 **3,038 ms** / P95 **3,181 ms** | `bytes_read` 最大 **0 B**（`index_bytes=0, payload_bytes=0, extra_bytes=0`；身份/版本 `validation_bytes=1,104 B` 单列） | 验证器 `truth_ok=true`、`sc002_worker_series_met=true`（按 worker 往返） |
| 单站 48h cold 对照（每样本新 worker/空目录，`cold-s1-48.jsonl`） | 20/20（`mode=cold`） | `series` 中位 **1,369 ms** / P95 **1,429 ms**；`end_to_end_ms`（`discovery_ms` 中位约 4.59 s + series）中位 **5,996 ms** / P95 **6,212 ms** | 每样本下载 **211,044 B** | `truth_ok=true`；`discovery_ms` 计入 `end_to_end_ms` |
| 地图重复加载（`map-reuse.jsonl`，`lead_h=24`，每轮换新 `field_id` 防止 field 缓存代答） | 3 轮全 `status=ok` | 第 1 轮 6,699 ms → 第 2、3 轮各 **15 ms** | 第 1 轮 `bytes_read=1,260,756 B`（`range_requests=10`）→ 第 2、3 轮 **`bytes_read=0`、`range_requests=0`、`validation_bytes=0`**，`reused_blocks=6` | `sc003_map_reuse_met=true`、`any_sc003_map_reuse_met=true`（验证器直接查第 2/3 轮 `bytes_read==0`） |
| 重开 worker（同持久缓存目录）同版本重查 | 重开前后各 1 轮，`reopened_values_equal=true` | 首次 4,889.76 ms → 重开后 **3,782.16 ms**（含重开后重新目录发现 `catalog_ms=3,508`） | 首次 `bytes_read=211,044` → 重开后 **`bytes_read=0`、`index_bytes=0`、`payload_bytes=0`、`extra_bytes=0`**（版本核验 `validation_bytes=1,104 B` 单列，`reused_blocks=1`） | 验证器直接数值核对为 `true` |

## SC-004 热切换、跨块与读数一致性（worker 层）

文件 `map-switch20.jsonl`（`zarr-map-profile --mode switch`，区域第 1–48h 数据预就绪后从 48 切回 1 再逐时切到 48，共 20 条序列；切后另发不计时的 `map_inspect` 原值抽查）：

| 指标 | 实测 | SC-004 目标（worker 层对照） | 结果 |
| --- | --- | --- | --- |
| 序列数与切换总数 | 20 序列 × 48 = 960 次；满足 ≥95% 的序列数 = 20/20 | 20 次序列全部达标 | ✓ `sc004_switch_ratio_met=true` |
| <100 ms 切换比例 | **960 / 960 = 100.0%** | ≥95%（48 次中至少 46 次） | ✓（worker `map_load_field`+`map_render_tiles`） |
| 切换中位 / P95 | **25 ms / 25 ms** | 报告中位、P95 | 已报告 |
| 48→49 跨块切换 | 中位 **25 ms**（逐次值 20–25 ms） | 报告跨块、无错标签 | ✓ |
| 错误时间标签 | `wrong_time_labels_total=0` | 0 | ✓ |
| 原值抽查（非截图） | `truth_checked_total=960`，`truth_mismatches_total=0`，`sc004_spot_reads_match=true` | 抽查读数与站点一致 | ✓ |

播放控制器层另跑 `cargo +1.100.0 test --locked -p omo-app --test zarr_cancel --test zarr_playback --test map_scheduler --test map_project_state`：共 **44 项通过、0 失败**（`zarr_cancel` 7、`zarr_playback` 11、`map_scheduler` 17、`map_project_state` 9），含 24→25、48→49 迟到旧帧不得提交、暂停/跳转替换在途帧、调色/版本绑定与失效撤下。**桌面窗口画面与标签同步已在真实 X11 窗口实测通过（48/48 热切换 ≤100 ms、错误时间标签 0、未预热 48→49 正确到达 49h，T045 已勾选 `[X]`，见 [us3.md](us3.md) §1）**。

## V2 流量、共址、配额与 LRU（由 `verify-010-zarr.py` 直接核对底层数值，不信自报 `pass`）

来源：[live-v2-v4-results-20261224.json](live-v2-v4-results-20261224.json)（SHA-256 `36a3e9571b22d2e6b29d3e5bf579a41df07ffcfd1e7f6c0dffe4c5e74ba4135c`；采集脚本从真实 `omo-worker` 收发协议请求），验证器在 `--live-checks-json` 下直接断言下列数值不变量并全部通过：

- **三城单查 vs 合查**：西安/北京/广州 48h 三次单查合计 `sum_single_bytes=628,223 B`（payload 合计 624,755 B），合查 `bytes_read=627,067 B`（index 2,312 + payload 624,755，`extra_bytes=0`，5 次 range request，1,932.74 ms）≤ 三次单查之和；合查值与单查不一致数 `combined_value_mismatches=0`。
- **同位置第二站零增量预报下载**：共址一站时 `payload_bytes=209,888 B`、`bytes_read=211,044 B`；同位置两站合查 `payload_bytes=209,888 B`（相等）、`bytes_read=211,044 B`（未增加预报值下载），返回 **96 行**（2 站 × 48 h）。
- **逻辑配额 LRU 与清除**：配置容量 `4,000,000 B`，填充后逻辑用量 `used_bytes=3,500,300 B ≤ 4,000,000 B`（物理磁盘文件 8,941,944 B 另报，不用物理大小判超配额）；清除后逻辑用量 **`used_bytes_after_clear=0`**，物理文件大小保持 8,941,944 B（符合 quickstart “不要求主文件和 WAL 立即缩小”），清除后重查重新下载 `bytes_read=211,044 B > 0`，独立导出物保持完整（`independent_export_intact=true`）。
- **重开与跨视图重叠**：见上表重开 `bytes_read=0`；第 24h 跨视图重叠 `series_value_k=268.9046630859375` 与 `map_inspect_value_k=268.9046630859375` 完全相等（`match=true`，同单位 K）。仅替换重叠分片 generation 时旧索引/内块不复用、任务中途替换拒绝拼接由离线确定性测试覆盖（`cargo test -p omo-worker zarr` 中 `zarr_cache`/`zarr` 测试，共 189 项 `zarr` 过滤测试全过）。

## 官方验证器命令、严格门控与负例篡改测试（T058 可信度核验）

正式正例（带 `--require-sc002 --require-map-gates` 严格退出码门控，退出码 **0**）：

```bash
python3 scripts/verify-010-zarr.py --scope profiles \
  --reference-json /tmp/omo-zarr-profile-input/oracle.json \
  --series-jsonl /tmp/verify-logs/formal/sc002-default-c8-s1-48.jsonl \
  --series-jsonl /tmp/verify-logs/formal/sc002-default-c8-s1-360.jsonl \
  --series-jsonl /tmp/verify-logs/formal/sc002-default-c8-50-360.jsonl \
  --sc003-first-jsonl /tmp/verify-logs/formal/sc003-first.jsonl \
  --map-jsonl /tmp/verify-logs/formal/sc002-default-c8-map24.jsonl \
  --map-jsonl /tmp/verify-logs/formal/map-switch20.jsonl \
  --map-jsonl /tmp/verify-logs/formal/map-reuse.jsonl \
  --live-checks-json /tmp/verify-logs/live_v2_v4_results.json \
  --require-sc002 --require-map-gates \
  --evidence-out /tmp/verify-logs/formal/verifier-final-gates.json
```

结果与归档文件 [verifier-gates-20261224.json](verifier-gates-20261224.json)（SHA-256 `d38b36231be5b0388b1684adf914d3235bc5723d5d58a11aa243101908bb5246`）一致：`all_series_truth_ok=true`、`all_map_truth_ok=true`、`all_sc002_worker_series_met=true`、`all_sc002_worker_map_met=true`、`all_sc003_first_met=true`、`any_sc004_worker_met=true`、`any_sc003_map_reuse_met=true`、`all_live_product_checks_pass=true`、`timing_sanitized=true`（未传 `--timing-log` 交互窗口日志，此项表示未混入异常时延记录，不代表 UI 计时已测）。

`profiles` scope 模式默认保留“只评估报告”行为（即使 `all_sc002_worker_series_met=false` 也退出 0，便于评估未达标基线并在 JSON 中输出 `false`）；传入 `--require-sc002` 和 `--require-map-gates` 后才把 SC-002 序列/首图、SC-004 与地图复用失败计入非零退出码。`--live-checks-json` 始终直接核对底层数值不变量（含 SC-003 摘要中位数与 JSONL 样本中位数差 `<1 ms` 一致性），不轻信 `pass` 字段。

新增（2026-12-25，T045）：`--ui-map-checks-json <path>` 接收真实桌面 UI 原始记录并由 `evaluate_ui_map_sc004_file` 独立重算预期 UTC 序列、错误时间标签数与 `sync_ms ≤ 100 ms` 同步次数（不信输入布尔位）；传入 `--require-ui-map-gates` 后，仅当重算 `ui_sc004_met=true` 才计入严格退出码 0（漏传 `--ui-map-checks-json` 时立即返回 1）。与 `--require-sc002 --require-map-gates --timing-log` 同时开启的完整命令及输出见 [us3.md](us3.md) §6（[verifier-us3-ui-20261225.json](verifier-us3-ui-20261225.json)，退出码 0；[verifier-ui-negative-tests-20261225.json](verifier-ui-negative-tests-20261225.json)，9 组负例退出码全 1）。

对正式文件副本做 9 组篡改负例，验证器实际退出码记录于 [verifier-negative-tests-20261224.json](verifier-negative-tests-20261224.json)（SHA-256 `10a4a24acdb8147512c8940ba9009ad9393786d6452b6d013fa2c7ec1f65a684`）：

| 篡改负例 | 实际退出码 | 说明 |
| --- | ---: | --- |
| 1. 真实 `kind="sample"` 记录 `truth_mismatches=1` | **1** | `all_series_truth_ok=false` 必拒绝 |
| 2. 真实样本 `missing_values` 改为 5（与参考缺测数不符） | **1** | 缺测掩码差必拒绝 |
| 3. 12/20 真实样本时延改为 99,999 ms（摘要不动） | **1**（带 `--require-sc002`）；不带该 flag 为 0 | 验证器从样本重算中位（摘要未改仍检出），严格 flag 下退出 1；默认报告模式如实输出 `false` |
| 4. 样本 `download_bytes` 改为 99,999,999 B | **1** | 超下载上限必拒绝（带 `--require-sc002`） |
| 5. 20 样本中 2 个改 `status="failed"`（成功率 90% < 95%） | **1** | 成功率 <95% 必拒绝 |
| 6. 地图 24h 首图 `submit_to_rendered_ms` 改 99,999 ms | **1** | `all_sc002_worker_map_met=false`（带 `--require-map-gates`） |
| 7. 重开 `bytes_read` 改为 1 但保留 `pass: true` | **1** | 证明直接指标核对而非轻信 `pass` 布尔 |
| 8. 地图复用第 2/3 轮 `bytes_read` 改为 10 但保留 `reuse_verified: true` | **1** | 证明复用直接核对 warm 轮 `bytes_read==0` |
| 9. 切换 `truth_mismatches_total` 改为 1 但保留 `sc004_spot_reads_match: true` | **1** | 证明核对 `truth_mismatches_total==0` |

## 原始正式文件 SHA-256 与位置

原始 JSONL 保存在采集机临时目录 `/tmp/verify-logs/formal/`（以及 T032 在 `/tmp/verify-logs/t032/`）；每份汇总内容已嵌入 `verifier-gates-20261224.json` / `verifier-t032-20261224.json` 归档。

| 文件 | SHA-256 |
| --- | --- |
| `sc002-default-c8-s1-48.jsonl` | `074a8f9e33677dc3e32d571278310165a97776cd9fdd4c763efe4ad53e02e689` |
| `sc002-default-c8-s1-360.jsonl` | `bf7ad9e90dc30ec0cb52c1d65581c2a722cb0a9370ba02b510a747942422a960` |
| `sc002-default-c8-50-360.jsonl` | `ca178dc71b14a08739e77ef9468716457fe14ed2476ab50a226799c179e1a958` |
| `sc002-default-c8-map24.jsonl` | `d3e1a4965725ba55a4997756ffb1c9c4ee18eae4b924641034ee43d2f5553017` |
| `sc003-first.jsonl` | `220024c3db5cb3b8fc0089dfc9458dca3370816e7e1950440a1e107f223e968a` |
| `map-switch20.jsonl` | `cd8653d9ffa2d8c06dce4f3f1df796f7f0523e53feefffb7d3d91a41c2f801c5` |
| `map-reuse.jsonl` | `6502efc22b1cb93ccc08e1e3c9ffc02ac6a5c7b57e91c156a3dd8539e1e58243` |
| `cold-s1-48.jsonl` | `02565de088b9a29a05c49b4980b2780aaf0109316ac41fd0a9f0667224d5bbdc` |
| `warm-s1-48.jsonl` | `d563a267e488f9e05415d2da77255f2a102bfbec8fd51bc6eb8d70b539157b0b` |

## 历史基线与修正复测记录（保留来源，不混入上方最终验收表）

1. **串行内块读取基线（未达标 → 修正触发依据）**：`read_zarr_series` 原先把内块循环逐块同步调用 `read_inner_chunk`，HTTP 请求串行发出，调度器并发槽位闲置。20 次 cold worker（c=6 配置）series 中位/P95 分别为：单站 48h `10,196/10,450 ms`、单站 360h `20,998/22,798 ms`、50×360h `58,501/74,900 ms`，字节达标但时延远超 SC-002。当时 6 组并发/合并基线（119/120 成功，m0-c6 一次 discover OAuth 刷新瞬时 `reauth_required` 排最后计 95%）series 中位均在 56.6–58.6 s。
2. **修正**：改为按 `store.concurrency_limit()` 的有界并行内块拉取并接入块级持久缓存复用；随后 T032 在修复后代码上以固定输入、同一 worker/数据/缓存模式公平比较并发 4/6/8 × 范围合并开关（详见 [us2.md](us2.md)），将胜者 `c=8` 应用于 `scheduler.rs` 的 `INITIAL_CONCURRENCY`（8）并保持合并默认开启，之后在不带任何覆盖环境变量的最终发布版 worker 上重测得到本文上方表格（单站 48h 10,196→1,371 ms、单站 360h 20,998→3,276 ms、50×360h 58,501→6,791 ms 中位）。
3. **元数据修正记录**：`omo-harness zarr-profile` 的 `profile_concurrency_value(None)` 原把 `"scheduler_default"` 硬编码显示为 `6`；修正为常量 `PROFILE_SCHEDULER_DEFAULT_CONCURRENCY=8` 并由 `verify-010-zarr.py --scope t032` 断言它与 `scheduler.rs` 的 `INITIAL_CONCURRENCY` 相等（对应 harness 单测 `zarr_profile_concurrency_override_is_bounded_and_source_labeled` 已通过，harness 13 项单测全过）。早期 `sc002-s1-48/s1-360/50-360.jsonl`（摘要标签 6，`scheduler_default`）系列中位分别为 1,346 / 2,422 / 6,717 ms（均达标），上方最终以纯代码默认（无覆盖 env、标签与 worker 默认值经脚本交叉核验一致）的 `sc002-default-c8-*` 复测为准。
4. 早期串行基线文件仍保留于 `/tmp/omo-zarr-live-probe-9s7019sw/`（`single48-c6-mergeon.jsonl` SHA-256 `2872b716cee5292e0bffa4a1f3d00cfbe614853b0f54ebcb5b28502ceedf74de`、`single360-c6-mergeon.jsonl` `cb4d9a28051abc3bb373a9508b7101ad82bf813d8491fabfa18a4affc6f2e4f4`、`stations50x360-c6-mergeon.jsonl` `0d3be58f93b7a4e6d7174203aa2264728bd41d8252254b5539a0bbd4274866e1`），仅作历史来源，不作为当前验收结果。
