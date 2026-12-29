# Usability evidence (T059 / SC-006)

**2026-12-25 结论（口径必须连同数字一起阅读）**：

- **受试者身份披露**：本轮 5 位“参与者”是 **5 个相互独立的 LLM subagent**（`agent: task`，模型 `magpie/snv/k3.2-flash:high`，`participant_kind: "llm_subagent"`），**不是真人目标用户**。`spec.md` SC-006 与 T059 原文写的是“至少 5 位目标用户”（人）。执行前已明确向项目所有者指出原文为真人受试者要求；所有者明确指示 **“T059 用 subagent 去完成”**，故按所有者决定以 5 个独立 subagent 作为代理受试者执行并勾选 T059。**`spec.md` 原文未修改**，文档中绝不把本轮结果表述为“已完成真人用户可用性验收”。
- **在 subagent 代理口径下的结果（自报与客观双口径完全一致）**：5 个独立 subagent 各自在完全隔离的桌面会话与进程/缓存目录中独立完成 6 个子任务。以各自正式提交的 `report.json` 计，`self_success` 全部为真的占 **4/5**；由独立脚本对照真实导出文件、`.omo.json` 侧车与操作审计日志复核全部通过的也占 **4/5**，达到 `≥4/5` 阈值。6 个子任务上**自报通过人数与客观实测通过人数逐项完全相同**（`30/30` 个 `(人, 任务)` 格子的 `self_success` 与客观通过布尔值一致）。
- **重要限制（不因勾选了 T059 而掩盖）**：虽然 5/5 都完成了“选定一个具体生效批次并完成查询”（`batch_selection` 实测 5/5），但 **5/5 都是退回默认 `latest complete`**（`was_latest_default = 5/5`）——试用所用的 worker 在 `Cycle run` 中列出的第一页 64 个显式批次全部是 `2032-12-29..31` 且 `0 h usable`，没有任何一位 subagent 能通过 `Cycle run` 列表成功提交非 latest 的显式批次。若把“批次选择”严格解释为“通过 run 列表选择非 latest 显式批次”，则修复前试用中该项为 **0/5**。该根因已在试用结束后定位并修复（见 §4.1）。若按 SC-006 原文“真人目标用户”理解，则真人试用仍未开展。

结构化原始证据、5 份 `report.json` 全文、服务端时间戳 `journal` 记录、客观评分细节与元数据见 [usability-t059-subagent-20261225.json](usability-t059-subagent-20261225.json)。

---

## 1. 测试环境、隔离与材料

- **日期与平台**：2026-12-25，本机 Linux `aarch64`（`arm64`），release 二进制 `target/release/omo-app` 与 `target/release/omo-worker`。
  - 正式试用期间使用的 `omo-app` 构建于 `2026-12-25 10:31:18 +0800`（含顶栏工程按钮修复与 3ms/4ms 事件桥接修复，试用后未重编，当前二进制 SHA-256 与试用的完全相同，见归档 JSON `study_meta`）。
  - 正式试用期间使用的 `omo-worker` 构建于 `2026-12-25 00:29:12 +0800`（含 `scheduler.rs` `ActivePermit` RAII 取消许可修复，**早于** `catalog.rs` 显式批次排序修复）。试用结束后为 SC-003 与验证 `zarr_discover` 才重编了 `omo-worker` 加入分页排序修复，试用自报的 2032 现象发生在修复前的 worker 上，证据与时间点一一对应。
- **每个槽位的严格隔离（5 个槽位并行、互不接触）**：
  - 独立私有 Xvfb 显示（`:141`–`:145`，`1440×960`），独立私有 `dbus-daemon` 会话总线；会话总线服务目录中**只放 `org.a11y.Bus`**（激活各自独立的 AT-SPI 总线与 `at-spi2-registryd`），**不包含 `org.freedesktop.portal`**，因此 GTK `FileDialog` 自动使用进程内原生文件对话框，不会弹到宿主机 `:0` 桌面，也不受残缺 portal 卡死影响。
  - 每个槽位独立 `XDG_RUNTIME_DIR`（AT-SPI socket 路径各不相同，无共用 socket 覆盖），独立全新的 `OMOBENCH_APP_DATA_DIR`、worker `data_dir`（空预测缓存/结果）与 `ext_cache_dir`；保留同一合法 ADC 登录（`CLOUDSDK_CONFIG` 指向用户已有有效登录），DuckIce v0.3.2 在 bootstrap 中确认 `loaded`。
  - 目录配置：从 `catalog/products.json` 原样抽取 4 个真实条目的目录文件（每个槽位一份相同副本）：`ecmwf_ifs.temperature_2m`（`is_default: true`，OM）、`dynamical_noaa_gfs.temperature_2m`（GFS Icechunk）、`wn3_zarr.res_0p1`（Zarr 0.1°）、`wn3_zarr.res_0p05`（Zarr 0.05°）。选 4 条目而非全部 21 条目是为了避免启动 `on_worker_ready → check_all()` 对 14 个 ERA5 S3 条目做长串行 readiness 探测、让 worker 长时间占用导致试用一开始就撞 `busy`。正式交接前 5 个槽位均确认 `Stage: idle`。
