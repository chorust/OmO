# 010 native Zarr source — 证据总索引与验收结论（T060）

状态均为**分层、按实测证据给出**：worker 协议/产品逻辑层通过不等于桌面窗口 UI 呈现层或真人可用性验收通过；未验证或失败项明确标为未通过并保持任务未勾选。主机为 Linux arm64 单机实测，CI 声明的其它平台矩阵不代表已运行结果（见 [platforms.md](platforms.md)）。

## 1. 执行环境汇总

- 主机：参考机 `lizhan-spark`，Linux `aarch64`，kernel `6.17.0-1029-nvidia`（Ubuntu 衍生环境）。
- 工具链：Rust `1.100.0`（`rustc 1.100.0 (0ef1bc386 2026-11-09)`，`cargo +1.100.0 ... --locked`）；Python `3.13`，`zarr==3.4.2`、`numpy==2.5.2`、`requests==2.33.1`。
- 固定样本：`WeatherNext 3 Statistics` 的 `predictions.zarr`（只读），`res_0p1` 基准起报 `2026-12-22T00:00:00Z`（`init_time` 小时数 `26064`），锚点 `34.3°N, 108.9°E`，陕西 50 站 S0–S49；分位数另验 `res_0p05` 的 `station_head_temperature_2m_p10/p90`。
- 授权：在线测试使用本机获授权用户的 ADC（gcloud 主体），未打印或复制令牌；V3 故障按 quickstart 要求仅用本地受控样本/传输与进程故障注入，不改动真实账号权限。无 Google 授权复核使用新建空 `HOME`/`XDG_CONFIG_HOME`/`CLOUDSDK_CONFIG` 并 `env -u` 清除全部 Google 凭据变量。
- 桌面窗口实测：原生 Wayland/桌面 `:0` 未触碰，改用本机 Xvfb `:128`（`1440×960` X11 显示）+ AT-SPI 总线驱动真实 release `omo-app` 桌面窗口（真实按钮激活、键盘、X11 输入与 `XGetImage` 画布像素读取）；**SC-004 地图 48 次热切换/48→49/播放/调色/切指标/清缓存与 SQL 预览 UI 单调计时已在真实窗口实测通过**（见 [us3.md](us3.md) §1）；**SC-003 桌面窗口 20 次全新空数据目录冷启动也已补测完成**（专用 Xvfb `:146` 顺序串行，20/20 成功且真值 0 差异，含权限与目录发现的全链路最近秩中位 **20,025.769 ms**，未达 6s，如实记录）；SC-002 四场景完整窗口 20 次冷启动首帧中位仍未做窗口门槛复测，保持如实标注。
- 工程边界：`scripts/check-boundaries.sh` 最终复跑 **rc=0**（输出 `dependency boundaries are valid`）；核心四包无 UI 依赖、`omo-app` 不链接 DuckDB/不依赖 `omo-worker` 库（进程边界）保持成立。

## 2. 按 FR-001–013 的证据索引

下表“责任故事”对应 `spec.md` 的 User Story（US1–US4）；跨切面基础协议/缓存/授权标注跨故事。

