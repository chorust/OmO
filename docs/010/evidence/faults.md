# Native Zarr export fault and V3 evidence（T057 / SC-005）

**T057 任务状态：已完成可勾选（任务要求的离线 V3 控制测试 + 三步注入真实进程强制终止与新进程恢复矩阵均已执行并记录）。**  
**SC-005 产品级结论：部分验证（worker/导出原子提交/崩溃恢复/受控传输与状态机层通过，SC-005 违规实测 0 次）；真实远端 IdP 主动吊销/401/403 交换未在 Google 生产账号上触发（按 quickstart 要求不修改真实账号权限），已在下方明确标注。** 完整产品可用性用户验收（SC-006）仍属 T059 未通过。

## 1. 真实进程导出中断与新进程恢复矩阵（本轮 2026-12-24 21:16–21:20 重跑，9/9 通过）

### 构建与执行命令（按 quickstart §5）

```bash
cargo +1.100.0 build --locked -p omo-app --no-default-features --features in-process-engine --bin omo-harness
cargo +1.100.0 build --locked -p omo-worker --features test-fault-injection

# 对 src ∈ {zarr-csv, zarr-parquet, zarr-png}、step ∈ {step1, step2, step3} 共 9 个组合：
# 每例使用全新 mktemp -d 隔离 --directory（权限 700），互不共享目录：
./target/debug/omo-harness export-kill \
  --at <step1|step2|step3> --source <zarr-csv|zarr-parquet|zarr-png> \
  --directory <独立新建目录> \
  --worker ./target/debug/omo-worker \
  --config /tmp/omo-zarr-live-probe-9s7019sw/bootstrap.json \
  --live-input /tmp/verify-logs/t057-live-input.json
```

- `--live-input` 包含真实 010 `discover`、`series`（含 `stations_ref`、`result_id`）与 `job_snapshot`、原生 Zarr `map_load` 与 `map_export` 请求体（**不含任何令牌或密钥字段**；harness 注释要求如此，已核对键名无 token）。bootstrap 配置指向本机用户 ADC 与已锁定 duckomo 工件。
- 流程完全由 `crates/omo-app/src/bin/omo-harness.rs` 的 `export_kill_zarr` 函数执行：
  1. 若目标不存在，先在**独立 seed 子进程**（`--seed-only`）中经正式 Zarr 导出路径生成可信旧交付物并校验侧车摘要；若目标已存在但 `is_saved` 为假则拒绝覆盖（`native_export_kill_requires_a_verified_existing_delivery` 单测在 `export_scan` 中通过）。
  2. 设置 `OMO_TEST_EXPORT_FAULT_STEP=step1|step2|step3`（仅 `test-fault-injection` 特性构建的 worker 识别）后启动真实 worker 子进程，发送 `zarr_discover`（使用 worker 校验过的 metrics）、真实 `series` / `map_load_field`（PNG 使用 worker 签发的新 `field_id`）和正式 `export` 请求（`overwrite_confirmed=true`）。
  3. harness 观察到 `committing` 进度后，worker 在对应原子提交边界之后被注入 **abort 强制终止**；harness 拒绝把 `failed` 返回或 `export_committed` 成功响应当作证据（收到 `export_committed` 会直接 bail `"fault hook did not terminate worker"`），并要求 supervisor 观察到 `WorkerCrashed` 失败事件和 generation 增加（证明 worker 崩溃并自动重启）。
  4. 关闭已重启的 worker 后，启动**全新的 `export-recover` 子进程**（`Command::new(current_exe()).arg("export-recover")`）做启动扫描与 `is_saved` 判定；校验恢复子进程 PID 与当前进程不同、退出码 0、`scenario=="export_recovery_fresh_process"`、verdict 与 saved 匹配后才允许 harness 以退出码 0 结束并输出最终 JSON。

### 本轮 9 例逐例记录（所有 PID 与退出状态均来自真实运行输出）

9 例 harness 顶层进程退出码全部为 **0**，`status="passed"`、`scenario="trusted_zarr_export_process_kill"`、`committing_observed=true`、`worker_crash_reported=true`、`worker_termination="abort observed by supervisor"`、重启后 `worker_generation=2`（从 1 增至 2），`sc005_violation=false`。每例目录均为全新隔离目录（故 9 例均包含真实独立 seed 子进程，其 PID 见下表）。独立复核时除读取 harness 报告外，还在磁盘上重算了 `target` 与 `<target>.omo.json` 的存在性和实际文件 SHA-256（独立“已保存交付物对”判定 `exists(target) && exists(sidecar) && sha256(file)==sidecar.data.sha256`），9/9 与期望完全一致：

