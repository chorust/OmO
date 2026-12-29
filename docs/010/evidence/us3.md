# US3 native Zarr evidence（地图原值、热切换、复用、配额、流量与真实界面时延；T045 已完成）

**T045 任务结论：已完成并在 `tasks.md` 标记 `[X]`（2026-12-25）。**
- T045 要求的“实际界面时延”已在真实桌面窗口会话中测得：本机 Xvfb `:128`（`1440×960` X11 根窗口，窗口内真实 `omo-app` 窗口）、AT-SPI 总线 `unix:path=/run/user/1000/at-spi/bus`、干净生产 release `target/release/omo-app` 与 `target/release/omo-worker`（无任何临时调试插桩）。
- 原始区域值核对不用截图：独立 `--scope reference` 对源 `zarr-python` 原始网格逐格比对 **6,461 值、0 不符**（[verifier-reference-20261225.json](verifier-reference-20261225.json)），worker `map_inspect` 抽查 **960 次 0 不符**（见 §3）；UI 层另用真实窗口时间标签与真实 X11 画布像素首变测“画面与时间同步呈现”，像素哈希只用来探测帧更新时刻，不用来冒充数值真值。
- `verify-010-zarr.py` 新增 `--ui-map-checks-json` 与 `--require-ui-map-gates`，由验证器**自行重算**预期 UTC 序列与 ≤100 ms 计数并核对各底层数值字段。正式全量严格正例（`--require-sc002 --require-map-gates --require-ui-map-gates` 同时开启）**退出码 0**（[verifier-us3-ui-20261225.json](verifier-us3-ui-20261225.json)），9 组 UI 证据篡改/缺参负例退出码**全部为 1**（[verifier-ui-negative-tests-20261225.json](verifier-ui-negative-tests-20261225.json)）。

## 1. 真实桌面界面实测环境、方法与结果（T045 新增，2026-12-25）

### 1.1 测量方法（透明、可复核）

- **动作触发**：在计时窗口外预先解析按钮的 AT-SPI `Action` 接口，计时窗口内只调用一次 `doAction(0)`（不在计时内遍历 AT-SPI 树；实测 `doAction` 自身耗时中位 **0.76 ms**、P95 **1.05 ms**，最小 0.46 ms、最大 1.10 ms）。
- **画面与时间同步判定**：计时起点为 `doAction(0)` 调用前 `Instant` 单调时钟；循环轮询 `◀` 所在固定行父容器下第 2 个子索引标签的可访问文本（实测每次读取 <0.5 ms）和 `XGetImage` 直接抓取的纯场内部像素块 **`[960, 370, 300, 200]`**（避开顶部徽章 y≤325、左侧站点圆点 x≈846、底部读数框 y≥618、右下色标 y≥616）的 MD5；`sync_ms` 为两者首次同时满足“标签等于本次预期 UTC 且像素块已变化”的时刻。
- **V2 流程**：指标只选 `temperature_2m_mean`；地图 `Fit to stations` 后缩放到 `z10`；先 `Jump` 到第 1 小时并逐时步进到第 48 小时（预就绪 1–48h 区域数据，47 步预热中位 **54.31 ms**、最大 **78.77 ms**），再 `Jump` 到第 48 小时；随后从 **48 切回 1（`Jump` 按钮，输入框提前填好 1h UTC）再逐时 1→2 … 47→48（`▶` 按钮），共 48 次切换**。随后在未预热下一块的情况下单独切 **48→49**。
- 原始逐次记录归档于 [ui-map-sc004-20261225.json](ui-map-sc004-20261225.json)（48 条 `hot48_transitions` 全量 `label_ms` / `first_px_ms` / `sync_ms` / `final_label`），预览单调计时日志归档于 [ui-preview-timing-20261225.jsonl](ui-preview-timing-20261225.jsonl)。

### 1.2 真实界面实测结果汇总