| 需求 | 责任故事 | 证据索引 | 执行环境 | 当前状态与剩余限制 |
| --- | --- | --- | --- | --- |
| **FR-001** 来源并列、保存恢复选择、来源不可用不自动切源 | 跨故事（US1/US3/US4 基础） | [us4.md](us4.md)（§2/§3）、[us1.md](us1.md)、[platforms.md](platforms.md) | 本机离线测试 + 隔离无 Google ADC 环境 | **部分达标**：来源目录并列注册（`res_0p1`/`res_0p05` 非默认目录项、OM、Icechunk）、来源选择与 preview 身份绑定（`zarr_choice_changes_preview_identity_while_map_styling_stays_separate`）、legacy 工程兼容与无效来源数据不替换现有选择（`zarr_selection` 6 项全过）已验证；未在桌面 GUI 手工切换并保存/重开工程验证，未逐一手动停掉每个来源网络做端到端 UI 不切换源演练（有拒绝能力门控测试） |
| **FR-002** 区分未登录/无权/过期/主体不可核验/断网，同主体续期恢复，失权拒交付，无凭据泄漏 | 跨故事（US1–US4） | [faults.md](faults.md)（§2/§3/§4）、[us1.md](us1.md) §4 | 本机受控 HTTP/状态机/缓存测试 | **部分达标（受控层通过）**：`zarr` 过滤 189 项、`zarr_fault` 13 项、`zarr_stale` 14 项全过，覆盖同主体刷新保 epoch、主体变化/未核验拒读拒缓存拒 SQL/导出、撤权 bump epoch、凭据不入工程/草稿/键/侧车。**未验证**：对 Google 远端真实触发 401/403 吊销与续期交换（按规不改真实账号权限） |
| **FR-003** 可用批次/发布状态/最大时效，latest_complete 完整候选，显式起报不替换，跨站/帧固定 | US1 | [us1.md](us1.md)（§1/§3）、[faults.md](faults.md) | 本机在线固定起报 + 离线 `run` 测试 | **部分达标（逻辑层通过）**：`zarr_run_checks_full_window_and_48_to_49_cap`、`zarr_run_rejects_gapped_actual_lead_coordinate`、`zarr_run_explicit_incomplete_does_not_fall_back`、`zarr_run_latest_skips_confirmed_incomplete_candidate`、`zarr_run_rejects_missing_metric`、`zarr_run_aborts_on_target_read_failure` 全过；`run_ref` 跨请求固定与 `latest` 语义往返测试通过。GUI 批次列表查看与“上一批 360h、新批 48h”在真实窗口点击核对未做 |
| **FR-004** 同分辨率多变量/各自均值或分位数，来源/单位/范围区分，换算保留原单位 | US1 | [us1.md](us1.md) §1、[us4.md](us4.md) §1 | 本机在线 `mean` 与 `p90` 双指标 + 离线 schema 测试 | **部分达标**：在线同时选择 `temperature_2m` 的 `mean` 与 `p90`（SQL 统计视图区分 `mean`/`p90` 两组，`source_unit="K"` 保留），`zarr_request_statistics_enforce_subset_retry_and_overflow_invariants` 与 `zarr_selection` 统计量校验通过。`0.05°` 产品端到端系列取数仅独立源分位数端点核对（8/8 通过），未跑 0.05° 完整 20 次产品 profile；多变量（风+温同时）完整产品会话与 UI 换算显示未做完整窗口验收 |
| **FR-005** 逐轴最小角差/周期经度取索引，等距取最小源索引，球面距离仅用于距离报告和上限 | US1 | [us1.md](us1.md) §1、`crates/omo-worker/src/zarr/stations.rs` 测试、`region::tests` | 本机离线确定性测试 | **达标（核心匹配算法单测层）**：`zarr_station_matching_uses_independent_axes_not_whole_grid_nearest`（证明按轴取而非球面最近格点）、`zarr_station_matching_wraps_longitude_and_normalizes_output`（179.8/-179.8 接缝环绕归一）、`zarr_station_matching_ties_choose_lowest_axis_indices`（等距取较小源索引）、`zarr_station_matching_keeps_ids_for_shared_grid_and_reports_rejections`（同格点双站保留 ID、非法经纬/超距报告原因）、`zarr_station_matching_rejects_invalid_axes_and_maximum_distance` 及 `region::tests` 4 项（0–360 经度归一、日界线两侧只取一次，4 passed）全过。限制：quickstart §3.3 手写的字面输入 `(60.4,30°)` 与“等于上限”数值用独立算法同性质断言覆盖，未逐字输入该字面坐标（等距与球面距离区别已直接验证） |
| **FR-006** 有效时间=起报+时效（UTC），地图/站点/SQL/导出在同解码与版本下数值/缺测一致，缺测不补零 | 跨故事（US1/US3/US4） | [performance.md](performance.md)、[us3.md](us3.md) §2/§3、[us4.md](us4.md) §1 | 本机在线固定起报 + 独立源读取 | **部分达标（核心一致性通过）**：独立源 24,869 位置（含 6,461 区域）0 不符；在线 `series` 与 `map_inspect` 跨视图同点第 24h 值完全相等（`268.9046630859375 K == 268.9046630859375 K`）；V4 导出携带 `valid_times`、单位与清单摘要。缺测填零防护在 `zarr` 系列 schema 测试覆盖；所有四种界面视图同时呈现核对未在 GUI 完成 |
| **FR-007** 限定区域、选时次、播放/暂停/跳转/调色/读原值，跨时次只显示当前标签画面 | US3 | [us3.md](us3.md)（§1/§2/§4）、[verifier-us3-ui-20261225.json](verifier-us3-ui-20261225.json) | 真实 X11 窗口 + 本机 worker 地图原值核对 + app 控制器测试 | **达标（worker 原值、控制器与真实窗口播放/切时序均实测通过）**：`zarr_playback` 11、`map_scheduler` 17、`map_project_state` 9 全过；worker `map_inspect` 960 次原值抽查 0 不符、0 错时间标签；真实窗口 48 次热切换 **48/48 画面与时间同步 ≤100 ms**（中位 65.96 ms、P95 83.81 ms、错误标签 0），未预热 48→49 正确呈现 49h 且错误标签 0，播放/暂停/Jump24/调色读数不变/切指标无 `stale` 均通过（T045 已勾选） |
| **FR-008** 复用同版本预报（共址、站↔图重叠、相邻时次），分散站不整区下载，时延见 SC-002–004 | 跨故事（US2/US3） | [performance.md](performance.md)、[us2.md](us2.md)、[us3.md](us3.md) | 本机在线发布版 worker（ADC） | **部分达标（复用与 worker 时延层、地图热切换 UI 层通过）**：同位置第二站 `payload_bytes` 零增加（209,888 B 不变）；地图复用第 2/3 轮与重开重查 `bytes_read=0`；worker SC-002 四场景与热切换达标（见 SC-002–004）；真实窗口 48 次热切换 UI 时延 48/48 ≤100 ms。分散站点计划由 `zarr_duplicate_stations_keep_ids_and_share_cell_chunk` 与批量 plan 测试核对内块计划，全国/任意分散站外接区域实测流量未全量外推；目录就绪首图与冷启动完整 UI 20 次中位未测 |
| **FR-009** 跨会话保留开关、逻辑配额、分别显示逻辑/物理占用、清除缓存、LRU、身份/版本边界与离线窗口 | US3（跨 US2） | [us3.md](us3.md) §3、[faults.md](faults.md) §3 | 本机在线缓存配置 + 离线持久缓存测试 | **部分达标（协议与缓存层通过）**：在线配置配额 4,000,000 B 后逻辑用量 3,500,300 B ≤ 配额、物理占用另报 8,941,944 B、清除后逻辑用量 0（物理文件未立即缩小符合说明）且重查重下 211,044 B、独立导出完好；离线 LRU 淘汰（`zarr_cache_evicts_lru_and_skips_oversized_blocks` 等）、清除代际与迟到写失效、离线到期/未覆盖拒绝测试全过。GUI 查看用量与清缓存按钮已在真实 X11 窗口实测；修改配额数值输入未做点击测试 |
| **FR-010** 限流降频与等待状态、任务超时失败可重试、随时取消、旧/取消/崩溃迟到结果不覆盖新选择、普通失败保留授权旧结果、失权/换号撤下 | 跨故事（US1–US4） | [faults.md](faults.md)（§2/§3）、[us3.md](us3.md) §4 | 本机受控传输/状态机/进程崩溃测试 | **部分达标（协议与控制器层通过）**：429 调度退避/最多 3 次/并发恢复、取消 1s 打断与 10s 排空升级 kill、旧 generation/迟到帧丢弃、失败保留授权旧结果、撤权/换号撤下预览与 field 并阻断缓存均有通过测试。**未验证**：UI 等待/重试状态视觉呈现、真实远端限流与换号操作 |
| **FR-011** 既有 SQL 站点分析查询已接收数据，保留九列字段与含义，标示截断/未匹配/缺测 | US4 | [us4.md](us4.md)（§1/§3/§4） | 本机在线 Zarr 结果 SQL + 无 Google ADC SQL 测试 | **部分达标（SQL 引擎层通过）**：`station_series` 九列保留，`station_series_stats` 扩展视图按站/变量/统计量/UTC 日汇总且逐行与本地 Python 一致（缺测 `observed`/`valued` 与 `total` 区分），来源切换与授权清除时视图移除/失效有测试。GUI SQL 编辑器输入执行未做窗口实测 |
| **FR-012** 授权有效时本地保存 CSV/Parquet/PNG，完整来源说明与适用条款/分发限制，数据+侧车齐才显示已保存 | US4 | [us4.md](us4.md) §1、[faults.md](faults.md) §1/§3 | 本机在线真实导出 + 9 例进程中断恢复 | **部分达标（导出与恢复层通过）**：三种交付真实生成且侧车摘要/清单 ID/单位/历史与实时分段（59+301=360，边界 1h 规则有单测）/无凭据字段全部通过；`is_saved` 严格在数据+匹配侧车齐备时为真，T057 9 例 `incomplete`/`finished` 判定 0 违规。GUI “另存为”点击后标签文案显示未在窗口实测 |
| **FR-013** 既有 OM 与 Icechunk 工程在原有条件下保持查询/地图/SQL/导出，新增来源未授权/断网/禁用不阻塞其它来源 | US4（跨来源兼容） | [us4.md](us4.md) §3、[platforms.md](platforms.md) | 本机隔离空 HOME/XDG + 清除 Google 凭据环境 | **部分达标（原配置测试与 Icechunk 在线 opt-in 层通过）**：无 Google ADC 下 worker OM/SQL/导出 14 项、engine Icechunk/OM 49 项、app 导出扫描 9 项、project 7 项全过；无 Google ADC 下固定 GFS/WeatherNext Icechunk 在线 opt-in 1 项（162 s）通过。限制：未拿到特定外部用户自存的原始 OM/Icechunk `.json` 工程文件做 GUI 重开逐值比对；实时 OM 公网查询本轮未重跑；Linux arm64 单机 |

## 3. 按 SC-001–006 的证据索引

