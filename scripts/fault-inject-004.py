#!/usr/bin/env python3
"""Repeatable worker fault probes for Feature 004.

The script only performs network reads when an explicit online bootstrap is
provided. It records unavailable trials as skipped rather than as passes.
"""
from __future__ import annotations
import argparse, json, sys, time, threading, uuid, shutil
from datetime import datetime, timedelta
from pathlib import Path
from omo_worker_client import WorkerClient

ROOT=Path(__file__).resolve().parents[1]
STEPS=("old_sidecar_moved","data_moved","sidecar_moved")

def trial(client, body, expected):
    started=time.perf_counter()
    try:
        result=client.request("archive_materialize",body,timeout=900)
        return {"status":"unexpected_success","elapsed_ms":(time.perf_counter()-started)*1000,"result":result}
    except Exception as exc:  # WorkerClient reports structured failed bodies here.
        detail=str(exc)
        matched=expected.lower() in detail.lower()
        return {"status":"pass" if matched else "unexpected_failure","elapsed_ms":(time.perf_counter()-started)*1000,"expected":expected,"failure":detail[:4000],"progress":[{"stage":event.get("stage"),"details":event.get("details")} for event in client.last_progress if event.get("details") is not None]}

def run_profile(worker, config, request, profile, repeat, expected, step=None, previous=None):
    client=WorkerClient(worker,config)
    results=[]
    try:
        for _ in range(repeat):
            body=json.loads(json.dumps(request))
            if profile=="byte_budget":
                body["budget"]={**body.get("budget",{}),"max_remote_bytes":1}
            elif profile=="deadline":
                body["budget"]={**body.get("budget",{}),"max_duration_s":1}
            elif profile=="commit_step":
                body["fault_inject_commit_step"]=step
            outcome=trial(client,body,expected)
            if profile=="deadline":
                bound_ms=10000
                failure=json.loads(outcome.get("failure","{}")) if isinstance(outcome.get("failure"),str) else {}
                failure_kind=failure.get("kind",{})
                typed_budget=failure_kind.get("kind")=="budget_exceeded" and "max_duration_s" in str(failure_kind.get("detail",""))
                outcome["deadline_budget_s"]=body["budget"]["max_duration_s"]
                outcome["deadline_bound_ms"]=bound_ms
                outcome["typed_budget_exceeded"]=typed_budget
                outcome["status"]="pass" if outcome.get("status")=="pass" and typed_budget and outcome.get("elapsed_ms",bound_ms+1)<=bound_ms else "deadline_not_interrupting_inflight_read"
            results.append(outcome)
        if previous:
            try:
                verified=client.request("snapshot_verify",{"snapshot_id":previous},timeout=60)
                results.append({"status":"prior_snapshot_readable" if verified.get("all_ok") is True else "prior_snapshot_invalid","verification":verified})
            except Exception as exc:
                results.append({"status":"prior_snapshot_invalid","failure":str(exc)[:4000]})
    finally:client.close()
    return results