- **交接前预装（facilitator 完成，subagent 不负责这部分）**：5 个槽位都在引擎 `Stage: idle` 后由 facilitator 通过 UI 导入并确认同一个 3 城市 CSV（西安/咸阳/渭南），确认状态为 `3 stations confirmed`；默认条目保持 `ecmwf_ifs.temperature_2m`，Zarr 访问/目录尚未发现，无打开对话框。全部 5 个槽位交接前检查 `ready_for_trial = true`（记录在归档数据与 `slots-prep-summary.json`）。
- **既有工程与原始导出材料（只读）**：`materials/` 目录权限 `0555`、文件 `0444`，包含：
  - `projects/om-review.omoproj` + 原有导出 `projects/om-original-export.csv`（及 `.omo.json`）：OM `ecmwf_ifs.temperature_2m`、窗口 `0–168 h`（`latest` 当时解析为 `2026-12-24T18:00:00Z` 批次、实际覆盖到 144 h 故 327 行）、3/3 站匹配。Facilitator 事先在真实 GUI 上重开该工程 → `Submit station batch` → 导出 CSV 与原件比对：**327/327 键相同、数值差 0、来源标识差 0**。
  - `projects/icechunk-review.omoproj` + 原有导出 `projects/icechunk-original-export.csv`（及 `.omo.json`）：Icechunk `dynamical_noaa_gfs.temperature_2m`，原始批次通过 `Init UTC = 2025-01-01T00:00:00Z`、`Snapshot = 74SR2FAATS3DC9PB21Q0`（在线测试已用 Python oracle 校验的固定快照）查询得到，411 行、3/3 站匹配，侧车记录 `run.reference_time_utc`、`run.snapshot_id`、`run.object_url`。
- **subagent 操作接口与禁限**：每个 subagent 只拿到自己槽位下的低层键鼠/读屏脚本 `gui.py`（写死只能连自己的 socket 和屏幕）。明确禁止读取仓库源码/设计文档/测试、禁止 `web_search` 搜用法、禁止向父 agent 或其他 agent 求提示、禁止读改 `audit.jsonl`/`journal.jsonl` 内部日志。要求每个子任务前后调用 `gui.py begin`/`finish`（由服务端打 `wall_ts`/`mono` 时间戳写入 `journal.jsonl`），所有 GUI 调用由服务端自动记入 `audit.jsonl`。用 `read` 查看自己 `shot` 截图的 PNG 和读取自己导出的 CSV/侧车文件完成任务。
- **独立客观评分方法（不信自报）**：`score_trials.py` 从磁盘真实文件独立重算：
  - 侧车完整性：`sidecar.data.sha256 == sha256(导出文件)`；
  - 交付物三要素：核对自报 `actual_init_or_reference_time_utc`、`statistic`、`unit` 是否与导出文件实际侧车字段/指标真值一致（Zarr 温度真值单位 `K` 取自目录 `variable.unit` 与 Zarr 数据 Kelvin 单位，地图 PNG 直接取 `color_scale.unit`）；
  - 两项指标比较：在包含两列不同指标 `variable` 的同一份导出 CSV 中重算均值并与自报均值比对（容差 2% 或 1.0 单位），且要求两项指标或统计量确实不同；
  - 地图时次：自报目标 UTC 与自报观察 UTC 解析后相等且 `time_matched=true`，并且审计中存在真实地图页签与加载/步进操作（按钮名或真实鼠标坐标区间匹配）与截图证据；另列出导出的地图 PNG 侧车 `forecast.valid_time_utc` 与自报时次的交叉核对文件列表供查验；
  - OM / Icechunk 重开：要求用 `Open project…` 实际打开过（审计按钮名或顶栏坐标点击证明）、导出文件在本轮测试时间窗内生成且不在 `materials/` 内，然后逐 `(station_id, variable, valid_time)` 与只读原始 CSV 比对（数值容差 `1e-4`，`source_object`/`object_version` 与侧车 `run.reference_time_utc`、`snapshot_id` 核对），同时核对其自报的一致性布尔是否与实测相符；
  - 材料完整性：5 个槽位的 `materials/` 只读原件 SHA-256 与原始模板逐一核对（5/5 未改动）。
  - **评分器修正透明记录**：在首位完成的 subagent 上试跑时发现两处评分脚本误杀（只搜按钮文本参数、漏掉 `click_xy` 坐标点击；把同一变量不同统计量 `mean` vs `p90` 因名称相同误判为同一指标，且未匹配 CSV 中 `temperature_2m_mean`/`_p90` 后缀变量名而误匹配到另一文件的 `temperature_2m`）。修正匹配规则并显式保留每次候选文件检查明细后重跑全量；修正后 6 项的自报人数与客观人数逐格一致。脚本路径与原始输出完整保留在 `trials-scoring-raw.json`（本仓库归档 JSON 已包含其全部内容）。

