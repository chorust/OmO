# 010 · 验证指南

[验收指标](spec.md#measurable-outcomes) · [worker](contracts/worker.md) · [工作台](contracts/workbench.md) · [数据模型](data-model.md)

从仓库根目录运行。第 1 节可复现已有原型。第 2–6 节用于实现后的验收，新增功能、测试筛选名和计时记录均为设计目标，本阶段未执行。不得把零项测试、网络跳过或单次最快值计作通过。

## 1. 固定基准与环境

参考机 `lizhan-spark`，Linux ARM64，Rust 1.100.0，按[开发说明](../../README.md#dev)准备桌面依赖。需要已获 WeatherNext Statistics 访问权限的 Google 用户及 gcloud。原型调用 `gcloud auth print-access-token`，产品使用独立的用户型 ADC。两者须对应同一获授权主体。只在需要新建或替换本机应用凭据时按 [Google 登录说明](https://docs.cloud.google.com/sdk/gcloud/reference/auth/application-default/login)执行 `gcloud auth application-default login --scopes=openid,https://www.googleapis.com/auth/cloud-platform`。不要将令牌放在命令行参数、工程或结果目录。

```bash
set -eu
umask 077
work=$(mktemp -d)
export work
python3 -m venv "$work/venv"
"$work/venv/bin/python" -m pip install zarr==3.4.2 numpy requests
spike=docs/spikes/wn3-zarr
"$work/venv/bin/python" "$spike/oracle.py" "$work/oracle.json"
cargo +1.100.0 run --locked --quiet --manifest-path "$spike/Cargo.toml" -- "$work/oracle.json" 3 > "$work/baseline.jsonl"
jq -e '.is_processed == 1 and .max_lead_hours >= 360 and ([.point,.bbox,.stations,.wind] | map(length) | add == 24869)' "$work/oracle.json"
printf 'id,lat,lon\nXA,34.3,108.9\n' > "$work/point.csv"
{ echo 'id,lat,lon'; jq -r '.positions | to_entries[] | [("S" + (.key|tostring)),.value[0],.value[1]] | @csv' "$work/oracle.json"; } > "$work/stations.csv"
```

要求 Python 3.12 或更高版本且满足所选包要求。核对[既有实测说明](../../docs/spikes/wn3-zarr/README.md)。基准 `res_0p1`、2026-12-22 00Z。受限数据保留在私有临时目录，归档仅含脱敏汇总。若固定起报不可访问，记录未验证，不静默换样本。

## 2. 本地测试与启动

在同一 shell，使用只读锁清单获取该机的社区签名 duckomo。已有合法引导配置可直接沿用。Icechunk 回归需额外配置[锁定 DuckIce](../../artifacts/duckice.lock.json)及原有测试工程。

```bash
scripts/check-boundaries.sh
cargo +1.100.0 test --locked -p omo-protocol -p omo-worker -p omo-engine -p omo-project -p omo-app --features omo-engine/test-support zarr
cargo +1.100.0 build --release --locked --bin omo-app --bin omo-worker
url=$(jq -er '.entries[] | select(.platform=="linux_arm64" and .channel=="community-signed") | .source.url' artifacts/duckomo.lock.json)
curl -fsSL "$url" -o "$work/duckomo.gz"
PYTHONPATH=scripts python3 - <<'PY' > "$work/bootstrap.json"
import hashlib,json,os,pathlib
from omo_worker_client import bootstrap_config
p=pathlib.Path(os.environ['work']).resolve()
a=p/'duckomo.gz'
c=bootstrap_config(pathlib.Path.cwd(),a,p,channel='community-signed')
assert hashlib.sha256(a.read_bytes()).hexdigest()==c['artifact']['sha256']
print(json.dumps(c))
PY
export OMOBENCH_BOOTSTRAP_CONFIG="$work/bootstrap.json"
export OMOBENCH_WORKER="$PWD/target/release/omo-worker"
target/release/omo-app
```

预期各改动包有实际匹配测试，边界检查通过，应用报告已验证引导。`omo-engine` 的原生 Zarr 导出与 Zarr 真值测试位于 `required-features = ["test-support"]` 的目标及特性门控单元测试中，因此必须带 `--features omo-engine/test-support`（否则不带该特性时 `omo-engine` 的 `zarr` 过滤匹配 0 项测试）。无需 DuckIce 即可从 Sources 打开 Google 来源。准备无 Google 凭据的独立配置用于兼容性复核。故障测试仅用本地受控样本，不改真实账号权限。

## 3. V1 选择与数值（US1、US2，SC-001）

1. 选择 `wn3_zarr.res_0p1` 和固定起报，导入 `point.csv`，选 2 m 气温均值、百米风速均值与已发布 p90，窗口 1–360。确认 1、48、49、360 小时的有效时间。对 0.05° 选 `station_head_temperature_2m` 的已发布分位数。分别独立读取同一数组、起报和格点的首末时次比较，不能把 0.1° 温度当成对照。
2. 导入 `stations.csv`，取气温均值 1–360。按站点原序 S0 至 S49、时效升序核对。Map 在北纬 31–40°、东经 105–112° 读取同组第 24 小时，按纬度升序再经度升序比对原始区域网格。使用 worker 测试导出的原始值，不采样图片。与 `$work/oracle.json` 中的 `point`、`stations`、`bbox`、`wind`（前 48 h）逐项匹配，24,869 项均须相符，缺测位置一致。独立核对格点、UTC 和单位。
3. 用可控样本让新批次仅覆盖 48 h，上一批覆盖 360 h；分别选择最新完整与显式新批次，核对跳过原因和必须主动缩短的提示。再测无完整候选、缺指标、0 h、反向窗口、跨组选择、同格点双站、超距、等距、−110° 与 250°、跨日界线及最后一个不足 48 h 的块。离线选点反例：源纬度 `[60°,61°]`、经度 `[0°,120°]`，站点 `(60.4°,30°)`；逐轴须取 `(60°,0°)`，即使球面距离到 `(61°,0°)` 更近。按选中格点的球面距离判断上限，等于上限匹配。预期见[模型](data-model.md)。

## 4. V2 性能、播放与复用（US2、US3，SC-002–004）

- 使用发布构建的验收计时记录。每条带试次、场景、冷暖状态、单调时钟提交与可交互呈现时刻、版本摘要、终态、首帧及 [scan_metrics](contracts/worker.md)。起点为用户提交，终点为完整结果可分页并可绘图或首幅可读区域图。单独记录 worker 耗时。端到端时间不得用内存取值代替。
- 每种在线场景至少 20 次。首次组每次新建空数据目录，保留有效登录，计入权限和目录准备。目录就绪组保留元数据与坐标，在无目标数值与分片索引下分别测 48 h、360 h、50 站 360 h 和第 24 小时区域。禁用隐式预热，记录所有尝试、额外字节及重试。按规格最近秩计算中位与 P95，20 次时取第 10 和 19 项，失败排最后。成功至少 19 次，逐次核对下载上限。
- 无重试时比较西安、北京、广州三站分别单查与合查的 48 h 结果及总字节。合查不得超过三次单查之和。确认同位置第二站不增加预报值下载。
- 数据就绪组独立测重复查询、缩窗、地图→站点、站点→覆盖该站且包含新增内块的地图，以及留存后用同账号同版本重查。按对象与范围核对已持有的预报内块和索引重复下载为零；新增覆盖允许取得缺失块与索引，身份和版本核验单列。报告端到端时延，不套用目录就绪组预算。
- 选对象覆盖不同的站点和地图，使清单摘要不同；核对重叠取样元数据、坐标、分片 generation 与原值一致。仅替换重叠分片的 generation，旧索引与内块不得复用；若在任务中途替换，拒绝拼接。
- 降低逻辑配额，验证按最近最少使用淘汰及最终 `used_bytes ≤ capacity_bytes`。物理占用另报，不用它判定超配额。清除后逻辑用量归零且再查需读取，不要求主文件和 WAL 立即缩小；工程和独立导出不受影响。
- 预先备齐第 1–48 小时区域数据，从第 48 小时切回第 1 小时再逐时到 48，共 48 次。至少 46 次在 100 ms 内完成画面与时间同步更新。另在未准备下一块时切 48→49，暂停、跳转、调色、抽查同点时序，必须无错误标签，调色不改变数值。
- 离线夹具中在播放或站点↔地图切换途中发布较新完整批次。切帧、换区域和跨视图继续使用原 `run_ref` 及实际起报，派生请求身份随范围变化；新增范围缺失时报告不完整。另验错起报、扩大窗口或跨代际使用引用均拒绝，显式刷新后才选中新批次。

## 5. V3 失败与恢复（US1–4，SC-005）

实施时设立匹配下列过滤名的离线回归，覆盖真实协议与可控上游。

```bash
cargo +1.100.0 test --locked -p omo-worker zarr_fault
cargo +1.100.0 test --locked -p omo-app zarr_stale
cargo +1.100.0 test --locked -p omo-engine --features test-support --test zarr_export
```

分别注入 401 续期成功及失败、403、有效令牌但无法核验主体、429 后恢复及耗尽、索引后对象被替换、损坏索引、错位或超长响应、整片 200、空间不足、暂停中取消、worker 崩溃、账号 A→B 及清除与迟到写入竞态。主体未核验时诊断仍可用，但读取、旧结果、缓存复用、SQL 与导出均拒绝。预期错误见[协议](contracts/worker.md)。取消 1 秒内可见，最多 10 秒排空再重启，迟到帧不得替换新结果。普通失败只保留仍获授权的过期结果；失权或换号撤下受限地图、曲线、表格、SQL 视图并阻止新导出。核对日志、工程、缓存、查询历史与来源说明无凭据。

在已核验会话准备完整且获准的本地结果后断网：早于令牌到期与核验后 5 分钟的较早截止时可读，显示实际版本、上次核验时间和无法确认最新；到截止时拒绝继续读取。断网重启和未覆盖范围也必须拒绝，不拼接不完整结果。

按 T057 扩展现有 [`omo-harness export-kill`](../../crates/omo-app/src/bin/omo-harness.rs) 的三个注入点。先构建带恢复子命令的 harness 和启用中断注入的 worker：

```bash
cargo +1.100.0 build --locked -p omo-app --no-default-features --features in-process-engine --bin omo-harness
cargo +1.100.0 build --locked -p omo-worker --features test-fault-injection
```

现有模式返回 I/O 错误并在同一进程扫描，不能作为本门槛的证据。使用本地 010 夹具，让隔离子进程通过正式站点或地图导出路径覆盖现有交付物，分别在下列每步完成后、下一步或成功响应前强制终止。对 CSV、Parquet、PNG 各运行三步，共 9 例。不得以错误返回、正常退出或伪造侧车代替。启动新的恢复进程，按实际文件和侧车摘要判定状态。

每个注入案例使用独立的 `--directory`。若目标文件不存在，harness 会先在独立进程中经正式 Zarr 导出路径生成一份真实交付物；若目标已存在但侧车摘要无效，则拒绝覆盖。每次注入后，supervisor 关闭已重启 worker，再启动独立 `export-recover` 进程执行启动扫描和保存判定。报告需含 seed 进程（如有）、worker 崩溃、恢复进程 PID/退出状态、恢复 verdict 和摘要校验结果。

| 注入点 | 重启恢复 | 已保存 |
| --- | --- | --- |
| `step1`：旧侧车移走后 | `incomplete` | 否 |
| `step2`：新数据重命名后 | `incomplete` | 否 |
| `step3`：新侧车重命名后 | `finished`，摘要匹配 | 是，即使未收到成功响应 |

逐例记录格式、注入点、进程终止状态、重启判定及摘要校验；提交前不得有成功响应，漏跑任一步不通过 SC-005。

## 6. V4 分析与交付（US4，SC-006）

运行[示例 SQL](contracts/workbench.md)和按 UTC 日分组的同类查询，逐组合对比本地序列聚合值及缺测数，确认无远程读取。导出 CSV、Parquet、PNG，核对来源说明、版本清单、单位和文件摘要。用固定判断时间分别校验仅历史、仅实时和混合覆盖；距判断时间恰好 1 小时的有效时次归历史。核对两类条款、署名及实时分发限制的标注范围；保存成功只表示本地提交完成。保存并重开工程，确认 latest 与显式选择保持原义。使用原有 OM、Icechunk 工程及各自已验证的配置，在无 Google 授权下分别复查结果、图层、九列 SQL 和导出来源。

至少 5 位目标用户独立完成规格 SC-006 的四项操作，记录匿名成功数及误读项，至少 4 人全部完成。实施验收时将脱敏记录、命令、日期、主机、版本和结果路径归档至 `docs/010/evidence/`。真实服务不可用、授权不足、零测试匹配或缺用户试用均不可记为验收通过。
