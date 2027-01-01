# 010 · worker 与 Google 存储契约

[数据模型](../data-model.md) · [工作台契约](workbench.md)。下列为实施目标，沿用 [v1 信封](../../../crates/omo-protocol/src/messages.rs)和现有发送顺序，未实现前不可视作已支持。

## 请求与响应

沿用长度前缀 JSON，`v=1`，每帧带 `worker_generation, job_id, request_id, kind, body`。`hello` 和已验证引导成功后才接受请求。`ready` 增加可选能力 `zarr_statistics`，旧 worker 缺失时只禁用该来源。能力表示读取能力，登录状态需按需确认。单任务槽保持，心跳、进度和中断不排在数据读取之后。以下为新增或增量字段，原有请求未带 Zarr 字段时维持原义。

目录 `layout.kind=zarr_statistics` 的 `layout.base` 固定为 `gs://weathernext_3_0_0_statistics/zarr/predictions.zarr`。两条非默认 `entry_id` 为 `wn3_zarr.res_0p1`、`wn3_zarr.res_0p05`，`zarr_layout.group` 与之对应。当地目录的单变量字段用真实默认展示项 `temperature_2m_mean` 或 `station_head_temperature_2m_mean`，单位 K。显式请求必须指定指标。worker 按内置目录匹配 ID、版本、布局和组，不接受调用者替换存储地址。

`zarr_discover` 请求体示例，首次只传 `entry_id` 即列出可用指标和候选批次，附带下列选择时返回就绪评估。

```json
{
  "entry_id": "wn3_zarr.res_0p1",
  "run": {"reference_time_utc":"2026-12-22T00:00:00Z"},
  "window": {"start_h":1,"end_h":360},
  "metrics": [
    {"variable":"temperature_2m","statistic":"mean"},
    {"variable":"wind_speed_100m","statistic":"p90"}
  ]
}
```

| kind | 请求体约束 | 成功结果 |
| --- | --- | --- |
| `zarr_discover`（新增） | `entry_id` 必填。`run,window,metrics` 同有或同无。`run` 也可为 `latest_complete`。可选 `cursor` 只能用于同一选择和目录版本。 | `entry_id, group, catalog_version, metrics, runs, next_cursor, checked_at_utc`。每页最多 64 个批次，按起报降序，末页游标为空。附选择返回 `readiness, skipped`。最新完整搜索跨页。 |
| `catalog_check`、`resolve_run` | 对新布局附 `zarr_selection={metrics,window,run}`，既有 run 字段须与选择一致。 | 沿用 `Readiness` 或 `ForecastRun`；成功解析时增加 `run_ref, skipped`，只在当前授权代号和代际有效。候选在读取时再核验具体范围。 |
| `series` | 保留 `SeriesRequest` 的站点引用与摘要、目录、起报、窗口、最大距离、结果 ID 和限制，增加 `zarr={metrics,run_ref?}`。未传引用时本次解析。 | 保留 `SeriesResultBody`，`plan=zarr_statistics`，`effective_window` 与请求相同，另带 `zarr={run_ref,selection_id,metrics,manifest_id,skipped}`。`matches_ref` 含站点诊断。 |
| `map_load_field` | 沿用 `LoadFieldRequest`，增加 `zarr={metrics,active_array,run_ref?,window}`。`valid_time_utc` 必须属于请求窗口，禁止 `force_data_run`。 | 原 `LoadFieldResult` 加同一 `zarr` 结果字段，`source_layout=zarr_statistics`，`object_version=manifest_id`，无回退。`map_render_tiles`、`map_inspect` 按当前 `field_id` 读取。 |
| `source_register`、`block_acquire`、`source_export_arrow` | 沿用 `ZarrChunk`。原始来源须同时满足固定 `store_url`、`variable` 为原始数组名、`selector={kind:wn3_statistics,group,reference_time_utc,lead_h,run_ref}`。 | 注册、块读取、区域读取和计算导出统一按已解析来源分派，验证实际取样范围。返回原 `SourceDescriptor`、`NumericBlockRef` 或 `ResultRef`，`native_numeric`。禁止把对象版本当 Icechunk 快照。 |
| `zarr_cache`（新增） | `action` 取 `status`、`configure`、`clear`。配置必须带 `enabled` 布尔值和 `capacity_bytes` 非负整数。仅当前授权主体可操作其数据。 | `enabled,capacity_bytes,used_bytes,disk_bytes,cache_epoch,last_checked_at,retention_allowed`。关闭持久化同时清除本主体磁盘留存。清理等待在途请求取消后执行。 |
| `sql_session`、`export` | 从当前受权的结果登记表解析结果和指标。检查代际、路径归属及版本，禁止信任调用者提交的来源说明。 | 按[工作台契约](workbench.md)返回视图列表或提交结果。 |

