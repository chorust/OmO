# 010 · 数据模型

[规格](spec.md) · [设计依据](research.md) · [控制协议](contracts/worker.md) · [工作台与交付](contracts/workbench.md)

## 1. 产品、批次、选择

| 实体 | 字段与关系 | 校验 |
| --- | --- | --- |
| ZarrLayout | `entry_id, layout.kind=zarr_statistics, layout.base, zarr_layout.group, grid, attribution` | 一个入口一个组。固定根 `gs://weathernext_3_0_0_statistics/zarr/predictions.zarr`，组只允许 `res_0p1` 或 `res_0p05`。非默认，不带其他布局。 |
| GroupCatalog | `entry_id, catalog_version, metadata_generation, coordinates, metrics[], runs[], checked_at_utc` | `catalog_version` 是本地目录版本。远端元数据、坐标和发布标志分别记录对象版本。经纬度有限、单调，源经度按 360° 循环。按元数据单位解码时间。 |
| Metric | `group, array_name, variable, statistic, source_unit, display_unit, conversion, dimensions, shape, shard_shape, inner_shape, codecs, fill_value` | 主键 `(group,array_name)`，与 `(group,variable,statistic)` 一一对应。只认终止后缀 `mean,p10,p25,p50,p75,p90` 和真实存在的数组。维度按名称匹配起报、时效、纬度、经度。排除辅助数组、无单位与不可解码项，返回原因。 |
| Run | `group, init_index, reference_time_utc, is_processed, max_lead_hours, lead_coordinates, status, reason` | 起报对应唯一实际坐标。有效时间为起报加实际时效。仅在有发布证据且时效存在时开放。0.05° 的站点温度保留 `station_head_temperature_2m` 名称。 |
| Selection | `entry_id, group, metrics[], run, window, max_distance_m, stations_sha256` 或 `bbox, active_metric, lead_h` | 一个组，指标列表非空、无重复，地图激活项属于所选集合。闭区间 `1 ≤ start_h ≤ end_h ≤ max_lead_hours`，所需时效全部有坐标。选择方式与实际起报分存。 |
| ResolvedRun | `run_ref, entry_id, group, metrics[], window, resolved_run, skipped[], metadata_versions, access_epoch, worker_generation` | worker 内不可变的批次引用，不含站点、区域、活动指标或帧。绑定目录入口、指标集合和解析窗口；派生请求可取子窗口及其中指标，不得扩大。从新会话、换号、改选批次或显式刷新重新解析。 |
| ReadSelection | `selection_id, run_ref, normalized_request` | 绑定本次具体读取：站点快照、距离与请求窗口，或区域、活动指标与单个有效时次。派生请求生成各自的 `selection_id`，不能用它代替 `run_ref`。 |

就绪判定按组读取发布数组，先筛掉预留的未来起报与未发布记录。对 `latest_complete` 按 UTC 从新到旧，逐个检查所选指标、目标时效和已知目标范围所需分片，返回跳过原因。仅目录解析时结果是候选，读取前须验证具体范围及索引。绑定 `run_ref` 后，派生请求只核验原起报和自身范围，不再求 latest；新增范围不完整报 `RunIncomplete`。其他批次发布导致发布数组变化时，只重验原起报的坐标与发布条件，不替换起报。显式选择不回退。未绑定引用时，仅遇到确定的发布缺口才跳过候选；权限、限流、超时、损坏和版本冲突终止本次任务。无完整候选报 `NoCompleteRun`。已发布且有效索引明确表示填充的内块属于缺测，不构成批次缺口。

## 2. 位置与结果

- **StationMatch** 以站点快照摘要和站点 ID 标识，存请求坐标、实际源索引、格点坐标、距离与未匹配原因。按原坐标轴最小绝对差取最近点，经度使用周期差，等距取最小源纬度索引再取最小源经度索引。实际经度输出到 `[-180,180)`。沿用已有球面距离与上限，刚好等于上限时匹配。无效与超距站不产生数值行。
- **StationSeries** 同一结果中键为 `(station_id,array_name,valid_time)`，逐站保留同格点记录。使用实际数组名作为稳定九列中的 `variable`。原始浮点值无损扩宽，确认填充值或 NaN 映射为空，非法无限值拒绝。只在展示层转换单位。明细见[输出契约](contracts/workbench.md)。
- **RegionalField** 包含 `field_id, active_metric, reference_time_utc, valid_time_utc, bbox, grid, manifest_id, stats, revision`。`MapBbox` 按南北闭区间和一或两个经度段定位，跨日界线从西界起循环排列，接缝去重。源取样与显示方向分开，显示北向上。原始数值使用 `native_numeric` 与恒等解码，缺测格点透明，全部缺测时显示无数据并隐藏范围。
- **Preview** 复用 `PreviewKey`、`MapPreviewKey`，将选择摘要、已解析起报、授权代号、版本清单摘要与当前请求关联。选择摘要包含有序指标、组、站点快照或区域、时效及转换。结果提交同时比较文档、修订号、代际、任务和请求。仅图层或配色改变可复用原始数值；不能复用旧画面标签。

