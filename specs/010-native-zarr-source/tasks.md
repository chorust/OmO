---
description: "010 原生 Zarr 数据源与 WeatherNext 3 查询性能优化实施任务"
---

# Tasks: 原生 Zarr 数据源与 WeatherNext 3 查询性能优化

**Input** 来自 `specs/010-native-zarr-source/` 的[规格](spec.md)、[计划](plan.md)、[研究决策](research.md)、[数据模型](data-model.md)、[worker 契约](contracts/worker.md)、[工作台契约](contracts/workbench.md)和[验收指南](quickstart.md)。

**Prerequisites** 遵守[宪章](../../.specify/memory/constitution.md) I–VII。只在 OmO 内实现。参考原型保持独立。以下路径均相对仓库根目录，新文件由对应任务创建。实施须由用户另行发起。

**Tests** 只列规格要求的数值、交互、性能、故障和兼容验收。每个故事先用可控输入复现未满足的行为，实施后复跑。无真实授权时保留离线结果，并标出未验证的在线指标。测试名包含 `zarr`，确保 [quickstart.md](quickstart.md) 的筛选实际命中。

## Format: `[ID] [P?] [Story] Description`

`[P]` 表示满足前置条件后可在同一批内并行。`[US1]` 至 `[US4]` 对应规格故事。按所在阶段和列出顺序推进；T025、T027、T030 保留原编号，移入共享前置。可并行的批次见末尾。证据只留脱敏汇总、平台、版本、命令、日期及结果路径，不入库令牌、用户数据或原始受限预报。

## Phase 1: Setup (Shared Infrastructure)

**目标** 确定依赖边界并准备参考样本。此阶段不改变默认来源。

- [X] T001 [P] 在 `crates/omo-worker/Cargo.toml` 限定 zarrs 0.23.14 的 sharding、crc32c、blosc、zstd 特性并更新 `Cargo.lock`，复用 ureq、rusqlite、sha2，核对 Rust 1.100.0 及现有平台依赖，保持 engine、app 无新增网络依赖。
- [X] T002 [P] 在 `scripts/verify-010-zarr.py` 封装 `docs/spikes/wn3-zarr/oracle.py` 的私有临时目录、固定起报、站点 CSV 和参考值读取，保留原型原样；增加两分辨率实际可用分位数首末值的独立读取，明确区分数据不可访问和数值不符。
- [X] T003 [P] 在 `crates/omo-worker/tests/support/zarr.rs` 构造离线双组小样本和可控传输，覆盖预留起报、不同发布上限、尾块、填充、对象版本和故障响应，使用测试专属凭据与临时目录，生产端不开放自定义地址。

**Checkpoint** 锁定依赖可解析，离线样本可独立使用，验证工具不会把缺失的在线样本判成通过。

## Phase 2: Foundational (Blocking Prerequisites)

**目标** 建立全部故事依赖的授权、对象版本、数据获取和结果隔离边界。完成本阶段后再接入用户故事。