| 格式 | 注入点 | 隔离目录（`/tmp/` 下） | Seed 子进程 PID | 恢复子进程 PID / 退出码 | worker 终止与重启 | 恢复 verdict | 已保存（`is_saved` 与磁盘独立复核） | 侧车摘要匹配 | SC-005 违规 |
| --- | --- | --- | ---: | --- | --- | --- | --- | --- | --- |
| CSV | `step1`（旧侧车移走后） | `omo-t057-v-zarr-csv-step1-WEtfBZ` | 462141 | 463624 / 0 | abort，generation 1→2 | `incomplete` | 否（`false` / 磁盘 `False`；磁盘有 `report.csv` 与移走的旧侧车 `.report.csv.omo-old`，无有效 `.omo.json`） | 否（无匹配侧车） | 否（`false`） |
| CSV | `step2`（新数据重命名后） | `omo-t057-v-zarr-csv-step2-OXmcP6` | 463631 | 464569 / 0 | abort，generation 1→2 | `incomplete` | 否（`false` / 磁盘 `False`；新数据已落盘但旧侧车仍在 `.omo-old`，无 `.omo.json`） | 否 | 否（`false`） |
| CSV | `step3`（新侧车重命名后） | `omo-t057-v-zarr-csv-step3-mtdPQ1` | 464575 | 465648 / 0 | abort，generation 1→2（未收到成功响应即崩溃） | `finished` | 是（`true` / 磁盘 `True`：`report.csv` + `report.csv.omo.json` 均在） | 是（独立重算文件 SHA-256 等于侧车 `data.sha256`） | 否（`false`） |
| Parquet | `step1` | `omo-t057-v-zarr-parquet-step1-o7EjI7` | 465654 | 466924 / 0 | abort，generation 1→2 | `incomplete` | 否（`false` / 磁盘 `False`；残留 `.parquet.omo-old` 与数据文件） | 否 | 否（`false`） |
| Parquet | `step2` | `omo-t057-v-zarr-parquet-step2-Owo1RZ` | 466938 | 467883 / 0 | abort，generation 1→2 | `incomplete` | 否（`false` / 磁盘 `False`；残留 `.parquet.omo-old` 与新数据） | 否 | 否（`false`） |
| Parquet | `step3` | `omo-t057-v-zarr-parquet-step3-HcSF4j` | 467891 | 468803 / 0 | abort，generation 1→2 | `finished` | 是（`true` / 磁盘 `True`） | 是（SHA-256 匹配） | 否（`false`） |
| PNG | `step1` | `omo-t057-v-zarr-png-step1-JRKKYa` | 468809 | 469823 / 0 | abort，generation 1→2 | `incomplete` | 否（`false` / 磁盘 `False`；残留 `.map.png.omo-old` 与 `map.png`） | 否 | 否（`false`） |
| PNG | `step2` | `omo-t057-v-zarr-png-step2-fNTq6W` | 469832 | 470851 / 0 | abort，generation 1→2 | `incomplete` | 否（`false` / 磁盘 `False`；残留 `.map.png.omo-old` 与新 PNG） | 否 | 否（`false`） |
| PNG | `step3` | `omo-t057-v-zarr-png-step3-rDvpL3` | 470857 | 471880 / 0 | abort，generation 1→2 | `finished` | 是（`true` / 磁盘 `True`：`map.png` + `map.png.omo.json`） | 是（SHA-256 匹配） | 否（`false`） |

汇总：`total_cases=9`、`passed_cases=9`、`all_pass=true`、**`sc005_violation_count=0`**。  
机器可读归档（含每例 17 项布尔检查全 `true`）：[t057-matrix-20261224.json](t057-matrix-20261224.json)，SHA-256 **`a2a9a711384bf81b4424b59c79d47b65c5453dd6e068f53de3672b64efdbadc7`**。

