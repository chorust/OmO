#!/usr/bin/env python3
"""Feature 004 live archive, offline reuse, and local spatial CI smoke.

Network/source outages are reported as skipped(network), never as a pass.
"""
from __future__ import annotations

import json
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import omo_worker_client as owc  # noqa: E402

NETWORK_HINTS = ("RemoteUnavailable", "CapabilityUnavailable", "remote data unavailable", "timed out", "Could not resolve",
                 "Connection", "HTTP", "urlopen", "Name or service", "SSL")
ENTRY_ID = "copernicus_era5.temperature_2m"
CATALOG_VERSION = json.loads((Path.cwd() / "catalog/products.json").read_text())["version"]
BUDGET = {"max_objects": 24, "max_remote_bytes": 536870912,
          "max_duration_s": 300, "max_output_rows": 5000000}


def is_network(error: BaseException) -> bool:
    detail = f"{type(error).__name__}: {error}"
    return any(hint.lower() in detail.lower() for hint in NETWORK_HINTS)


def materialize(entry_id: str, start: str, end: str, bbox: dict, rollup: dict) -> dict:
    return {
        "catalog_entry_id": entry_id,
        "catalog_version": CATALOG_VERSION,
        "variable": {"kind": "single", "entry_id": entry_id},
        "spatial_scope": {"kind": "regional_bbox", **bbox},
        "start_utc": start,
        "end_utc": end,
        "rollup": rollup,
        "budget": BUDGET,
        "force_refresh": False,
    }


def sql_literal(value: str) -> str:
    return "'" + value.replace("'", "''").replace("\\", "\\\\") + "'"


def station_region_wkb(latitude: float, longitude: float) -> str:
    import struct
    longitude = (longitude + 180.0) % 360.0 - 180.0
    epsilon = 0.0001
    points = [(longitude-epsilon,latitude-epsilon),(longitude+epsilon,latitude-epsilon),
              (longitude+epsilon,latitude+epsilon),(longitude-epsilon,latitude+epsilon),
              (longitude-epsilon,latitude-epsilon)]
    return (bytes([1,3,0,0,0,1,0,0,0,5,0,0,0]) +
            b"".join(struct.pack("<dd",lon,lat) for lon,lat in points)).hex()


def verify_padded_series_fixture(client: owc.WorkerClient, root: Path, timeout: float) -> dict:
    manifest=json.loads((root/"fixtures/reference/station_series_manifest.json").read_text(encoding="utf-8"))
    chunk=root/"fixtures/reference/duckomo-regions-v0.4.0/series/value/chunk_0000.om"
    expected=manifest["source_fixture"]["source_object_sha256"]
    digest=__import__("hashlib").sha256(chunk.read_bytes()).hexdigest()
    assert digest==expected and manifest["array"]["shape"]==[2,3,5,5]
    assert manifest["array"]["dimensions"]==["member","time","lat","lon"]
    assert manifest["array"]["chunk_time_length"]==3 and manifest["array"]["time_step_seconds"]==3600
    sql=f"SELECT count(*) AS row_count FROM read_om_series({sql_literal(str(chunk.parent))}, chunk_time_length := 3, time_step := INTERVAL '3600 seconds', dimensions := map(['/'], [['member','time','lat','lon']]), grid := {{'nx':5,'ny':5,'lat0':20.0,'lon0':100.0,'dlat':1.0,'dlon':1.0,'order':'separate'}}, spatial_axes := ['lat','lon'], valid_times := [TIMESTAMP '1970-01-01 00:00:00', TIMESTAMP '1970-01-01 02:00:00'], strict := true, include_source := true) HAVING count(*) != 150"
    result=client.request("query",{"sql":sql,"result_id":"padded-series-strict-probe","purpose":"job","limits":{"rows":1,"bytes":1048576}},timeout=timeout)
    assert result["result_ref"]["rows"]==0,result
    return {"status":"passed","rows":150,"strict":True,"axes":manifest["array"]["dimensions"],"chunk_sha256":digest}