---

## 2. 过程管理与协议偏离披露（逐项如实列出）

- **程序性时间提醒（只谈限时纪律、不含任何操作或界面提示）**：原说明已写明“单个子任务约 8–15 分钟仍无法完成则记失败继续、整场建议 45–55 分钟”。5 位中 3 位在执行约 42 分钟时仍卡在子任务 1，为执行原协议中的限时条款、防止整场超时无法产出报告，facilitator 向这几位投递了纯流程时间提醒（措辞只强调按原约定限时、未完成如实写 `false` 并推进后续任务，不提供任何按钮名、解法或结果倾向）。逐人提醒次数：
  - `subagent-1`：**2 次**（约 42 分钟时首次提醒按原限时收尾子任务 1；约 53 分钟时第二次提醒要求剩余每个子任务限时 5 分钟并在接下来 25 分钟内写齐 `report.json`）。
  - `subagent-2`：**1 次**（约 42 分钟时）。
  - `subagent-3`：**0 次**（独立完成，用时 38m12s）。
  - `subagent-4`：**0 次**（独立完成，用时 40m52s）。
  - `subagent-5`：**1 次**（约 42 分钟时）。
- **`subagent-1` 对话正文与 `report.json` 不一致**：它在最后对话总结正文里声称第 3（地图）和第 5（OM 复核）也成功（仅第 6 失败），但正式写盘的 `report.json` 中第 3、5 项保留了模板占位 `self_success: false`、`duration_s: 0`、`notes: "尚未完成"`（第 6 项同样为 `false`）。本报告的 `self_report` 一律以**正式落盘的 `report.json`** 为准（`subagent-1` 正式自报完成数为 3/6，整场 all-6 为 `false`；即便按对话正文 5/6 算，其整场 all-6 同样是 `false`）。进一步核对磁盘文件还发现：它的 `om-review-reexport.csv` 在磁盘上确实重导出且与原件 327 行 **0 数值差、0 来源差**，但其 `report.json` 却填了 `opened_via_ui: false`、`reported_values_consistent: false`（自报一致性子布尔与磁盘文件事实不符，已单列披露）。它的 Icechunk 文件确实导出了错误的 327 行 OM 残留数据，其 `report.json` 如实把一致性和成功都写成 `false`（此处自报与实测一致）。

---

## 3. 逐人匿名结果矩阵

记号：`✓` = 该项通过，`✗` = 该项未通过；每格写作 `自报/客观`。全部 5 人的自报与客观在每一格均相同（因此同行两字符恒一致）。