说明两点复核脚本口径（如实记录，避免误读中间文件）：
1. `export-kill` 输出的是 `serde_json::to_string_pretty` 的**多行 JSON**（单行 JSON 对象共 19 行缩进文本，不是 JSONL）。临时汇总脚本最初按行解析 `{` 导致解析列表为空（误报 `report={}`）；改用 `json.JSONDecoder().raw_decode` 在完整文本流上解码后拿到完整报告。所有原始 stdout 文件保留在 `/tmp/verify-logs/t057-matrix/<tag>.stdout.json` 可复查。
2. quickstart 表中“已保存=否”指 `is_saved`（数据文件与匹配侧车均提交才算已保存），不是“目标裸文件不存在”：`step1`/`step2` 目标文件在磁盘上存在但有效 `.omo.json` 侧车已被移走（位于 `.omo-old`），故 `is_saved=false`、启动恢复判 `incomplete`；独立磁盘复核按“存在匹配侧车且摘要匹配”计算 `saved` 与规范完全一致。
3. 同日早些时候 10:59 也曾跑通一轮 9/9 真实进程矩阵（旧 PID 表已被本表新构建实测替代）；本轮是在全部最新代码修改后的干净复跑。

### 子命令入口与构建特性注意事项（供复现者参考，已写入 T060 quickstart 核查）

- `export-recover` 是**隐藏内部子命令**（源码 `#[cfg(feature = "in-process-engine")]` 且 `#[command(hide = true)]`，`crates/omo-app/src/bin/omo-harness.rs:50-52`），用于由 `export-kill` 在新进程中调用，也可单独执行：
  `omo-harness export-recover --directory <dir> --target <name> --expect <incomplete|finished>`。
  在带 `in-process-engine` 构建的二进制上实测 `export-recover --help` **rc=0**，参数 `--directory`、`--target`、`--expect`（可选值 `incomplete, finished`）与代码完全一致；它不出现在顶层 `--help` 列表中是 `hide = true` 的预期行为。
- 本机 Cargo 会把 `target/debug/omo-harness` 硬链接到当前构建特性对应的缓存产物；若先用 `--no-default-features --features in-process-engine` 构建，随后又运行不带 `in-process-engine` 的 `cargo test -p omo-app ...`，`target/debug/omo-harness` 会被指回不含 `export-recover` 子命令的无特性构建（报 `unrecognized subcommand 'export-recover'`）。因此复现 T057 时应像 quickstart §5 那样**紧邻 `export-kill` 之前运行 §5 的两条构建命令**（本轮已按此顺序重跑并实测 `export-recover` 正常进入恢复逻辑）。

## 2. Quickstart §5 指定的三条离线 V3 测试命令（当前最终代码实测）

| 命令 | 退出码 | 通过 / 失败 | 匹配分布（非零测试保证） |
| --- | ---: | --- | --- |
| `cargo +1.100.0 test --locked -p omo-worker zarr_fault` | **0** | **13 passed / 0 failed** | lib 4、`src/main.rs` 2、`tests/zarr_cache.rs` 6、`tests/zarr_single.rs` 1 |
| `cargo +1.100.0 test --locked -p omo-app zarr_stale` | **0** | **14 passed / 0 failed** | app lib 与集成二进制中名字含 `zarr_stale` 的用例（另用 `--no-default-features --features in-process-engine` 跑同名过滤亦 14 passed, 0 failed） |
| `cargo +1.100.0 test --locked -p omo-engine --features test-support --test zarr_export` | **0** | **2 passed / 0 failed** | `tests/zarr_export.rs` 2 项全部匹配并通过 |

补充 V3 范围运行的套件（最终代码，均实测 rc=0、0 失败）：
- `scripts/check-boundaries.sh` → rc=0，输出 `dependency boundaries are valid`。
- 全包 `zarr` 过滤：`cargo +1.100.0 test --locked -p omo-protocol -p omo-worker -p omo-engine -p omo-project -p omo-app --features omo-engine/test-support zarr` → **189 passed, 0 failed**（各包列出匹配测试数：protocol 24、worker 124、engine 13、project 3、app 25，合计 189）。
- `cargo +1.100.0 test --locked -p omo-app --no-default-features --features in-process-engine --test export_scan` → **9 passed, 0 failed**（含 `kill_injection_at_each_commit_step_has_the_contract_recovery_verdict`、`fresh_recovery_process_checks_verdict_and_sidecar_digest`、`native_export_kill_requires_a_verified_existing_delivery`）。
- 取消与 supervisor 排空：`cargo +1.100.0 test --locked -p omo-worker --lib cancellation_interrupts_retry_after_wait_within_one_second` → **1 passed, 0 failed**（耗时 0.11 s，断言 1 秒内打断 `Retry-After` 等待）；`cargo +1.100.0 test --locked -p omo-app --test supervisor` → **12 passed, 0 failed**（含 `cancellation_escalates_interrupt_drain_then_kill_within_ten_seconds`）；`zarr_cancel` 集成测试 **7 passed, 0 failed**。
- 全量 worker 侧 Zarr 缓存/安装/批量/单站/导出集成目标（`zarr_cache`、`zarr_setup`、`zarr_batch`、`zarr_single` 等）共 **32 passed, 0 failed**。