| 真实 UI 场景 | 实测数值 | 门槛/判定 | 结果 |
| --- | --- | --- | --- |
| Zarr discovery（目录/权限核验，`Refresh Zarr access`） | **4.7 s**，`Group res_0p1 · 64 runs · 116 metrics · run latest complete`（单次会话实测值，非 20 次中位） | 报告实测 | 单次通过 |
| 站点批量序列 UI 提交（`anchor.csv` 1 站、`temperature_2m_mean`、1–72h） | 提交到 `Received, not saved` 徽章 **5.30 s**；`72` 行，`1/1` 站点匹配；`SQL session setup failed` **0**（单次会话实测值） | 数值/会话链路正常 | 通过 |
| 真实界面 SQL 表格/绘图预览 user-submit-to-presented（`OMOBENCH_TIMING_LOG` 单调时钟） | **23 样本（20 表格 + 3 绘图），中位 12 ms、P95 13 ms**；`timing_sanitized=true`、`sanitized_and_monotonic=true`（验证器核对） | T023 预览界面单调计时核对 | 通过 |
| **SC-004 48 次热切换（画面与时间同步 `sync_ms`）** | **48/48 ≤100 ms（100.0%）**，中位 **65.96 ms**、P95 **83.81 ms**、最小 **43.36 ms**、最大 **84.91 ms** | ≥46/48（≥95%）≤100 ms | **通过** |
| 48 次热切换单看时间标签 / 单看画面首像素 | `label_ms` 中位 **57.87 ms**（P95 66.42 ms，48/48 ≤100 ms）；`first_px_ms` 中位 **65.96 ms**（P95 83.81 ms，48/48 ≤100 ms） | 报告 | **48/48 均 ≤100 ms** |
| 48 次热切换错误时间标签 / `stale` 残留 | 错误时间标签 **0**（48/48 `final_label` 精确等于验证器重算的 `reference + lead` UTC）；`stale` 徽章 **0** | 错误时间标签为 0 | **通过** |
| **未预热下一块切 48→49 跨块** | `sync_ms` **2,407.87 ms**（真实跨块网络读取：UI `Last scan` 显示下载 `209.3 KiB (214331 B)`、worker `2.35 s`）；右上角 `VALID TIME` 与底部 `valid` 均为 `2026-12-26T07:00:00Z`；错误时间标签 **0**，无 `stale` | 错误时间标签 0、正确呈现 49h | **通过** |
| 播放 / 暂停 | `Play` 后进入播放态（出现 `Pause`）且时次真实推进（`07:00→08:00`），`Pause` 后 2 秒内时次稳定在 `09:00` 不变、按钮恢复 `Play` | 状态与时次一致 | **通过** |
| 跳转 `Jump` 到第 24 小时 | `VALID TIME` 精确变为 `2026-12-25T06:00:00Z`（`reference 2026-12-24T06:00:00Z + 24h`） | 时次准确 | **通过** |
| 调色 `turbo → viridis` 与同点读数 | 全区域首像素变化 **32.14 ms**；`VALID TIME` 不变；同一悬停点 `34.344°N 109.180°E` 读数前后均为 `273.91 K · native numeric`（文本完全一致） | 调色不改变数值与时次 | **通过** |
| 地图 `Next metric / statistic` 切指标（`temperature_2m Mean` → `temperature_2m P10`） | 副标题切换为新指标并加载完成，全程无 `stale`、无 `stale_run_ref`、无 `Map retained as stale` | 切指标不误报过期引用 | **通过** |
| 地图 `Check cache` → `Clear cache` | 逻辑用量 **14,001,198 B → 0 B**；`VALID TIME` 变为 `—`；受限地图内容撤下并显示 `Zarr access revoked; restricted map content hidden · The private Zarr cache is being cleared.` | 清除后逻辑用量 0、受限内容隐藏 | **通过** |