| 参与者（均为 `llm_subagent`） | 整场耗时 | 1 批次选择 | 2 两指标比较 | 3 地图时次核对 | 4 可追溯导出 | 5 OM 复核 | 6 Icechunk 复核 | 全部 6 项通过（自报 / 客观） | 用时提醒次数 |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `subagent-1` | 约 62 分钟（task 各段） | ✓/✓ | ✓/✓ | ✗/✗ | ✓/✓ | ✗/✗ | ✗/✗ | **否（3/6）** | 2 |
| `subagent-2` | 48m00s | ✓/✓ | ✓/✓ | ✓/✓ | ✓/✓ | ✓/✓ | ✓/✓ | **是（6/6）** | 1 |
| `subagent-3` | 38m12s | ✓/✓ | ✓/✓ | ✓/✓ | ✓/✓ | ✓/✓ | ✓/✓ | **是（6/6）** | 0 |
| `subagent-4` | 40m52s | ✓/✓ | ✓/✓ | ✓/✓ | ✓/✓ | ✓/✓ | ✓/✓ | **是（6/6）** | 0 |
| `subagent-5` | 43m38s | ✓/✓ | ✓/✓ | ✓/✓ | ✓/✓ | ✓/✓ | ✓/✓ | **是（6/6）** | 1 |
| **通过人数合计** | — | **5/5** | **5/5** | **4/5** | **5/5** | **4/5** | **4/5** | **自报 4/5，客观 4/5** | — |

注：`subagent-1` 在 `report.json` 里自填的 6 项 `duration_s` 为 `[1100, 600, 0, 180, 0, 340]`（合计 `2220 s`，其中地图与 OM 两项为占位 `0`），故该行“整场耗时”按后台作业实测总墙钟 `1h02m` 列示（含其未计入 `duration_s` 的探索/重试时段）；其他四人同为后台作业实测 `duration` 墙钟（各 `duration_s` 明细见归档 JSON）。

### 3.1 SC-006 交付物“起报、单位、统计量”机器核对要点

- **起报时间（5/5 通过者全部正确）**：序列 CSV 侧车 `zarr.reference_time_utc` 与 `run.reference_time_utc` 均明确给出，5 位全部正确读出 `2026-12-24T18:00:00Z`（默认 `latest` 当时对应批次；`subagent-4` 生效批次为 `2026-12-24T21:00:00Z`，与其自身导出一致）。
- **统计量（5/5 通过者全部正确）**：序列侧车 `zarr.metrics[].statistic` 给出 `mean`、`p90` 等，5 位多指标导出均正确写出 `mean, p90`（或逐项对应）。
- **单位（5/5 参与者自报值正确为 `K`，但序列 CSV 侧车本身不含 `unit`）**：
  - 独立脚本核验：5/5 的 `unit = K` 判断正确；但 `participants_with_unit_explicitly_in_csv_sidecar = 0`（0/5 的序列 CSV 侧车含显式 `unit` 字段，CSV 列本身也没有 `unit` 列）；
  - 每位 subagent 都自行发现序列侧车缺 `unit`，转而通过**地图 PNG 导出侧车的 `color_scale.unit = "K"`**（`participants_with_any_export_explicit_unit_sidecar = 5/5`）结合图面色标/`K` 读数确认单位。地图 PNG 侧车除单位外也同时包含 `zarr.reference_time_utc`、`forecast.valid_time_utc`、`zarr.metrics` 与 `source_object`，是本次试用中被独立用户找到的最完整可追溯交付物。

### 3.2 既有 OM / Icechunk 工程复核详情

- **OM（4/5 通过，5/5 磁盘文件其实都曾匹配）**：通过的 4 位均用 UI 打开 `om-review.omoproj`、丢弃临时草稿后恢复 `ecmwf_ifs.temperature_2m`、窗口 `0–168 h`、最大距离 `7200 m` 和 3 站点，重查得到 327 行并导出，`om-review-reexport.csv` 与原件 **327 行全键一致、数值 0 差、`source_object`/`object_version` 与侧车起报一致**。`subagent-1` 磁盘上的 `om-review-reexport.csv` 也满足 0 差异，但其正式报告未把该项标记为完成（见 §2）。
- **Icechunk（4/5 通过）**：4 位成功者在重开工程后都遇到了 `.omoproj` **未恢复 Series 的 `Init UTC`/`Snapshot` 输入**（直接默认重查回到 `latest` 或遇到条目 `Not ready`/`busy` 无法立即提交），最终都是**打开原导出 `.csv.omo.json` 侧车，读出 `run.reference_time_utc = 2025-01-01T00:00:00Z` 与 `run.snapshot_id = 74SR2FAATS3DC9PB21Q0`，手动填回界面 `Init UTC` 和 `Snapshot` 后重查导出**，得到 411 行与原件数值、快照 ID、来源 URL 100% 一致（差异 0）。绕开初始 `Not ready` 的路径各不相同：有人等空闲后重试/`Retry series`，有人重启 app 后重开工程再填参数，有人用 `Add Icechunk` 添加同一仓库 URI 得到 Ready 自定义条目再填参数（后者侧车 `catalog.entry_id` 因此变为自定义条目 ID，但数值、起报、快照、`object_url` 与原件完全一致，且该参与者已在 notes 中如实写明）。`subagent-1` 因 `Init UTC`/`Snapshot` 输入框点击不切换焦点（snapshot 串误填进 `Init UTC`）与后台持续 `busy`，未能产出有效新结果，导出的仍是残留 327 行 OM 数据，并如实报告失败。