def cancel_mid_read(worker, config, request, previous, repeat):
    results=[];store=Path(config["data_dir"])
    for trial_index in range(repeat):
        body=json.loads(json.dumps(request));body["force_refresh"]=True
        client=WorkerClient(worker,config);started=time.perf_counter();sent=False;failure=None
        try:
            request_id=client.send("archive_materialize",body)
            deadline=time.monotonic()+180
            while time.monotonic()<deadline:
                event=client.event(deadline)
                if event.get("request_id")!=request_id:continue
                if event.get("kind")=="progress":
                    progress=event.get("body",{});client.last_progress.append(progress)
                    details=progress.get("details",{})
                    if not sent and progress.get("stage")=="reading" and details.get("objects_completed")==0:
                        time.sleep(0.35)
                        client.send("interrupt",{"target_request_id":request_id})
                        sent=True
                elif event.get("kind")=="failed":
                    failure=event.get("body",{});break
                elif event.get("kind")=="result":break
            failure_kind=failure.get("kind",{}) if isinstance(failure,dict) else {}
            cancel_detail=failure_kind.get("detail",{}) if isinstance(failure_kind,dict) else {}
            cancelled=sent and failure_kind.get("kind")=="cancelled" and isinstance(cancel_detail,dict) and cancel_detail.get("level")=="interrupt"
            client.close()
            verified=WorkerClient(worker,config)
            try:
                prior=verified.request("snapshot_verify",{"snapshot_id":previous},timeout=60)
                retry_body=json.loads(json.dumps(body));retry_body["force_refresh"]=True
                retried=verified.request("archive_materialize",retry_body,timeout=900)
                prior_after=verified.request("snapshot_verify",{"snapshot_id":previous},timeout=60)
                owned=[path for path in store.glob("omo-archive-*") if path.is_dir() and (path/".omo-owner").is_file() and (path/".omo-owner").read_text(errors="ignore")=="omo-archive-staging/1\\n"]
                passed=cancelled and prior.get("all_ok") is True and prior_after.get("all_ok") is True and not owned and retried.get("snapshot",{}).get("snapshot_id")!=previous
                results.append({"status":"pass" if passed else "failed","trial":trial_index,"interrupt_sent":sent,"structured_cancellation":cancelled,"failure":failure,"prior_snapshot_readable":prior.get("all_ok") is True and prior_after.get("all_ok") is True,"owned_stages_after_retry":len(owned),"elapsed_ms":round((time.perf_counter()-started)*1000)})
            finally:verified.close()
        except Exception as exc:
            results.append({"status":"failed","trial":trial_index,"interrupt_sent":sent,"failure":str(exc)[:1000]})
            client.close()
    return results

def sigkill_mid_read(worker, config, request, previous, repeat):
    results=[];store=Path(config["data_dir"])
    for trial_index in range(repeat):
        body=json.loads(json.dumps(request));body["force_refresh"]=True
        client=WorkerClient(worker,config);killed=False;started=time.perf_counter()
        try:
            request_id=client.send("archive_materialize",body)
            deadline=time.monotonic()+180
            while time.monotonic()<deadline:
                event=client.event(deadline)
                if event.get("request_id")!=request_id:continue
                if event.get("kind")=="progress":
                    detail=event.get("body",{}).get("details",{})
                    if event.get("body",{}).get("stage")=="reading" and detail.get("objects_completed")==0:
                        client.proc.kill();client.proc.wait();killed=True;break
                elif event.get("kind") in ("result","failed"):
                    break
        except Exception as exc:
            results.append({"status":"failed","trial":trial_index,"error":str(exc)[:1000]});client.close();continue
        client.close()
        owned=lambda:[path for path in store.glob("omo-archive-*") if path.is_dir() and (path/".omo-owner").is_file() and (path/".omo-owner").read_text(errors="ignore")=="omo-archive-staging/1\n"]
        before=owned()
        restart=WorkerClient(worker,config)
        try:
            verified=restart.request("snapshot_verify",{"snapshot_id":previous},timeout=60)
            retry_body=json.loads(json.dumps(body));retry_body["force_refresh"]=True
            retried=restart.request("archive_materialize",retry_body,timeout=900)
            verified_after=restart.request("snapshot_verify",{"snapshot_id":previous},timeout=60)
            remaining=owned()
            passed=killed and bool(before) and not remaining and verified.get("all_ok") is True and verified_after.get("all_ok") is True and retried.get("snapshot",{}).get("snapshot_id")!=previous
            results.append({"status":"pass" if passed else "failed","trial":trial_index,"sigkill":killed,"owned_stages_before_restart":len(before),"owned_stages_after_retry":len(remaining),"previous_snapshot_readable_before_and_after":verified.get("all_ok") is True and verified_after.get("all_ok") is True,"retry_snapshot_id":retried.get("snapshot",{}).get("snapshot_id"),"elapsed_ms":round((time.perf_counter()-started)*1000)})
        except Exception as exc:
            results.append({"status":"failed","trial":trial_index,"sigkill":killed,"owned_stages_before_restart":len(before),"error":str(exc)[:1000]})
        finally:restart.close()
    return results

