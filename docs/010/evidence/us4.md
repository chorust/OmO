# US4 V4 analysis, export and legacy-source evidence（T054）

Run date: 2026-12-24 UTC（在线 V4 与离线回归均在本轮重新执行）  
Host: `lizhan-spark`, Linux ARM64 (`aarch64`), kernel `6.17.0-1029-nvidia`  
Rust: `rustc 1.100.0 (0ef1bc386 2026-11-09)`，命令均使用 `cargo +1.100.0 ... --locked`  
Scope: 真实在线 WeatherNext Zarr V4 协议查询/聚合/导出 + 工程模型与落盘重开测试 + 隔离无 Google 授权环境下原有 OM / Icechunk 配置与工程路径复核 + 固定公开端点 Icechunk opt-in 在线复核。

**T054 结论**：任务要求的比对与复核均已实际执行并记录结果，差异与平台限制按任务要求记录于下方 §6；可勾选 T054。完整 SC-006 中的“至少 5 位目标用户、至少 4 位全部成功”真人可用性部分仍属 T059，保持未通过（见 [usability.md](usability.md) 与 [README.md](README.md)）。

## 1. 在线 WeatherNext Zarr V4：按日聚合、统计视图与三种交付（真实远端数据）

证据来自真实 `target/release/omo-worker` 在线会话（用户 ADC 授权，固定起报 `2026-12-22T00:00:00Z`），原始结果已脱敏归档至 [live-v2-v4-results-20261224.json](live-v2-v4-results-20261224.json)（`v4_sql_and_exports` 段，文件 SHA-256 `36a3e9571b22d2e6b29d3e5bf579a41df07ffcfd1e7f6c0dffe4c5e74ba4135c`），并由 `scripts/verify-010-zarr.py --scope profiles --live-checks-json ...` **直接核对底层字段与不变量**（不信自报 `pass`，核对逻辑见 `scripts/verify-010-zarr.py` `_run_profiles_scope`），严格正例退出码 **0**（归档 [verifier-gates-20261224.json](verifier-gates-20261224.json)，SHA-256 `d38b36231be5b0388b1684adf914d3235bc5723d5d58a11aa243101908bb5246`）。

| 核对项 | 实测结果 | 验证器直接断言（全部通过） |
| --- | --- | --- |
| SQL 视图存在与来源绑定 | 收到 Zarr 结果后 SQL 会话暴露 `views = ["stations", "station_series", "station_series_stats"]`，`series_row_count_arrow = 66`（33 个有效时次 × 所选 `mean`、`p90` 两个统计量） | `v4_sql_and_exports` 纳入 `all_live_product_checks_pass=true` |
| `station_series_stats` 两指标聚合 | 2 行分组结果：`mean`（`physical_variable=temperature_2m, statistic=mean, source_unit=K, positions=33, observed=33, average_value=273.35953036221593`）与 `p90`（同单位 K、`positions=33, observed=33, average_value=274.54674275716144`）；`stats_sql_groups_match=true`、`stats_sql_statistic_values=["mean","p90"]` | 直接断言 `stats_sql_groups_match is True` |
| 按 UTC 日聚合与本地 Python 独立对比 | `daily_sql_rows` 共 **6 行**（`temperature_2m_mean` 与 `temperature_2m_p90` 两个变量统计 × 3 个 UTC 日 `2026-12-22`（4 时次）、`2026-12-23`（24 时次）、`2026-12-24`（5 时次）），逐行 `day_utc`/`total`/`valued`/`average_value` 与独立本地 Python 对 Arrow 结果聚合完全一致：`daily_sql_matches_local_python=true`、`daily_mismatches=[]`（长度 0）。SQL 查询在本地 DuckDB/duckomo 沙箱对已接收结果执行，无远程 Zarr 读取 | 直接断言 `daily_sql_matches_local_python is True` 且 `daily_mismatches == []` |
| CSV 交付 | 站点 CSV 导出成功且侧车核对通过：`csv_sidecar_ok=true`。另导出混合窗口 `v4-mixed-1-360.csv`（1–360h，含实时部分）并生成侧车（见下） | 直接断言 `csv_sidecar_ok is True` 与混合 CSV 侧车全项 |
| Parquet 交付（`v4-series.parquet`） | 侧车 `schema="omo-export-sidecar/2"`，`data_sha256_matches_file=true`（独立重算文件 SHA-256 与侧车一致），`zarr_present=true`，`manifest_id="cec7354eff8685f5a6377ca32549cfdb947ae1f6e5c1e993e7ccca7fd900d2d6"`，`objects_count=9`，`valid_times_count=33`，`terms_segment_kinds=["historical"]`、`terms_segment_counts=[33]`，`no_token_strings_in_sidecar=true` | 直接断言 `parquet_sidecar.pass`、`data_sha256_matches_file`、`no_token_strings_in_sidecar` 全 `true` |
| 混合窗口 CSV 侧车（历史+实时分段条款） | `v4-mixed-1-360.csv` 侧车 `schema="omo-export-sidecar/2"`，`data_sha256_matches_file=true`，`zarr_present=true`，同一来源 `manifest_id`（9 对象），`valid_times_count=360`，`terms_segment_kinds=["historical","realtime"]`、`terms_segment_counts=[59,301]`（合计 360），`no_token_strings_in_sidecar=true` | 直接断言侧车 `pass`、SHA-256 匹配、`terms_segment_kinds == ["historical","realtime"]`、无凭据字段 |
| PNG 区域地图交付（`map_png_sidecar`） | PNG 字节数 **78,516 B**，侧车 `schema="omo-export-sidecar/4"`，`sha_matches=true`（SHA-256 匹配实际 PNG 字节），`zarr_manifest_id="792dc4e7f56139aea6892dd5130f71e3f192fc62bdd290a1854631425340f3ad"`（与序列对象清单区分的地图对象清单），`terms_segment_kinds=["historical"]` | 直接断言 `map_png_sidecar.pass` 与 `sha_matches` 为 `true` |