def verify_station_seam(client: owc.WorkerClient, workdir: Path, timeout: float) -> dict:
    import csv
    import hashlib
    stations_path=workdir/"archive-stations.csv"
    stations_path.write_text("station_id,latitude,longitude,name,elevation_m\nS1,30.0,120.0,west,0\nS2,30.25,120.25,east,0\n",encoding="utf-8")
    stations=list(csv.DictReader(stations_path.open(encoding="utf-8")))
    request=materialize(ENTRY_ID,"2021-12-20T00:00:00Z","2022-01-10T23:00:00Z",{}, {"kind":"hourly"})
    request["spatial_scope"]={"kind":"stations","stations_ref":str(stations_path.resolve()),
        "stations_sha256":hashlib.sha256(stations_path.read_bytes()).hexdigest(),"max_distance_m":20000}
    request["force_refresh"]=True
    plan_body={key:value for key,value in request.items() if key!="force_refresh"}
    plan=client.request("archive_plan",plan_body,timeout=60)["plan"]
    assert plan["total_time_slots"]==528 and len(plan["segments"])==2 and plan["spatial_cell_count"]==2,plan
    result=client.request("archive_materialize",request,timeout=timeout)
    assert result["snapshot"]["rows"]==1056 and result["scan_metrics"]["objects_completed"]==2,result
    snapshot_path=workdir/"data"/"snapshots"/(result["snapshot"]["snapshot_id"]+".parquet")
    assert snapshot_path.is_file(),snapshot_path
    region_values=",".join("{'id':"+sql_literal(row["station_id"])+",'wkb':from_hex("+
        sql_literal(station_region_wkb(float(row["latitude"]),float(row["longitude"])))+")}" for row in stations)
    direct=[]
    for segment in plan["segments"]:
        uri=segment["object_url"].replace("s3://openmeteo/","https://openmeteo.s3.amazonaws.com/")
        origin=segment["object_origin_utc"][:19].replace("T"," ")
        start=segment["clamped_start_utc"][:19].replace("T"," ")
        end=segment["clamped_end_utc"][:19].replace("T"," ")
        direct.append(f"SELECT region_id::VARCHAR AS station_id, 'temperature_2m'::VARCHAR AS variable, valid_time, value::FLOAT AS value, sampling.source_lat::FLOAT AS grid_lat, sampling.source_lon::FLOAT AS grid_lon, sampling.distance_m::DOUBLE AS distance_m, {sql_literal(segment['object_url'])}::VARCHAR AS source_object FROM read_om_regions({sql_literal(uri)}, regions := [{region_values}], region_crs := 'grid_lonlat', method := 'nearest', domain := 'copernicus_era5', dimensions := map(['/'], [['lat','lon','time']]), axes := {{'time':{{'axis':'time','start':TIMESTAMP {sql_literal(origin)},'step':INTERVAL '3600 seconds'}}}}, include_source := true) WHERE valid_time BETWEEN TIMESTAMP {sql_literal(start)} AND TIMESTAMP {sql_literal(end)} AND sampling.distance_m <= 20000")
    direct_sql=" UNION ALL ".join(direct)
    archive_sql=f"SELECT station_id::VARCHAR AS station_id, variable::VARCHAR AS variable, valid_time, value::FLOAT AS value, grid_lat::FLOAT AS grid_lat, grid_lon::FLOAT AS grid_lon, distance_m::DOUBLE AS distance_m, source_object::VARCHAR AS source_object FROM read_parquet({sql_literal(str(snapshot_path))})"
    mismatch_sql=f"WITH archive AS ({archive_sql}), oracle AS ({direct_sql}), mismatches AS ((SELECT * FROM archive EXCEPT ALL SELECT * FROM oracle) UNION ALL (SELECT * FROM oracle EXCEPT ALL SELECT * FROM archive)) SELECT * FROM mismatches LIMIT 1"
    mismatch=client.request("query",{"sql":mismatch_sql,"result_id":"archive-station-seam-oracle","purpose":"job","limits":{"rows":1,"bytes":1048576}},timeout=timeout)
    assert mismatch["result_ref"]["rows"]==0,mismatch
    return {"snapshot_id":result["snapshot"]["snapshot_id"],"rows":result["snapshot"]["rows"],
        "stations":len(stations),"segments":len(plan["segments"]),"slots_per_station":528,
        "direct_read_oracle":"exact EXCEPT ALL parity","mismatches":0}