## 3. 版本与缓存

| 实体 | 标识与内容 | 生命周期 |
| --- | --- | --- |
| AccessContext | `principal_hash, access_epoch, expires_at, last_authorized_at, retention_allowed` | 由 worker 持有。令牌仅在内存。须先核验稳定主体与桶权限才建立可读上下文；主体无法核验只允许访问状态诊断。身份变更、失权或清理使旧代号失效。 |
| ObjectVersion | `bucket, key, generation, size` | generation 为非空十进制字符串，防止大整数精度丢失。索引和数据范围必须指向同一对象版本。 |
| VersionManifest | `manifest_id, group, reference_time_utc, objects[], metrics[], checked_at_utc` | 对按键排序的对象版本列表、组和起报做规范 JSON 摘要得到 ID。包含实际使用的元数据、坐标、发布标志和数据分片。核验时间另记，不参与版本身份。 |
| InnerBlock | `principal_hash, ObjectVersion, metadata_digest, array_name, inner_indices, offset, length, checksum, last_used` | 同一块可服务多个站、时次和视图。仅对同一对象同一版本共享索引。摘要覆盖缓存字节，不能代替源校验。磁盘只保留校验完整的压缩内容与定位信息。 |
| CachePolicy | `enabled, capacity_bytes, used_bytes, last_checked_at, cache_epoch` | 用户本机设置，默认关闭跨会话保存。开启须容量为正。以有效负载和索引字节计费，另报文件实际占用。按最近最少使用释放，超大项直接跳过。 |
| Delivery | `result_id 或 field_id, manifest_id, selection, coverage, conversions, attribution, data_hash, state` | 交付记录绑定不可变来源。导出从提交时的已接收快照产生，不跟随后续操作。 |

`manifest_id` 只标识单次结果的完整来源清单，不是跨视图相等条件。比较重叠值时，要求同组、起报、原数组、源格点和时效索引，以及该取样所用的解码元数据、坐标对象版本与对应数据分片的 `(bucket,key,generation)` 一致。发布标志是就绪证据，不参与数值同源比较；两清单中的非重叠对象不要求相同。同键分片 generation 变化使旧索引和内块失效，不得复用或拼接。

磁盘采用 `data_dir/cache/zarr.sqlite`，用户私有目录和文件，事务内写入与淘汰。索引键为授权主体、对象版本和元数据摘要，块键再加内部索引。命中后先核验授权、版本及本地摘要。在线版本已变则旧项失效；任务中途变化则丢弃本任务未发布数据，禁止拼接。清空提升 `cache_epoch`，丢弃旧写入，解除驻留并清理磁盘记录，不触及用户工程和独立导出。配额对有效载荷和索引计费，`disk_bytes` 单列主文件及 WAL 实际占用，清除不保证立即缩小文件。磁盘不足回收后仍失败时显示未留存，允许当前受预算约束的内存查询完成。

## 4. 状态与恢复

- 授权从未登录到已认证，再到桶访问已核验。过期只刷新一次并核对同一主体。拒绝或换号立即取消请求、解除 SQL 视图、撤下受限预览、释放引用并禁止再导出。已知终止清理该主体受限缓存。断网仅在本会话主体、令牌、授权和核验有效期均有效时查看已核验的完整本地版本，截止取令牌到期和最近成功核验后 5 分钟的较早者。标明上次核验时间。重启须重新在线核验。
- 任务遵循 `queued → planning → reading → writing → received`。暂时限流进入可取消等待，恢复后继续当前版本。失败、取消和代际变化是终态。普通失败保留旧结果并标过期，撤权优先于保留。`edited`、`draft_staged` 与 `received` 均不等于 `saved`。
- 播放只在帧和时间同时就绪时推进。未就绪保留上一帧与旧时间并提示加载，暂停或跳转撤销待提交帧。导出按 `writing → committing → saved`，仅来源说明原子重命名后成功。重启扫描识别未提交文件。