| 指标 | 责任故事 | 证据索引 | 执行环境 | 当前结论与剩余限制 |
| --- | --- | --- | --- | --- |
| **SC-001** 24,869 位置逐项匹配 + 两组分位数首末时效 | US1（区域属 US3） | [us1.md](us1.md) §1、[us3.md](us3.md) §2、[verifier-reference-20261224.json](verifier-reference-20261224.json) | 本机在线，现场重跑 `oracle.py` 与独立无缓存 `zarr-python` | **通过（独立源数值与位置核对范围）**：18,000 + 360 + 6,461 + 48 = **24,869** 位置数值/缺测一致（区域 0 缺测差），8 个分位数端点独立读全 `ok`，验证器退出码 0。产品 UI 全视图人工逐项展示核对未做（quickstart §3 第 2 步注明用 worker 原始值比对不采样图片，worker 侧样本与 map 抽查已核，独立源全覆盖已完成） |
| **SC-002** 目录与坐标就绪、未持目标值时用户提交到完整结果可查看中位（2s/4s/8s/4s）与下载上限 | US2/US3 | [performance.md](performance.md)（SC-002 表）、[us2.md](us2.md) §4、[verifier-gates-20261224.json](verifier-gates-20261224.json) | 本机发布版 worker，默认并发 c=8 + merge on、零 env 覆盖，每场景 20 次 | **部分达标（worker 层四场景全达标；完整产品 UI 中位未测）**：单站 48h 中位 **1,371 ms**（≤2,000，211,044 B ≤300,000）；单站 360h **3,276 ms**（≤4,000，1,587,865 B ≤2,000,000）；50×360h **6,791 ms**（≤8,000，6,331,620 B ≤8,000,000）；区域 24h 首图 worker submit-to-rendered **1,863 ms**（≤4,000，1,260,756 B ≤2,000,000）。全部 20/20（100% ≥95%）、0 重试、真值 0 不符，`--require-sc002 --require-map-gates` 严格验证退出码 0，9 组篡改负例退出码全 1（[verifier-negative-tests-20261224.json](verifier-negative-tests-20261224.json)）。**缺口**：桌面窗口用户提交→完整结果可交互查看时延未测（未做 20 次窗口门槛复测），因此完整产品 SC-002 不能宣称通过 |
| **SC-003** 首次单站 48h（含权限/目录/坐标）中位 ≤6s；已覆盖热查询内块与索引零重下 | US1/US2/US3 | [performance.md](performance.md)（SC-003 节与 2026-12-25 补测小节）、[us3.md](us3.md) §7、[sc003-ui-cold-20261225.json](sc003-ui-cold-20261225.json)、[sc003-first-worker-20261225.jsonl](sc003-first-worker-20261225.jsonl)、[verifier-sc003-worker-20261225.json](verifier-sc003-worker-20261225.json)、[live-v2-v4-results-20261224.json](live-v2-v4-results-20261224.json) | 本机在线 worker 协议 + 专用 Xvfb `:146` 真实桌面窗口（每轮全新空 `app-data` 与 worker `data_dir`，保留 ADC 登录） | **部分达标（复用零重下全达标；首次 ≤6s 未稳定达标）**：① **首次 ≤6s worker 层临界波动**：2026-12-24 轮 20/20 中位 **5,578.847 ms**（达标，`all_sc003_first_met=true`，`rc=0`）；2026-12-25 当前代码重测轮 20/20 中位 **6,263.772 ms**（P95 6,707.0 ms，公网 GCS 波动，`all_sc003_first_met=false`，`rc=1`，两轮 `truth_ok` 全为 `true`）。② **桌面窗口全链路口径未达 6s**：20 次全新空目录冷启动 **20/20 成功、独立 Python Zarr 真值差异总计 0、每轮冷下载 217,361 B**，但从切到 Zarr（计入权限核验与目录发现）到 UI 呈现 48 行的最近秩中位为 **20,025.769 ms**（P95 27,110.701 ms；目录发现本身中位 13,214 ms；仅提交到呈现子区间中位 1,744.8 ms，按原文不计入该口径，不以此冒称达标）。③ **复用零重下保持全部达标**：warm 单站 `bytes_read=0`（272 ms 中位）、地图重复加载第 2/3 轮 `bytes_read=0` 且 `reused_blocks=6`、重开 worker 同版本重查 `bytes_read=0` 且值相等。缩窗与站↔图全路径矩阵以共址/跨视图重叠一致与复用测试覆盖，未在 GUI 逐条走查 |
| **SC-004** 区域就绪后 48 次切换 ≥95% <100 ms 显示正确画面和时间，48→49 跨界，错误标签为 0，抽查与站点一致 | US3 | [us3.md](us3.md)、[verifier-us3-ui-20261225.json](verifier-us3-ui-20261225.json)、[performance.md](performance.md) | 真实 X11 桌面窗口（Xvfb `:128` + AT-SPI + `XGetImage`）+ 本机 worker `map_load_field`+`map_render_tiles` + 控制器单测 | **达标（worker、控制器与真实桌面窗口三层均通过）**：worker 层 20 序列 ×48 = **960 次切换 960 次 <100 ms**（中位/P95 25/25 ms），原值抽查 `truth_checked_total=960`、0 不符；真实窗口预就绪 1–48h 后从 48 切回 1 再逐时到 48 共 **48 次热切换 48/48 画面与时间同步 ≤100 ms**（中位 **65.96 ms**、P95 **83.81 ms**、最大 84.91 ms），错误时间标签 **0**；未预热 48→49 正确到达 49h 且错误标签 0；`--require-ui-map-gates` 严格验证退出码 0、9 组 UI 负例全 1（T045 已勾选 `[X]`） |
| **SC-005** 授权/离线/限流/版本/取消/崩溃/导出中断逐一演练；每步强杀真实进程后重启判恢复；泄漏/跨账号复用/旧覆盖/静默切源/误报保存为 0；取消 1s 可见 | US1–US4（跨切面） | [faults.md](faults.md)、[t057-matrix-20261224.json](t057-matrix-20261224.json) | 本机离线受控测试 + 9 例真实进程 abort 矩阵 | **部分达标（受控与进程级门槛实测通过且违规 0；真实远端撤权/换号与窗口像素未演练）**：三步真实 `export-kill` CSV/Parquet/PNG 各 3 步共 **9/9 通过**（`step1/2` 恢复 `incomplete` 未保存，`step3` `finished` 已保存且摘要匹配，恢复子进程独立 PID 退出码 0），**SC-005 违规次数 = 0**；离线故障测试 `zarr_fault` 13、`zarr_stale` 14、`zarr_export` 2、`zarr` 过滤 189 全过；取消 1s 内可见测试通过（0.11s 完成）。未演练项：真实 Google 远端 401/403/吊销与真实第二账号切换、物理拔网、窗口像素级撤下确认 |
| **SC-006** ≥5 位目标用户中 ≥4 位独立完成任务并从交付物正确指出起报/单位/统计量；既有 OM/Icechunk 工程数值与来源一致 | US4（真人可用性） | [usability.md](usability.md)、[us4.md](us4.md) §3、[usability-t059-subagent-20261225.json](usability-t059-subagent-20261225.json) | 本机 Xvfb 5 个隔离会话（:141–:145），release `omo-app` + `omo-worker`（试用时 worker 含 permit 修复、早于 2032 分页排序修复）；在线真实 Zarr/OM/Icechunk | **按所有者指示的 subagent 替代口径达标（4/5 自报、4/5 客观实测一致），但真人 SC-006 仍未执行**：真人目标用户试用未开展；所有者明确指示以 5 个独立 LLM subagent 替代执行，结果 `report.json` 自报全过 4/5、独立文件/审计复核全过也是 4/5（逐项人数完全一致），已按所有者指示勾选 T059 并附行内披露。重要保留项：① 修复前 5/5 因 `Cycle run` 第一页全是 `2032` 年 `0 h` 未处理占位批次而退回 `latest`（若要求必须用列表选非 latest 显式批次则修复前 0/5；该分页排序根因已修复并验证 `zarr_discover` 返回真实批次）；② 5/5 序列 CSV 侧车无 `unit` 字段，单位靠地图 PNG 侧车 `color_scale.unit` 读出；③ `.omoproj` 不持久化 Series 的 Icechunk `Init UTC`/`Snapshot`，4/5 靠原侧车手工填回恢复一致。若严格按 `spec.md` 原文真人目标用户口径验收，SC-006 仍未通过 |

## 4. 已归档的小型机器可读证据（本目录内，不随 `/tmp` 清理丢失）

所有归档前均扫描确认无 `ya29.`、`Bearer `、`refresh_token`、私钥等凭据内容：