def verify_grid_window(client: owc.WorkerClient, workdir: Path, timeout: float,
                       start: str, end: str, bbox: dict, expected_rows: int, result_id: str) -> dict:
    request=materialize(ENTRY_ID,start,end,bbox,{"kind":"hourly"});request["force_refresh"]=True
    plan=client.request("archive_plan",{key:value for key,value in request.items() if key!="force_refresh"},timeout=60)["plan"]
    result=client.request("archive_materialize",request,timeout=timeout)
    assert result["snapshot"]["rows"]==expected_rows,result
    path=workdir/"data"/"snapshots"/(result["snapshot"]["snapshot_id"]+".parquet")
    direct=[]
    for segment in plan["segments"]:
        uri=segment["object_url"].replace("s3://openmeteo/","https://openmeteo.s3.amazonaws.com/")
        origin=segment["object_origin_utc"][:19].replace("T"," ")
        selected_start=segment["clamped_start_utc"][:19].replace("T"," ")
        selected_end=segment["clamped_end_utc"][:19].replace("T"," ")
        direct.append(f"SELECT 'temperature_2m'::VARCHAR AS variable, lat::FLOAT AS lat, lon::FLOAT AS lon, valid_time, value::FLOAT AS value, {sql_literal(segment['object_url'])}::VARCHAR AS source_object FROM read_om({sql_literal(uri)}, domain := 'copernicus_era5', dimensions := map(['/'], [['lat','lon','time']]), axes := {{'time':{{'axis':'time','start':TIMESTAMP {sql_literal(origin)},'step':INTERVAL '3600 seconds'}}}}) WHERE valid_time BETWEEN TIMESTAMP {sql_literal(selected_start)} AND TIMESTAMP {sql_literal(selected_end)} AND lat BETWEEN {bbox['lat_min']} AND {bbox['lat_max']} AND lon BETWEEN {bbox['lon_min']} AND {bbox['lon_max']}")
    oracle=" UNION ALL ".join(direct)
    archive=f"SELECT variable::VARCHAR AS variable, lat::FLOAT AS lat, lon::FLOAT AS lon, valid_time, value::FLOAT AS value, source_object::VARCHAR AS source_object FROM read_parquet({sql_literal(str(path))})"
    mismatch=f"WITH archive AS ({archive}), oracle AS ({oracle}), mismatches AS ((SELECT * FROM archive EXCEPT ALL SELECT * FROM oracle) UNION ALL (SELECT * FROM oracle EXCEPT ALL SELECT * FROM archive)) SELECT * FROM mismatches LIMIT 1"
    check=client.request("query",{"sql":mismatch,"result_id":result_id,"purpose":"job","limits":{"rows":1,"bytes":1048576}},timeout=timeout)
    assert check["result_ref"]["rows"]==0,check
    return {"snapshot_id":result["snapshot"]["snapshot_id"],"rows":expected_rows,
        "segments":len(plan["segments"]),"sources":[segment["object_url"] for segment in plan["segments"]],
        "direct_read_mismatches":0}