def cumulative_late_object_crossing(worker, config, request, repeat):
    client=WorkerClient(worker,config);results=[]
    try:
        for _ in range(repeat):
            calibration=json.loads(json.dumps(request));calibration["force_refresh"]=True
            calibration["budget"]={**calibration.get("budget",{}),"max_remote_bytes":536870912}
            client.request("archive_materialize",calibration,timeout=900)
            progress=client.last_progress
            first=next((item.get("details",{}) for item in progress if item.get("stage")=="reading" and item.get("details",{}).get("objects_completed")==1),None)
            if not first or first.get("objects_planned",0)<2 or first.get("remote_bytes",0)<=0:
                results.append({"status":"unverified","reason":"calibration did not report a first object in a multi-object plan","progress":progress});continue
            first_bytes=first["remote_bytes"]
            # Preserve enough room for observed first-object accounting variance, while keeping
            # the cap below the two-object sum so the later object causes the crossing.
            limit=first_bytes+8192
            trial_body=json.loads(json.dumps(request));trial_body["force_refresh"]=True
            trial_body["budget"]={**trial_body.get("budget",{}),"max_remote_bytes":limit}
            try:
                client.request("archive_materialize",trial_body,timeout=900)
                results.append({"status":"unexpected_success","byte_limit":limit})
            except Exception as exc:
                crossing=next((item.get("details",{}) for item in client.last_progress if item.get("details",{}).get("byte_budget_exceeded") is True),None)
                passed= "budget" in str(exc).lower() and crossing is not None and crossing.get("objects_completed")==2 and crossing.get("objects_planned")==2 and crossing.get("remote_bytes",0)>limit
                results.append({"status":"pass" if passed else "unexpected_failure","first_object_bytes":first_bytes,"byte_limit":limit,"failure":str(exc)[:1000],"crossing":crossing})
    finally:client.close()
    return results

def startup_recovery(worker, config, request):
    snapshots=Path(config["data_dir"])/"snapshots"
    snapshots.mkdir(parents=True,exist_ok=True)
    owned=snapshots/f".snap-{'a'*64}-{uuid.uuid4().hex}.parquet.omo-tmp-startup"
    owned.mkdir();(owned/".omo-owner").write_text("omo-export-staging/1\n")
    foreign=snapshots/f".foreign-{uuid.uuid4().hex}.omo-tmp-startup"
    foreign.mkdir();(foreign/"payload").write_text("keep")
    client=WorkerClient(worker,config)
    try:client.request("archive_materialize",request,timeout=60)
    except Exception:pass
    snapshot_id=owned.name[1:].split(".omo-tmp-",1)[0].removesuffix(".parquet")
    try:
        preview=client.request("snapshot_gc",{"snapshot_ids":[snapshot_id],"remove_incomplete":True,"dry_run":True},timeout=60)
        cleanup=client.request("snapshot_gc",{"snapshot_ids":[snapshot_id],"remove_incomplete":True,"dry_run":False},timeout=60)
    except Exception as exc:
        client.close();return {"status":"failed","error":str(exc)}
    client.close()
    classified=snapshot_id in preview.get("removed_incomplete",[]);removed=snapshot_id in cleanup.get("removed_incomplete",[])
    outcome={"status":"pass" if classified and removed and not owned.exists() and foreign.exists() else "failed","classified_incomplete":classified,"owned_stage_removed":removed and not owned.exists(),"foreign_stage_preserved":foreign.exists()}
    shutil.rmtree(foreign,ignore_errors=True)
    return outcome