| 文件 | 内容 | SHA-256 |
| --- | --- | --- |
| `verifier-reference-20261224.json` | 默认 `--scope reference` 全新在线独立真值输出（退出码 0 的完整 stdout） | `510c1db62a4239620e444f2b445c51acfd06ce9cb100f70fcf530d247e4e5e46` |
| `verifier-t032-20261224.json` | `--scope t032` 六组对照评估、胜者与应用一致性核对（退出码 0） | `da6e7b6ebd97b3f3cfabfe8fd3e08fe0d97d515746a5ec4c2165292d40ea8863` |
| `verifier-gates-20261224.json` | `--scope profiles --require-sc002 --require-map-gates` 严格正例输出（退出码 0，全部布尔门控为 true） | `d38b36231be5b0388b1684adf914d3235bc5723d5d58a11aa243101908bb5246` |
| `verifier-negative-tests-20261224.json` | 9 组篡改负例实际退出码（全部 1）及正例汇总 | `10a4a24acdb8147512c8940ba9009ad9393786d6452b6d013fa2c7ec1f65a684` |
| `t057-matrix-20261224.json` | T057 本轮 9 例真实进程终止+独立恢复逐例字段、PID、磁盘复核与 17 项布尔检查（`all_pass=true`、`sc005_violation_count=0`） | `a2a9a711384bf81b4424b59c79d47b65c5453dd6e068f53de3672b64efdbadc7` |
| `live-v2-v4-results-20261224.json` | V2 流量/共址/配额清除/重开跨视图/SC-003 首次/V4 SQL 与导出原始结构化汇总 | `36a3e9571b22d2e6b29d3e5bf579a41df07ffcfd1e7f6c0dffe4c5e74ba4135c` |
| `ui-map-sc004-20261225.json` | 真实桌面窗口 US3/SC-004 原始证据（48 次热切换逐次时间、跨块、播放/调色/切指标/清缓存） | `94cfcc0cdc8a255879d6ee035dd0d1389010dd5264fa4c342e932938f019be6a` |
| `ui-preview-timing-20261225.jsonl` | 真实桌面窗口 23 条预览 user-submit-to-presented 单调计时日志（中位 12 ms、P95 13 ms） | `742bc8c63a5086507b4970c68a46352cc23dd32977c95a5069e2e9a50fb38b1d` |
| `verifier-us3-ui-20261225.json` | 加入 `--ui-map-checks-json --require-ui-map-gates --timing-log` 后的全量严格正例输出（退出码 0） | `1d5a5745d5ed2b3473bf8c62394b0938f9f0d4f95c76203f8bd65239a4617265` |
| `verifier-ui-negative-tests-20261225.json` | 9 组真实 UI 证据篡改/缺参负例退出码（全部 1） | `9a98e3f404e26df467fbcbd67dd5eb82d8d70e2a039599b67fff327f89545808` |
| `verifier-reference-20261225.json` | T045 复核重跑 `--scope reference` 原始源真值输出（与 20261224 字节一致） | `510c1db62a4239620e444f2b445c51acfd06ce9cb100f70fcf530d247e4e5e46` |
| `usability-t059-subagent-20261225.json` | T059 5 个独立 subagent 可用性试用完整证据包（披露元数据、5 份 `report.json`、服务端 `journal`、导出文件哈希、客观评分汇总与明细） | `49cf74b2ce77768de6c410ec8bf743dc99d0e498efef5e7707457fc348684a17` |
| `sc003-ui-cold-20261225.json` | SC-003 桌面窗口 20 次全新空数据目录冷启动补测汇总与逐样本原始记录（主口径中位 20,025.769 ms，20/20 成功、真值差异 0、冷下载 217,361 B/次） | `a170cb6cc3002f0bf40aac4a6e1179ec5c832c09708ce3d2d45fecd6a5cfdbea` |
| `sc003-first-worker-20261224.jsonl` | 2026-12-24 轮 worker SC-003 首次 20 样本原始 JSONL（中位 5,578.847 ms 达标） | `220024c3db5cb3b8fc0089dfc9458dca3370816e7e1950440a1e107f223e968a` |
| `sc003-first-worker-20261225.jsonl` | 2026-12-25 当前代码重测 worker SC-003 首次 20 样本原始 JSONL（中位 6,263.772 ms 超标） | `a6fd355ba9c59561be3406069327212a6b2ae876473d8dad690dfe0fb64097e4` |
| `verifier-sc003-worker-20261224.json` | 官方验证器对 2026-12-24 worker SC-003 JSONL 输出（`all_sc003_first_met=true`，运行退出码 0） | `df177e8e0307b5f6fb9fdb02654e3fefd7399077d20396e22ff7ed87c7512026` |
| `verifier-sc003-worker-20261225.json` | 官方验证器对 2026-12-25 worker SC-003 JSONL 输出（`all_sc003_first_met=false`、`all_series_truth_ok=true`，运行退出码 1） | `cd10d32cf1532480bd04869b8b881da6d06a83b8ad3f437a65935eae4a314e69` |

原始 20 样本 JSONL 留在采集机 `/tmp/verify-logs/formal/` 与 `/tmp/verify-logs/t032/`（各文件完整 SHA-256 见 [performance.md](performance.md) 与 [us2.md](us2.md)；其汇总值已嵌入 `verifier-gates-20261224.json` 和 `verifier-t032-20261224.json`）。

## 5. `quickstart.md` 命令与真实入口逐项核查（T060）

核查原则：核对脚本/文件存在、Cargo target/测试过滤名实际匹配数（**零匹配不算通过**）、子命令与参数在编译出的真实二进制 `--help` 中一致，以及命令在当前仓库实际执行结果。发现问题处已同步修正 `specs/010-native-zarr-source/quickstart.md` 并在此记录前后差异。