- [X] T004 在 `crates/omo-protocol/src/zarr.rs` 定义组、指标、批次引用 `run_ref`、单次读取身份 `selection_id`、授权状态、变更原因、版本清单及有界请求统计，在 `crates/omo-protocol/src/lib.rs` 导出。按 `data-model.md` 校验指标唯一性、同组、闭窗口、UTC 和十进制 generation。
- [X] T005 [P] 在 `crates/omo-worker/src/zarr/auth.rs` 实现受信本地用户 ADC、固定 OAuth 和 UserInfo 端点、主体摘要与授权代号。401 续期一次并复核主体，403 撤权，无法核验主体只允许访问诊断并返回 `identity_unverified`，拒绝重定向和工程提供的凭据路径。
- [X] T006 [P] 在 `crates/omo-worker/src/zarr/manifest.rs` 实现按对象键排序的版本清单和规范摘要。按取样位置、解码元数据、坐标与相关分片 generation 比较跨视图重叠值，不比较整份清单摘要；拒绝同键跨版本复用，核验时间不参与摘要。
- [X] T007 [P] 在 `crates/omo-protocol/src/series.rs` 和 `crates/omo-protocol/src/data_source.rs` 定义可选原生布局及固定根目录、组、数组与选择器的联合校验，保留原有 OM 和 HTTPS/STAC Icechunk 解析，拒绝任意地址和认证参数。
- [X] T008 在 `crates/omo-worker/src/zarr/store.rs` 实现只读 GCS 适配器。检查网络及 httpfs 能力，强制可信 HTTPS、禁透明转码、按对象编码键。索引和数据绑定 generation，核验 206、范围、总长、校验和及尺寸上限，拒绝整片回包、越界和 412，404 不填空。
- [X] T009 在 `crates/omo-worker/src/zarr/reader.rs` 接入 zarrs 的部分读取，按维度名、实际坐标、声明形状和 codec 验证索引，解码边缘内块。限制单次工作集 256 MiB，区分确认缺测、无限值和损坏，保留版本及范围统计。
- [X] T010 在 `crates/omo-worker/src/zarr/mod.rs`、`crates/omo-worker/src/lib.rs`、`crates/omo-worker/src/server.rs` 和 `crates/omo-worker/src/main.rs` 装配惰性读取服务、单任务槽和代际登记表。沿用 v1、锁定引导、心跳及中断，按 `contracts/worker.md` 输出能力、脱敏错误和进度，失权或退出时撤销旧引用。

- [X] T025 在 `crates/omo-app/tests/zarr_cancel.rs` 编写共享 `zarr_stale` 用例，覆盖退避中取消、改选起报、迟到响应、超时和 worker 崩溃，核对仍获授权的旧结果标过期、失权撤下以及新请求不被覆盖。使用受控工作任务，不依赖批量或地图。
- [X] T027 在 `crates/omo-worker/src/zarr/scheduler.rs` 实现共享请求限额、429 减半及成功恢复、Retry-After、带抖动退避、最多三次临时重试和默认 120 秒总时限。初始 6、最多 8 个在途请求，各等待点响应中断。目录、站点与地图读取共用。
- [X] T030 在 `crates/omo-worker/src/server.rs`、`crates/omo-worker/src/main.rs` 和 `crates/omo-app/src/host/cancel.rs` 贯通重试状态、目标请求取消、最多 10 秒排空及重启。阻止取消后发布结果或写入已失效任务。

**Checkpoint** `scripts/check-boundaries.sh` 通过，旧客户端可引导，无 Google 登录仍能打开原有来源。读取器不会默认联网或接受未登记地址。

## Phase 3: User Story 1 - 找到完整预报并查看单站曲线 (Priority: P1) MVP

**目标** FR-001–006。授权后选择实际可用批次、变量和统计量，查看可信单站曲线。

**独立验收** V1、V3，SC-001、SC-002、SC-003、SC-005 的单站部分。西安点核对第 1、48、49、360 小时和两组分位数首末值。48 h、360 h 目录就绪中位数分别 ≤2、4 秒，下载 ≤0.30、2 MB，首次 48 h 中位数 ≤6 秒。

### Tests for User Story 1

- [X] T011 [P] [US1] 在 `crates/omo-protocol/tests/zarr_discovery.rs` 按 worker 契约验证发现分页、显式与最新选择、混组与重复指标、缺变量、非法窗口及旧帧兼容。
- [X] T012 [P] [US1] 在 `crates/omo-worker/tests/zarr_single.rs` 编写 `zarr_fault` 前缀用例，覆盖无登录、续期、拒绝、有桶权限但无法核验主体、起报未发布、已确认缺测、索引损坏、错误范围、版本变化及 48→49 与末块。未核验主体不得请求预报对象、复用缓存或交付结果；不得静默切源或泄露凭据。
- [X] T013 [P] [US1] 在 `crates/omo-project/tests/zarr_selection.rs` 验证旧工程缺省、显式与 latest 往返、指标失效时保留输入、改选使预览失效，以及工程和草稿不含授权或临时句柄。

### Implementation for User Story 1