历史/实时 1 小时边界说明：
- 混合导出文件在本地 20:28（UTC `2026-12-24T12:28Z` 左右）生成，判断时刻减 1 小时截止约为 `11:28Z`：起报 `2026-12-22T00:00Z` + lead 59 = `2026-12-24T11:00Z`（≤ 截止，历史，共 59 个时次），lead 60 = `12:00Z`（> 截止，实时，共 `360-60+1=301` 个时次），与实测 `[59, 301]` 精确对应。
- 固定判断时间的精确边界（`10:59:59Z` 与恰好 `11:00:00Z` 归历史、`11:00:01Z` 归实时）由离线测试 `zarr_terms_split_valid_times_at_the_one_hour_boundary_and_group_coverage`（本轮 `zarr` 过滤套件内通过）及导出侧车测试断言覆盖。两类适用条款、署名与实时分发限制文本写入侧车 `terms_segments`/`zarr` 字段；本地保存只代表本地原子提交完成，不表示获准分发（代码/契约文案与侧车字段一致）。

## 2. 重开显式和 latest 工程（`latest` 与显式起报语义保持）

实际执行（均 rc=0）：
- `cargo +1.100.0 test --locked -p omo-project --test project_file --test zarr_selection --test project_map --test map_layer_stack --test doc` → **22 passed, 0 failed**：
  - `tests/zarr_selection.rs` **6 passed**：`latest_and_explicit_selection_round_trip_order_and_active_item`（显式选择与 `latest` 选择往返序列化后保持各自原义、顺序与当前选中项）、`legacy_project_json_defaults_to_no_zarr_selection`、`invalid_metric_json_does_not_replace_existing_project_state`、`invalid_selection_is_rejected_without_replacing_existing_state`、`zarr_choice_changes_preview_identity_while_map_styling_stays_separate`、`saved_project_and_draft_exclude_auth_values_and_transient_worker_handles`（保存的工程与草稿不含授权令牌值与临时 worker 句柄）。
  - `tests/project_file.rs` **1 passed**：`roundtrip_fixture_opens_with_golden_stations_hash_and_saves_atomically`（真实工程文件落盘、原子保存后重新打开）。
  - `project_map` 6、`map_layer_stack` 6、`doc` 3 均通过（地图图层/草稿文档往返）。
- 重开运行时数据一致性：`reopen_persistent_cache_and_overlap` 在同一持久目录关闭后新起 `omo-worker` 重查（保持有效授权与版本核验），`reopened_values_equal=true`、`bytes_read=0`（已覆盖预报内块零重下，版本核验流量 1,104 B 单列）——见 [us3.md](us3.md) §3 与 [performance.md](performance.md)。
- 差异/限制：工程模型的 JSON 序列化、原子文件重开、预览身份绑定与重开 worker 的数值一致均已实测；**GUI 中点击“打开工程”对话框完整交互重开**未在无显示后端环境执行（明确记录，不冒充 UI 验收）。

## 3. 原有 OM 与 Icechunk 配置在无 Google 授权下的复核

### 3.1 隔离 HOME / XDG / CloudSDK 目录、显式清除全部 Google 凭据环境变量的实测

命令统一采用以下环境包装（临时目录每次 `mktemp -d` 创建、`chmod 700`）：

```bash
env -u GOOGLE_APPLICATION_CREDENTIALS -u GOOGLE_CLOUD_PROJECT \
    -u CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE -u CLOUDSDK_CORE_ACCOUNT \
    RUSTUP_HOME=/home/blizhan/.rustup CARGO_HOME=/home/blizhan/.cargo \
    HOME=<新建空HOME> XDG_CONFIG_HOME=<新建空XDG> CLOUDSDK_CONFIG=<空gcloud目录> \
    cargo +1.100.0 test --locked ...
```

