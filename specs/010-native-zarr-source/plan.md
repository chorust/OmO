# Implementation Plan: 原生 Zarr 数据源与 WeatherNext 3 查询性能优化

**Branch**: `main`（Spec Kit BRANCH 为 `010-native-zarr-source`） | **Date**: 2026-12-23 | **Spec**: [spec.md](spec.md)

**Input**: `specs/010-native-zarr-source/spec.md`

## Summary

在现有受监管 worker 内新增只读 WeatherNext 3 Statistics 数据源。一个批次解析结果供多指标站点查询、区域场与时间轴使用。按实际所选格点和时次读内块，跨视图共享同一版本。保留 OM、Icechunk、SQL 和导出行为。性能优化与功能交付按同一组 SC-001–006 验收。

## Technical Context

- **Language/Version**：Rust 1.100.0，edition 2024，workspace MSRV 1.97，所有交付构建使用 `--locked`。
- **Primary Dependencies**：保持 NSH 0.7.2、DuckDB v2.0.0、duckdb-rs 1.20000.1、duckomo 0.4.0、可选 duckice 0.3.2 与 Arrow 60.0.0。worker 采用 zarrs 0.23.14，开启 sharding、crc32c、blosc、zstd，关闭非必要默认特性。复用 worker 已有 ureq 3.5、rusqlite 0.37、sha2。依赖组合须经锁文件及三平台构建验证。
- **Storage**：固定 Google 桶只读。内存数值、可选私有压缩缓存、代际 Arrow 文件和数值区域分离。工程、草稿及来源说明不含认证材料。
- **Testing**：本地可控数据与故障注入、独立数值对照、真实桌面计时、旧工程回归及目标用户试用。见 [quickstart.md](quickstart.md)。
- **Target Platform**：参考机 lizhan-spark，Linux ARM64。另覆盖 Linux x86_64、macOS 14+ ARM64，Intel Mac 仅构建测试。DuckIce 真实对照限已有锁产物的平台。
- **Project Type**：原生桌面工作台及无界面子进程。
- **Performance Goals**：目录就绪时 48 h、360 h、50 站、区域首图分别 ≤2、4、8、4 秒（中位数），每次下载分别 ≤0.30、2、8、2 MB。首次 48 h ≤6 秒，48 次热切换至少 46 次 ≤100 ms。其他热查询报告时延，只以已覆盖数据零重复下载为门槛。成功率及测量边界按规格执行。
- **Constraints**：单任务槽，网络只在 worker，受限数据按授权和版本隔离。现有交互上限 100,000 行、64 MiB，见 `crates/omo-engine/src/limits.rs`。区域和下载另做预算，不以截断结果通过验收。
- **Scale/Scope**：0.1° 和 0.05° 分组，单任务单分辨率、一个起报、多个指标，时效从 1 h 到已发布上限。支持点、稀疏站集和区域。无通用地址输入、跨网格重采样或远程 SQL 扫描。

## Constitution Check

依据[宪章 2.0.0](../../.specify/memory/constitution.md)。下表为设计审查，运行证据由实施验收提供。

| 原则 | Phase 0 前的约束及判断 | Phase 1 复核 |
| --- | --- | --- |
| I 核心边界 | 通过。读取器与外网留在 worker，核心无 UI，host 无 NSH，app 无直接网络客户端或 DuckDB。 | 通过。认证、范围读取、解码和持久化只在 worker，协议无网络类型。 |
| II 界面 | 通过。保持 NSH 和现有地图运行时。 | 通过。复用地图与现有数值块，不启用新 CEF 路径，不修改图形运行时门槛。 |
| III 引导 | 通过。保留逐连接校验、锁定和能力探针。 | 通过。无新增扩展，httpfs 缺失拒绝远程查询，Google 与 DuckIce 权限独立。 |
| IV 生命周期 | 通过。保留单任务、代际隔离、取消和原子导出。 | 通过。控制帧走 v1，表格走 ResultRef，地图走 NumericBlockRef。按修订和授权代号拒收旧响应，侧车最后提交。 |
| V 报告与结果 | 通过。保留九列站点结果。 | 通过。扩展视图单独注册，不引入报告脚本或运行时。 |
| VI 证据 | 通过。原型仅作输入。 | 通过。验收按 SC-001–006 分开记录原型、离线测试、在线产品与用户试用。未运行不得标为通过。 |
| VII 仓库 | 通过。仅使用本仓库和已发布依赖。 | 通过。无需改写邻仓或同步外部工作树。 |

设计前后均无宪章例外。实施时按 §Development Workflow 执行锁定构建、依赖边界、引导和各平台 CI。保留原有引导、协议帧、故障恢复和取消回归；V3 必须覆盖 010 站点和地图导出的逐提交步骤进程终止与重启恢复，不能以返回错误或原型代替。