- [X] T014 [US1] 在 `catalog/products.json` 添加 `wn3_zarr.res_0p1` 和 `wn3_zarr.res_0p05` 非默认入口，分别声明真实默认温度数组、分辨率、单位与署名，保持原目录选择不变。
- [X] T015 [P] [US1] 在 `crates/omo-worker/src/zarr/catalog.rs` 解析合并元数据、坐标与分组发布数组。保留 `station_head_`，仅列真实存在且有单位的支持项，说明排除原因。按起报倒序分页，每页最多 64 项，游标绑定组、选择和目录版本。
- [X] T016 [P] [US1] 在 `crates/omo-project/src/doc.rs` 和 `crates/omo-project/src/preview_key.rs` 实现可省略的 `zarr_selection` 与选择摘要，保留指标顺序、窗口、批次方式和活动项。新会话重新解析 latest，切换来源清除附加选择。
- [X] T017 [US1] 在 `crates/omo-worker/src/zarr/run.rs` 联合检查 `is_processed`、`max_lead_hours`、坐标、指标和目标分片，跨页找最新完整候选并记录跳过原因。显式选择禁止回退，读取故障不得解释成未发布；解析后以 `run_ref` 固定起报，具体读取派生 `selection_id`。
- [X] T018 [US1] 在 `crates/omo-worker/src/zarr/stations.rs` 按两轴角差匹配单站，处理经度周期、等距最小索引、球面距离上限和无效站。按 V1 验证逐轴选点与全网格球面最近点不同的样本。逐指标记录实际格点、距离、单位和版本。
- [X] T019 [US1] 在 `crates/omo-engine/src/series/mod.rs` 和 `crates/omo-engine/src/series/schema.rs` 将已验证行组装成既有九列，原数组名作为 `variable`，空值保留位置和来源。复用结果上限、Arrow 引用及匹配诊断，不在 engine 发起网络读取。
- [X] T020 [US1] 在 `crates/omo-protocol/src/series.rs`、`crates/omo-worker/src/server.rs` 和 `crates/omo-worker/src/main.rs` 接通 `zarr_discover`、`catalog_check`、`resolve_run` 和 `series` 可选字段，核验目录版本与选择归属，登记指标、清单、匹配及有效窗口。
- [X] T021 [US1] 在 `crates/omo-app/src/host/series_host.rs`、`crates/omo-app/src/host/supervisor.rs` 和 `crates/omo-app/src/ui/series_panel.rs` 添加独立来源、登录恢复、分组、批次、多指标选择与显式缩窗控制。在当前选择内保留 `run_ref` 供后续站点和地图请求使用。仅当前任务可提交，失权清除预览，其他来源不依赖 Google。
- [X] T022 [US1] 在 `crates/omo-app/src/ui/plot_view.rs` 和 `crates/omo-app/src/ui/table_view.rs` 区分站点、变量与统计量，按量纲分图或分轴，展示实际格点、起报、UTC、原单位和显示转换，区分缺测、未匹配和截断。
- [x] T023 [US1] 在 `crates/omo-app/src/ui/workspace.rs` 记录脱敏的用户提交到完整结果呈现的单调时间。在 `scripts/verify-010-zarr.py` 核对 360 个气温及 48 个风速位置、分位数、首次与目录就绪样本，把完整计时和故障结论记入 `docs/010/evidence/us1.md`。

**Checkpoint** 单独运行单站流程即可演示 MVP。未达等待目标的样本须保留，T032 后重新核验，不以原型耗时代替产品通过。

## Phase 4: User Story 2 - 一次取得多座电站的预报 (Priority: P1)

**目标** FR-005、FR-006、FR-008、FR-010。共享内块，限制分散站点流量，支持等待和取消。

**独立验收** V1–V3，SC-001–003、SC-005。50 站 × 360 小时共 18,000 个位置，目录就绪中位数 ≤8 秒，每次 ≤8 MB。三座分散城市合查不超过无重试时单查之和。取消后 1 秒内可见状态变化。

### Tests for User Story 2

- [X] T024 [P] [US2] 在 `crates/omo-worker/tests/zarr_batch.rs` 按 `series` 契约断言同格点双站、无效和超距站、缩窗、三座分散城市、最后半块、重试字节计数与结果顺序。对比单查和合查的值与下载范围。

### Implementation for User Story 2

