# US1 evidence（选择与数值、单调计时、SC-001）

- Date: 2026-12-24
- Host/toolchain: `lizhan-spark`, Linux aarch64 (`6.17.0-1029-nvidia`), Rust `1.100.0`, Python `3.13`, zarr-python `3.4.2`, NumPy `2.5.2`, requests `2.33.1`.
- Fixed dataset: `wn3_zarr.res_0p1`（分位数另验 `res_0p05`），起报 `2026-12-22T00:00:00Z`（固定小时 `26064`），锚点 `(34.3, 108.9)`。

## 1. 独立源真值（`scripts/verify-010-zarr.py`，T023）

命令与结果：
- `python3 scripts/verify-010-zarr.py`（默认 `--scope reference`，**不带** `--reference-json`）：现场调用 `docs/spikes/wn3-zarr/oracle.py` 重新在线生成固定参考，并用独立无缓存 `zarr-python` 读取区域、独立读取分位数端点。**退出码 0**。完整输出归档：[verifier-reference-20261224.json](verifier-reference-20261224.json)（SHA-256 `510c1db62a4239620e444f2b445c51acfd06ce9cb100f70fcf530d247e4e5e46`）。
- 核对数量与结果：
  - 锚点气温 **360** 个位置（1×360）、锚点百米风速 **48** 个位置（前 48h）、50 站气温 **18,000** 个位置（50×360）、原始区域（`temperature_2m_mean`，lead index 23，`31–40°N, 105–112°E`，北向上行序）**6,461** 个值：合计 **24,869**，全部与独立源读取一致，区域缺测数 **0**。
  - 两组已发布分位数 `res_0p1`（`temperature_2m_p10`/`p90`）与 `res_0p05`（`station_head_temperature_2m_p10`/`p90`）各取首末时效共 **8 个端点**独立在线核对，全部 `status="ok"`（0.05° 分位数直接读 `res_0p05` 组，不拿 0.1° 温度替代）。

离线选择与匹配规则补充回归（在 `quickstart` `zarr` 过滤套件内一并执行并通过，见下方 §4）覆盖：`zarr_selection_enforces_group_uniqueness_and_closed_windows`、固定起报解析与 `latest_complete` 窗口完整性（`zarr_run_checks_full_window_and_48_to_49_cap`）、最近轴/等距/经度周期取点与球面距离上限（`zarr` 选择/匹配测试），以及产品 profile 内逐值比对。交互式 UI 手工导入 `point.csv`/`stations.csv` 点击操作未在本机无显示环境执行（限制见 §5）。

## 2. `workspace.rs` 脱敏单调时延记录（T023）

- 实现位置：`crates/omo-app/src/ui/workspace.rs`：
  - `preview_presentation_elapsed_ms(submitted_at: Instant)`（`workspace.rs:73`）用单调时钟 `std::time::Instant::elapsed()` 计算毫秒，并封顶 `86_400_000` ms。
  - `record_user_submit_to_presented(submitted_at, row_count)`（`workspace.rs:87`）写入 `presented_timing_event`：`{"event":"user_submit_to_presented","clock":"monotonic_instant","elapsed_ms":...,"row_count":...}`。**只包含事件名、时钟类型、毫秒与行数**，不写 SQL、文件路径、站点坐标或令牌；仅在显式设置 `OMOBENCH_TIMING_LOG` 时以追加方式写入指定日志文件，返回值供界面状态使用。
  - 实际接入点：预览请求发出时记录 `submitted_at: Instant::now()` 到 `PendingPreview`（`workspace.rs:326`），完整结果返回并处理呈现时调用 `record_user_submit_to_presented(pending.submitted_at, row_count)`（`workspace.rs:627`）。
- 已执行验证：
  - `cargo +1.100.0 test --locked -p omo-app --lib reports_monotonic_submit_to_presentation_duration` → **rc=0，1 passed, 0 failed**（断言单调耗时非负与记录值一致）。
  - `verify-010-zarr.py --scope profiles --timing-log <path>` 支持读取 `OMOBENCH_TIMING_LOG` JSONL 并检查 `clock=="monotonic_instant"`、`elapsed_ms` 非负有限、事件脱敏字段集（`timing_sanitized`）。

## 3. 首次与目录就绪计时样本核对（T023，`verify-010-zarr.py`）