对应关键截图（采集机本地 `/tmp/verify-logs/ui-x11/`）已人工复核：`sc004-clean-after-48-hot.png`（第 48h 标题与状态一致、色标 263.2–277.0 K、真实温度场渲染）、`sc004-clean-after-cross-48-49.png`（第 49h 两处标签一致、色标 263.4–277.5 K、`Last scan` 记录 214,331 B）、`sc004-clean-palette-readout.png`、`sc004-clean-after-clear-cache.png`（清缓存后地图撤下）。归档文件中经扫描不含 `ya29.`、`Bearer `、`refresh_token`、私钥等凭据内容。

## 2. 在 `verify-010-zarr.py` 中对照原始区域值而非截图（已执行，通过）

- 本轮重新执行 `python3 scripts/verify-010-zarr.py`（默认 `--scope reference`，现场生成 `oracle.py` 固定参考 + 独立无缓存 `zarr-python` 读取）：退出码 **0**。`native_region_source_check` 对 `res_0p1` `temperature_2m_mean` lead index 23、bbox `[31.0, 40.0, 105.0, 112.0]` 的原始区域网格（shape `[91, 71]`）逐格比对 **`matched_values=6461`、`missing_values=0`**，新归档 [verifier-reference-20261225.json](verifier-reference-20261225.json)（SHA-256 与 `20261224` 版一致：`510c1db62a4239620e444f2b445c51acfd06ce9cb100f70fcf530d247e4e5e46`，确定性 JSON）。
- 地图 profile 与 V2 行为核验与新增的真实 UI 证据核对合并为同一次 `--scope profiles` 严格调用，退出码 **0**（完整命令见 §6，输出 [verifier-us3-ui-20261225.json](verifier-us3-ui-20261225.json)）：
  - `all_series_truth_ok=true`、`all_map_truth_ok=true`、`all_sc002_worker_series_met=true`、`all_sc002_worker_map_met=true`、`all_sc003_first_met=true`、`any_sc004_worker_met=true`、`any_sc003_map_reuse_met=true`、`all_live_product_checks_pass=true`、`timing_sanitized=true`；
  - 新增 `ui_map_sc004.ui_sc004_met=true`，且 `under100_sync_count=48`、`wrong_time_labels=0`、`checks` 全部 10 项为 `true`（全部由验证器独立重算）。
- worker 地图 profile `truth_ok` 仍由 worker `map_inspect` 原始数值抽查与真值核对决定：地图 24h 首图 `truth_checked=20`、0 不符；热切换 `truth_checked_total=960`、`truth_mismatches_total=0`。

### 验证器对 UI 证据的独立核对与负例测试

`evaluate_ui_map_sc004_file` 不读取输入 JSON 里的任何 `pass`/`verified` 布尔值作为判定依据，而是：
1. 由 `run_reference_time_utc` 自行计算第 1..49 小时的预期 UTC，核对 48 条记录的顺序与 `expected_vt`（第 `i` 条对应 lead `i+1`）；
2. 自行统计 `final_label != expected_vt` 的错误时间标签数、`sync_ms <= 100 ms` 且 `label_ms/first_px_ms` 非负且不超过 `sync_ms` 的同步 ≤100 ms 次数；
3. 独立核对 48→49 跨块完成且两处时间标签等于重算的 49h UTC、播放暂停布尔与 Jump24 标签（Jump24 标签与重算的第 24h UTC 比对）、调色前后 HUD 文本与 `palette_values_unchanged`/`valid_time_unchanged` 且首像素 >0、`next_metric_switch_stale_free`、清除后 `logical_after_bytes == 0` 且撤权隐藏字段齐全、像素探针矩形尺寸 ≥16×16。

9 组负例实测（[verifier-ui-negative-tests-20261225.json](verifier-ui-negative-tests-20261225.json)）：

