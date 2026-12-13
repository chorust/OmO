#!/usr/bin/env python3
"""Persistent-worker V3 local planning and V4 offline snapshot latency benchmark."""
from __future__ import annotations
import argparse, json, math, os, statistics, subprocess, sys, time
from pathlib import Path
from omo_worker_client import WorkerClient

ROOT=Path(__file__).resolve().parents[1]

def percentile(values,p):
    ordered=sorted(values);index=max(0,min(len(ordered)-1,math.ceil(p*len(ordered))-1));return ordered[index]
def run_worker(worker,config):return WorkerClient(worker,config)
def main():
    p=argparse.ArgumentParser();p.add_argument('--mode',choices=['v3','v4','both'],default='both');p.add_argument('--bootstrap',type=Path);p.add_argument('--offline-bootstrap',type=Path);p.add_argument('--snapshot-id');p.add_argument('--columns',default='');p.add_argument('--max-rows',type=int,default=4096);p.add_argument('--repeat',type=int,default=30);p.add_argument('--assert-p95-ms',type=float);p.add_argument('--worker',type=Path,default=ROOT/'target/debug/omo-worker');p.add_argument('--entry',default='copernicus_era5.temperature_2m');p.add_argument('--bbox',default='-90,90,-180,179.75');p.add_argument('--start',default='1945-01-01T00:00:00Z');p.add_argument('--end',default='2024-12-31T23:00:00Z');p.add_argument('--output',type=Path,default=ROOT/'docs/004/evidence/perf-004.json');args=p.parse_args()
    if args.repeat<2:raise SystemExit('--repeat must be at least 2 to report warm-cache statistics')
    if not args.worker.is_file():raise SystemExit(f'worker binary missing: {args.worker}')
    records={};
    if args.mode in ('v3','both'):
        if not args.bootstrap:raise SystemExit('--bootstrap is required for V3')
        config=json.loads(args.bootstrap.read_text());client=run_worker(args.worker.resolve(),config)
        try:
            coords=list(map(float,args.bbox.split(',')))
            if len(coords)!=4:raise SystemExit('--bbox must contain four numbers')
            body={'catalog_entry_id':args.entry,'catalog_version':json.loads((ROOT/'catalog/products.json').read_text())['version'],'variable':{'kind':'single','entry_id':args.entry},'spatial_scope':{'kind':'regional_bbox','lat_min':coords[0],'lat_max':coords[1],'lon_min':coords[2],'lon_max':coords[3]},'start_utc':args.start,'end_utc':args.end,'rollup':{'kind':'hourly'}}
            started=time.perf_counter();plan=client.request('archive_plan',body,timeout=30);elapsed=(time.perf_counter()-started)*1000
            records['v3']={'elapsed_ms':elapsed,'plan':plan.get('plan'),'remote_payload_bytes':0,'assert_under_500ms':elapsed<500}
            if not records['v3']['assert_under_500ms']:raise RuntimeError(f'V3 plan took {elapsed:.2f} ms (limit 500 ms)')
            if plan.get('plan',{}).get('budget_check',{}).get('kind')!='exceeded':raise RuntimeError('80-year global plan did not report an exceeded budget')
        finally:client.close()
    if args.mode in ('v4','both'):
        if not args.bootstrap or not args.offline_bootstrap or not args.snapshot_id:raise SystemExit('--bootstrap, --offline-bootstrap and --snapshot-id are required for V4')
        mode_records={};columns=[x for x in args.columns.split(',') if x]
        online_config=json.loads(args.bootstrap.read_text());offline_config=json.loads(args.offline_bootstrap.read_text())
        if Path(online_config['data_dir']).resolve()!=Path(offline_config['data_dir']).resolve():raise SystemExit('online and no_network bootstraps must share the verified snapshot store')
        for network_mode,bootstrap_path in [('online',args.bootstrap),('no_network',args.offline_bootstrap)]:
            config=json.loads(bootstrap_path.read_text());times=[];result_bytes=[]
            expected_offline=network_mode=='no_network'
            if bool(config.get('no_network',False))!=expected_offline:raise RuntimeError(f'{network_mode} bootstrap has incompatible no_network setting')
            client=run_worker(args.worker.resolve(),config)
            try:
                inspected=client.request('snapshot_inspect',{'snapshot_id':args.snapshot_id},timeout=30)
                data_file=inspected.get('sidecar',{}).get('data',{}).get('file')
                snapshot_path=Path(config['data_dir'])/'snapshots'/data_file if data_file else None
                file_size=snapshot_path.stat().st_size if snapshot_path and snapshot_path.is_file() else None
                if file_size is None:raise RuntimeError('snapshot Parquet is missing from the requested store')
                if hasattr(os,'posix_fadvise'):
                    with snapshot_path.open('rb') as handle:os.posix_fadvise(handle.fileno(),0,0,os.POSIX_FADV_DONTNEED)
                for index in range(args.repeat):
                    started=time.perf_counter();body=client.request('snapshot_query',{'snapshot_id':args.snapshot_id,'columns':columns or None,'offset':0,'limits':{'rows':args.max_rows,'bytes':16*1024*1024}},timeout=30);times.append((time.perf_counter()-started)*1000);ref=body.get('result_ref',{});path=ref.get('path');result_bytes.append(Path(path).stat().st_size if path and Path(path).is_file() else None)
                    if ref.get('rows',0)>args.max_rows:raise RuntimeError('snapshot page exceeded the requested row limit')
                    if result_bytes[-1] is None or result_bytes[-1]>16*1024*1024:raise RuntimeError('Arrow page is missing or exceeds ResultLimits.bytes')
                sidecar=inspected.get('sidecar',{});snapshot_data=sidecar.get('data',{})
                mode_records[network_mode]={'requests':len(times),'first_request_ms':times[0],'warm_p50_ms':statistics.median(times[1:]),'warm_p95_ms':percentile(times[1:],.95),'p95_ms':percentile(times,.95),'max_ms':max(times),'rows_per_page':args.max_rows,'page_bytes':result_bytes,'snapshot_id':args.snapshot_id,'snapshot_sha256':snapshot_data.get('sha256'),'digest_verified_each_request':True,'synthetic_fixture':sidecar.get('parameters',{}).get('synthetic_fixture') is True,'network_isolated':expected_offline,'snapshot_bytes':file_size,'snapshot_rows':snapshot_data.get('rows'),'cache_state':'DONTNEED advised before first query; OS eviction is best-effort; subsequent requests warm'}
            finally:client.close()
        records['v4']={'network_modes':mode_records,'p95_ms':max(record['p95_ms'] for record in mode_records.values()),'assertion_scope':'both online and no_network modes'}
    args.output.parent.mkdir(parents=True,exist_ok=True);args.output.write_text(json.dumps(records,indent=2,sort_keys=True)+'\n');print(json.dumps(records,indent=2,sort_keys=True))
    if args.assert_p95_ms is not None and 'v4' in records and records['v4']['p95_ms']>=args.assert_p95_ms:raise RuntimeError(f"V4 p95 {records['v4']['p95_ms']:.2f} ms exceeds {args.assert_p95_ms} ms")
if __name__=='__main__':
    try:main()
    except Exception as exc:print(f'FAIL: {exc}',file=sys.stderr);raise
