# Dynamical Icechunk → DuckDB Spike 交接

目标是在 DuckDB CLI 中按变量、起报批次和时空范围读取 Icechunk，用 SQL 筛选或关联后通过 `COPY` 导出 Parquet。已跑通真实数据的 Python 和 Rust 读取链路，也已用 DuckDB CLI 查询 Rust 写出的 Parquet。扩展加载和 DuckDB 直接扫描仍需验证。

## 推荐落点

在新仓库 `duckdb-icechunk`（项目名可用 `DuckIce`）实现 Rust 读取库和 DuckDB 表函数。读取库负责打开仓库、解析并锁定快照、按坐标读块及解码。表函数负责参数绑定、将数据分批交给 DuckDB，以及把失败传回 SQL。用 DuckDB 自带的 `COPY` 导出。OmO 后续可评估复用读取库，duckomo 继续负责 Open-Meteo OM 扫描。数据集目录首版只需支持已验证的 STAC collection 或显式仓库 URI。 [DuckDB 表函数](https://duckdb.org/docs/2.0/clients/c/table_functions.html) · [DuckDB COPY](https://duckdb.org/docs/2.0/sql/statements/copy.html)

## 固定复现样本

| 项目 | 值 |
| --- | --- |
| 数据集 | `noaa-gfs-forecast`，STAC collection 版本 `0.2.7`，常规重分块 Icechunk v2 |
| HTTPS 资产 | `assets["icechunk-https"].href`，公开匿名读取 |
| Icechunk 快照 | `74SR2FAATS3DC9PB21Q0` |
| 数组与单位 | `temperature_2m`，`float32`，`degree_Celsius` |
| 查询 | 起报 `2025-01-01T00:00:00Z`，实际格点 `(0°, 0°)`，全部预报时效 |
| 快照中的形状 | `init_time × lead_time × latitude × longitude = 8217 × 209 × 721 × 1440` |
| 结果 | `209` 个有限值，时效 `0–384 h`，最小 `26.00 °C`，最大 `27.50 °C`，均值四舍五入为 `26.96 °C` |
| 前五条 | 时效 `0, 1, 2, 3, 4 h` 分别为 `26.875, 26.75, 26.75, 26.625, 26.625 °C` |
| 署名 | NOAA NWS NCEP GFS data processed by dynamical.org from NOAA Open Data Dissemination archives. CC BY 4.0 |

`init_time` 在 Zarr 里是 `int64` UTC epoch 秒，`lead_time` 是 `float64` 秒，样本的时效坐标均为整数秒。生成 `valid_time` 时使用实际坐标做 `init_time + lead_time`。前 120 h 逐小时，之后每 3 h 一步。 [数据集说明与署名](https://dynamical.org/catalog/noaa-gfs-forecast/) · [STAC collection](https://stac.dynamical.org/noaa-gfs-forecast/collection.json)

如需查询目录当前发布的地址，可运行以下命令。复现代码固定使用已验证的仓库版本和快照，两者都应随结果记录。

```bash
curl -fsSL https://stac.dynamical.org/noaa-gfs-forecast/collection.json |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["assets"]["icechunk-https"]["href"])'
```

## 原始 Spike 记录

| 阶段 | Python | Rust |
| --- | --- | --- |
| 打开仓库和只读会话 | 2.04 s | 1.84–2.48 s |
| 元数据和坐标 | 3.79 s，打开全组 | 0.99–1.86 s，仅四个坐标数组与目标变量 |
| 读取单点的 209 个时效 | 5.77 s | 3.57–5.44 s |
| 本地处理 | 约 104 ms，Arrow 转换及 DuckDB 聚合 | 约 3 ms，Arrow 构造及 Parquet 写入 |

这些是不同阶段范围的少量观测，适合判断远程读取与本地处理的大致量级。DuckDB CLI 复核环境是 `v1.5.5 / linux_arm64`，Rust 为 `1.100.0`。原始 Rust Spike 的 Arrow 使用秒精度时间戳，写出的 Parquet 中 `init_time` 是 `BIGINT` epoch 秒，DuckDB 可用 `to_timestamp(init_time)` 解释旧样本。下面的复现改用微秒精度 UTC 时间戳，并在每行保留 `snapshot_id`。

温度数组的逻辑 chunk 形状是 `[1, 105, 121, 121]`（未压缩约 5.9 MiB），shard 形状是 `[1, 210, 726, 726]`。单点全时效切片跨两个逻辑 chunk。实际 HTTP 请求数、响应字节和多站点读放大需要单独计量。相邻站点落到同一块时，批量取样可以复用已读取、解码的数据。 [数据集 chunk 与 shard 说明](https://dynamical.org/catalog/noaa-gfs-forecast/)

## 复现 Rust → Parquet → DuckDB

在空目录创建 `Cargo.toml` 和 `src/main.rs`，用可访问公共 HTTPS 的 Rust 环境运行。下列直接依赖是精确版本。复验时 Cargo 用本机缓存解析并复用了编译产物，Icechunk 数据从公开 HTTPS 读取。提交到新仓库时一并提交 `cargo run` 生成的 `Cargo.lock`，固定传递依赖。

样例以精确坐标查找固定格点 `(0°, 0°)`。若扩展接受任意站点坐标，需要定义最近格点、经度环绕和等距点的处理规则。

`Cargo.toml`

```toml
[package]
name = "icechunk-spike"
version = "0.1.0"
edition = "2021"

[dependencies]
arrow = { version = "=60.2.0", default-features = false }
icechunk = { version = "=2.4.2", default-features = false, features = ["object-store-http"] }
parquet = { version = "=60.2.0", default-features = false, features = ["arrow"] }
tokio = { version = "=1.54.2", features = ["macros", "rt-multi-thread"] }
zarrs = { version = "=0.23.14", features = ["async", "bitround"] }
zarrs_icechunk = { version = "=0.7.1", default-features = false, features = ["object-store-http"] }
```

`src/main.rs`

```rust
use std::{error::Error, fs::File, sync::Arc};

use arrow::{
    array::{
        ArrayRef, Float32Array, Float64Array, Int64Array, StringArray, TimestampMicrosecondArray,
    },
    record_batch::RecordBatch,
};
use icechunk::{repository::VersionInfo, storage::new_http_storage, Repository};
use parquet::arrow::ArrowWriter;
use zarrs::array::{Array, ArraySubset};
use zarrs_icechunk::AsyncIcechunkStore;

const REPO: &str = "https://dynamical-noaa-gfs.s3.us-west-2.amazonaws.com/noaa-gfs-forecast/v0.2.7.icechunk";
const SNAPSHOT: &str = "74SR2FAATS3DC9PB21Q0";
const INIT_SECONDS: i64 = 1_735_689_600;
const LATITUDE: f64 = 0.0;
const LONGITUDE: f64 = 0.0;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let repo = Repository::open(new_http_storage(REPO, None, None)?)
        .execute()
        .await?;
    let version = VersionInfo::SnapshotId(SNAPSHOT.try_into()?);
    let session = repo.readonly_session(&version).await?;
    let snapshot_id = session.snapshot_id().to_string();
    let store = Arc::new(AsyncIcechunkStore::new(session));

    let (init, lead, lat, lon, temperature) = tokio::try_join!(
        Array::async_open(store.clone(), "/init_time"),
        Array::async_open(store.clone(), "/lead_time"),
        Array::async_open(store.clone(), "/latitude"),
        Array::async_open(store.clone(), "/longitude"),
        Array::async_open(store, "/temperature_2m"),
    )?;
    let [init_subset, lead_subset, lat_subset, lon_subset] = [
        init.subset_all(), lead.subset_all(), lat.subset_all(), lon.subset_all(),
    ];
    let (init_values, lead_values, lat_values, lon_values) = tokio::try_join!(
        init.async_retrieve_array_subset::<Vec<i64>>(&init_subset),
        lead.async_retrieve_array_subset::<Vec<f64>>(&lead_subset),
        lat.async_retrieve_array_subset::<Vec<f64>>(&lat_subset),
        lon.async_retrieve_array_subset::<Vec<f64>>(&lon_subset),
    )?;
    let init_index = init_values.iter()
        .position(|&value| value == INIT_SECONDS).ok_or("missing init_time")? as u64;
    let lat_index = lat_values.iter()
        .position(|&value| value == LATITUDE).ok_or("missing latitude")? as u64;
    let lon_index = lon_values.iter()
        .position(|&value| value == LONGITUDE).ok_or("missing longitude")? as u64;

    let subset = ArraySubset::new_with_ranges(&[
        init_index..init_index + 1,
        0..lead_values.len() as u64,
        lat_index..lat_index + 1,
        lon_index..lon_index + 1,
    ]);
    let values: Vec<f32> = temperature.async_retrieve_array_subset(&subset).await?;
    let rows = values.len();
    if rows != 209 || lead_values.len() != rows || values.iter().any(|v| !v.is_finite()) {
        return Err("unexpected values in the fixed sample".into());
    }
    if lead_values.iter().any(|&seconds| {
        !seconds.is_finite() || seconds.fract() != 0.0 || !(0.0..=1_382_400.0).contains(&seconds)
    }) {
        return Err("invalid lead_time coordinate in the fixed sample".into());
    }
    let lead_seconds: Vec<i64> = lead_values.into_iter().map(|seconds| seconds as i64).collect();
    let init_time = TimestampMicrosecondArray::from(vec![INIT_SECONDS * 1_000_000; rows])
        .with_timezone("+00:00");
    let valid_time = TimestampMicrosecondArray::from_iter_values(
        lead_seconds.iter().map(|&seconds| (INIT_SECONDS + seconds) * 1_000_000),
    ).with_timezone("+00:00");
    let columns: Vec<(&str, ArrayRef)> = vec![
        ("init_time", Arc::new(init_time)),
        ("lead_time_sec", Arc::new(Int64Array::from(lead_seconds))),
        ("valid_time", Arc::new(valid_time)),
        ("latitude", Arc::new(Float64Array::from(vec![LATITUDE; rows]))),
        ("longitude", Arc::new(Float64Array::from(vec![LONGITUDE; rows]))),
        ("temperature_2m", Arc::new(Float32Array::from(values))),
        ("snapshot_id", Arc::new(StringArray::from(vec![snapshot_id.as_str(); rows]))),
    ];
    let batch = RecordBatch::try_from_iter(columns)?;
    let path = "noaa_gfs_point.parquet";
    let mut writer = ArrowWriter::try_new(File::create(path)?, batch.schema(), None)?;
    writer.write(&batch)?;
    writer.close()?;
    println!("wrote {rows} rows from {snapshot_id} to {path}");
    Ok(())
}
```

```bash
cargo run
duckdb :memory: <<'SQL'
SET TimeZone = 'UTC';
SELECT count(*) AS rows,
       min(lead_time_sec) AS first_lead_sec,
       max(lead_time_sec) AS last_lead_sec,
       min(temperature_2m) AS min_c,
       max(temperature_2m) AS max_c,
       round(avg(temperature_2m), 2) AS mean_c,
       typeof(min(valid_time)) AS time_type,
       count(DISTINCT snapshot_id) AS snapshots
FROM read_parquet('noaa_gfs_point.parquet');
SQL
```

已用本节代码重新读取固定的公开快照并生成 Parquet。DuckDB `v1.5.5 / linux_arm64` 实际返回 `209 / 0 / 1382400 / 26.0 / 27.5 / 26.96 / TIMESTAMP WITH TIME ZONE / 1`。

## 用 Python 逐点对照

在生成 Parquet 的目录运行。校验使用同一公开快照中的 Zarr 原始坐标和值，覆盖全部 209 个时效、每个温度值、起报和有效时间、格点及快照 ID。已运行并返回 `209 rows match for snapshot 74SR2FAATS3DC9PB21Q0`。

```bash
uv run --no-project --with icechunk==2.4.2 --with zarr==3.4.2 --with pyarrow==25.0.1 python - <<'PY'
from datetime import datetime, timedelta, timezone

import icechunk
import numpy as np
import pyarrow.parquet as pq
import zarr

url = 'https://dynamical-noaa-gfs.s3.us-west-2.amazonaws.com/noaa-gfs-forecast/v0.2.7.icechunk'
snapshot = '74SR2FAATS3DC9PB21Q0'
init = datetime(2025, 1, 1, tzinfo=timezone.utc)
repo = icechunk.Repository.open(icechunk.http_storage(url))
session = repo.readonly_session(snapshot_id=snapshot)
source = zarr.open_group(store=session.store, mode='r')
init_index, = np.flatnonzero(source['init_time'][:] == int(init.timestamp()))
lat_index, = np.flatnonzero(source['latitude'][:] == 0.0)
lon_index, = np.flatnonzero(source['longitude'][:] == 0.0)
leads = source['lead_time'][:]
values = source['temperature_2m'][init_index, :, lat_index, lon_index]
actual = pq.read_table('noaa_gfs_point.parquet').sort_by('lead_time_sec')

assert actual.num_rows == 209
np.testing.assert_array_equal(actual['lead_time_sec'].to_numpy(), leads)
np.testing.assert_array_equal(actual['temperature_2m'].to_numpy(), values)
assert set(actual['init_time'].to_pylist()) == {init}
assert actual['valid_time'].to_pylist() == [init + timedelta(seconds=int(lead)) for lead in leads]
assert set(actual['latitude'].to_pylist()) == {0.0}
assert set(actual['longitude'].to_pylist()) == {0.0}
assert set(actual['snapshot_id'].to_pylist()) == {snapshot}
print(f'{actual.num_rows} rows match for snapshot {snapshot}')
PY
```

## 新仓库的首个验收目标

```sql
-- 接口草案，使用本地构建的扩展产物。
LOAD './duckice.duckdb_extension';
COPY (
    SELECT *
    FROM read_icechunk(
        'noaa-gfs-forecast',
        snapshot_id := '74SR2FAATS3DC9PB21Q0',
        variable := 'temperature_2m',
        init_time := TIMESTAMPTZ '2025-01-01 00:00:00+00',
        latitude := 0.0,
        longitude := 0.0,
        lead_hours := 384
    )
) TO 'gfs_temperature.parquet' (FORMAT PARQUET);
```

1. **先打通加载。** 用 `SELECT version(); PRAGMA platform;` 确认每日任务使用的 CLI。先在该版本和平台上加载一个最小 Rust 表函数。已查看的官方模板用 unstable C API，默认目标为 `v2.0.1`，扩展与目标版本精确绑定。现有 CLI `v1.5.5` 要单独验证兼容的构建路径，或为每日任务选用一个明确锁定的新 CLI。仅本地测试自建未签名产物时用 `duckdb -unsigned`。 [固定版本的官方 Rust 扩展模板](https://github.com/duckdb/extension-template-rs/blob/c517ec1d417cf4ed7a1d6e9925eecf7e53b001d9/Makefile)
2. **跑通一次真实 `COPY`。** 用显式变量、起报、空间范围和时效上限约束远程读取。固定样本按真实时效坐标裁剪，输出 UTC 时间、源坐标、单位及仓库与快照身份，使用上面的 Python 对照校验值。可将单位和仓库 URI 写入导出元数据，也可以放入结果列。日常任务可以解析一次 `main` 并记录实际快照，重跑时传入该快照 ID。
3. **确认资源边界。** 在单点及相邻多站点上测量实际请求、读取字节与解码块数。限制并发与缓冲区，用 DuckDB 数据块分批交付，验证取消或远端错误能停止扫描。先用函数参数做裁剪，再按真实 SQL 工作流决定是否做过滤或投影下推。

### 已知集成差异

- Icechunk 2.4.2 的 HTTP 读取链要求 `serde_json >= 1.0.157`、`tokio >= 1.52.3`。此前在独立的临时 Cargo 项目中分别复现了与 OmO 的 `=1.0.145`、`=1.48.0` 锁定冲突。新仓库可以独立解析依赖。OmO 直接复用前要复验其 workspace，或通过 Parquet 交付结果。
- Rust 读取器使用异步 Tokio，DuckDB 表函数使用同步执行回调。扩展 Spike 需验证 runtime 的生命周期、取消及错误传播。该复现程序的完整 `main` 适用于独立验证，扩展内需要把仓库读取与 SQL 回调的生命周期分开。
- `noaa-gfs-forecast-virtual` 的外部 GRIB2 引用、解码和授权属于后续验证。当前样本也只覆盖一个变量、一个格点、一个快照，缺测值转换、网格边缘和跨经度接缝留给扩展验收。 [Dynamical NOAA GFS 产品目录](https://dynamical.org/catalog/models/noaa-gfs/)