| quickstart 位置与命令 | 核查方式与真实结果 | 一致性结论 |
| --- | --- | --- |
| §1 `python3 -m venv ... && pip install zarr==3.4.2 numpy requests` | 标准 venv/pip 入口；本机系统 Python `3.13` 已安装 `zarr 3.4.2` 等相同版本并实际跑通 oracle 与验证器。本轮未另建全新空 venv 重新 pip 下载 | 入口一致；新建 venv 下载步骤本轮未重复执行（已记录） |
| §1 `"$work/venv/bin/python" "$spike/oracle.py" "$work/oracle.json"` | `docs/spikes/wn3-zarr/oracle.py` 存在；`verify-010-zarr.py` 内部以 python3 子进程实际调用该脚本生成参考 JSON 成功（退出码 0，字段齐全） | 一致（实跑成功） |
| §1 `jq -e '.is_processed == 1 and .max_lead_hours >= 360 and ([.point,.bbox,.stations,.wind] \| map(length) \| add == 24869)'` | 在真实固定参考 `oracle.json` 上**实跑该 `jq -e` 表达式**：输出 `true`，退出码 **0**。键 `is_processed=1`、`max_lead_hours=360`、`point=360`、`bbox=6461`、`stations=18000`、`wind=48` 全部存在 | 一致（实跑通过） |
| §1 `point.csv` 与 `stations.csv` 生成 jq 片段 | `positions` 键存在（50 个键值对），实跑 `jq -r '.positions \| to_entries[] \| [("S"+(.key\|tostring)),.value[0],.value[1]] \| @csv'` 输出 50 行合法 `"S0",lat,lon` CSV | 一致（实跑通过） |
| §1 `cargo +1.100.0 run --locked --quiet --manifest-path "$spike/Cargo.toml" -- "$work/oracle.json" 3` | `docs/spikes/wn3-zarr/Cargo.toml` 文件存在（既有原型 spike 清单） | 入口存在；本轮未重跑 spike 原型 benchmark（验收使用产品 worker 与 `verify-010-zarr.py`，不是原型二进制） |
| §2 `scripts/check-boundaries.sh` | 最终修改全部落地后实跑：退出码 **0**，输出 `dependency boundaries are valid` | 一致（实跑通过） |
| §2 原命令 `cargo +1.100.0 test --locked -p omo-protocol -p omo-worker -p omo-engine -p omo-project -p omo-app zarr` | 实跑发现两个问题：① `omo-protocol` 测试 `zarr_cache_actions_require_configuration_only_when_configuring` 因测试自身笔误失败（已修正为缺字段 `None` 断言并补启用时 0 配额断言）；② **`omo-engine` 在该命令下匹配 0 项测试**（`-- --list` 列出 0 项），不满足 quickstart 自己“各改动包有实际匹配测试”的预期，因为 `zarr_export` target 有 `required-features = ["test-support"]` 且相关单测受 `test-support` 门控 | **原命令不满足 §2 预期 → 已修正 `quickstart.md` 并实跑新命令通过（见下一行）** |
| §2 **修正后**命令 `cargo +1.100.0 test --locked -p omo-protocol -p omo-worker -p omo-engine -p omo-project -p omo-app --features omo-engine/test-support zarr` | 已写入 `quickstart.md` 第 34 行并补说明句。**实跑 rc=0，189 passed, 0 failed**；逐包 `-- --list` 匹配数（engine 用 `--features test-support`）：`omo-protocol` **24**、`omo-worker` **124**、`omo-engine` **13**、`omo-project` **3**、`omo-app` **25**，合计 189，**每包均 >0** | 修正后与真实 Cargo 特性/目标结构一致，五包全有实际匹配测试且全过 |
| §2 `cargo +1.100.0 build --release --locked --bin omo-app --bin omo-worker` | 根 `Cargo.toml` 为虚拟工作区（无 `default-members`），实跑该完整命令**可以解析两包 bin 目标并编译成功**：退出码 **0**（耗时 47 s），生成 `target/release/omo-app`（30,053,008 B）与 `target/release/omo-worker`（84,468,736 B）。无需附加 `-p` | 一致（实跑到完整编译成功） |
| §2 duckomo `jq` URL + `bootstrap_config(..., channel='community-signed')` + SHA-256 断言片段 | `artifacts/duckomo.lock.json` 含 `platform="linux_arm64"` 且 `channel="community-signed"` 条目，`.source.url` 非空（指向 `community-extensions.duckdb.org`），锁文件含 sha256；`scripts/omo_worker_client.py` 中 `bootstrap_config(root, artifact_path, workdir, *, no_network=False, channel=...)` 签名支持 `channel` 关键字，返回 `['artifact']['sha256']`；本机在线 bootstrap 所用已下载工件的 sha256 与锁条目一致 | 一致（未重复 `curl` 下载同一压缩包，改核对了锁 URL 字段、函数签名与本机已有工件 SHA-256） |
| §2 `target/release/omo-app`（启动 GUI） | 已在 Xvfb `:128` X11 显示上以真实 release `omo-app` 启动桌面窗口并经 AT-SPI / X11 键鼠交互完成 Zarr 选择发现、CSV 导入、批量序列、表格/绘图预览、地图加载/48 次热切换/播放/调色/切指标/清缓存（[us3.md](us3.md) §1） | **一致（真实 GUI 窗口已启动并完成交互验证）** |
| §5 `cargo +1.100.0 test --locked -p omo-worker zarr_fault` | 实跑 **rc=0，13 passed, 0 failed**（非零匹配） | 一致 |
| §5 `cargo +1.100.0 test --locked -p omo-app zarr_stale` | 实跑 **rc=0，14 passed, 0 failed**（默认特性；`--no-default-features --features in-process-engine` 亦 14 passed, 0 failed） | 一致 |
| §5 `cargo +1.100.0 test --locked -p omo-engine --features test-support --test zarr_export` | 实跑 **rc=0，2 passed, 0 failed**（target 存在且已声明 `required-features = ["test-support"]`，命令带 `--features test-support` 正确） | 一致 |
| §5 `cargo +1.100.0 build --locked -p omo-app --no-default-features --features in-process-engine --bin omo-harness` 与 `cargo +1.100.0 build --locked -p omo-worker --features test-fault-injection` | 两条命令均实跑成功（rc=0）。构建后 `export-kill --help` 显示 `--source` 含 `zarr-csv/zarr-parquet/zarr-png`、`--at step1/step2/step3`、`--directory`、`--worker`、`--config`、`--live-input` 全部参数；`export-recover --help` rc=0（`--directory`、`--target`、`--expect incomplete/finished`） | 一致。注意：`export-recover` 是 `hide = true` 的隐藏内部子命令（需 `in-process-engine` 特性），且后续跑不带 `in-process-engine` 的 `cargo test -p omo-app` 会把 `target/debug/omo-harness` 硬链接切换为非特性构建，故 §5 构建命令必须紧邻故障运行之前执行（quickstart §5 顺序本身正确；详细说明见 [faults.md](faults.md) §1） |
| §5 `export-kill` 行为描述（隔离子进程、真实导出、每步强杀、新进程恢复判定、报告 PID/退出状态/verdict/摘要） | 本轮 9 例（CSV/Parquet/PNG × step1–3）全部实测符合：seed 子进程独立、worker 注入 abort 崩溃（非返回 I/O 错误，收到 `export_committed` 会失败退出）、worker generation 1→2、关闭后独立 `export-recover` 子进程判定且摘要/磁盘独立复核一致；每例独立 `--directory`，拒绝覆盖无有效侧车的已有交付物 | 一致（9/9 实跑验证，见 [faults.md](faults.md)） |
| §6 V4 命令（`cargo test ... --test zarr_export` 等）与 SC-006 要求 | `--test zarr_export`（2 passed）已验证；V4 日聚合、三种交付、显式/latest 选择往返、OM/Icechunk 无 Google 环境复核均按 §6 项目用真实命令/协议测试执行并写入 [us4.md](us4.md)。SC-006 真人用户试用未开展；经所有者明确指示以 5 个独立 LLM subagent 替代执行试用，自报与客观文件复核均为 4/5 全过（详见 [usability.md](usability.md)，含显式非 latest 批次修复前 0/5 等限制披露） | 命令入口一致；代理试用已执行并充分披露身份与限制；真人可用性原文口径仍未执行，不冒称真人验收 |

## 6. 本机离线测试总表（最终代码实测汇总，全部 `--locked`、Rust 1.100.0）