## Project Structure

### Documentation (this feature)

```text
specs/010-native-zarr-source/
├── spec.md
├── checklists/requirements.md
├── plan.md
├── research.md
├── data-model.md
├── contracts/
│   ├── worker.md
│   └── workbench.md
└── quickstart.md
```

### Source Code (repository root)

下图标明计划修改的现有位置及新增模块。未在设计阶段创建生产文件。

```text
catalog/products.json                         两个独立组入口
crates/
├── omo-protocol/src/                         series.rs、map.rs、data_source.rs、export.rs 与新增 zarr.rs
├── omo-worker/src/
│   ├── server.rs、main.rs                     请求路由、取消、已接收结果登记
│   └── zarr/                                 新增认证、目录、读取、分块规划和缓存
├── omo-engine/src/                           series/、query.rs、map/、export.rs、source/
├── omo-project/src/                          doc.rs、preview_key.rs、map.rs
└── omo-app/src/
    ├── host/                                 series_host.rs、map_host.rs、supervisor.rs
    └── ui/                                   series_panel.rs、map_view/、tasks_view.rs、workspace.rs
docs/spikes/wn3-zarr/                         现有独立基准，非生产依赖
scripts/omo_worker_client.py                   复用 v1 引导与验证工具
```

**Structure Decision**：在 worker 内按数据源隔离 I/O，以既有 `EngineBackend` 承接生命周期。engine 提供可共享的纯数值转换、站点行组装与现有分析能力。保留 `DataSourceSpec::ZarrChunk`，按固定根地址加明确的产品选择器分派。旧 HTTPS/STAC 仍走 `IcechunkZarrSlice`。注册、取块、区域数值导出和计算图导出统一使用相同的来源判定。复用已有导出事务和工程格式。

## Phase 0 · 已解决的设计问题

- [R1–R2](research.md) 确定模块位置、编解码依赖、目录入口、分组发布判定和时效规则。
- [R3–R5](research.md) 确定用户型 ADC、授权到期与离线限制、对象条件请求、稀疏站点批量读取和缓存。跨会话仅在授权、版本、身份及留存策略均允许时复用。
- [R6](research.md) 保留九列语义，以真实数组名区分各指标，新增可独立筛选物理量与统计量的视图。工程、预览、地图及来源说明共同绑定同一批次。

## Phase 1 · 设计与验收路径

- **共享前置**（FR-010）。单站、批量与地图共用限流、退避、任务期限、取消和迟到结果隔离；先完成 T025、T027、T030，再接入故事路径。批量去重、范围合并与并发调优不阻塞地图的独立验收。

1. **目录与单站**（US1，FR-001–006）。先锁定[数据模型](data-model.md)和[请求契约](contracts/worker.md)。按组读实际坐标与状态数组，返回固定批次的 `run_ref`，为各具体读取生成 `selection_id`。单站与批量使用同一取样规则，单点先完成首尾时效、两分辨率与独立真值对照。
2. **批量与优化**（US2，FR-005、008–010）。从站点集合生成唯一内块请求，按分片定位和合并。分批解码并散发到站点，避免持有所有站点外接区域。每批按实际形状估算解码字节，初始共享内存缓存上限 128 MiB，单次工作集上限 256 MiB，超限分批或返回预算错误。对比无合并与连续范围合并、4/6/8 并发。先检验数值与传输上限，再选成功率达标且中位耗时最低的设置，同等表现取较小并发。
3. **地图与持久化**（US3，FR-007–010）。复用同一块键，按时间轴取区域场，跨小时仅调取缺失块。缓存命中不经过远端值读取。以实际画面呈现计时，先测完全就绪再测跨界加载。单任务槽内按当前选择供给下一帧，后台准备不得阻塞用户中断。测试撤权、版本变化、容量不足、清空与迟到回填。
4. **分析、交付与兼容**（US4，FR-011–013）。按[工作台契约](contracts/workbench.md)绑定授权范围内的站点结果和指标字典，验证 SQL、表格和地图来源说明。保存和重开工程后重建有效选择，不复用旧任务句柄。回归没有 Google 凭据的 OM 和 Icechunk 工程。

各路径共享协议、权限和故障处理。验证顺序与期望见 [quickstart.md](quickstart.md)。[实测基准](../../docs/spikes/wn3-zarr/README.md)尚未覆盖正式引导、续期、对象版本保护、重启复用和真实呈现。单站 15 天及 50 站中位耗时仍高于目标，若未通过需保留失败证据和瓶颈拆分，不下调预算。本计划至 Phase 1 设计结束。