验证器原生检查项（`evaluate_series_profile_file` 逐样本核对 `status`、`truth_mismatches==0`、`truth_checked_values == 期望窗口长度`、`missing_values == 期望缺测数`、`rows == expected_rows == 站点数×小时数`、`download_bytes` 上限，并从样本重算最近秩中位/P95、失败排最后）：
- 目录就绪样本：`--series-jsonl` 传入最终应用默认并发 `c=8` 的三份 `sc002-default-c8-s1-48/s1-360/50-360.jsonl`（每份 20 样本，`sc002_worker_precondition_met=true`），配合 `--require-sc002` 严格门控。
- 首次样本：`--sc003-first-jsonl /tmp/verify-logs/formal/sc003-first.jsonl`（20 个全新 worker 进程 + 全新空 `data_dir`，`mode="sc003_first"`，目标中位 ≤6,000 ms），与 SC-002 列表分开计入 `sc003_first_profiles` / `all_sc003_first_met`，同时核对 `--live-checks-json` 中 SC-003 汇总中位与 JSONL 中位一致（差 <1 ms）。
- 严格正例退出码 **0**（完整命令与全部输出见 [performance.md](performance.md)，归档 [verifier-gates-20261224.json](verifier-gates-20261224.json)）。

| 计时场景（worker/协议层，不含桌面合成） | 样本（成功/尝试） | 中位 / P95 (ms) | 最大下载字节 vs 上限 | 重试 | 判定 |
| --- | --- | --- | --- | ---: | --- |
| 目录就绪：单站 1–48h | 20/20（100%） | 1,371 / 1,421（目标 ≤2,000） | 211,044 B ≤ 300,000 B | 0 | 达标 |
| 目录就绪：单站 1–360h | 20/20（100%） | 3,276 / 3,619（目标 ≤4,000） | 1,587,865 B ≤ 2,000,000 B | 0 | 达标 |
| 目录就绪：陕西 50 站 1–360h | 20/20（100%） | 6,791 / 7,248（`end_to_end_ms` P95 7,249，目标 ≤8,000） | 6,331,620 B ≤ 8,000,000 B | 0 | 达标 |
| 目录就绪：陕西区域第 24h 首图 | 20/20（100%） | submit-to-rendered 1,863 / 2,053（目标 ≤4,000） | 1,260,756 B ≤ 2,000,000 B | 0 | 达标（worker `map_load_field`+`map_render_tiles`） |
| 首次：单站 1–48h（全新进程+空目录） | 20/20（100%） | 5,578.847 / 6,017.781（目标中位 ≤6,000） | 211,044 B ≤ 300,000 B | 0 | 达标（worker 内权限/目录/坐标/下载链路） |
| 热重复查询：单站 48h warm | 20/20 | `series` 272 / 336（`end_to_end_ms` 含目录重发现 3,038 / 3,181） | `bytes_read` 0 B（`validation_bytes` 1,104 B 单列） | 0 | 零预报重下达成 |

历史对照：接入有界并行内块拉取与持久块缓存前，cold worker 48h / 360h / 50×360h 的 series 中位为 10,196 / 20,998 / 58,501 ms（未达标）；修正后重测达到上表结果，符合“未达标返回修正并复测”。早期 3 次 smoke（22.1–23.9 s 端到端、未达 20 次）不用于任何中位/验收结论。

## 4. 故障结论汇总（详细证据见 [faults.md](faults.md)）

全部在最终代码上实际执行（Rust `+1.100.0 --locked`）：