def verify_djf_and_wind(client: owc.WorkerClient, workdir: Path, timeout: float) -> dict:
    bbox={"lat_min":30.0,"lat_max":30.5,"lon_min":120.0,"lon_max":120.5}
    def plan_and_materialize(request: dict, tag: str) -> tuple[dict,dict,Path]:
        plan_body={key:value for key,value in request.items() if key!="force_refresh"}
        plan=client.request("archive_plan",plan_body,timeout=60)["plan"]
        result=client.request("archive_materialize",request,timeout=timeout)
        path=workdir/"data"/"snapshots"/(result["snapshot"]["snapshot_id"]+".parquet")
        assert path.is_file(),path
        return plan,result,path
    def direct_object(segment: dict, *, variable: str | None = None) -> str:
        uri=segment["object_url"].replace("s3://openmeteo/","https://openmeteo.s3.amazonaws.com/")
        origin=segment["object_origin_utc"][:19].replace("T"," ")
        start=segment["clamped_start_utc"][:19].replace("T"," ")
        end=segment["clamped_end_utc"][:19].replace("T"," ")
        extra=f", {sql_literal(variable)}::VARCHAR AS archive_variable" if variable else ""
        return (f"SELECT lat::FLOAT AS lat, lon::FLOAT AS lon, valid_time, value::FLOAT AS value{extra} "
            f"FROM read_om({sql_literal(uri)}, domain := 'copernicus_era5', dimensions := map(['/'], [['lat','lon','time']]), "
            f"axes := {{'time':{{'axis':'time','start':TIMESTAMP {sql_literal(origin)},'step':INTERVAL '3600 seconds'}}}}) "
            f"WHERE valid_time BETWEEN TIMESTAMP {sql_literal(start)} AND TIMESTAMP {sql_literal(end)} "
            f"AND lat BETWEEN {bbox['lat_min']} AND {bbox['lat_max']} AND lon BETWEEN {bbox['lon_min']} AND {bbox['lon_max']}")

    djf_request=materialize(ENTRY_ID,"2021-12-01T00:00:00Z","2022-02-28T23:00:00Z",bbox,
        {"kind":"seasonal","op":"mean","seasons":["djf"],"djf_year_convention":"jan_feb_year"})
    djf_plan,djf_result,djf_path=plan_and_materialize(djf_request,"djf")
    assert djf_result["snapshot"]["rows"]==9 and djf_plan["total_objects"]==5,djf_result
    raw=" UNION ALL ".join(direct_object(segment) for segment in djf_plan["segments"])
    oracle=("SELECT 'temperature_2m'::VARCHAR AS variable, lat, lon, '2022-DJF'::VARCHAR AS time_bucket, "
        "2022::INTEGER AS year, 'DJF'::VARCHAR AS season, sum(value)/nullif(count(value),0) AS value, "
        "count(value)::BIGINT AS sample_count, min(value) AS min_value, max(value) AS max_value "
        f"FROM ({raw}) AS direct_values GROUP BY lat,lon")
    archive=(f"SELECT variable::VARCHAR AS variable, lat::FLOAT AS lat, lon::FLOAT AS lon, time_bucket::VARCHAR AS time_bucket, "
        f"year::INTEGER AS year, season::VARCHAR AS season, value::DOUBLE AS value, sample_count::BIGINT AS sample_count, "
        f"min_value::FLOAT AS min_value, max_value::FLOAT AS max_value FROM read_parquet({sql_literal(str(djf_path))})")
    mismatch=f"WITH archive AS ({archive}), oracle AS ({oracle}), mismatches AS ((SELECT * FROM archive EXCEPT ALL SELECT * FROM oracle) UNION ALL (SELECT * FROM oracle EXCEPT ALL SELECT * FROM archive)) SELECT * FROM mismatches LIMIT 1"
    djf_check=client.request("query",{"sql":mismatch,"result_id":"archive-djf-seam-oracle","purpose":"job","limits":{"rows":1,"bytes":1048576}},timeout=timeout)
    assert djf_check["result_ref"]["rows"]==0,djf_check

    wind_request=materialize("copernicus_era5.wind_u_component_10m","2021-12-31T22:00:00Z","2022-01-01T01:00:00Z",bbox,{"kind":"hourly"})
    wind_request["variable"]={"kind":"vector_magnitude","u_entry_id":"copernicus_era5.wind_u_component_10m","v_entry_id":"copernicus_era5.wind_v_component_10m","output_name":"wind_speed_10m"}
    wind_plan,wind_result,wind_path=plan_and_materialize(wind_request,"wind")
    assert wind_result["snapshot"]["rows"]==36 and wind_plan["total_objects"]==4,wind_result
    wind_raw=" UNION ALL ".join(direct_object(segment,variable=segment["variable_name"]) for segment in wind_plan["segments"])
    wind_oracle=("SELECT 'wind_speed_10m'::VARCHAR AS variable, lat, lon, valid_time, "
        "sqrt(power(max(value) FILTER (WHERE archive_variable='wind_u_component_10m'),2)+ "
        "power(max(value) FILTER (WHERE archive_variable='wind_v_component_10m'),2))::FLOAT AS value "
        f"FROM ({wind_raw}) AS components GROUP BY lat,lon,valid_time")
    wind_archive=(f"SELECT variable::VARCHAR AS variable, lat::FLOAT AS lat, lon::FLOAT AS lon, valid_time, value::FLOAT AS value "
        f"FROM read_parquet({sql_literal(str(wind_path))})")
    wind_mismatch=f"WITH archive AS ({wind_archive}), oracle AS ({wind_oracle}), mismatches AS ((SELECT * FROM archive EXCEPT ALL SELECT * FROM oracle) UNION ALL (SELECT * FROM oracle EXCEPT ALL SELECT * FROM archive)) SELECT * FROM mismatches LIMIT 1"
    wind_check=client.request("query",{"sql":wind_mismatch,"result_id":"archive-wind-seam-oracle","purpose":"job","limits":{"rows":1,"bytes":1048576}},timeout=timeout)
    assert wind_check["result_ref"]["rows"]==0,wind_check
    return {"djf":{"rows":djf_result["snapshot"]["rows"],"objects":djf_plan["total_objects"],"jan_feb_year":"2022","direct_read_mismatches":0},
        "paired_wind":{"rows":wind_result["snapshot"]["rows"],"objects":wind_plan["total_objects"],"components_joined_hourly":True,"direct_read_mismatches":0}}