---

## 4. 试用暴露的缺陷、根因与处置状态

### 4.1 已在试用结束后定位并修复的缺陷（有测试与在线复核证据）

1. **Zarr `Cycle run` 第一页全是 `2032` 年 `0 h` 未处理占位批次（5/5 subagent 遇到，完全阻断显式非 latest 批次选择）**
   - **现象（修复前 worker）**：`Refresh Zarr access` 后目录显示 `64 runs`；`Cycle run` 可选的 64 个显式 run 全部为 `2032-12-29`–`2032-12-31` 且 `(0 h usable)`。前端提示“缩短窗口到 0 h 或以下”，用户把窗口改为 `0`–`0` 后又被引擎拒绝（`invalid closed lead-time window 0–0 h for run cap 360 h`），形成提示与后端互相矛盾的死锁。独立 stdio worker `zarr_discover` 复现确认第一页 `runs` 64 条全部 `horizon_h: 0` 且 `run_ref` 缺失。
   - **根因**：`catalog.rs` 的 `paginate`（`crates/omo-worker/src/zarr/catalog.rs`）只按 `reference_time_utc` 字符串降序排，不看 `is_processed` 与 `lead_hours` 是否可用，再按 `MAX_RUNS_PER_PAGE = 64` 取第一页；而上游 `predictions.zarr` 的 `init_time` 坐标预分配到了 2032 年，尾部大量 `is_processed = false`、`max_lead_hours = NaN`（转为 0 h）的未处理占位时间排在最前，把第一页 64 条全部占满。UI 只请求并持有这一页（`zarr_catalog.runs`），因此 `Cycle run` 永远只能翻到占位批次。
   - **修复（仅改排序优先级、不删除未处理项、游标语义不变）**：`paginate` 先按“是否可用已处理 run”（`is_processed && !lead_hours.is_empty()`）降序，再按 `reference_time_utc` 降序。已处理可用 run 全部排在最前，未处理占位 run 仍保留在其后并可通过游标分页访问；同一 `catalog_version` 下 `ordered` 仍确定，cursor `offset` 语义不变。
   - **验证**：按 TDD 先写测试 `pagination_prioritizes_usable_processed_runs_before_unprocessed_placeholders` 跑出 red（第一页前 6 个全是 `is_processed: false`），修复后转 green；显式更新 `unselected_discovery_returns_all_metrics_and_unprocessed_runs` 的顺序期望为 `[01-03 已处理, 01-01 已处理, 01-02 未处理]` 并断言 3 项含未处理全部返回；`cargo test --locked -p omo-worker --lib zarr` **104 passed, 0 failed**；重编 release `omo-worker` 通过 `check-boundaries.sh`（`dependency boundaries are valid`）。用新 worker 在线重跑 `zarr_discover`：第一页前 8 个 run 已变为 `2026-12-24T22:00:00Z` 等真实批次，`horizon_h` 为 `48` 或 `360`（不再是 2032/`0 h`）。
   - **如实说明**：正式 5 位 subagent 试用是在修复前的 worker 上完成的，因此矩阵中的批次选择结果（5/5 退回 `latest`）保持原样记录，**没有用修复后重跑来覆盖或改写试用结果**。