| 测试运行 | rc | passed / failed / ignored | 备注 |
| --- | ---: | --- | --- |
| `scripts/check-boundaries.sh` | 0 | —（边界检查通过） | 输出 `dependency boundaries are valid` |
| 全包 `zarr` 过滤（带 `--features omo-engine/test-support`） | 0 | **189 / 0 / 0** | 各包匹配 24 / 124 / 13 / 3 / 25，全非零 |
| `cargo test -p omo-worker zarr_fault` | 0 | **13 / 0 / 0** | quickstart V3 指定命令 |
| `cargo test -p omo-app zarr_stale`（默认与 `--no-default-features --features in-process-engine` 各跑） | 0 / 0 | **14 / 0 / 0** 与 **14 / 0 / 0** | 两种特性组合均通过 |
| `cargo test -p omo-engine --features test-support --test zarr_export` | 0 | **2 / 0 / 0** | quickstart V3 指定命令 |
| `cargo test -p omo-app --test zarr_cancel --test zarr_playback --test map_scheduler --test map_project_state` | 0 | **44 / 0 / 0** | `zarr_cancel` 7、`zarr_playback` 11、`map_scheduler` 17、`map_project_state` 9 |
| `cargo test -p omo-app --no-default-features --features in-process-engine --test export_scan` | 0 | **9 / 0 / 0** | 导出扫描与恢复判定 |
| `cargo test -p omo-app --features in-process-engine --bin omo-harness` | 0 | **13 / 0 / 0** | 修复测试少传 2 个计数器实参后全套 harness 单测通过 |
| `cargo test -p omo-app --lib reports_monotonic_submit_to_presentation_duration` | 0 | **1 / 0 / 0** | `workspace.rs` 单调时延记录单测 |
| `cargo test -p omo-worker --lib cancellation_interrupts_retry_after_wait_within_one_second` | 0 | **1 / 0 / 0** | 取消 1s 内打断重试等待（测试总耗时 0.11s） |
| `cargo test -p omo-app --test supervisor` | 0 | **12 / 0 / 0** | 含 10s 排空→升级 kill 测试 |
| `cargo test -p omo-worker --lib region::tests` | 0 | **4 / 0 / 0** | 跨日界线/0–360 经度区域切分单测 |
| `cargo test -p omo-worker --test zarr_cache --test zarr_setup --test zarr_batch --test zarr_single --test sql_session --test m2_map_handlers --test source_export_arrow --test inference_and_export_v4` | 0 | **32 / 0 / 0** | 含 `inference_and_export_v4` 5、`sql_session` 4、`m2_map_handlers` 4 等 |
| `cargo test -p omo-engine --features test-support --test icechunk --test export --test export_v2 --test export_map_v3 --test map_inspect --test spatial_aggregate --test archive_plan` | 0 | **57 / 0 / 1** | V4 引擎侧广泛导出/SQL/地图/聚合套件 |
| `cargo test -p omo-project --test project_file --test zarr_selection --test project_map --test map_layer_stack --test doc` | 0 | **22 / 0 / 0** | 工程落盘往返与 Zarr 选择 |
| 隔离无 Google ADC 环境四组测试（worker OM/SQL/auth、engine Icechunk/OM 导出、app `export_scan`、project 文件/选择） | 全 0 | **14 / 0 / 0**；**49 / 0 / 1**；**9 / 0 / 0**；**7 / 0 / 0** | 见 [us4.md](us4.md) §3.1 |
| 隔离无 Google ADC 环境 Icechunk 在线 opt-in（`--ignored --exact live_bootstrap_offline_guard_and_fixed_gfs_and_wn3_reads`） | 0 | **1 / 0 / 0** | 162 s，固定公开 GFS/Icechunk 与 WeatherNext Icechunk 真实读取 + 离线保护 |
| `cargo +1.100.0 build --release --locked --bin omo-app --bin omo-worker` | 0 | — | 完整 release 构建成功 |

测试修复说明（为通过测试所做的两处测试源码修正，均为测试自身缺陷而非放宽断言）：
1. `crates/omo-protocol/src/zarr.rs` 测试 `zarr_cache_actions_require_configuration_only_when_configuring`：原断言写 `capacity_bytes: Some(0)` 与上方刚验证合法的 `configure` 完全相同导致误败；按 `ZarrCacheRequest::validate` 的真实规则改为 `capacity_bytes: None` 验证 `MissingCacheConfiguration`，并新增 `enabled: Some(true), capacity_bytes: Some(0)` 验证 `ZeroEnabledCacheCapacity` 拒绝（断言更严格且语义正确）。
2. `crates/omo-app/src/bin/omo-harness.rs` 单测 `failed_profile_samples_keep_download_metrics_but_not_latencies`：补齐 `record_zarr_profile_sample` 新增的两个计数器参数，并让失败样本携带 `group_cache_hit: true` 以额外断言失败样本不计入目录命中/未命中统计（修复了此前开启 `in-process-engine` 时 `--bin omo-harness` 测试编译 `E0061` 失败的问题）。

## 7. 任务勾选状态与总体验收结论

`specs/010-native-zarr-source/tasks.md` 当前 **60 项全部勾选**（含 T059 按项目所有者明确指示以 subagent 替代真人试用执行的勾选，详见下文行内与文档双重披露；`spec.md` 原文的真人口径未改）：

- **本轮完成并勾选 `[x]`（6 项）**：
  - `T023`（`workspace.rs` 脱敏单调计时接入呈现路径 + 单测通过；`verify-010-zarr.py` 核对 360/48/分位数/首次/目录就绪样本通过；完整计时与故障结论已写入 `us1.md`，UI 实时计时未采集已明确写出）
  - `T032`（`verify-010-zarr.py` 六组正确性/传输/重试/成功率/内存 RSS/中位/P95 对照通过；胜者 c=8 与默认合并应用于 `scheduler.rs` 并由脚本交叉核验；纯默认无 env 覆盖复跑单站/多站全达标并写入 `us2.md`）
  - `T054`（V4 在线日聚合、三种交付、显式/latest 往返与重开、无 Google ADC 下 OM/Icechunk 复核与 Icechunk 在线 opt-in 均执行，差异与平台限制已写入 `us4.md`）
  - `T057`（三条 V3 离线命令全过且非零匹配；`export-kill` 三步真实子进程强杀+新进程恢复 9/9 通过；格式、步骤、退出状态、恢复 verdict、摘要与 SC-005 违规次数 0 已写入 `faults.md`）
  - `T058`（`performance.md` 汇合独立真值 24,869+分位数、端到端/系列时延、分项字节与失败/重试记录；每场景 ≥20 次、失败排最后、完整率 ≥95%、中位/P95/下载上限/热切换全报告；worker 历史未达标项已修正并复测达标，9 组篡改负例证明验证器拒绝不合格数据；UI 未测明确标注）
  - `T060`（本文件按 FR-001–013 与 SC-001–006 索引证据、责任故事、执行环境与剩余限制，明确标记未验证项，逐条核查 quickstart 命令与真实入口并修正 §2 测试命令，提交本验收结论）
- `T045` 已于 2026-12-25 在真实 X11 窗口（Xvfb `:128` + AT-SPI）实测补齐真实界面时延与 V2 界面流程并标为 **`[X]`**：48 次热切换 **48/48 ≤100 ms**（画面与时间同步中位 65.96 ms、P95 83.81 ms、错误时间标签 0），未预热 48→49、播放/暂停、Jump24、调色同点读数不变、切指标无 `stale`、清缓存逻辑归零并撤下受限内容全部通过，`verify-010-zarr.py --require-ui-map-gates` 严格正例退出码 0、9 组负例退出码全 1（详表见 [us3.md](us3.md)）。
- **`T059` 于 2026-12-25 按项目所有者明确指示以 5 个独立 LLM subagent 替代真人受试者执行并勾选 `[X]`**（非真人试用，`tasks.md` 行内与 [usability.md](usability.md) 均明确披露）：5 位在 5 个完全隔离的 Xvfb/进程/缓存槽位独立完成 6 个子任务，`report.json` 自报全部成功 **4/5**，独立文件与审计复核全部通过也是 **4/5**，6 个子任务自报与客观人数逐项完全一致；同时如实披露修复前 5/5 因 `Cycle run` 2032 占位批次退回 `latest`（若要求必须从列表选非 latest 显式批次则修复前 0/5，该排序根因已修复）、5/5 CSV 侧车缺 `unit` 字段、`.omoproj` 不持久化 Icechunk `Init UTC`/`Snapshot` 等限制。**`spec.md` SC-006 按原文“真人目标用户”理解的验收仍未通过/未执行**，不做真人口径冒称。