- [X] T026 [P] [US2] 在 `crates/omo-worker/src/zarr/planner.rs` 由站点匹配、指标和窗口生成唯一内块与散发位置表。先算行数、字节和工作集，拒绝溢出，按预算分批，不读取稀疏站点外接框。
- [X] T028 [US2] 在 `crates/omo-worker/src/zarr/reader.rs` 和 `crates/omo-worker/src/zarr/store.rs` 复用版本化索引、合并同分片连续范围至 4 MiB 上限，稀疏站禁止跨间隙，解码仅用已获取范围。逐次统计索引、有效载荷、额外下载和失败流量，额外字节不得重复累计。
- [X] T029 [US2] 在 `crates/omo-worker/src/zarr/stations.rs` 接入批量规划与调度，按站点和指标散发值与缺测，复用当前已收结果满足缩窗请求，报告未匹配原因，严格保留同格点不同站点 ID。
- [X] T031 [US2] 在 `crates/omo-app/src/ui/tasks_view.rs`、`crates/omo-app/src/ui/stations_view.rs` 和 `crates/omo-app/src/ui/series_panel.rs` 接入批量提交与按站筛选，复用共享等待、取消及重试状态；只为仍获授权的旧成功结果显示过期标识】【。
- [x] T032 [US2] 在 `scripts/verify-010-zarr.py` 对照连续范围合并开关和 4、6、8 并发，固定样本比较正确性、传输量、重试、成功率、内存及中位与 P95 耗时。将合格配置中延迟最低者应用于 `crates/omo-worker/src/zarr/scheduler.rs`，同分取较低并发，复跑单站与多站并记录 `docs/010/evidence/us2.md`。

**Checkpoint** 无需地图即可独立验证单站、多站数值一致、限流恢复与取消，保留性能未达标记录并继续优化至满足规格。

## Phase 5: User Story 3 - 播放区域地图并复用已取得的数据 (Priority: P1)

**目标** FR-006–010。站点和地图共享受授权的数据块，保证播放、离线、重启和版本变化时呈现正确。

**独立验收** V1–V3，SC-001–005。第 24 小时区域 6,461 个格点正确，首幅可读地图中位数 ≤4 秒且 ≤2 MB。48 次热切换至少 46 次 ≤100 ms，48→49 无错误时间标签。重启核验后相同版本已覆盖预报值下载为零。

### Tests for User Story 3

- [X] T033 [P] [US3] 在 `crates/omo-protocol/tests/zarr_map.rs` 验证 `map_load_field`、`ZarrChunk`、`zarr_cache` 控制体，覆盖冲突选择器、日界线、旧 Icechunk 路由和不允许的根地址。
- [X] T034 [P] [US3] 在 `crates/omo-worker/tests/zarr_cache.rs` 编写 `zarr_fault` 用例，覆盖有效期内离线成功、到期后拒绝、跨账号、重启、损坏、减配额和清除竞态；验证不同清单的重叠内块双向复用、单分片 generation 变化拒绝旧块，按 V2 核对逻辑用量和重复下载。
- [X] T035 [P] [US3] 在 `crates/omo-app/tests/zarr_playback.rs` 编写 `zarr_stale` 用例，覆盖 24→25、48→49、暂停跳转、改色、全缺测、旧帧晚到和撤权。播放及跨视图切换途中发布新批次仍保持实际起报，显式刷新才选择新批次；新增范围不完整不得回退】【。

### Implementation for User Story 3