2. **Linux GUI 中“打开/保存工程”原本不可达（试用前 pilot 发现并修复，否则 T059 第 5/6 项在 GUI 无法操作）**
   - **现象（修复前）**：`Open project…` / `Save project` / `Save project as…` 仅注册在 `set_application_menu`（`workspace.rs`），其 `PopoverMenuBar` 在窗口 `TitleBarStyle::Hidden` 下被 nsh Linux 后端设为不可见；屏幕与 AT-SPI 树均无 `File`/`menu item`，且实测键盘快捷键 `Ctrl+Shift+O`、`Ctrl+S`、`Ctrl+N`、`Ctrl+O` 在真实 X11 键事件下均未触发动作（底部 `project_status` 一直停在 `No file action yet.`），`open_path` 在整个 UI 没有其他调用点。这也是此前 README 记录“未在桌面 GUI 手工切换并保存/重开工程验证”的原因。
   - **修复**：在 `crates/omo-app/src/ui/workspace.rs` 顶栏 `Open CSV`/`Export` 旁增加 4 个可见按钮（`New project`、`Open project…`、`Save project`、`Save project as…`），直接调用同一个 `ProjectController` 的既有方法，不改动任何保存/打开业务逻辑；同时读屏 AT-SPI 可直接识别为 `push button`。
   - **验证**：`cargo test --locked -p omo-app --lib` **47 passed, 0 failed**，release `omo-app` 重编，`scripts/check-boundaries.sh` 通过；在真实 Xvfb 上实测 `Save project as…` → 原生 GTK 保存对话框写盘 → `New project` → `Open project…` → 原生 GTK 打开对话框双击选中 → `Opened ...` 且窗口标题、条目恢复，完整闭环通过。

### 4.2 未修复的产品与可用性问题（如实保留为已知问题/后续工作）

1. **单任务槽 worker 与并发请求扇出冲突（严重，多位参与者遇到）**
   - 启动 `on_worker_ready → check_all()`、`Refresh readiness`（`check_all` 循环逐条目触发请求）向单任务槽 worker 同时发多个请求，导致部分请求返回 `busy`，且 readiness 被缓存成 `Not ready: RemoteUnavailable — worker already has an active request`（在试点中也复现了 GFS Icechunk 目录摘要直接显示这句“RemoteUnavailable — worker already has an active request”，使条目永远被判 `is_ready == false` 拦截 `Submit station batch`）。
   - 伴随症状：`Submit station batch` 多次卡在 `Series planning…`/`Series reading…` 无进展（点 `Retry series` 后才恢复）；Icechunk 规划单次约 50s；底部出现长时间卡住的预览请求（`subagent-5` 报告 `Request 31 committing` 只能重启 app 恢复）；`subagent-5` 还报告多次在 `Stage: idle` 下序列卡 `reading` 而重试即恢复。`subagent-1` 和 `subagent-2` 报告后台 `busy`/预览队列卡住拦截 `Submit station batch` 且 `Cancel` 无效。
2. **`.omoproj` 未持久化 Series 的 Icechunk `Init UTC` / `Snapshot`（以及 Zarr 显式 run / 勾选指标集合）**
   - 代码核对：`project_ctl.rs` `snapshot_doc`/`apply_doc` 保存并恢复 `entry_id`、`window`、`max_distance_m`、`stations`、`sql_tabs` 与 `map` 状态，未保存 Series 的 `icechunk_init_time`、`icechunk_snapshot_id` 信号。重开后若不做手工恢复，直接重查可能落到 `latest` 批次/最新 HEAD 快照，导致数值与原有固定快照导出不一致。4/5 用户靠读取原导出侧车手工填回才复现一致，1/5 因此失败——这既证明了侧车信息足够追溯，也证明工程自身没有完整保留这些查询条件。
3. **序列 CSV/Parquet 导出交付物缺少显式 `unit`（0/5 CSV 侧车带 `unit`）**
   - 序列 CSV 列头为 `station_id,variable,valid_time,value,grid_lat,grid_lon,distance_m,source_object,object_version`（无 `unit` 列），`.csv.omo.json` 侧车 `zarr.metrics[]` 只有 `group/array_name/variable/statistic`（无 `unit` 键，尽管 `export.rs` 测试示例结构允许 `unit` 字段）。Icechunk 侧车 `run` 记录了 `reference_time_utc`/`snapshot_id`/`object_url` 很完整，但也没有像地图 PNG `color_scale.unit` 那样的直接单位字段。用户想从单一序列交付物直接确认单位必须另开地图导出或回界面看色标/图例，5/5 参与者都指出这一点。