| 负例 | 严格模式退出码 | 说明 |
| --- | ---: | --- |
| 1. 3/48 条 `sync_ms` 改为 150 ms（≤100 ms 比例降至 45/48 = 93.75%） | **1**（不带 `--require-ui-map-gates` 的报告模式为 **0** 且 `ui_sc004_met=false`，符合报告/门控分离契约） | `hot48_under100_sync_at_least_95_percent` 为 false |
| 2. 第 6 条 `final_label` 改为错误时间（伪造布尔位不动） | **1** | 验证器重算 `wrong_time_labels` |
| 3. 第 11 条 `expected_vt` 篡改为非预期时间 | **1** | `hot48_sequence_is_leads_1_to_48_from_run_ref` 为 false |
| 4. 48→49 后 `final_label_after` 停在第 48h | **1** | 跨块时间标签核对失败 |
| 5. `logical_after_bytes` 改为 4096 同时保留 `verified: true` | **1** | 直接核对数值归零，不信 `verified` |
| 6. `palette_values_unchanged` 改为 false | **1** | 调色数值不变门控 |
| 7. `play_pause_verified` 改为 false | **1** | 播放/暂停门控 |
| 8. `jump24_label` 改为起报时间同时保留 `jump24_ok: true` | **1** | Jump 标签与重算第 24h UTC 比对失败 |
| 9. 传 `--require-ui-map-gates` 但漏传 `--ui-map-checks-json` | **1** | fail-closed，不静默放行 |

## 3. V2 各场景 worker / 协议与工程层核查结果（既有实测，复核引用不变）

| V2 场景 | 执行方式与样本量 | 实测结果（数值/时延/字节） | `verify-010-zarr.py` 核对字段 | 结论 |
| --- | --- | --- | --- | --- |
| 首图（SC-002 目录就绪第 24h 区域首图，worker 层） | `zarr-map-profile --mode sc002 --lead-h 24 --iterations 20` | 20/20 成功，`median_load_ms=1,858`、`median_render_ms=5`、`median_submit_to_rendered_ms` **1,863 ms**（P95 2,053 ms），最大 `bytes_read=1,260,756 B ≤ 2,000,000 B`，`truth_checked=20`、0 不符 | `all_map_truth_ok=true`、`all_sc002_worker_map_met=true` | **worker 层达标**；窗口首帧 UI 20 次冷启动中位另见边界说明 |
| 48 次热切换 + 48→49 跨块（worker 层） | `map-switch20.jsonl`（20 序列 × 48 次切换） | `transitions_total=960`，`under_100ms_total=960`（100.0%），`median_switch_ms=25`、`p95_switch_ms=25`，48→49 中位 **25 ms**，错误时间标签 **0**，原值抽查 960 次 0 不符 | `any_sc004_worker_met=true`、`truth_ok=true` | **worker 层达标**（真实 UI 层亦见 §1.2 达标） |
| 重开工程/会话缓存持久化 | 同一持久 `data_dir` 关闭并重启新 worker 重查 + `cargo test -p omo-project --test project_file --test zarr_selection ...` | 重开 worker 重查 `bytes_read=0`、`index_bytes=0`、`payload_bytes=0`、`extra_bytes=0`（版本核验 `validation_bytes=1,104 B` 单列），`reopened_values_equal=true`；project 测试 22 passed, 0 failed | `reopen_persistent_cache_and_overlap` 核对通过 | **持久缓存与工程模型重开达标**（GTK 原生文件选择对话框点击流未做，见边界说明） |
| 跨视图重叠（站点↔地图） | 同 worker `series` 与 `map_inspect` 重叠格点第 24h | `268.9046630859375 K` 两侧完全相等（`match=true`） | 验证器断言 `match is True` | **跨视图数值一致达标** |
| 地图数据复用（每轮换新 `field_id`） | `map-reuse.jsonl` 3 轮 | 第 2、3 轮 `bytes_read=0`、`range_requests=0`、`validation_bytes=0`、`reused_blocks=6`，各 **15 ms** | `any_sc003_map_reuse_met=true` | **零重复下载达标** |
| 三城合查/同位置双站 | 在线 `three_cities_and_colocated` | 共址两站 `payload_bytes=209,888 B` 不增；三城合查 `627,067 B ≤ 628,223 B` | 验证器直接数值断言 | **流量目标达标** |
| 清空后的流量与逻辑用量归零（worker） | 在线 `quota_lru_and_clear` | 清除后 `used_bytes_after_clear=0`，重查重新下载 `bytes_read=211,044 B` | 验证器直接核对 | **配额/清除/再查流量达标**（真实 UI `Check cache`/`Clear cache` 另见 §1.2） |