def retry_and_cache(worker, config, request, repeat):
    results=[]
    for index in range(repeat):
        client=None
        body=json.loads(json.dumps(request));body.pop("fault_inject_commit_step",None)
        start=datetime.fromisoformat(body["start_utc"].replace("Z","+00:00"))+timedelta(days=7*index)
        end=datetime.fromisoformat(body["end_utc"].replace("Z","+00:00"))+timedelta(days=7*index)
        body["start_utc"]=start.isoformat().replace("+00:00","Z");body["end_utc"]=end.isoformat().replace("+00:00","Z");body["force_refresh"]=True
        try:
            client=WorkerClient(worker,config);first=client.request("archive_materialize",body,timeout=900)
            body["force_refresh"]=False;second=client.request("archive_materialize",body,timeout=60)
            passed=first.get("snapshot",{}).get("snapshot_id")==second.get("snapshot",{}).get("snapshot_id") and second.get("cache_hit") is True and second.get("scan_metrics",{}).get("remote_bytes")==0
            results.append({"status":"pass" if passed else "failed","trial":index,"first_snapshot_id":first.get("snapshot",{}).get("snapshot_id"),"second_snapshot_id":second.get("snapshot",{}).get("snapshot_id"),"second_cache_hit":second.get("cache_hit"),"second_remote_bytes":second.get("scan_metrics",{}).get("remote_bytes")})
        except Exception as exc:results.append({"status":"failed","trial":index,"error":str(exc)[:1000]})
        finally:
            if client is not None:client.close()
    return results

