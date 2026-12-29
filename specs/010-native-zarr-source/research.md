# 010 · Phase 0 研究决策

依据 [规格](spec.md)、[已有资料](../../docs/spikes/wn3-zarr-sources.md)和[三轮实测](../../docs/spikes/wn3-zarr/README.md)。下列是设计选择。只有引用原型的数值经过实测，尚无产品延迟或跨平台通过结论。

## R1 · 读取边界与依赖（FR-001、003、013）

**Decision** 采用 `omo-worker/src/zarr/` 内部模块，按需启动。用 zarrs 0.23.14 处理元数据、索引和编解码，经 `ReadableStorageTraits` 对接现有 ureq 客户端。限定固定桶和前缀。`omo-engine` 只接收已验证的行与规则网格，使用已有 Arrow、DuckDB、地图和导出能力。

**Rationale** [原型依赖](../../docs/spikes/wn3-zarr/Cargo.toml)验证了 zarrs 同步读取。现有 [worker](../../crates/omo-worker/Cargo.toml) 已有 ureq 与 SQLite。[边界检查](../../scripts/check-boundaries.sh)约束核心、host、engine 和 app。使用专用的有限阻塞线程，不占用心跳或控制帧线程。ureq 替换原型 reqwest 后的范围行为及编译兼容性需单独验证。

**Alternatives considered** 社区扩展缺少此工作流所需的分块控制。独立 DuckDB 扩展会增加签名、平台和引导成本。新增核心 crate 会扩大边界治理范围。现阶段只有 worker 消费远端数据。

## R2 · 产品与发布状态（FR-003–006）

**Decision** `omo-catalog/1` 按分辨率各设一个非默认入口。读取合并元数据和实际坐标，按组展示有单位、四个指定维度且可解码的统计数组。解析末尾的统计量后缀，保留 `station_head_`。以实际 `init_time`、`lead_time`、`is_processed`、`max_lead_hours` 及选中指标的发布证据联合判定。只对已知不完整候选向前搜索，访问失败不能解释成未发布。