| 验证项 | 命令/方式 | 实测结果 |
| --- | --- | --- |
| worker Zarr 故障过滤套件 | `cargo +1.100.0 test --locked -p omo-worker zarr_fault` | **rc=0，13 passed, 0 failed**（非零匹配） |
| app 过期/撤权/迟到结果过滤套件 | `cargo +1.100.0 test --locked -p omo-app zarr_stale`（默认特性；`--no-default-features --features in-process-engine` 另跑） | 两种特性组合均 **rc=0，14 passed, 0 failed** |
| engine Zarr 导出原子提交/来源说明 | `cargo +1.100.0 test --locked -p omo-engine --features test-support --test zarr_export` | **rc=0，2 passed, 0 failed** |
| 全包 `zarr` 过滤回归（含离线到期/未覆盖拒绝、磁盘满原子性、撤销缓存封锁、401/403/429、损坏索引与分片等） | `cargo +1.100.0 test --locked -p omo-protocol -p omo-worker -p omo-engine -p omo-project -p omo-app --features omo-engine/test-support zarr` | **rc=0，189 passed, 0 failed**（各包匹配：protocol 24、worker 124、engine 13、project 3、app 25） |
| 取消 1s 可见与 10s 排空升级 | `cargo +1.100.0 test --locked -p omo-worker --lib cancellation_interrupts_retry_after_wait_within_one_second`；`cargo +1.100.0 test --locked -p omo-app --test supervisor` | 前者 **rc=0，1 passed**（整个测试进程内执行 0.11s 完成，断言 1s 内中断重试等待）；后者 **rc=0，12 passed**（含 `cancellation_escalates_interrupt_drain_then_kill_within_ten_seconds`） |
| 取消/撤权/换号/迟到结果/无凭据泄露控制器测试 | `cargo +1.100.0 test --locked -p omo-app --test zarr_cancel`（在四文件组中运行） | `zarr_cancel` **7 passed, 0 failed**（含撤权撤下、账号切换只保留新主体预览、证据与键不含凭据） |
| 真实进程导出中断与新进程恢复 | `omo-harness export-kill` 对 CSV、Parquet、PNG × `step1/2/3` 各一例，隔离目录、真实 worker 子进程强制 abort、独立 `export-recover` 子进程判定 | 本轮 **9/9 通过**，`committing_observed=true`、`worker_crash_reported=true`、worker generation 由 1 重启至 **2**、恢复子进程退出码全 0，`incomplete/incomplete/finished` 与 `saved` 判定全部符合契约，**SC-005 违规次数 = 0**（独立磁盘 SHA-256 复核一致）。明细与归档 JSON 见 [faults.md](faults.md) |

主体结论（由以上真实测试支持）：
- 未核验主体时只允许诊断：读取、旧结果、缓存复用、SQL 与导出均被拒绝（`zarr_unverified_context_is_diagnostics_only`、`zarr_unverified_access_never_requests_or_delivers_cached_data`）。
- 401 同主体续期保持 epoch 恢复，续期失败或主体变化/换号立即撤权并清除绑定缓存（`zarr_refresh_preserves_epoch_for_same_verified_subject`、`zarr_refresh_revokes_if_subject_changes`、`zarr_revocation_clears_bound_cache_and_invalidates_clones`），撤权后受限地图、预览与 SQL 视图撤下并阻止新导出。
- 403、429（恢复与最多 3 次重试耗尽、遵守 `Retry-After`、并发恢复上限）、对象 generation 替换拒绝拼接、损坏索引/内块拒收且不污染缓存、错位/超长/整片 200 拒绝均有确定性测试通过；磁盘写满不产生半写状态且内存查询仍可交付（`zarr_fault_disk_full_rejects_new_block_without_partial_state`、`zarr_fault_disk_full_cache_write_failure_still_delivers_memory_query`）。
- 断网宽限截止取令牌到期与核验后 5 分钟的较早者（`zarr_fault_offline_cache_deadline_is_earlier_of_token_and_verification`），重开持久缓存校验版本并限制离线复用（`zarr_persistent_cache_reopen_verifies_versions_and_limits_offline_reuse`），离线未覆盖内块拒绝拼接（`zarr_fault_offline_uncovered_block_is_refused_without_splicing`）。

## 5. 明确未验证/未覆盖的限制

1. **真实桌面窗口 submit-to-presentation 计时未采集**：`workspace.rs` 的单调计时代码与单测、验证器 `--timing-log` 解析均已验证，但本机 GTK4 无可用显示后端（Broadway `gdk_display_open` 返回空、无 Xvfb/Xephyr），未能驱动真实交互窗口采集 `OMOBENCH_TIMING_LOG` 会话日志。上文时延全部是 **worker IPC / 地图加载渲染层** 数据，**不等于 UI 提交到完整结果呈现时延**；因此 SC-002 完整产品 UI 时延门槛在 `README.md` 标为部分达标（UI 层未测）。
2. 默认 `verify-010-zarr.py`（`reference` scope）源码内的 `timing_evidence`/`fault_evidence` 字段固定输出 `"not_run"` 并在 `live_only_skips` 注明原因——那是源值核对 scope 的固定占位说明，不是本文故障与计时结论的来源；真实结论来自上面列出的产品 profile、离线测试和 T057 进程级矩阵。
3. 401/403/真实身份提供方换号未在 Google 远端账号上故意触发封禁/吊销（不改动真实账号权限，遵守 quickstart §2“故障测试仅用本地受控样本，不改真实账号权限”）；采用受控 HTTP 传输 + 授权状态机 + 确定性 subject 测试覆盖。
