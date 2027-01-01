# WeatherNext 3 Zarr 单点读取资料核验

Google canonical statistics Zarr 的空间内块支持只读取单点所在的瓦片。OmO 固定的 DuckIce v0.3.2 读取 Dynamical 的 Icechunk 资产，单点仍需下载所选变量、统计量和时效对应的压缩全球层。这里依据规范、官方文档和固定版本源码核验读取粒度。 [Google statistics DataTree](https://developers.google.com/weathernext/guides/gcs#2_precomputed_statistics_datatree_store_gsweathernext_3_0_0_statistics) · [DuckIce v0.3.2 WeatherNext 3](https://github.com/chorust/duckice/blob/9fe9ebb1f07858198af69c44431572d8b1173d13/README.md#weathernext-3)

## 固定复现样本

| 项目 | 值 |
| --- | --- |
| 数据源 | `gs://weathernext_3_0_0_statistics/zarr/predictions.zarr`，组 `res_0p1`。[Google 存储目录](https://developers.google.com/weathernext/guides/gcs#available_buckets) |
| 起报 | `2026-12-22T00:00:00Z`，距 `2024-01-01T00:00:00Z` 共 `26064` 小时，已离线复算。按该组的 `is_processed`、`max_lead_hours` 和实际坐标确认数据可读范围。 [Google canonical 布局](https://developers.google.com/weathernext/guides/gcs#canonical_multi-init_datatree_buckets) |
| 请求点 | `34.3°N, 108.9°E`。从实际 `lat`、`lon` 坐标选择格点，原始经度使用 `0°–360°`。 [Google canonical 布局及单点示例](https://developers.google.com/weathernext/guides/gcs#canonical_multi-init_datatree_buckets) · [最近邻示例](https://developers.google.com/weathernext/guides/gcs#2_precomputed_statistics_datatree_store_gsweathernext_3_0_0_statistics) |
| 标称分块 | 按 `init_time × lead_time × lat × lon`，shard 为 `1 × 48 × 405 × 360`，内块为 `1 × 48 × 45 × 45`。统计量以变量名后缀表示，例如 `wind_speed_100m_mean`。 [Google statistics DataTree](https://developers.google.com/weathernext/guides/gcs#2_precomputed_statistics_datatree_store_gsweathernext_3_0_0_statistics) |

## Zarr v3 与 zarrs 0.23.14

- `sharding_indexed` 将外层 chunk 存为一个 shard 对象。按元数据的 `index_location` 从对象头部或尾部读固定长度的索引，再按各内块的 `uint64` 偏移和长度读编码数据。索引中两项均为 `2^64−1` 的内块按填充值处理。上述布局每 shard 有 `72` 个内块，索引编码前为 `1152` 字节，采用 `bytes` 加 `crc32c` 时为 `1156` 字节。实际索引位置与 codec 以数组元数据为准。 [Zarr v3 sharding 规范](https://zarr-specs.readthedocs.io/en/latest/v3/codecs/sharding-indexed/index.html#binary-shard-format)
- zarrs 的 `sharding` 特性默认启用。`ArrayShardedReadableExt` 与 `async` 特性下的 `AsyncArrayShardedReadableExt` 提供内块字节范围、编码内块和解码后子集读取。实际 Range I/O 取决于存储实现和 codec 链。普通 `Array` 读取方法本身无缓存，整 chunk 快速路径在分片数组中对应整个 shard。 [sharding 特性](https://docs.rs/zarrs/0.23.14/zarrs/array/codec/array_to_bytes/sharding/index.html) · [同步接口](https://docs.rs/zarrs/0.23.14/zarrs/array/trait.ArrayShardedReadableExt.html) · [异步接口](https://docs.rs/zarrs/0.23.14/zarrs/array/trait.AsyncArrayShardedReadableExt.html) · [Array 读取行为](https://docs.rs/zarrs/0.23.14/zarrs/array/struct.Array.html#optimising-reads)
- 分片扩展的缓存复用 shard 索引。`ChunkCachePartialDecoderLru*` 可限制缓存块数或字节数，分片解码器缓存索引，重复读同一内块仍需考虑数据读取和解码。编码或解码 chunk 缓存未命中时会整块读取。多站点落在同一内块时，可在一次批量读取中复用该内块。 [分片缓存](https://docs.rs/zarrs/0.23.14/zarrs/array/struct.ArrayShardedReadableExtCache.html) · [ChunkCache](https://docs.rs/zarrs/0.23.14/zarrs/array/chunk_cache/index.html) · [Google 多站点示例](https://developers.google.com/weathernext/guides/gcs#2_precomputed_statistics_datatree_store_gsweathernext_3_0_0_statistics)

## GCS 范围读取与访问

- GCS JSON `objects.get?alt=media` 支持 `Range`。读取 shard 时，先取得对象 generation，索引和数据范围均使用同一个 generation。可以用 `generation` 指定仍可读取的版本，或用 `ifGenerationMatch` 约束当前版本。发生 `412` 时，重新取得版本并读取索引。缓存以对象键和 generation 一起标识，generation 只约束该对象。 [JSON Objects.get](https://docs.cloud.google.com/storage/docs/json_api/v1/objects/get) · [GCS 版本前置条件](https://docs.cloud.google.com/storage/docs/request-preconditions)
- 范围读取要核对 `206`、`Content-Range` 和实际字节数，按上限读取响应体。GCS 解压转码可忽略 `Range` 并返回整对象。GCS 响应校验和覆盖整对象，配置了 `crc32c` 的 shard 索引可用自身校验和核对索引。 [HTTP 206 与 Content-Range](https://www.rfc-editor.org/rfc/rfc9110.html#section-15.3.7.1) · [GCS Range 与转码](https://docs.cloud.google.com/storage/docs/transcoding#range) · [GCS 校验和](https://docs.cloud.google.com/storage/docs/xml-api/get-object-download#request_headers) · [Zarr 索引格式](https://zarr-specs.readthedocs.io/en/latest/v3/codecs/sharding-indexed/index.html#binary-shard-format)
- statistics 桶关闭 Requester Pays，WeatherNext 仍按获准的用户或服务账号身份授权。ADC 依次查找 `GOOGLE_APPLICATION_CREDENTIALS`、`gcloud auth application-default login` 创建的本地凭证文件、元数据服务器提供的附加服务账号。所选存储客户端的 ADC 支持与实际授权需验证。 [Google 存储目录](https://developers.google.com/weathernext/guides/gcs#available_buckets) · [WeatherNext 访问授权](https://developers.google.com/weathernext/guides/access-forecast#step_1_request_data_access_to_weathernext_datasets) · [Google ADC](https://docs.cloud.google.com/docs/authentication/application-default-credentials)

## DuckIce v0.3.2 的 WeatherNext 边界

- OmO 锁定 `linux_arm64`、DuckDB `v2.0.0` 的 DuckIce v0.3.2。`read_icechunk` / `read_icechunk_regions` 读取匿名 HTTPS Icechunk v2 仓库。WeatherNext 虚拟块仅接受 Dynamical 指定的仓库与 `https://wn.dynamical.org/chunks/` 前缀，固定版本的接口范围不含 Google canonical `gs://` Zarr。 [OmO 工件锁](../../artifacts/duckice.lock.json) · [固定版本接口](https://github.com/chorust/duckice/blob/9fe9ebb1f07858198af69c44431572d8b1173d13/README.md#scope-and-constraints) · [仓库和虚拟块限制](https://github.com/chorust/duckice/blob/9fe9ebb1f07858198af69c44431572d8b1173d13/crates/duckice-core/src/session.rs#L170-L207)
- 0.1° 的 15 天与 48 小时产品提供 `wind_speed_10m` 和 `wind_speed_100m`，通过 `statistic` 选择 `mean`、`p10`、`p25`、`p50`、`p75` 或 `p90`，首个时效为 1 小时。以 `min_lead_hours` 和 `lead_hours` 限定时效，批量点共享同一全球层的读取。v0.3.2 并发下载和解码，每个窗口最多 24 个时效，查询超时默认 300 秒，单点仍下载每个所选变量、统计量和时效的全球 Zstd 帧。 [固定版本 WeatherNext 文档](https://github.com/chorust/duckice/blob/9fe9ebb1f07858198af69c44431572d8b1173d13/README.md#weathernext-3) · [全球帧布局](https://github.com/chorust/duckice/blob/9fe9ebb1f07858198af69c44431572d8b1173d13/crates/duckice-core/src/statistic.rs#L1) · [v0.3.2 发布说明](https://github.com/chorust/duckice/releases/tag/v0.3.2)

## 待实测的性能假设

- 按标称布局，若 `1–360 h` 自首个时效每 48 小时连续分块，单点单变量涉及 8 个时效块，每块只涉及一个空间内块。`float32` 内块解码后为 `388800` 字节。实际压缩字节、冷暖缓存请求数、generation 探测与重试开销、解码耗时、峰值内存，以及相对 DuckIce 的端到端收益均待测。 [Google statistics DataTree](https://developers.google.com/weathernext/guides/gcs#2_precomputed_statistics_datatree_store_gsweathernext_3_0_0_statistics) · [GCS 前置条件开销](https://docs.cloud.google.com/storage/docs/request-preconditions#cost_of_preconditions)
- 本次核验只读公开资料并离线复算时间和分块。样本的起报发布状态、实际格点、对象 generation、Range 响应、ADC 授权和预报数值均未实测。DuckIce README 的快照示例使用 `2026-12-20T00:00:00Z`，固定样本的 `2026-12-22T00:00:00Z` 是否可在对应资产查到也未验证。 [Google 起报发布标记](https://developers.google.com/weathernext/guides/gcs#canonical_multi-init_datatree_buckets) · [DuckIce 固定快照示例](https://github.com/chorust/duckice/blob/9fe9ebb1f07858198af69c44431572d8b1173d13/README.md#weathernext-3)