**提交验收结论**：
1. **在独立源真值（SC-001）、worker 层目录就绪性能（SC-002 worker 部分）与数据复用零重下（SC-003 复用部分）、worker 与真实窗口地图切换（SC-004）、受控授权/故障状态机与真实进程导出崩溃恢复（SC-005 受控部分、T057）、以及 V4 数据聚合/三种交付/无 Google 授权下 OM 与 Icechunk 兼容测试范围（FR-011–013 相应层）**，010 原生 Zarr 来源在参考机 Linux arm64 上有充分实测证据支持其正确性。
2. **完整产品级验收不整体宣称通过**：以下产品级验收项仍未闭合或未达标：
   - **SC-002** 桌面窗口四场景 20 次冷启动窗口中位仍未做窗口门槛复测；**SC-003** 窗口 20 次全新空目录冷启动已补测但**全链路口径未达 ≤6s**（中位 20,025.769 ms），worker 层 2026-12-25 重测中位 6,263.772 ms 也略超 6s（2026-12-24 轮 5,578.847 ms 达标，证明网络敏感临界）；GTK 原生“打开工程”对话框点击流已在补齐顶栏可见工程按钮后实测通过（facilitator 与 5 个 subagent 均完成 OM/Icechunk 工程重开与导出核对）；
   - 真人目标用户可用性试验（SC-006 按 `spec.md` 原文的真人口径）：未开展；所有者明确指定以 5 个独立 LLM subagent 替代执行，结果为自报 4/5、客观文件核验 4/5（T059 已按所有者指示勾选并在 `tasks.md` 行内与 [usability.md](usability.md) 双重披露；修复前显式 `Cycle run` 2032 批次阻塞已修复）；
   - 真实 Google 远端 401/403/吊销与真实双账号切换、物理断网演练（SC-005 线上授权子项）：按规则未对真实账号执行；
   - 非参考平台 CI 实际运行结果（Linux x86_64、macOS arm64、Intel macOS）：本轮未运行（声明的配置不是测试结果）。

## 8. 2026-12-26 审查问题全部修复与复测增补

针对 OMP 代码审查（Standards 7 项违规 + 3 项气味、Spec 6 项功能缺口 + 验收脚本缺陷）已在工作区完成全部代码/文档/脚本修复并重新验证：

### 已修复并验证

- **Constitution III 探针与能力门控**：`crates/omo-engine/src/conn.rs` 恢复任务前 `verify_required_functions_for` 探针，缺失函数时丢弃连接并清零能力；`crates/omo-worker/src/main.rs` 的 `bootstrap()` 在 `open_bootstrapped` 后按 `!offline && conn.capabilities().remote` 设置 Zarr 网络开关，离线或无 `httpfs` 时 `zarr_statistics=false` 且 `zarr_discover` 不联网拒绝。
- **统一撤权清理**：`crates/omo-app/src/ui/workspace.rs` 在 `map.handle_event` / `series.handle_event` 消费失败事件前记录 `had_zarr`，只要属于 Zarr 撤权失败就执行统一清理（取消在途预览、清空结果/图表/表格/SQL 预览及地图/序列受限数据），防止一次地图撤权残留站点曲线或表格。
- **Worker 协议契约与导出单位**：`resolve_zarr_run` 注册并返回 `run_ref`；`zarr_discover` 带选择请求时返回 `readiness` 与 `skipped`；`map_load_field` 控制帧移除 `object_versions` 改报有界 `object_count` 与 `manifest_id`；`build_zarr_sidecar_json` 在站点与地图导出 `zarr.metrics` 中写入逐指标 `source_unit` / `display_unit`（`parse_zarr_attribution` 兼容并校验）。
- **工程持久化契约与接入**：`crates/omo-project/src/doc.rs` 对齐 `contracts/workbench.md`（`run`: `"latest_complete"` / `{"reference_time_utc":"..."}`，`active_array`，`metrics`），`crates/omo-app/src/ui/project_ctl.rs` 完整接入 `fingerprint` / `snapshot_doc` / `apply_doc` 与组冲突提示；`zarr_selection.rs` 6 项测试全过。
- **跨视图批次固定、分页、时效校验与重授权保留输入**：`SeriesController` 维护跨 Series/Map 共享的 `zarr_pinned_run`、`zarr_run_choice`、`zarr_selected_metric_names`、`zarr_active_metric_name`；接入 `next_cursor` 分页（`Load more runs` 按钮，避免第 65 条及之后不可达）；`map_view/mod.rs` 移除静默 `.max(1)` / `.max(start_h)` 钳制并显式报错拒绝 0 小时/反向/非法窗口；失权/重授权仅清受限数据而保留用户选择与窗口；`check_all()` 跳过 Zarr 项，遵守按需检查原则。
- **代码气味与文档**：提取 `ZarrGroup::entry_id`、`ZarrStatistic::{ALL, as_str, suffix}` 复用至 `protocol`/`engine`/`worker`/`app`；将 `SeriesInputKey` 改为结构化 `ZarrInputKey`；修正 `README.md` 与 `README.en.md` 中的 `res_0p05`、缓存路径 `<worker data_dir>/cache/<主体摘要>/cache/zarr.sqlite` 与误贴补丁文本；修复 `zarrs` 启用 `serde_json/preserve_order` 导致工作区统一特性下 `canonical_request_hash`（`snapshot_store`）失稳的问题（递归键排序）。
- **SC-001 验证脚本与产品对照实测**：重写 `scripts/verify-010-zarr.py` 的 `independent_quantile_reads`，支持 `--worker` + `--bootstrap-config` 直接驱动 release `omo-worker` 并对比独立 Python Zarr 源读取。对固定样本 `2026-12-22T00:00:00Z` 实跑退出码 **0**，8/8 分位数端点（`res_0p1` `temperature_2m_p10/p90` 与 `res_0p05` `station_head_temperature_2m_p10/p90` 首末时效）及 6,461 区域格点全部逐位一致（归档：[verifier-reference-20261226.json](verifier-reference-20261226.json)，SHA-256 `d3aa30cfff3472f91f31dbe707e252b73e28bf16c142c744060bbecfd7ff6047`）。
- **SC-003 冷启动优化与 20 样本 worker 复测**：在 `auth.rs` 复用 `LazyLock<ureq::Agent>` 避免重复 TLS 握手；在 `store.rs` 增加仅用于有界目录/坐标元数据（非预报分片）的 `read_small_object` 并在 `remote_catalog.rs` 并行预取 `zarr.json` 与 6 个坐标数组及缓存对象元数据。20 样本全新 worker + 空目录复测 **20/20 成功、0 重试、0 真值不符、211,044 B ≤ 300,000 B**，中位从 2026-12-25 的 `6,263.772 ms` 降至 **`5,174.556 ms ≤ 6,000 ms`**（P95 `6,242.483 ms`，官方验证 `all_sc003_first_met=true`，退出码 **0**；归档：[sc003-first-worker-20261226.jsonl](sc003-first-worker-20261226.jsonl) SHA-256 `e128b13b5feb5d5c8c15ac8671dfbe9f16e299d9352113189044e83bd09efe71`，[verifier-sc003-worker-20261226.json](verifier-sc003-worker-20261226.json) SHA-256 `0ceca4b8df243a783add246f0fdd8c3c77069cf27a45524346a9f1f927fdd781`）。
- **边界与全套验证**：`scripts/check-boundaries.sh` 通过（rc=0）；核心四包无 UI 依赖；`cargo +1.100.0 test --workspace --no-fail-fast --locked` 全部通过（唯一初失败 `snapshot_store` 修复后 7/7 通过）；`omo-worker` `zarr` 过滤全过；`omo-worker` / `omo-app` release 构建成功；5 项实时 worker 契约核验（离线拒连、`zarr_discover` 带选择返回 `readiness`、`resolve_run` 返回 `run_ref`、站点导出 CSV 侧车含逐指标单位、`map_load_field` 控制帧无 `object_versions`）全部通过。