- [X] T036 [US3] 在 `crates/omo-protocol/src/map.rs`、`crates/omo-protocol/src/zarr.rs` 和 `crates/omo-project/src/preview_key.rs` 增加活动指标、`run_ref`、按区域及帧派生的 `selection_id`、区域版本、缓存动作及用量字段，保留旧字段缺省语义。
- [X] T037 [P] [US3] 在 `crates/omo-worker/src/zarr/cache.rs` 实现 128 MiB 有界解码块缓存及可关闭的私有 `data_dir/cache/zarr.sqlite` WAL 留存。按主体、对象版本、元数据和内部索引命中，校验摘要，事务内按最近最少使用淘汰，超大项跳过，清空提升代号并释放驻留。
- [X] T038 [P] [US3] 在 `crates/omo-worker/src/zarr/region.rs` 与 `crates/omo-engine/src/map/field.rs` 实现按实际网格截取一个或两个经度段、接缝去重和北向上显示，使用原生数值、透明缺测、同格点检查与空场统计，限制区域工作集。
- [X] T039 [US3] 在 `crates/omo-worker/src/zarr/reader.rs` 和 `crates/omo-worker/src/zarr/auth.rs` 将站点和区域获取统一接入缓存。重启在线核验主体及对象，覆盖全部留存时次检查权限，离线受令牌和最近核验后 5 分钟的较早截止限制，拒绝拼接新旧数据。失权立即失效并清理受影响留存。
- [X] T040 [US3] 在 `crates/omo-worker/src/server.rs` 和 `crates/omo-worker/src/main.rs` 接通 `zarr_cache`、`map_load_field`、`map_render_tiles` 和 `map_inspect`，按当前选择返回受控的 `NumericBlockRef` 及版本统计。缓存清除先取消在途任务，关闭留存清除该主体磁盘项。
- [X] T041 [US3] 在 `crates/omo-engine/src/source/mod.rs`、`crates/omo-engine/src/source/arrow_export.rs` 和 `crates/omo-worker/src/main.rs` 对注册、取块、区域 Arrow 与计算导出统一分派原生和 Icechunk 来源。检验数值来源、引用代际和范围，禁止 engine 直接联网。
- [X] T042 [US3] 在 `crates/omo-app/src/host/map_host.rs` 和 `crates/omo-app/src/host/map_view.rs` 保留当前帧与下一帧的有界引用，复用同块小时，等待时保留原图原时间，跳转、暂停或换号使陈旧提交失效】【。
- [X] T043 [US3] 在 `crates/omo-app/src/ui/map_controls.rs` 和 `crates/omo-app/src/ui/map_view/panel.rs` 提供指标、区域、播放、暂停、单步、跳转、色标与原值查看，将画面和时间同修订提交并记录实际呈现时刻。
- [X] T044 [US3] 在 `crates/omo-app/src/ui/dialogs.rs` 和 `crates/omo-app/src/ui/workspace.rs` 提供留存开关、容量、逻辑与物理用量、清除、上次核验及离线标识，默认关闭持久化，撤权立即遮蔽受限内容。
- [X] T045 [US3] 在 `scripts/verify-010-zarr.py` 对照原始区域值而非截图，并按 V2 核查首图、48 次热切换、跨块、重开工程、跨视图与清空后的流量。将实际界面时延和故障结果写入 `docs/010/evidence/us3.md`。

**Checkpoint** 从独立区域选择开始即可完成播放和重开工程验收；用 US1 单站核对地图读数与复用，无需 50 站负载。

## Phase 6: User Story 4 - 分析、导出并复核预报来源 (Priority: P2)

**目标** FR-001、FR-011–013。保留既有分析行为，交付可追溯的站点表和地图。

**独立验收** V3、V4，SC-005、SC-006。使用固定已接收结果和区域场运行按日汇总，检查无远程预报读取，核验三种导出与中断恢复，并复核无 Google 登录下的旧工程。

### Tests for User Story 4

- [X] T046 [P] [US4] 在 `crates/omo-worker/tests/sql_session.rs` 增加 Zarr 多统计量、九列顺序、NULL 计数、按 UTC 日聚合、撤权清理以及切换 OM 后不残留扩展视图的回归。
- [X] T047 [P] [US4] 在 `crates/omo-engine/tests/zarr_export.rs` 编写 `zarr_export` 用例，校验 CSV、Parquet、PNG 来源字段、历史/实时/混合许可分段、无敏感信息及返回提交错误时不得误报保存。真实进程终止另由 T057 验收。
- [X] T048 [P] [US4] 在 `crates/omo-app/tests/export_scan.rs` 验证重启识别未提交文件及旧侧车兼容，检测文件摘要错误，不删除已完成的用户交付物。

### Implementation for User Story 4