该环境下用户 `~/.config/gcloud/application_default_credentials.json` 不可见、`GOOGLE_APPLICATION_CREDENTIALS` 未设置，Google 用户 ADC 不可用。实测四组命令全部 rc=0、0 失败：

| 包与命令 | 通过明细 | 覆盖的原有路径（查询/地图/SQL/导出） |
| --- | --- | --- |
| `omo-worker`：`--test sql_session --test m2_map_handlers --test source_export_arrow --test zarr_setup` | **14 passed**（`m2_map_handlers` 4、`source_export_arrow` 3、`sql_session` 4、`zarr_setup` 3） | OM 地图字段 handler 与图层加载（`m2_map_handlers`）、既有九列 SQL 会话与重连（`sql_session`）、站点结果 Arrow/导出（`source_export_arrow`）；同时 `zarr_setup` 3 项通过验证无授权/未引导时的 Zarr 认证边界 |
| `omo-engine`（`--features test-support`）：`--test icechunk --test export --test export_v2 --test export_map_v3 --test archive_plan` | **49 passed, 1 ignored**（`icechunk` 13 过 1 忽略为在线 opt-in、`archive_plan` 11、`export` 6、`export_map_v3` 18、`export_v2` 1） | Icechunk 离线序列组装/schema/距离/快照稳定（`offline_icechunk_series_assembly_enforces_c10_schema_distance_and_snapshot_stability`）、Icechunk 快照 Parquet SQL 导出侧车记录快照 ID（`export_sql_records_snapshot_id_from_staged_parquet_without_m1_sidecar`）、缺失 DuckIce 能力时拒绝 Icechunk SQL（`query_rejects_icechunk_sql_when_duckice_capability_is_absent`、`icechunk_mention_cannot_bypass_remote_capability_check`）、OM 归档计划（11）、OM 与 Zarr 导出侧车（`export` 6，含来源说明完整性校验拒绝）、地图 PNG 合成导出与条款边界（`export_map_v3` 18） |
| `omo-app`（`--no-default-features --features in-process-engine`）：`--test export_scan` | **9 passed** | 既有与 Zarr 侧车（`/2`、`/3`、`/4`）扫描、摘要匹配判定、提交步中断恢复 verdict、独立进程恢复检查、拒绝覆盖无有效侧车交付物 |
| `omo-project`：`--test project_file --test zarr_selection` | **7 passed** | 既有工程文件往返保存/打开与 Zarr 选择序列化互不影响（legacy 工程无 `zarr` 字段默认空选择） |

同一组 `m2_map_handlers`、`sql_session`、`source_export_arrow` 在正常环境下也另行跑过（`worker_zarr_cache_and_om` 共 32 passed 0 failed，含 `zarr_cache` 6、`zarr_setup` 3、`zarr_batch` 5、`zarr_single` 2、`inference_and_export_v4` 5 及上述 OM/SQL/导出目标），结果一致。

### 3.2 Icechunk 固定公开配置在线 opt-in（在无 Google ADC 隔离环境下重跑）

执行：
```bash
# 与 3.1 相同的隔离 HOME/XDG/CloudSDK 与清除 Google 凭据环境：
cargo +1.100.0 test --locked -p omo-engine --test icechunk -- \
  --ignored --exact live_bootstrap_offline_guard_and_fixed_gfs_and_wn3_reads --nocapture
```
- 实测：**rc=0，1 passed, 0 failed**（耗时 **162 s**，`13 filtered out`）。
- 覆盖内容（由 `crates/omo-engine/tests/icechunk.rs` 该测试断言）：使用本机已缓存的锁定 `duckomo` 与 DuckIce 扩展（`/tmp/omo-duckice-cache/duckice-v0.3.2-duckdb-v2.0.0-linux_arm64.duckdb_extension.gz` 等），对固定公开 GFS Icechunk 端点做真实站点序列与地图读取、以及对固定 WeatherNext Icechunk 引用读取并校验数值与网格/时间一致性，同时验证离线保护（offline guard）不会被 Zarr/在线来源绕过。
- `icechunk` 常规非忽略套件在同一无 Google 环境下为 **13 passed, 1 ignored**（比早期文档记录的 10 项多，因测试后续新增了 3 项离线/能力检查，全部真实运行通过）。

## 4. 非隔离环境完整 V4 定向套件（交叉核对）