**Rationale** [Google 数据布局](https://developers.google.com/weathernext/guides/gcs)与[参考取样](../../docs/spikes/wn3-zarr/oracle.py)表明起报轴可预分配。单有坐标、目录、标记或 HTTP 成功均不能保证所有所选数组完整。通过目标对象索引确认可读性，发布标记有效且索引明确为空时按填充值规则处理。无法确认的对象缺失按不可用处理。

**Alternatives considered** 按当前时间推算批次、硬编码变量清单、跨分辨率共用就绪状态都会隐去产品差异。逐个枚举全年历史对象会扩大启动成本。

## R3 · 授权、离线与条款（FR-002、009、012）

**Decision** 首期桌面选择用户型 Google Application Default Credentials（ADC）。只在 worker 读取本机受信配置，支持本地 `authorized_user`，使用固定 Google OAuth 端点换取短期令牌。拒绝工程提供凭据路径、自定义令牌端点及不支持的凭据类型。用同一令牌请求 Google OpenID UserInfo 的 `sub`，以发行者和 `sub` 的摘要隔离账号。无法核验稳定主体时只做登录及访问状态诊断，拒绝读数、复用、SQL 和导出；同一已核验会话断网仅按[数据模型](data-model.md)限定的有效期使用本地数据。换号或失权立即撤销旧视图和读取资格。错误按[接口契约](contracts/worker.md)分类。

**Rationale** [ADC 搜索规则](https://docs.cloud.google.com/docs/authentication/application-default-credentials)、[用户授权](https://docs.cloud.google.com/sdk/gcloud/reference/auth/application-default/login)与[OpenID Connect](https://developers.google.com/identity/openid-connect)区分命令行账号和应用凭据。用户身份与该桶的读取权限必须分别验证。原型用的 CLI 登录不能证明 ADC 可用。开发时验证刷新、账号切换和 scope 受限情形。

[许可说明](https://developers.google.com/weathernext/guides/disclaimers)按有效时间划分。有效时间距今至少一小时适用 CC BY 4.0，其余遵循 [2026-09-03 实时条款 §§2–5](https://storage.googleapis.com/weathernext-public/terms-of-use.pdf)。内部使用、对外共享和授权终止的要求各有区别。裁切和着色本身不授予自由分享权。选择私有、显式开启的留存，按覆盖的全部时次判断，包括所下载但未展示的小时。授权终止时清理受影响缓存并提示用户处置其控制的外部副本。产品只作本地导出，不自动分发。

**Alternatives considered** 每次启动 gcloud 获取令牌有进程与账号耦合。邮件地址或路径不能可靠标识用户。无限期离线可用无法满足撤权要求。

## R4 · 范围与版本（FR-006、008–010）

**Decision** 首次访问分片时读取索引及响应的 `x-goog-generation`，缺少可用版本则先取对象元数据并重新条件读取索引。后续范围用 `ifGenerationMatch` 绑定当前版本。索引与数据、元数据和坐标均有独立版本记录。复用磁盘记录前在线验证身份和对象版本。一次任务中检测变化即报 `SourceChanged`，新任务才可重新解析。

**Rationale** [GCS 对象读取](https://docs.cloud.google.com/storage/docs/json_api/v1/objects/get)、[条件请求](https://docs.cloud.google.com/storage/docs/request-preconditions)与[转码行为](https://docs.cloud.google.com/storage/docs/transcoding)要求对范围响应独立校验。`generation` 只标识一个对象。导出的版本清单用于核查实际来源，不能声称获得了全桶原子快照。

**Alternatives considered** 对每个数据块额外探测会增加往返。仅用起报时间或根元数据版本无法识别单个分片被替换。跳过范围校验可能下载完整对象。

## R5 · 批量与性能（FR-007–010）

**Decision** 批量先按内块去重。用 [ArrayShardedReadableExt](https://docs.rs/zarrs/0.23.14/zarrs/array/trait.ArrayShardedReadableExt.html) 的 `subchunk_byte_range` 和按版本绑定的索引缓存计划读取。在同一对象内合并连续区间，再由本次读取的只读范围视图提供给 zarrs 解码，禁止隐式二次联网。先合并零间隙范围，限 4 MiB，超出则拆分；对非零间隙仅在区域实验中测试，稀疏站点不跨间隙。按实际形状处理边缘内块。内存复用已解码值，SQLite WAL 持久化经校验的压缩内块和索引，独立于 Web 瓦片缓存。

**Rationale** [逐次记录](../../docs/spikes/wn3-zarr/measurements.jsonl)显示 50 站命中 32 个内块和 16 份索引，3 轮共 5 次重试。中位数 10.719 秒超过 8 秒，单站 360 小时 4.413 秒超过 4 秒。先减少往返，再约束突发流量。用同样请求顺序和独立样本对照 4、6、8 并发及合并开关，同时观察耗时、重试、额外字节、内存和完整率。性能改动仅在数值和流量均合格时接受。

**Alternatives considered** 整分片缓存导致稀疏读放大。站点外接框会浪费分散站点间的数据。固定高并发下单轮最快值无法解释长尾。原型内存计时也不能证明真实地图达到 100 ms。

## R6 · 工作台兼容（FR-001、004–007、011–013）

**Decision** 站点保持[九列](../../crates/omo-engine/src/series/schema.rs)。Google 原始来源的 `variable` 使用原数组名，对应指标字典在附加视图 `station_series_stats` 中展开。保留 `series`、`sql_session`、`map_load_field` 和 [ZarrChunk](../../crates/omo-protocol/src/data_source.rs)；固定原始来源与显式选择器共同决定分派。表格和 PNG 在现有来源说明中追加 `zarr` 字段。

**Rationale** [站点去重](../../crates/omo-engine/src/series/mod.rs)只认识站点、变量与有效时间。只写物理量会让分位数冲突。现有 [Icechunk 解析](../../crates/omo-engine/src/icechunk.rs)与 [worker](../../crates/omo-worker/src/main.rs) 的注册、获取、区域导出和计算均须分离原生入口。地图沿用既有加载与检查路径，按同一修订号提交时间和图像。

**Alternatives considered** 直接增列会改变旧查询的 `SELECT *`，只在指标汇总里附一个统计量又无法逐行识别。放宽 Icechunk 的匿名 HTTPS 约束会混淆授权域。采用新的来源入口和独立指标字典，旧工程维持原义。

授权、分块、版本、输出以及兼容方案均已确定。余下风险是产品实测与依赖验证，验收方法见 [quickstart.md](quickstart.md)。