4. **控件焦点、布局遮挡与交互可用性问题（多位独立参与者重复命中）**
   - **布局重叠与遮挡**：确认导入后空的 `STATION IMPORT` 映射卡片常驻不关闭（点 `Discard` 只把左侧文案改成 `Station import cancelled.`，卡片仍占据约 450px 高度），把 `CATALOG`/`SERIES` 控件推到下方并被底部 `Tasks` 停靠面板遮挡；Zarr `CATALOG` 选中后按钮折行、摘要与指标列表重叠；指标内层滚动框（`max-h`）溢出或重叠遮挡下方 `Cycle run`/`Submit` 按钮（`subagent-2` 的 `p90` 项被 `Cycle run` 遮挡只能 `Tab`+`Space`）；结果表时间与变量列过窄、表头横幅文字叠影（`subagent-3`）；Plot 元数据文本过长把图表挤出可视区（`subagent-4`）。
   - **自绘输入框焦点与打字**：`Window (h)`、`Init UTC`、`Snapshot`、地图 `UTC valid time` 多次鼠标点击后焦点仍留在旧输入框（例如输入跑到了左侧 CSV 路径框，`subagent-1/3/4` 均报告，直接导致 `subagent-1` Icechunk 任务失败）；快速连续输入丢字符（`subagent-2` 需放慢逐字输入）；滚轮在数字/距离输入框上方滚动会误改数值（`subagent-3`）。地图 `UTC valid time` 输入后点 `Jump` 对 `subagent-1`、`subagent-2` 未生效，他们改用 `▶` 步进成功（`subagent-3/4/5` 在正确聚焦后 `Jump` 成功）。
   - **只能循环的切换控件**：`Entry:` 与 `Cycle run` 只能单击顺序循环切换、无下拉列表直达目标（5/5 在切换条目/批次上花费大量额外点击；换批次后不会重置窗口上界，切到 `horizon_h` 较小的批次需手动缩窗）。
   - **多对话框叠层与 AT-SPI 作用对象混淆**：GTK 文件对话框/提示框叠层时，可访问性激活动作有时会作用到后台对话框，`subagent-1` 改用前台坐标鼠标点击后才稳定。
   - **长会话地图授权自动过期**：`subagent-5` 在约 43 分钟试用中途遇到 Zarr 地图授权（约 10 分钟）过期自动撤销地图内容，需重新授权加载（安全撤销行为本身符合契约，但长任务工作流中感知突兀）。

### 4.3 被独立验证为正面、可靠的特性

- **来源侧车可追溯性强**：`.csv.omo.json` 与 `.png.omo.json` 中的 `data.sha256` 与实际文件哈希 100% 匹配，起报 `reference_time_utc`、`snapshot_id`、`source_object`、`object_version`、`manifest_id` 和地图 `color_scale.unit` 内容准确，支撑了参与者用 Python 逐行比对 327/411 行导出结果并给出与独立脚本完全一致的结论（30/30 格 `self_success` 与客观通过一致，无一人虚报成功骗过文件核验）。
- **多指标 CSV 比较准确**：同一 CSV 内 `variable` 用 `*_mean` / `*_p90` 明确区分指标，5/5 参与者都正确算出并报告了两项指标均值差异（均值与独立重算一致，如 dewpoint `p90` 比 `mean` 高约 2.67 K）。
- **地图时次标签一致性可靠**：成功走到核对步骤的 4 位均确认地图 `VALID TIME` 与目标 UTC 完全一致；导出的地图 PNG 侧车 `forecast.valid_time_utc` 与自报观察时次一致（有地图 PNG 交叉验证的参与者均吻合）。

---

## 5. 归档文件清单

| 文件 | 说明 | SHA-256 |
|---|---|---|
| `docs/010/evidence/usability-t059-subagent-20261225.json` | 5 个 subagent 的身份与披露元数据、完整 `report.json`、服务端 `journal` 事件、导出文件 SHA-256 清单、客观评分汇总与逐人逐字段细节 | `49cf74b2ce77768de6c410ec8bf743dc99d0e498efef5e7707457fc348684a17` |

本地临时过程文件（不进入仓库，保留在本机 `/tmp` 供复查）：各槽位完整 `audit.jsonl`、截图 PNG（`/tmp/verify-logs/usability/slots/slot_*/shots/`）、导出 CSV/PNG 与侧车原件（`/tmp/verify-logs/usability/slots/slot_*/exports/`），以及评分脚本 `/tmp/verify-logs/usability/score_trials.py`。