- [X] T049 [P] [US4] 在 `crates/omo-protocol/src/export.rs` 和 `crates/omo-protocol/src/attribution.rs` 定义可选 `zarr` 说明，保留既有 /2、/3、/4 和文件摘要。按有效时间距今是否至少一小时分别记录历史及实时条款、署名、修改说明和混合时段。
- [X] T050 [P] [US4] 在 `crates/omo-engine/src/query.rs` 按已登记指标字典一对一扩展 `station_series_stats`，保留 `stations` 与九列 `station_series`。原子更新视图，按 `contracts/workbench.md` 公开物理量、统计量、源单位、组、起报和时效，切源撤下旧视图。
- [X] T051 [US4] 在 `crates/omo-worker/src/main.rs` 与 `crates/omo-app/src/ui/sql_view.rs` 将 SQL 会话绑定当前已接收结果、主体和有效代际，拒绝主体未核验或旧路径重绑，失权移除视图、结果引用及显示缓存，支持有效期内离线已授权聚合。
- [X] T052 [US4] 在 `crates/omo-engine/src/export.rs` 和 `crates/omo-engine/src/map/compose_export.rs` 从受信快照生成站点与图层来源说明，附实际对象清单、起报、范围、转换、匹配和许可。保持目标文件系统内暂存、侧车最后原子提交和跨设备失败语义。
- [X] T053 [US4] 在 `crates/omo-worker/src/main.rs`、`crates/omo-app/src/ui/dialogs.rs` 和 `crates/omo-app/src/host/export_scan.rs` 校验交付时权限与完整性，提示实时使用限制、未匹配和截断，禁止把部分结果作为完整交付，仅在提交成功后显示已保存并接通重启恢复】【。
- [x] T054 [US4] 按 `specs/010-native-zarr-source/quickstart.md` V4 比对按日聚合及三种交付，重开显式和 latest 工程，并用原有 OM 与 Icechunk 配置复核查询、地图、SQL 和导出，在 `docs/010/evidence/us4.md` 记录差异与平台限制。

**Checkpoint** 固定站点序列、区域场和旧工程各自可复验，任一来源不需要其他来源的认证。

## Phase 7: Polish & Cross-Cutting Concerns

**目标** 汇合四条路径，依照规格判定是否具备交付条件。

- [X] T055 [P] 在 `README.md` 补充支持的两组数据、ADC 与 CLI 登录区别、授权恢复、留存与清除、来源标记和许可限制，说明已有来源仍可独立工作。
- [X] T056 [P] 依据 `scripts/check-boundaries.sh` 和 `.github/workflows/ci.yml` 确认锁定构建、核心无 UI、host 无 NSH、app 无 DuckDB、引导、帧与取消回归。将 Linux 双架构、macOS ARM64 和 Intel Mac 仅构建测试的可得证据及缺口写入 `docs/010/evidence/platforms.md`。
- [x] T057 [P] 按 `specs/010-native-zarr-source/quickstart.md` V3 验证授权、离线、限流、版本、损坏、取消和崩溃。扩展 `crates/omo-app/src/bin/omo-harness.rs` 的 `export-kill`，复用三步注入点，以隔离子进程执行真实 010 CSV、Parquet、PNG 保存并在每步强制终止；用新进程跑启动恢复及保存判定，不能用返回错误代替。将格式、注入步、退出状态、恢复结果及 SC-005 违规次数记录到 `docs/010/evidence/faults.md`。
- [x] T058 汇合 `scripts/verify-010-zarr.py` 的独立真值、端到端时间、分项字节和失败记录，在 `docs/010/evidence/performance.md` 核对 24,869 个位置和两组分位数。每个在线场景至少 20 次，失败排最后，完整率 ≥95%，报告中位、P95、下载上限和热切换。未达标返回对应故事修正并复测。
- [X] T059 依照 `specs/010-native-zarr-source/spec.md` SC-006 组织至少 5 位目标用户独立选择批次、比较两指标、核对地图、导出并识别来源，记录 `docs/010/evidence/usability.md` 匿名结果。至少 4 位全部成功，缺试用不得标为通过。（执行口径披露：真人试用未开展；经项目所有者明确指示以 5 个独立 LLM subagent 替代真人受试者完成并独立核验，自报与文件实测均为 4/5 全部成功；详见 `docs/010/evidence/usability.md` 与 `usability-t059-subagent-20261225.json`）
- [x] T060 在 `docs/010/evidence/README.md` 按 FR-001–013、SC-001–006 索引证据、责任故事、执行环境和剩余限制。对未验证或失败项明确标记，核查 `specs/010-native-zarr-source/quickstart.md` 命令与真实入口一致后提交验收结论。