def archive_cli(binary: Path, bootstrap: Path, *arguments: str) -> dict:
    completed = subprocess.run([str(binary), "--bootstrap", str(bootstrap), *arguments],
                              capture_output=True, text=True, timeout=180)
    if completed.returncode!=0:
        raise RuntimeError(f"omo-archive {' '.join(arguments)} failed: {completed.stderr[-2000:]}")
    try:
        return json.loads(completed.stdout)
    except json.JSONDecodeError as error:
        raise RuntimeError(f"omo-archive returned non-JSON stdout: {completed.stdout[-1000:]!r}; {error}") from error


def main() -> int:
    import argparse
    parser = argparse.ArgumentParser()
    parser.add_argument("--worker", type=Path, default=Path("target/debug/omo-worker"))
    parser.add_argument("--timeout", type=float, default=900.0)
    args = parser.parse_args()
    root = Path.cwd()
    report: dict = {"scenario": "ci_verify_era5", "platform": owc.detect_platform()}
    online = offline = None
    phase = "bootstrap"
    with tempfile.TemporaryDirectory(prefix="omo-ci-era5-") as tmp:
        workdir = Path(tmp)
        try:
            artifact = owc.stage_artifact(root, workdir)
            online_config = owc.bootstrap_config(root, artifact, workdir)
            online_config["install_spatial_before_lock"] = True
            online_bootstrap_path=workdir/"online-bootstrap.json"
            online_bootstrap_path.write_text(json.dumps(online_config,indent=2)+"\n")
            cli_binary=args.worker.resolve().with_name("omo-archive")
            if not cli_binary.is_file():raise FileNotFoundError(f"omo-archive CLI missing: {cli_binary}")
            online = owc.WorkerClient(args.worker.resolve(), online_config)
            phase = "live_archive"

            # V1 seam and V2 unpadded chunk read share the same catalog-resolved entry.
            seam = materialize(ENTRY_ID, "2021-12-31T00:00:00Z", "2022-01-02T00:00:00Z",
                               {"lat_min": 30.0, "lat_max": 30.5, "lon_min": 120.0, "lon_max": 120.5},
                               {"kind": "hourly"})
            seam_result = online.request("archive_materialize", seam, timeout=args.timeout)
            assert seam_result["snapshot"]["rows"] > 0, seam_result
            seam_inspect = online.request("snapshot_inspect", {"snapshot_id": seam_result["snapshot"]["snapshot_id"]}, timeout=60)
            sources = seam_inspect["sidecar"]["sources"]["objects"]
            assert any("year_2021.om" in source for source in sources), sources
            assert any("chunk_904.om" in source for source in sources), sources
            assert seam_result.get("scan_metrics", {}).get("objects_completed") == 2, seam_result
            report["seam"] = {"snapshot_id": seam_result["snapshot"]["snapshot_id"],
                              "rows": seam_result["snapshot"]["rows"], "sources": sources,
                              "scan_metrics": seam_result.get("scan_metrics", {})}
            report["grid_seam_528"] = verify_grid_window(online,workdir,args.timeout,
                "2021-12-20T00:00:00Z","2022-01-10T23:00:00Z",
                {"lat_min":30.0,"lat_max":30.5,"lon_min":120.0,"lon_max":120.5},4752,"archive-grid-seam-528")
            report["chunk_904_905"] = verify_grid_window(online,workdir,args.timeout,
                "2022-01-12T00:00:00Z","2022-01-13T23:00:00Z",
                {"lat_min":30.0,"lat_max":30.5,"lon_min":120.0,"lon_max":120.5},432,"archive-chunk-904-905")
            report["station_seam"] = verify_station_seam(online, workdir, args.timeout)
            report["padded_series_fixture"] = verify_padded_series_fixture(online, root, args.timeout)
            report["djf_and_wind"] = verify_djf_and_wind(online, workdir, args.timeout)

            # The local coverage gate must reject before any remote object scan.
            sst = materialize("copernicus_era5.sea_surface_temperature", "2020-01-01T00:00:00Z",
                              "2020-01-02T00:00:00Z", seam["spatial_scope"], {"kind": "hourly"})
            sst["variable"]["entry_id"] = "copernicus_era5.sea_surface_temperature"
            try:
                online.request("archive_materialize", sst, timeout=args.timeout)
                raise AssertionError("2020 SST request unexpectedly materialized")
            except RuntimeError as error:
                detail = str(error)
                assert "coverage" in detail.lower(), detail
                assert not any(event.get("stage")=="reading" for event in online.last_progress),online.last_progress
                report["sst_2020"] = {"status": "coverage_rejected", "remote_reads": 0, "detail": detail[:500]}

            # V4-sized local fixture exercises year objects and seasonal aggregation.
            seasonal = materialize(ENTRY_ID, "2018-01-01T00:00:00Z", "2021-01-01T00:00:00Z",
                                   {"lat_min": 20.0, "lat_max": 21.0,
                                    "lon_min": 100.0, "lon_max": 101.0},
                                   {"kind": "seasonal", "op": "mean"})
            seasonal_result = online.request("archive_materialize", seasonal, timeout=args.timeout)
            seasonal_id = seasonal_result["snapshot"]["snapshot_id"]
            report["seasonal"] = {"snapshot_id": seasonal_id,
                                   "rows": seasonal_result["snapshot"]["rows"]}
            online.close(); online = None
            phase = "offline_and_spatial"

            offline_config = dict(online_config)
            offline_config["no_network"] = True
            offline_bootstrap_path=workdir/"offline-bootstrap.json"
            offline_bootstrap_path.write_text(json.dumps(offline_config,indent=2)+"\n")
            offline = owc.WorkerClient(args.worker.resolve(), offline_config)
            cached = offline.request("archive_materialize", seasonal, timeout=args.timeout)
            assert cached.get("cache_hit") is True, cached
            assert cached.get("scan_metrics", {}).get("remote_bytes") == 0, cached
            seasonal_inspect = offline.request("snapshot_inspect", {"snapshot_id": seasonal_id}, timeout=60)
            verified = offline.request("snapshot_verify", {"snapshot_id": seasonal_id}, timeout=60)
            assert verified.get("all_ok") is True, verified
            listed = offline.request("snapshot_list", {"include_recovery": True, "limit": 20}, timeout=60)
            assert any(item.get("snapshot_id") == seasonal_id for item in listed.get("snapshots", [])), listed
            queried = offline.request("snapshot_query", {"snapshot_id": seasonal_id, "offset": 0,
                "limits": {"rows": 4096, "bytes": 16777216}}, timeout=60)
            query_ref = queried.get("result_ref", {})
            assert query_ref.get("rows", 0) <= 4096 and Path(query_ref.get("path", "")).is_file(), queried
            export_path = workdir / "seasonal-export.parquet"
            exported = offline.request("snapshot_export", {"snapshot_id": seasonal_id,
                "target": str(export_path), "overwrite_confirmed": False}, timeout=60)
            assert export_path.is_file() and exported.get("data_sha256") == seasonal_inspect["sidecar"]["data"]["sha256"], exported
            gc_preview = offline.request("snapshot_gc", {"snapshot_ids": [], "dry_run": True}, timeout=60)
            assert gc_preview.get("removed_snapshots") == [], gc_preview
            report["offline_reuse"] = {"cache_hit": True, "remote_bytes": 0,
                                        "verified": verified["all_ok"], "listed": True,
                                        "query_rows": query_ref["rows"], "exported": True,
                                        "gc_dry_run": True}
            global_request=materialize(ENTRY_ID,"1945-01-01T00:00:00Z","2024-12-31T23:00:00Z",
                {"lat_min":-90.0,"lat_max":90.0,"lon_min":-180.0,"lon_max":179.75},{"kind":"hourly"})
            global_plan_request={key:value for key,value in global_request.items() if key!="force_refresh"}
            global_plan=offline.request("archive_plan",global_plan_request,timeout=60)
            assert global_plan["plan"]["budget_check"]["kind"]=="exceeded",global_plan
            assert len(global_plan["plan"]["segments"])==130,global_plan["plan"]
            try:
                offline.request("archive_materialize",global_request,timeout=60)
                raise AssertionError("over-budget materialization unexpectedly started")
            except RuntimeError as error:
                assert "budget_exceeded" in str(error).lower(),str(error)
                assert not any(event.get("stage")=="reading" for event in offline.last_progress),offline.last_progress
            tiny_output=dict(seam);tiny_output["budget"]={**BUDGET,"max_output_rows":1};tiny_output["force_refresh"]=True
            try:
                offline.request("archive_materialize",tiny_output,timeout=60)
                raise AssertionError("over-output-limit materialization unexpectedly started")
            except RuntimeError as error:
                assert "budget_exceeded" in str(error).lower(),str(error)
                assert not any(event.get("stage")=="reading" for event in offline.last_progress),offline.last_progress
            metadata_request={key:value for key,value in seam.items() if key!="force_refresh"};metadata_request["probe_remote_meta"]=True
            try:
                offline.request("archive_plan",metadata_request,timeout=60)
                raise AssertionError("offline static metadata probe unexpectedly succeeded")
            except RuntimeError as error:
                assert "capability" in str(error).lower(),str(error)
            report["budget_preflight"]={"global_objects":len(global_plan["plan"]["segments"]),"over_budget_rejected_before_read":True,"output_rows_rejected_before_read":True,"metadata_probe_offline_capability":True}
            offline.close();offline=None
            cli_list=archive_cli(cli_binary,offline_bootstrap_path,"snapshot","list","--limit","20")
            cli_inspect=archive_cli(cli_binary,offline_bootstrap_path,"snapshot","inspect",seasonal_id)
            cli_verify=archive_cli(cli_binary,offline_bootstrap_path,"snapshot","verify",seasonal_id)
            cli_query=archive_cli(cli_binary,offline_bootstrap_path,"snapshot","query",seasonal_id,"--max-rows","4096")
            cli_export_path=workdir/"seasonal-cli-export.parquet"
            cli_export=archive_cli(cli_binary,offline_bootstrap_path,"snapshot","export",seasonal_id,"--target",str(cli_export_path))
            cli_gc=archive_cli(cli_binary,offline_bootstrap_path,"snapshot","gc","--dry-run","--id",seasonal_id)
            assert any(item.get("snapshot_id")==seasonal_id for item in cli_list.get("snapshots",[])),cli_list
            assert cli_inspect["sidecar"]["snapshot_id"]==seasonal_id,cli_inspect
            assert cli_verify.get("all_ok") is True,cli_verify
            assert cli_query["result_ref"]["rows"]<=4096,cli_query
            assert cli_export_path.is_file() and cli_export.get("data_sha256")==seasonal_inspect["sidecar"]["data"]["sha256"],cli_export
            assert seasonal_id in cli_gc.get("removed_snapshots",[]),cli_gc
            report["snapshot_cli"]={"list":True,"inspect":True,"verify":True,"query_rows":cli_query["result_ref"]["rows"],"export":True,"gc_dry_run":True}
            offline=owc.WorkerClient(args.worker.resolve(),offline_config)
            post_gc_verify=offline.request("snapshot_verify",{"snapshot_id":seasonal_id},timeout=60)
            assert post_gc_verify.get("all_ok") is True,post_gc_verify

            polygon = root / "fixtures/era5/polygons/miniatures.geojson"
            aggregate = offline.request("spatial_aggregate", {
                "source_snapshot_id": seasonal_id,
                "boundary": {"path": str(polygon.resolve()), "id_column": "feature_id",
                             "name_column": "feature_name", "invalid_geometry_policy": "make_valid"},
                "small_polygon_policy": "nearest_centroid",
                "force_refresh": False,
            }, timeout=args.timeout)
            aggregate_id = aggregate["snapshot"]["snapshot_id"]
            assert aggregate["snapshot"]["rows"] > 0, aggregate
            aggregate_inspect = offline.request("snapshot_inspect", {"snapshot_id": aggregate_id}, timeout=60)
            assert isinstance(aggregate.get("diagnostics"), list), aggregate
            assert aggregate_inspect["sidecar"].get("engine") is not None, aggregate_inspect["sidecar"]
            aggregate_lineage = aggregate_inspect["sidecar"]["lineage"]
            assert aggregate_lineage["parent_snapshots"][0]["snapshot_id"] == seasonal_id, aggregate_lineage
            assert aggregate_lineage["boundary"] is not None, aggregate_lineage
            report["spatial_aggregate"] = {"snapshot_id": aggregate_id,
                                            "rows": aggregate["snapshot"]["rows"],
                                            "parent_lineage": True, "boundary_lineage": True}
            projected_path=workdir/"projected-boundary.geojson"
            projected_path.write_text(json.dumps({"type":"FeatureCollection","name":"projected","crs":{"type":"name","properties":{"name":"EPSG:3857"}},"features":[{"type":"Feature","properties":{"feature_id":"P1"},"geometry":{"type":"Polygon","coordinates":[[[0,0],[1000,0],[1000,1000],[0,1000],[0,0]]]}}]}),encoding="utf-8")
            try:
                offline.request("spatial_aggregate",{"source_snapshot_id":seasonal_id,"boundary":{"path":str(projected_path.resolve()),"id_column":"feature_id","invalid_geometry_policy":"reject"},"small_polygon_policy":"strict_empty","force_refresh":True},timeout=60)
                raise AssertionError("projected CRS aggregation unexpectedly succeeded")
            except RuntimeError as error:
                assert "crs" in str(error).lower() or "wgs84" in str(error).lower(),str(error)
            report["projected_crs_aggregation"]={"rejected":True,"snapshot_published":False}

            events_path = root / "fixtures/era5/events.csv"
            auxiliary = offline.request("aux_register", {"path": str(events_path.resolve())}, timeout=60)
            assert auxiliary["table"]["row_count"] > 0, auxiliary
            report["aux_register"] = {"row_count": auxiliary["table"]["row_count"],
                                      "sha256": auxiliary["table"]["sha256"]}
            composite = offline.request("event_composite", {
                "spec": {
                    "source_snapshot_id": seasonal_id,
                    "value_column": "value",
                    "slice_column": "season",
                    "event_table": {"path_or_table_id": str((root / "fixtures/era5/events.csv").resolve()),
                                    "year_column": "year", "slice_column": "season", "filter": []},
                    "baseline": {"kind": "fixed_period", "start_year": 2018, "end_year": 2019},
                    "compute_rel_pct": True,
                    "min_baseline_abs": 1.0,
                    "zero_epsilon": 0.0,
                    "consistency": {"consistent_min_ratio": 0.75, "leaning_min_ratio": 0.5,
                                    "consistent_min_count": 2, "min_valid_events": 1},
                    "force_refresh": False,
                },
            }, timeout=args.timeout)
            assert composite["snapshot"]["rows"] > 0, composite
            assert isinstance(composite.get("diagnostics"), list), composite
            composite_inspect = offline.request("snapshot_inspect", {"snapshot_id": composite["snapshot"]["snapshot_id"]}, timeout=60)
            composite_lineage = composite_inspect["sidecar"]["lineage"]
            assert composite_lineage["parent_snapshots"][0]["snapshot_id"] == seasonal_id, composite_lineage
            assert composite_lineage["auxiliary_table"] is not None, composite_lineage
            report["event_composite"] = {"snapshot_id": composite["snapshot"]["snapshot_id"],
                                          "rows": composite["snapshot"]["rows"],
                                          "parent_lineage": True, "auxiliary_lineage": True}
            report["status"] = "passed"
            print(json.dumps(report, sort_keys=True))
            return 0
        except (OSError, EOFError, TimeoutError, RuntimeError) as error:
            if is_network(error) and phase in ("bootstrap", "live_archive"):
                report.update({"status": "skipped(network)", "detail": str(error)[:500]})
                print(json.dumps(report, sort_keys=True))
                return 0
            report.update({"status": "failed", "detail": str(error)[:1000]})
            print(json.dumps(report, sort_keys=True))
            return 1
        except AssertionError as error:
            report.update({"status": "failed", "detail": f"invariant violated: {error}"})
            print(json.dumps(report, sort_keys=True))
            return 1
        finally:
            if online is not None:
                online.close()
            if offline is not None:
                offline.close()


if __name__ == "__main__":
    sys.exit(main())