## 4. 控制器、调度与故障结果

- 离线控制器与调度回归：本轮相关修改后复跑 `zarr_playback` **11 passed**、`map_scheduler` **17 passed**、`zarr_cancel` **7 passed**、`map_project_state` **9 passed**（合计 44 passed），以及 `preview_queue` **5 passed**、`supervisor` **12 passed**、`omo-app --lib` **47 passed**、`omo-worker --lib zarr` **103 passed**（含新增 permit 回归测试）、`omo-worker --test zarr_batch` **5 passed**、`--test zarr_cache` **6 passed**、`--test zarr_single` **2 passed**，全部 `rc=0`；`scripts/check-boundaries.sh` 输出 `dependency boundaries are valid`。
- 故障结果汇总（详表见 [faults.md](faults.md)）：
  - 离线确定性故障：`zarr_fault` 13 passed、`zarr_stale` 14 passed（两组特性）、engine `zarr_export` 2 passed 等；
  - 真实进程崩溃与导出恢复：9 例 `export-kill`（CSV/Parquet/PNG × `step1/2/3`）真实子进程终止 + 新恢复进程判定 **9/9 通过**，`sc005_violation_count=0`（[t057-matrix-20261224.json](t057-matrix-20261224.json)）；
  - **本轮真实 UI 长时间会话暴露并修复的调度器取消冻结问题（已回归测试）**：修复前在 UI 连续中断/热切换后 worker 偶发永久停在 `Stage: planning`（OS 观测：外部 TCP 全 `CLOSE-WAIT`、`/proc` `rchar` 2 秒零增量、线程全 `futex_do_wait`、0% CPU），后续地图请求全部吃 `busy`、界面停留 `Loading forecast field…`。独立新 worker 从不复现。单测复现确认根因为 `Scheduler::run` 外层取消 `select!` drop 时手工 `release()` 不执行导致全局并发槽位泄漏（见 §5）。修复后完整 UI 会话（含 20 表格+3 绘图预览、地图加载、48 次热切换、跨块 48→49、播放、调色、切指标、清缓存）全程无一次卡死或 `busy` 卡滞。

## 5. 本轮真实 UI 验证发现并修复的根因（代码与测试位置）

1. **地图 `run_ref` 跨指标误复用导致 `stale_run_ref` 卡死旧场**（`crates/omo-app/src/ui/map_view/mod.rs`）：
   - 现象：地图先前以默认指标（如 `dewpoint_temperature_2m_mean`）加载过场后，用户在 Series 改选 `temperature_2m_mean`，`request_field` 仍把旧场的 `zarr.run_ref`（绑定旧指标/窗口的 `ZarrSelection` 与对象版本清单）发给新指标请求，worker 按契约拒绝返回 `stale_run_ref`，UI 保留旧场为 `stale`，后续 `▶` 一直基于旧场时次失败。
   - 修复：`LoadedField`/`Pending::Field` 记录本次请求对应的 `ZarrSelection`（从实际发往 worker 的 `LoadFieldRequest` body 统一解析 `zarr_selection_from_load_body`）；新增纯函数 `reusable_zarr_run_ref`，仅当新旧 `ZarrSelection`（group、完整 metrics、window）完全相等时复用 `run_ref`，否则 `run_ref=None` 并保留 `Explicit` run 起报时间，由 worker 为新选择钉住新 `run_ref`。
   - 测试：新增 3 个 TDD 单测 `zarr_run_ref_reused_for_same_metric_and_window`（先跑出 red `left: None, right: Some(...)`，实现后转绿）、`zarr_run_ref_dropped_when_selected_metrics_change`、`zarr_run_ref_dropped_when_lead_window_changes`。