## 3. SC-005 / quickstart V3 故障项对照矩阵

下表测试名均为仓库真实测试函数，且在本轮上述已列出 rc=0 的套件（`zarr` 过滤 189 项、`zarr_fault` 13 项、`zarr_stale` 14 项、`zarr_export` 2 项、`export_scan` 9 项、取消相关命令、T057 进程矩阵）中实际执行通过：

| 故障/门槛项 | 实际通过的真实测试或运行证据 | 覆盖层级与限制 |
| --- | --- | --- |
| 401 续期成功（同主体） | `zarr_refresh_preserves_epoch_for_same_verified_subject` | 验证主体一致时同 epoch 恢复原任务与令牌安装；受控状态机测试，未对 Google 远端故意制造 401 交换 |
| 401 续期失败 / 无法核验主体 / 主体变化 | `request_auth_state_blocks_a_second_401_refresh`、`zarr_unverified_context_is_diagnostics_only`、`zarr_unverified_access_never_requests_or_delivers_cached_data`、`zarr_refresh_revokes_if_subject_changes` | 主体未核验时仅允许诊断：读取、旧结果、缓存读取/复用、SQL 与导出全部拒绝；确定性授权状态机覆盖 |
| 403 拒绝访问与撤权 | `zarr_access_transitions_revoke_and_bump_epoch`、`zarr_revocation_clears_bound_cache_and_invalidates_clones`、`zarr_revoked_access_blocks_store_and_cached_block_reads`、`zarr_stale_authorized_result_retained_on_failure_and_cleared_on_revoke`、`zarr_revocation_drops_authorized_field_and_late_completion_cannot_replace_newer_request` | 撤权后撤下受限地图与预览、失效 SQL/缓存视图并阻止新导出，迟到结果不能复活旧视图；受控响应/状态机 |
| 429 限流恢复与耗尽 | `metadata_and_range_requests_share_scheduled_retry_policy`、`zarr_scheduler_honors_retry_after`、`zarr_scheduler_retries_at_most_three_times`、`zarr_scheduler_recovers_to_but_never_above_eight` | 共享调度器有界重试（最多 3 次）、`Retry-After` 退避、并发窗口先降后恢复且不超过上限（且当前上限 `MAX_CONCURRENCY=8`）；无远端配额耗尽演练 |
| 版本 / generation 替换与旧引用 | `startup_and_generation_changes_do_not_authenticate_or_retain_refs`、`zarr_fault_rejects_stale_generation_versions_and_bad_ranges`、`rejects_missing_and_stale_objects`、`zarr_reader_verified_objects_dedup_metadata_checks_without_bypassing_expiry` | 索引后对象被替换、跨 generation 拼接、旧 `run_ref`/字段引用拒绝；确定性 generation 值 |
| 损坏索引、损坏持久缓存内块 | `zarr_reader_rejects_corrupt_shard_index_without_caching_payload`、`zarr_cache_rejects_corrupt_persistent_payload`、`zarr_fault_persistent_cache_survives_restart_and_evicts_corrupt_payloads` | 损坏 shard index 拒绝且不写入解码缓存；持久缓存损坏条目淘汰并自恢复 |
| 错位/超长响应、编码与整片 200 | `does_not_retry_invalid_metadata_responses`、`rejects_full_object_200`、`rejects_bad_range_size_checksum_and_version`、`rejects_transparent_content_encoding_and_auth_statuses` | 本地受控 HTTP 传输响应（`local_http` 测试基础设施）覆盖长度不符、校验和不符、非预期 200、透明解压编码与认证状态码 |
| 磁盘空间不足 | `zarr_fault_disk_full_rejects_new_block_without_partial_state`、`zarr_fault_disk_full_cache_write_failure_still_delivers_memory_query` | 受控磁盘满注入：新块不写入半状态；缓存写盘失败时当前内存查询仍正常交付结果（不伪造落盘成功） |
| 暂停/退避中取消、1s 内可见 | `cancellation_interrupts_retry_after_wait_within_one_second`（实测 1 项通过，运行 0.11 s）、`zarr_scheduler_cancels_while_waiting_for_capacity`、`zarr_scheduler_wait_is_cancellable`、`zarr_stale_cancel_during_backoff_then_reselection_preserves_new_request` | 取消在退避等待与调度容量等待中 1s 内打断可见，取消后重选保留新请求；`zarr_stale_timeout_and_worker_crash_fail_work_without_publishing` 验证超时/崩溃不发布 |
| 10s 排空再重启 / 异常退出迟到帧 | `cancellation_escalates_interrupt_drain_then_kill_within_ten_seconds`（supervisor 12 项全过）、`stale_generation_frames_and_referenced_files_are_discarded`、`crash_fails_active_jobs_and_advances_generation` | 三级取消中断→排空→10s 内升级 kill 状态机；旧 generation 帧与文件引用丢弃 |
| 断网宽限与到期拒绝、离线重启、未覆盖范围 | `zarr_fault_offline_cache_deadline_is_earlier_of_token_and_verification`、`zarr_persistent_cache_reopen_verifies_versions_and_limits_offline_reuse`、`zarr_fault_offline_uncovered_block_is_refused_without_splicing`、`zarr_reader_verified_objects_dedup_metadata_checks_without_bypassing_expiry` | 截止时间取 `min(token_expiry, verified_at+5min)`；到期拒绝继续读取；重启后持久缓存校验身份/版本并限制离线复用；离线未覆盖内块拒绝拼接不完整结果。采用受控时钟/网络开关，非拔网线实测（环境 SSH 不断） |
| 账号 A→B 切换 | `zarr_refresh_revokes_if_subject_changes`、`zarr_stale_account_switch_keeps_only_new_subject_preview`、`zarr_revocation_clears_bound_cache_and_invalidates_clones` | 主体变化立即撤权并清理旧主体绑定缓存与预览，仅保留新主体结果；确定性主体标识测试，未使用第二个真实 Google 账号登录切换 |
| 清除缓存与迟到写入竞态 | `zarr_fault_clear_invalidates_stale_epoch_writes_and_accounting_tracks_entries`、`zarr_cache_clear_generation_survives_reopen` | 清除使旧 epoch 迟到写入失效并正确记账，清除代际跨重开保留 |
| 凭据泄露检查 | `zarr_stale_preview_keys_and_evidence_carry_no_credentials`、`saved_project_and_draft_exclude_auth_values_and_transient_worker_handles`、V4 侧车 `no_token_strings_in_sidecar=true`（验证器直接断言） | 预览键、证据、工程文件、草稿与导出侧车均无凭据字段/字符串；日志侧本轮 harness stderr 日志 9 份均为 0 字节（无 panic/凭据输出） |
| 导出中断与误报保存（CSV/Parquet/PNG × step1–3） | 上文 9 例真实进程 `export-kill` + 独立 `export-recover` 子进程矩阵 9/9 通过；`export_scan` 9 项（`export_counts_as_saved_only_after_data_and_matching_sidecar_commit` 等） | 三步强制终止真实进程（非返回 I/O 错误模拟），重启进程判定 verdict 与侧车摘要，`step3` 在未收到成功响应时仍判 `finished` 已保存。SC-005 违规实测 **0** |