### 仍需外部环境或人工执行的验收项（未伪造结果）

- **SC-002 / SC-003 / SC-004 桌面窗口重测（固定起报 `2026-12-22T00:00:00Z`）**：当前主机未安装 `/usr/bin/Xvfb`（不干扰用户 `:0` 桌面），因此桌面窗口 4 场景 SC-002、优化后的 UI 冷启动 SC-003（启动已跳过 Zarr 自动后台检查）以及固定起报 `2026-12-22T00:00:00Z` 的 UI SC-004 复测尚未在此轮重跑。
- **SC-006 真人目标用户试用**：仍需 ≥5 位真人受试者执行（既有 4/5 为 LLM subagent 替代记录）。
- **跨平台 CI（Linux x86_64、macOS arm64、Intel macOS）**：本机为 Linux arm64，其余平台需 CI 实跑结果。
- **范围外变更**：`.specify/init-options.json`、`.specify/integration.json`、`.specify/integrations/omp.manifest.json` 及 `.omp/` 保持未改动，建议单独提交。

## 9. 2026-12-29 双轴代码审查修复与发布前构建验证

针对 2026-12-29 双轴审查（Standards 3 项 Constitution IV 违规 + 4 项代码气味；Spec 3 项缺口 + 4 项契约实现偏差）在工作区完成代码、文档与回归测试修复，并补跑全套本地测试、边界自检与 `--release` 三二进制构建（均在 `lizhan-spark` Linux `aarch64`、Rust `1.100.0`、`--locked` 下执行）：

### 本轮修复项

- **UI 主线程零同步 I/O 与完整 `PreviewKey` 绑定（Constitution IV）**：`crates/omo-app/src/ui/workspace.rs` 移除 UI 线程同步写 `OMOBENCH_TIMING_LOG`，改为 `blocking(...)` 异步落盘；`build_sql_preview_key` 接入 `PreviewKey::with_zarr_selection`，结果回填按完整 `PreviewKey` 校验，丢弃跨 Zarr 选择变更的迟到预览。
- **地图导出单提交点保护（Constitution IV）**：`crates/omo-worker/src/main.rs` 中 `export_map_png` 的 `after_step` 仅在 `step != ExportStep::SidecarMoved` 时复核 Zarr 授权，防止 sidecar 重命名提交后报错跳过暂存与备份清理。
- **截断预览导出拦截与实时/混合分发提示（FR-012、`contracts/workbench.md`）**：`crates/omo-app/src/ui/workspace.rs`、`crates/omo-app/src/ui/map_view/mod.rs`、`crates/omo-app/src/ui/series_panel.rs` 与 `crates/omo-app/src/ui/mod.rs` 阻止导出截断预览（`reference.truncated == true`），并对包含实时有效时次的 CSV/Parquet/PNG 导出显式提示外部分发限制及本地保存不代表获准分发。
- **压缩磁盘缓存、持久化分片定位索引、规范路径与持久化配额（FR-009、SC-003、`data-model.md` §3）**：`crates/omo-worker/src/zarr/cache.rs` 统一落盘于 `<data_dir>/cache/zarr.sqlite`（取消双层目录嵌套），按 `principal_hash` 隔离 `blocks`、`shard_indexes` 与 `principal_policy`，重启恢复持久化启用状态与逻辑配额（不再钳制为 128 MiB）；`crates/omo-worker/src/zarr/reader.rs` 仅持久化校验解码后的压缩内块（保留原始 Zarr 压缩内块或 Zstd 封装，填值块仅 6 B）与分片尾索引（重开后跨内块读取 `index_bytes == 0`）；同步更新 `README.md` 与 `README.en.md`。
- **`run_ref` 派生子集/子窗口校验（`data-model.md` §1、`contracts/worker.md`）**：`crates/omo-protocol/src/zarr.rs` 新增 `ZarrSelection::covers`，`crates/omo-worker/src/zarr/service.rs` 新增 `RegisteredRun::validate_derived_selection`，接入 worker `read_zarr_series` / `map_load_zarr_field` 与 app 共享 `run_ref` 复用：允许指标子集与子窗口复用 `run_ref`，拒绝扩大范围及携带 `run_ref` 时的 `latest_complete`。
- **导出溯源与许可条款（FR-012、`contracts/workbench.md`）**：抽出 `crates/omo-worker/src/zarr/provenance.rs`，按 `terms_segments` 动态生成顶层 `zarr.terms`（`crates/omo-engine/src/export.rs` 拒绝实时/混合窗口声明纯 CC BY 4.0）、保留清单真实 `checked_at_utc`（与 `evaluated_at_utc` 区分），并为 SQL 派生 Zarr 导出完整保留 `zarr` sidecar 与 `ZARR_ATTRIBUTION`（不再回退 Open-Meteo 署名）。
- **线缆字段与 `snapshot_id` 契约（`contracts/worker.md`）**：`ZarrMapRequest` / `ZarrMapIdentity` 字段更名为 `active_array`；`SeriesResultBody.plan` 及导出回退 `plan` 统一为 `"zarr_statistics"`；`SourceLayout::ZarrStatistics` 的 `NumericBlockRef.snapshot_id` 置为 `None`。
- **结构与气味收敛**：收敛 `ZarrSeriesReadContext`、方法化 `EngineBackend::invalidate_zarr_bindings`、统一 `load_native_zarr_source_field` / `reset_zarr_cache_for_principal` / `region::select_bbox_axes` / `reader::prepare_sharded_array`，并将 `zarr_auth_revoked` 改为强类型 `FailKind::Capability` 反序列化。

### 本轮验证记录（2026-12-29，Linux `aarch64`，Rust `1.100.0`，`--locked`）

| 命令 | 退出码 | 结果 |
| --- | ---: | --- |
| `cargo +1.100.0 test --workspace --locked --no-fail-fast` | 0 | **659 passed, 0 failed, 7 ignored** |
| `cargo +1.100.0 test --locked -p omo-protocol -p omo-worker -p omo-engine -p omo-project -p omo-app --features omo-engine/test-support zarr` | 0 | **202 passed, 0 failed** |
| `cargo +1.100.0 test --locked -p omo-app --no-default-features --features in-process-engine --test export_scan --bin omo-harness` | 0 | **22 passed, 0 failed**（`omo-harness` 13 + `export_scan` 9） |
| `scripts/check-boundaries.sh` & `scripts/check-boundaries.sh --self-test` | 0 / 0 | `dependency boundaries are valid`；26 项越界/锁篡改注入全部检出 |
| `cargo +1.100.0 build --release --locked --bin omo-app --bin omo-worker --bin omo-archive` | 0 | 零错误零警告构建完成（`omo-app` 29M、`omo-worker` 81M、`omo-archive` 1.8M） |
| GitHub Actions 4 平台 CI（Run `52544942423`，Commit `b716961`，`2026-12-30`） | 0 | **4/4 全绿**：`linux_amd64`（`163282032715`）、`linux_arm64`（`163282031666`）、`osx_arm64`（`163282029783`）、`macos-15-intel`（`163282089097`）全部 `success`（含 `map-cef`、边界自检、Duckomo 3× 与 M1/M2/004 烟测；详见 [platforms.md](platforms.md)） |

仍待外部环境完成的验收项保持原样披露：桌面窗口 SC-002/SC-003 冷启动复测、以及 SC-006 真人目标用户试用；范围外 Spec Kit OMP 配置（`.specify/init-options.json`、`.specify/integration.json`、`.specify/integrations/omp.manifest.json`、`.omp/`）未纳入本分支提交。