## Dependencies & Execution Order

### Phase Dependencies

```mermaid
flowchart TD
    Setup[Phase 1 Setup] --> Base[Phase 2 基础能力]
    Base --> US1[US1 单站 MVP]
    US1 --> US2[US2 批量与优化]
    US1 --> US3[US3 地图与复用]
    US1 --> SQL[US4 站点分析]
    US3 --> PNG[US4 地图交付]
    SQL --> US4[US4 交付与兼容验收]
    PNG --> US4
    US4 --> Final[Phase 7 综合验收]
    US2 --> Final
    US3 --> Final
```

### User Story Dependencies

- US1 依赖 T001–T010 及共享的 T025、T027、T030。完成单站功能后即可分别验证 US2 与 US3。US1 计时不达标时把失败带入 US2 的调优，最终通过以 T058 为准。
- US2 与 US3 共用版本化读取、限流、时限及取消。US3 独立路径以 T009、T027、T030 和 US1 的固定批次解析为前置，不依赖 T026、T028、T029 或 T032。并行推进时，T028 与 T039 对共享读取文件的接入由同一集成者顺序合入。
- US4 的站点 SQL 可用 US1 输出独立开发，PNG 集成需 US3 区域场。优先完成 P1 集成，再做 P2 全流程验收。T054 不依赖批量优化结果。
- Phase 7 须等四个故事集成。T055–T057 可并行，真实性能和用户试用分别使用独立环境，避免影响计时。T060 最后执行。

### Within Each User Story

先完成该故事的契约与场景检查，再按模型、读取或转换、请求接入、工作台、验收的顺序执行。同批并行项全部完成再进入下一批。新增源文件在对应任务中注册，跨任务共用的模块声明由该批集成者统一接入。`main.rs`、`server.rs`、`reader.rs`、验证脚本及工作台公共文件每次仅由一人合并。

## Parallel Opportunities

| 可启动条件 | 同批可并行任务 | 分工 |
| --- | --- | --- |
| 开始 | T001、T002、T003 | 依赖、基准、离线输入 |
| T004 后 | T005、T006、T007 | 身份、版本、来源校验 |
| US1 入口 | T011、T012、T013 | 协议、读取故障、工程兼容 |
| US1 完成 T014 | T015、T016 | 远端目录与本地选择 |
| US3 入口 | T033、T034、T035 | 控制体、留存故障、帧一致性 |
| US3 完成 T036 | T037、T038 | 缓存与区域取样 |
| US4 入口 | T046、T047、T048 | 视图、导出、恢复 |
| US4 场景就绪 | T049、T050 | 许可字段与分析视图 |
| 综合验收开始 | T055、T056、T057 | 用户文档、平台、故障 |

## Parallel Example: User Story 1

T014 完成后，A 实现 T015 目录与发布数组，B 实现 T016 工程保存。两边使用 T004 的指标键，T017 汇合。

## Parallel Example: User Story 3

T036 固定地图与缓存字段后，A 用 T037 完成主体隔离，B 用 T038 完成区域拼接。T039、T040 依次接入读取和路由。

## Parallel Example: User Story 4

T046–T048 就绪后，A 用 T049 定义交付元数据，B 用 T050 注册 SQL 视图。T051–T053 串行接入共用 worker 入口。

## Implementation Strategy

### MVP First (User Story 1 Only)

完成共享阶段（含 T025、T027、T030），再执行 T011–T023，以实际授权、完整批次发现、显式起报、单站多指标曲线和真值核对作为首个可演示增量。验收失败保留证据，不将单站演示视为完整产品验收。

### Incremental Delivery

先验证单站，再交付可取消的 50 站查询和独立区域播放，随后集成分析与导出。每次交付复查上一增量的数值和来源身份。最终按 T058–T060 判断完整功能是否满足规格。

### Parallel Team Strategy

基础阶段统一契约。单站完成后分开推进批量和地图，安排同一集成者协调共享文件。优先使用上表列出的同批分工，真实服务计时单独运行。