## 4. 仍未覆盖的 SC-005 完整产品边界（诚实声明）

1. **真实 Google 远端授权交互未人为破坏**：未对真实 Google 账号触发远端 401/403/吊销/切换另一真实 Google 账号（quickstart 明确要求“故障测试仅用本地受控样本，不改真实账号权限”）；上述覆盖来自受控 HTTP 传输 + 授权状态机 + 确定性主体测试。实时远端授权封禁列为未演练项，而非“已通过线上演练”。
2. **物理断网（拔网线/断路由）未做**：离线宽限/到期/重启/未覆盖拒绝在受控网络与模拟时钟条件下验证；未对运行桌面应用的整机断网做物理断连观察。
3. **桌面 UI 失权撤下画面与 SQL 编辑器可见状态**：撤权时预览/field/SQL 会话视图清理有控制器与协议测试（`zarr_stale`、`zarr_cancel`、`sql_session`），但窗口像素与交互点击未在无显示后端环境观测（与 T045 同一环境限制）。
4. 因此 [README.md](README.md) 对 SC-005 给出“worker/协议与导出恢复层通过、真实远端撤权与窗口交互层未实测”的分层结论，不将 SC-005 整项无条件标为产品通过；T057 任务本身的交付物（离线故障测试、`export-kill` 三步真实子进程扩展与新进程恢复、格式/注入步/退出状态/恢复结果/违规次数写入 `faults.md`）已全部完成并验证，故 T057 勾选。
