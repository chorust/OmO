# 010 · 工作台、工程、SQL 与导出契约

## 来源与交互

- Sources 独立显示 Google WeatherNext 3 Statistics、OM、Icechunk。Google 访问检查按需触发，缺授权仅影响 Google。区分未登录、过期、拒绝、无法核验主体、网络不可用及已核验，保留选择和重新授权指引。失权或切换账号撤下地图、曲线、表格和 SQL 视图，并阻止新导出，不能以过期标识替代撤下。
- Series 先选择组和批次模式，再选指标列表与闭时效窗口。展示实际起报 UTC、最大时效、跳过原因、变量、统计量及单位。显式批次超限只提供用户主动缩短选项。相同物理量的不同统计量可共存。图例按站点、指标、单位区分，不同量纲分轴或分图。超出显示上限提供筛选，完整结果仍可分页和分析。
- Tasks 显示读取、限流等待、重试、取消、已接收与保存状态。拒绝或失败给可操作提示。结果页分开列出未匹配和缺测；截断带范围，禁止把截断预览导出为完整结果。
- Series 与 Map 共享当前选择的 `run_ref`，向 worker 发送实际起报；改站点、区域、活动指标或时次不重新解析 latest。Map 播放、暂停、单步、跳转均以 UTC 时次为准。保留当前和下一帧的有界数值引用，按可见区域重用已读小时。待加载时保留仍获授权的旧图、旧时间和等待徽标。仅在画面与时间标签在同一修订下提交后记切换完成。地图读数使用原格点值，配色仅影响呈现。
- 缓存设置显示是否允许留存、逻辑配额与用量、主文件及 WAL 实际占用、核验时间及清除操作，默认仅会话内。离线标明实际版本和上次核验时间，禁用最新批次确认。

## 工程兼容

保留 `omo-project/1` 与 `catalog_selection`。给 `ProjectDoc` 增加可省略的 `zarr_selection`，与现有 `window`、`max_distance_m`、`map` 配合。示例为增量片段。

```json
{
  "zarr_selection": {
    "group":"res_0p1",
    "run":"latest_complete",
    "metrics":[{"variable":"temperature_2m","statistic":"mean"},{"variable":"temperature_2m","statistic":"p90"}],
    "active_array":"temperature_2m_mean"
  }
}
```

显式起报使用 `{"reference_time_utc":"2026-12-22T00:00:00Z"}`。旧工程字段缺失时原样运行。若新入口缺选择、组与目录冲突或指标下架，保留输入并提示重新选择。恢复 latest 时重新解析，显示本次实际起报。工程与草稿不保存短期选择句柄、结果路径、授权信息或用户缓存。更换为其他来源后移除新增字段。

## 站点 SQL 与绘图

`sql_session` 继续注册 `stations` 与 `station_series`。九列顺序沿用 [schema.rs](../../../crates/omo-engine/src/series/schema.rs)。`station_id, variable, valid_time, value, grid_lat, grid_lon, distance_m, source_object, object_version` 分别保留站点 ID、原数组名、UTC 时间、源单位数值或 NULL、实际格点、距离及对应对象与 generation。空值也保留对象身份。`source_object` 只用无凭据的规范对象名。原有 OM 与 Icechunk 值不改名。

仅在当前 Zarr 结果上注册 `station_series_stats`，包含上述九列并追加 `physical_variable, statistic, source_unit, resolution_group, init_time_utc, lead_h`。用已接收结果的指标字典按原数组名一对一展开。不得猜测其他来源的统计量。替换结果前撤下旧扩展视图，主视图和指标字典一起更新。换号、失权、撤下来源或代际失效时清理相关临时视图、结果文件引用和显示缓存。不得通过恢复旧 Parquet 路径重绑受限结果。

```sql
SELECT station_id, physical_variable, statistic, source_unit,
       count(*) AS positions, count(value) AS observed, avg(value) AS average_value
FROM station_series_stats
GROUP BY station_id, physical_variable, statistic, source_unit
ORDER BY station_id, physical_variable, statistic, source_unit
```

提交 SQL 仅使用本地已接收结果。统计量是行标识的一部分，绘图和筛选以 `(station_id,variable)` 分组。取消、失权或版本变化后的晚到结果一律拒收。

## 导出与许可

保持既有 CSV、Parquet、PNG 数据和 `<target>.omo.json`。站点用 `omo-export-sidecar/2`，地图沿用既有 `/3` 或带数值来源的 `/4`。仅含本来源时或混合图中含本来源时增加 `zarr` 对象，保留 `schema` 和 `data.sha256` 恢复路径。现有 OM、Icechunk 无新增强制字段。

| `zarr` 字段 | 内容 |
| --- | --- |
| `provider, dataset, group, attribution, terms, evaluated_at_utc` | Google DeepMind、规范根地址、组、署名、适用条款及判断时间。 |
| `requested_run, reference_time_utc, window, valid_times_utc, metrics` | 请求模式、实际起报、实际覆盖时间及数组名到物理量、统计量、原始和显示单位、转换的映射。 |
| `manifest_id, objects, checked_at_utc` | [对象清单](../data-model.md)及核验时间。混合图按来源分别记录。不得使用访问令牌、签名 URL 或用户标识。 |
| `sampling` | 站点快照摘要、匹配方法、距离限制、未匹配说明，或视口、地理覆盖、有效时间、活动指标、图层及配色。 |
| `transformations` | 已应用的单位变化、聚合、筛选、缺测规则和其他修改，未变化时为空列表。 |

按[提供方条款](../research.md)逐有效时次记录许可，以一次导出的 `evaluated_at_utc` 为准。历史时段记录 CC BY 4.0 和署名；实时数据记录实验性质、版权、条款链接及修改说明，并提示内部使用与外部分发限制；混合窗口分别标注两类覆盖范围。只提供本地保存，不提供发送或分享动作，不把保存成功表述为获准分发。授权失效禁止新导出。保存先在目标文件系统暂存，来源说明最后原子重命名。此前中断不得标为已保存；来源说明已提交但响应未发出时，重启核对文件摘要后可识别为已完成。