请求携带 `run_ref` 时，原 run 字段必须使用引用对应的实际起报，不接受 `latest_complete` 或不一致的起报；校验入口、指标子集、窗口、授权代号及代际。站点、区域、帧各按具体请求派生 `selection_id`，只用于结果和预览身份。引用失效或派生范围不完整时拒绝，不重新解析 latest。来源清单摘要不作为重叠取样同源判断，按[对象版本规则](../data-model.md#3-版本与缓存)校验。

既有 Icechunk 的 HTTPS 或 STAC 选择器保留原校验和 `icechunk` 能力检查。任何其他 `gs://`、不匹配的选择器或混入认证字段均拒绝。大结果走代际 Arrow IPC。地图使用代际 arena 上的数值块，沿用已有受控 loopback 条件。控制帧仅携带引用、状态及有界摘要。完整来源清单随 worker 结果保管，导出时展开。

## 读取与错误

1. 先检查网络模式、httpfs 能力、登录和目标权限。固定 Google OAuth、UserInfo 与 `storage.googleapis.com` HTTPS 主机，禁止重定向携带凭据。对象名由已验证数组、组和数字坐标生成，按 GCS 对象键整体编码。拒绝外部 URL、路径穿越和非预期 codec。对元数据、坐标和解码后的尺寸预先做上限及整数溢出检查。
2. 预检匹配站点数 × 指标数 × 时效数、区域格点和内存。按元数据识别索引位置与长度，读取并校验 CRC32C。分片只允许单个有界 Range。要求 `206`，`Content-Range` 起止与对象总长正确，响应体长度完全一致，禁用透明转码。对后缀先由总长求绝对范围。版本、偏移或长度异常以及 `200` 整片回包均立即中止，不写缓存。已验证缺测走空值，404 不能直接填空。
3. 单任务初始最多 6 个在途远端请求，最大 8 个，按同一来源共享。429 时减半至至少 1，等待 `Retry-After`，没有提示时用 0.5 秒起的指数退避和抖动。连续 8 个成功请求后增加 1。仅对临时连接故障、429 和 500/502/503/504 最多重试 3 次。总时限默认 120 秒，退避与请求均受剩余时限约束。每次调度、等待、解码及发布前检查取消。参数是待测初值，不放宽验收目标。
4. `progress` 沿用阶段，追加可选 `zarr_state` 和 `retry_after_ms`。`scan_metrics` 记录 `index_bytes, payload_bytes, metadata_bytes, validation_bytes, extra_bytes, attempts, retries, unique_blocks, reused_blocks, elapsed_ms`。索引与预报响应体按实际读取累计，含失败和重试，无法分类的任务响应保守计入 payload。`extra_bytes` 属于 payload 子集，不重复相加。目录与坐标准备、身份和版本检查分列，禁止将分片索引记为核验流量。

沿用 `failed` 的 `request_id,kind,message`，`kind` 为 [FailKind](../../../crates/omo-protocol/src/state.rs)，下表为分类和稳定 detail。只给脱敏提示，不透传请求头、凭据文件内容或远端错误正文。

| 条件 | 分类和动作 |
| --- | --- |
| 凭据缺失、刷新失败、403、无法核验主体、离线无有效本地数据 | `Capability`，分别为 `login_required`、`reauth_required`、`access_denied`、`identity_unverified`、`remote_unavailable`。401 最多单次同步刷新，确认同一主体后重放。`identity_unverified` 仅允许诊断，不读取预报对象或交付结果；同一已核验会话的断网例外见数据模型。403 不自动换源。 |
| 闭区间或指标非法、格网不符、超预算 | `InvalidArgument`、`VariableMissing`、`GridMismatch`、`BudgetExceeded`，给出可用范围或缩减建议。 |
| 选定批次不完整、无完整候选、时次缺失 | `RunIncomplete`、`NoCompleteRun`、`ValidTimeUnavailable`。不自动缩短。 |
| 412、版本不一致、损坏、超时 | `SourceChanged`、`Query`（`corrupt_range` 或 `decode_error`）、`Timeout`。新请求重新解析。临时故障重试耗尽且未到时限用 `Query` 的 `retry_exhausted`。 |
| `interrupt` 指定目标请求 | 响应 `Cancelled`，按原流程中断、最多 10 秒排空、必要时终止并重新引导。旧请求不得发布结果或回填已清除缓存。 |