def concurrent_requests(worker, config, request):
    body=json.loads(json.dumps(request));body.pop("fault_inject_commit_step",None);body["force_refresh"]=False
    start=datetime.fromisoformat(body["start_utc"].replace("Z","+00:00"));end=datetime.fromisoformat(body["end_utc"].replace("Z","+00:00"));offset=10+uuid.uuid4().int%300;body["start_utc"]=(start+timedelta(days=offset)).isoformat().replace("+00:00","Z");body["end_utc"]=(end+timedelta(days=offset)).isoformat().replace("+00:00","Z")
    second_config=dict(config);second_config["database_path"]=str(Path(config["data_dir"])/"worker-concurrent-2.duckdb")
    clients=[WorkerClient(worker,config),WorkerClient(worker,second_config)]
    barrier=threading.Barrier(2);results=[None,None];errors=[None,None]
    def run(index):
        try:barrier.wait();results[index]=clients[index].request("archive_materialize",body,timeout=900)
        except Exception as exc:errors[index]=str(exc)
    threads=[threading.Thread(target=run,args=(i,)) for i in range(2)]
    for thread in threads:thread.start()
    for thread in threads:thread.join()
    for client in clients:client.close()
    ids=[result.get("snapshot",{}).get("snapshot_id") for result in results if result]
    hits=sum(bool(result.get("cache_hit")) for result in results if result)
    return {"status":"pass" if len(ids)==2 and ids[0]==ids[1] and hits==1 and not any(errors) else "failed","same_snapshot":len(ids)==2 and ids[0]==ids[1],"cache_hits":hits,"errors":errors,"results":results}

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--worker",type=Path,default=ROOT/"target/debug/omo-worker")
    p.add_argument("--bootstrap",type=Path,help="online or offline worker bootstrap JSON")
    p.add_argument("--offline-bootstrap",type=Path,help="no_network bootstrap JSON for offline rejection trials")
    p.add_argument("--request-template",type=Path,help="valid archive_materialize request JSON")
    p.add_argument("--previous-snapshot-id")
    p.add_argument("--repeat","--trials",dest="repeat",type=int,default=10)
    p.add_argument("--output",type=Path,default=ROOT/"docs/004/evidence/fault-inject-004.json")
    args=p.parse_args()
    if args.repeat<10:raise SystemExit("--repeat must be at least 10 for each enabled fault class")
    if not args.worker.is_file():raise SystemExit(f"worker binary missing: {args.worker}")
    report={"required_trials_per_class":args.repeat,"classes":{},"limitations":[]}
    if args.offline_bootstrap and args.request_template:
        config=json.loads(args.offline_bootstrap.read_text());request=json.loads(args.request_template.read_text())
        report["classes"]["offline_uncached"] = run_profile(args.worker.resolve(),config,request,"offline",args.repeat,"remote data unavailable")
        report["classes"]["startup_recovery"]=[startup_recovery(args.worker.resolve(),config,request) for _ in range(args.repeat)]
    else:
        report["limitations"].append("offline_uncached and byte_budget: require --offline-bootstrap and --request-template")
    if args.bootstrap and args.request_template:
        config=json.loads(args.bootstrap.read_text());request=json.loads(args.request_template.read_text())
        report["classes"]["byte_budget"] = run_profile(args.worker.resolve(),config,request,"byte_budget",args.repeat,"budget")
        progress=[entry.get("details",{}) for trial in report["classes"]["byte_budget"] for entry in trial.get("progress",[])]
        planned=max((entry.get("objects_planned",0) for entry in progress),default=0)
        completed=max((entry.get("objects_completed",0) for entry in progress),default=0)
        no_scan_trials=[entry.get("progress",[]) for entry in report["classes"]["byte_budget"]]
        no_scan_ok=all(any(item.get("details",{}).get("objects_planned",0)>1 and item.get("details",{}).get("objects_completed")==1 for item in trial) for trial in no_scan_trials)
        report["classes"]["no_scan_after_byte_crossing"]={"status":"pass" if no_scan_ok and planned>1 and completed==1 else "unverified","trials":len(no_scan_trials),"objects_planned":planned,"objects_completed":completed,"detail":"each trial crossed after the first object; the second planned object was not read"}
        report["classes"]["deadline"] = run_profile(args.worker.resolve(),config,request,"deadline",args.repeat,"max_duration_s")
        report["classes"]["cancel_mid_read"] = cancel_mid_read(args.worker.resolve(),config,request,args.previous_snapshot_id,args.repeat) if args.previous_snapshot_id else {"status":"not_run","reason":"requires --previous-snapshot-id"}
        report["classes"]["sigkill_mid_read"] = sigkill_mid_read(args.worker.resolve(),config,request,args.previous_snapshot_id,args.repeat) if args.previous_snapshot_id else {"status":"not_run","reason":"requires --previous-snapshot-id"}
        report["classes"]["cumulative_late_object_crossing"] = cumulative_late_object_crossing(args.worker.resolve(),config,request,args.repeat)
        for step in STEPS:
            # A worker without the gated feature rejects this field before archive IO.
            profile=f"commit_{step}"
            report["classes"][profile] = run_profile(args.worker.resolve(),config,request,"commit_step",args.repeat,"injected commit interruption",step,args.previous_snapshot_id)
        report["classes"]["retry_and_cache"]=retry_and_cache(args.worker.resolve(),config,request,args.repeat)
        report["classes"]["concurrent_duplicate_requests"]=[concurrent_requests(args.worker.resolve(),config,request) for _ in range(args.repeat)]
    else:
        report["limitations"].append("byte_budget, deadline and three commit-step classes: require --bootstrap and --request-template")
    if "concurrent_duplicate_requests" not in report["classes"]:report["classes"]["concurrent_duplicate_requests"]={"status":"not_run","reason":"requires online bootstrap and request template"}
    if "startup_recovery" not in report["classes"]:report["classes"]["startup_recovery"]={"status":"not_run","reason":"requires offline bootstrap and request template"}
    args.output.parent.mkdir(parents=True,exist_ok=True);args.output.write_text(json.dumps(report,indent=2,sort_keys=True)+"\n")
    print(json.dumps(report,indent=2,sort_keys=True))
    failed=[(name,i,item) for name,items in report["classes"].items() if isinstance(items,list) for i,item in enumerate(items) if item.get("status") not in ("pass","prior_snapshot_readable")]
    failed.extend((name,item) for name,item in report["classes"].items() if isinstance(item,dict) and item.get("status") not in ("pass",))
    not_run=[name for name,item in report["classes"].items() if isinstance(item,dict) and item.get("status")=="not_run"]
    if failed or not_run or report["limitations"]:return 1
    return 0

if __name__=="__main__":
    try:raise SystemExit(main())
    except Exception as exc:print(f"FAIL: {exc}",file=sys.stderr);raise