- `cargo +1.100.0 test --locked -p omo-engine --features test-support --test icechunk --test export --test export_v2 --test export_map_v3 --test map_inspect --test spatial_aggregate --test archive_plan` → **rc=0，57 passed, 1 ignored, 0 failed**：`icechunk` 13、`archive_plan` 11、`export` 6、`export_map_v3` 18、`export_v2` 1、`map_inspect` 7、`spatial_aggregate` 1。
- `cargo +1.100.0 test --locked -p omo-engine --features test-support --test zarr_export` → **rc=0，2 passed**（Zarr 条款三类值/无私有身份字段导出断言 `sql_csv_and_parquet_preserve_all_zarr_terms_classes_without_private_fields` 等）。
- 历史较早一轮（同日早些时候）使用完全隔离 `HOME` 并 `--features test-support` 的 OM 专项测试同样通过（OM 规划 11、OM 地图导出 18、OM sidecar `export_v2` 1），与本轮 49 项合并套件中的子集计数一致（`archive_plan` 11 + `export_map_v3` 18 + `export_v2` 1 = 30，均为同一批测试）。

## 5. 快速回归（quickstart V4/V3 相关过滤名）

quickstart V4 指定/相关命令实测汇总（全部 `--locked`，Rust 1.100.0）：
- `cargo +1.100.0 test --locked -p omo-engine --features test-support --test zarr_export`：2 passed, 0 failed。
- `cargo +1.100.0 test --locked -p omo-worker zarr_fault`：13 passed, 0 failed。
- `cargo +1.100.0 test --locked -p omo-app zarr_stale`：14 passed, 0 failed。
- `cargo +1.100.0 test --locked -p omo-app --no-default-features --features in-process-engine --test export_scan`：9 passed, 0 failed。
- `cargo +1.100.0 test --locked -p omo-project --test zarr_selection`：包含在 22 passed 组内（`zarr_selection` 单独 6 passed）。此前首轮直接单跑 `--test sql_session`（4）、`--test zarr_selection`（6）、`export_scan`（9）也通过，与本轮合并运行计数一致。

## 6. 差异、平台限制与剩余未验证项（T054 要求明确记录）

| 方面 | 已验证事实 | 差异 / 平台限制 / 未验证边界 |
| --- | --- | --- |
| V4 在线 SQL 与日聚合 | 真实在线接收 Zarr 结果后在本地 SQL 会话聚合，与本地 Python 逐行完全一致；无远程读取 | SQL 会话通过 worker 协议直接驱动，不是桌面 SQL 编辑器 UI 点击；`stats_query_ms`/`daily_query_ms` 字段在本次 JSON 摘要中为 `null`（采集脚本未填该耗时字段，不补写估计值；SQL 正确性由结果逐值比对保证） |
| 三种交付 | 在线 CSV、Parquet、PNG 真实导出并逐字节核对侧车摘要、清单 ID、对象数、单位与历史/实时分段 | 侧车 schema 版本按交付类型区分：站点 CSV/Parquet 为 `omo-export-sidecar/2`，PNG 为 `omo-export-sidecar/4`（与离线旧 OM 测试中的 `/1` 等旧版本号不同，属既有格式版本约定，非缺陷）；侧车不含令牌字符串已验证，完整来源说明人类可读文案在真实导出侧车中随 `zarr` 块给出 |
| 显式与 latest 工程重开 | 工程模型 6 项选择测试 + 原子落盘打开测试 + worker 重开数值相等且 0 重下均通过 | 未执行真实桌面“打开/保存工程”对话框点击流（无可用显示后端） |
| 原有 OM 配置复核 | 无 Google ADC 下 OM 地图 handler、SQL 会话、Arrow/CSV/Parquet/PNG 导出、归档规划共 49/14 项测试全过 | 使用仓库自带原有 OM 配置/固定 fixture 与 handler 路径，未打开一份特定外部用户手存的线上 OM `.json` 工程原文件并逐格比对历史截图；本轮未重新跑实时 OM 公网服务端点请求（OM 走原有本地/归档/duckomo 路径） |
| 原有 Icechunk 配置复核 | 无 Google ADC 下 13 项离线测试（含 Icechunk SQL 导出与快照 ID）+ 1 项固定公开 GFS/WeatherNext Icechunk 在线 opt-in 全过 | 在线 opt-in 是该测试固定的 GFS/WeatherNext 引用路径，不是任意用户自存 Icechunk 工程文件在 GUI 中重开；DuckIce 扩展缺失时按契约拒绝远程 Icechunk SQL（测试验证拒绝路径） |
| 平台覆盖 | 仅参考机 `lizhan-spark`（Linux `aarch64`、Rust 1.100.0）实测通过；`scripts/check-boundaries.sh` rc=0（`dependency boundaries are valid`） | CI 声明的 Linux x86_64、macOS arm64、Intel macOS lanes 本轮未运行（声明≠通过），详见 [platforms.md](platforms.md)；Windows 不在 CI 声明矩阵中。无桌面显示后端导致 GUI 验收（T045、T023 的 UI 计时部分）未测；SC-006 真人可用性（T059）未执行，明确未通过 |