2. **Zarr 地图专属控件行在切换条目后不挂载**（`crates/omo-app/src/ui/map_controls.rs`）：
   - 原因：`is_zarr` `computed` 闭包内调用了内部全部 `.get_untracked()` 的 `series.selected_catalog_entry()`，挂载时默认非 Zarr 条目算出 `false` 后不再订阅信号。
   - 修复：改为 `series.selected_catalog_entry_tracked()`；真实 UI 验证切换到 Zarr 后 `Play`、`Next region`、`Next metric / statistic`、`Check cache`、`Clear cache` 全部挂载可用。
3. **全局 Zarr 调度器取消时泄漏并发 permit 导致 worker 永久假死**（`crates/omo-worker/src/zarr/scheduler.rs`）：
   - 原因：`GcsStore::scheduled_get` 外层 `tokio::select!` 响应取消时直接 drop `Scheduler::run` future；而 `run` 在 `acquire`（`state.active += 1`）后手工在 `request().await` 之后才调 `self.release()`，future 在 HTTP 请求处被 drop 时永远走不到 `release()`，全局 `SCHEDULER` 的 `state.active` 永久 +1；漏满 `limit` 后所有后续请求在 `acquire` 等待名额直至 deadline，worker 卡死在当前任务、新请求全 `busy`。
   - 修复：新增 `ActivePermit` RAII 守卫（`Drop` 调 `release()`），`acquire` 成功后立即持有，每次尝试结束显式 `drop(permit)`（仍保证退避等待期不占名额），future 中途被 drop 时由 `Drop` 自动归还名额并 `notify_one`。
   - 测试：新增 `zarr_scheduler_dropped_inflight_future_releases_permit`（TDD：修复前稳定报 `dropping in-flight attempts leaked scheduler permits: Err(Elapsed(()))`，修复后通过）；13 项 scheduler 单测与 103 项 zarr 单测全绿。
4. **App 进程内事件桥固定睡眠节拍垫高 UI 时延**（`crates/omo-app/src/host/runtime.rs`、`crates/omo-app/src/ui/workspace.rs`）：
   - 原因：`runtime` 桥线程只在 `commands.recv_timeout(20ms)` 醒来后才 drain 一次 `supervisor.try_recv()`，worker 回执不能唤醒它；UI 侧 `workspace` 事件 drain 循环每 25 ms `timer` 才取一次队列。地图每次切换串行经历 `map_load_field` + `map_render_tiles` 两次 worker 往返，被两层节拍平均垫高约 30–45 ms。
   - 修复：`runtime` 兜底超时收紧为 **3 ms**（UI 命令本就被通道 signal 立即唤醒，超时只约束 worker 回执排空延迟），`workspace` 排空后 `timer` 改为 **4 ms**（内层本就一次排空全部就绪事件）。
   - 实测效果：同一严格 `verify-010-zarr.py --timing-log` 下真实 UI 预览提交到呈现中位由修复前 **32 ms（P95 40 ms）** 降至 **12 ms（P95 13 ms）**；地图 `z10` 48 次切换同步中位由修复前 **95.85 ms（37/48 ≤100 ms）** 降至 **65.96 ms（48/48 ≤100 ms）**。

## 6. 官方验证器命令与归档哈希

全量严格正例（worker V2 + 产品 V2 + 真实 UI 计时日志 + 真实 UI SC-004 证据，同一次退出码 **0**）：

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
  --live-checks-json docs/010/evidence/live-v2-v4-results-20261224.json \
  --timing-log docs/010/evidence/ui-preview-timing-20261225.jsonl \
  --ui-map-checks-json docs/010/evidence/ui-map-sc004-20261225.json \
  --require-sc002 --require-map-gates --require-ui-map-gates \
  --evidence-out docs/010/evidence/verifier-us3-ui-20261225.json
```

新增归档（`20261224` 旧归档原样保留，其 SHA 不变）：

| 文件 | 内容 | SHA-256 |
| --- | --- | --- |
| `ui-map-sc004-20261225.json` | 真实 UI 原始证据（48 次热切换逐次时间、跨块、播放/跳转/调色/切指标/清缓存） | `94cfcc0cdc8a255879d6ee035dd0d1389010dd5264fa4c342e932938f019be6a` |
| `ui-preview-timing-20261225.jsonl` | 真实 UI 23 条预览单调计时日志（`OMOBENCH_TIMING_LOG`） | `742bc8c63a5086507b4970c68a46352cc23dd32977c95a5069e2e9a50fb38b1d` |
| `verifier-us3-ui-20261225.json` | 全量严格正例验证器完整输出（退出码 0） | `1d5a5745d5ed2b3473bf8c62394b0938f9f0d4f95c76203f8bd65239a4617265` |
| `verifier-ui-negative-tests-20261225.json` | 9 组 UI 证据篡改/缺参负例退出码（全部 1）与失败字段 | `9a98e3f404e26df467fbcbd67dd5eb82d8d70e2a039599b67fff327f89545808` |
| `verifier-reference-20261225.json` | 默认 `--scope reference` 独立原始源读取输出（6,461 原始区域值 0 不符） | `510c1db62a4239620e444f2b445c51acfd06ce9cb100f70fcf530d247e4e5e46` |

## 7. 非 T045 范围的诚实边界（保留，不借 T045 外推）

- **SC-003 完整桌面窗口 20 次冷启动已补测（全链路口径未达 6s）**：2026-12-25 在专用 Xvfb `:146` 按每轮全新空 `OMOBENCH_APP_DATA_DIR` 与全新空 worker `data_dir` 串行实测 20 次（保留合法登录，预查询等到 `Stage: idle` 后再起表），从切到 Zarr（含权限核验与目录发现）到界面呈现 48 行的最近秩中位为 **20,025.769 ms**（P95 27,110.701 ms），20/20 成功且独立 Python Zarr 真值差异为 0（详见 [performance.md](performance.md) SC-003 补测小节与 [sc003-ui-cold-20261225.json](sc003-ui-cold-20261225.json)）。同轮 worker 重测 20 次中位 6,263.772 ms 也略超 6s（昨夜一轮 5,578.847 ms 达标）。**SC-002 四场景完整桌面窗口 20 次冷启动中位仍未按窗口门槛复测**，保持未测标注不外推。
- **GTK 原生文件选择器“打开工程”对话框点击流已实测通过**（在补齐顶栏可见的 `Open project…`/`Save project as…` 按钮后，原生 GTK 进程内打开/保存对话框实测重开 OM 与 Icechunk 工程并导出逐行核对一致，详见 [usability.md](usability.md) 及 `project_ctl`/`project_io` 往返测试）；重开工程的无重复下载与模型往返另由同 `data_dir` 重启 worker 实测和 `omo-project` 落盘测试覆盖。
- **真实 Google 生产账号 401/403/吊销与双账号切换**按规则未在真实账号上执行。
- **T059（SC-006）**：真人目标用户试用未开展；按项目所有者明确指示以 5 个独立 LLM subagent 替代执行，自报与文件/审计客观复核均为 **4/5** 全部成功，T059 已按所有者指示勾选 `[X]` 并在 `tasks.md` 行内与本节同级披露（SC-006 原文真人口径仍未通过/未执行，详见 [usability.md](usability.md)）。
