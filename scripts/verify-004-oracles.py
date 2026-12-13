#!/usr/bin/env python3
"""Independent NumPy/Shapely oracles for feature 004 exported CSV snapshots."""
import argparse, csv, json, math, sys
from collections import defaultdict
from pathlib import Path

TOL=1e-5
R=6_371_229.0

def rows(path):
    with open(path,newline='',encoding='utf-8') as f:return list(csv.DictReader(f))
def num(value):
    try:
        x=float(value)
        return x if math.isfinite(x) else None
    except (TypeError,ValueError):return None
def close(a,b):
    if a is None or b is None:return a is None and b is None
    return abs(a-b)<=TOL

def verify_polygon(args):
    import numpy as np
    from shapely.geometry import Point,shape
    from shapely import make_valid
    source=rows(args.source);actual=rows(args.actual)
    polygons=json.loads(Path(args.polygons).read_text(encoding='utf-8'))['features']
    cells=sorted({(float(r['lat']),float(r['lon'])) for r in source})
    slices=sorted({(r.get('variable',''),r.get('time_bucket') or r.get('valid_time'),r.get('year',''),r.get('season','')) for r in source})
    lookup={(float(r['lat']),float(r['lon']),r.get('variable',''),r.get('time_bucket') or r.get('valid_time'),r.get('year',''),r.get('season','')):num(r.get('value')) for r in source}
    expected=[]
    for feature in polygons:
        props=feature['properties'];fid=str(props[args.id_column]);name=str(props.get(args.name_column or 'feature_name',fid));geom=shape(feature['geometry'])
        if not geom.is_valid:geom=make_valid(geom)
        covered=[cell for cell in cells if geom.covers(Point(cell[1],cell[0]))]
        matches=[(lat,lon,'covers',0.0) for lat,lon in covered]
        if not matches and args.policy=='nearest-centroid' and cells:
            c=geom.centroid;clat,clon=c.y,c.x
            def distance(cell):
                lat,lon=map(math.radians,(cell[0],cell[1]));a=math.radians(clat);o=math.radians(clon)
                h=math.sin((a-lat)/2)**2+math.cos(lat)*math.cos(a)*math.sin((o-lon)/2)**2
                return 2*R*math.asin(math.sqrt(h))
            lat,lon=min(cells,key=lambda cell:(distance(cell),cell[0],cell[1]));matches=[(lat,lon,'nearest_centroid',distance((lat,lon)))]
        for variable,time_bucket,year,season in slices:
            vals=[];weights=[]
            for lat,lon,method,distance_m in matches:
                value=lookup.get((lat,lon,variable,time_bucket,year,season))
                if value is not None:vals.append(value);weights.append(max(math.cos(math.radians(lat)),0.0))
            weighted=sum(v*w for v,w in zip(vals,weights))/sum(weights) if vals and sum(weights)>0 else None
            expected.append({'feature_id':fid,'feature_name':name,'variable':variable,'time_bucket':time_bucket,'year':year,'season':season,'area_weighted_mean':weighted,'unweighted_mean':float(np.mean(vals)) if vals else None,'sum':sum(vals) if vals else None,'min':min(vals) if vals else None,'max':max(vals) if vals else None,'cell_count':len(vals),'match_method':matches[0][2] if matches else 'strict_empty','distance_m':matches[0][3] if matches else None})
    compare(args,expected,actual,['feature_id','variable','time_bucket'],['area_weighted_mean','unweighted_mean','sum','min','max','distance_m'],['cell_count','match_method'])

def verify_composite(args):
    import numpy as np
    source=rows(args.source);events=rows(args.events);actual=rows(args.actual)
    entities=['feature_id','feature_name'] if source and 'feature_id' in source[0] else ['lat','lon']
    slice_col=args.slice_column
    def slice_key(r):return str(r.get(slice_col,'all')) if slice_col else str(r.get('season','all'))
    event_slices={slice_key(r) for r in source}
    selected=[]
    for event in events:
        if args.event_filter:
            k,v=args.event_filter.split('=',1)
            if event.get(k)!=v:continue
        year=num(event.get(args.event_year_column))
        if year is None or int(year)!=year:raise ValueError('event year is not an integer')
        if args.event_slice_column:
            selected.append((int(year),str(event.get(args.event_slice_column,''))))
        else:
            selected.extend((int(year),s) for s in event_slices)
    selected=sorted(set(selected))
    keyed={}
    for row in source:
        entity=tuple(row[c] for c in entities);key=entity+(int(float(row['year'])),slice_key(row))
        if key in keyed:raise ValueError(f'duplicate source key {key}')
        keyed[key]=num(row[args.value_column])
    base_groups=defaultdict(list)
    for key,value in keyed.items():
        if value is not None:base_groups[(key[:len(entities)],key[-1])].append((key[-2],value))
    by_entity=sorted({key[:len(entities)] for key in keyed})
    outputs=[]
    for entity in by_entity:
      for target_slice in sorted({s for _,s in selected}):
        target_events=[year for year,s in selected if s==target_slice]
        anomalies=[];zs=[];rel=[]
        for event_year in target_events:
            pool=base_groups[(entity,target_slice)]
            if args.baseline=='fixed': pool=[(y,v) for y,v in pool if args.start_year<=y<=args.end_year]
            else: pool=[(y,v) for y,v in pool if event_year-args.half_window<=y<=event_year+args.half_window and (not args.exclude_event_year or y!=event_year)]
            vals=np.array([v for _,v in pool],dtype=float)
            required=args.min_baseline_years if args.baseline=='rolling' else 1
            mu=float(vals.mean()) if len(vals)>=required else None
            sigma=float(vals.std(ddof=1)) if len(vals)>=max(required,2) else None
            value=keyed.get(entity+(event_year,target_slice))
            anomaly=value-mu if value is not None and mu is not None else None
            z=anomaly/sigma if anomaly is not None and sigma is not None and sigma>0 else None
            pct=(anomaly/mu)*100 if args.relative and anomaly is not None and mu is not None and abs(mu)>=args.min_baseline_abs else None
            anomalies.append(anomaly);zs.append(z);rel.append(pct)
        valid=[v for v in anomalies if v is not None];positive=sum(v>args.zero_epsilon for v in valid);negative=sum(v< -args.zero_epsilon for v in valid);zero=sum(abs(v)<=args.zero_epsilon for v in valid);same=max(positive,negative);ratio=same/len(valid) if valid else None
        if len(valid)<args.min_valid_events:tier='insufficient_data'
        elif ratio>=args.consistent_ratio and (args.consistent_count is None or same>=args.consistent_count):tier='consistent'
        elif ratio>=args.leaning_ratio:tier='leaning'
        else:tier='inconsistent'
        outputs.append(dict(zip(entities,entity),slice_key=target_slice,event_count=len(target_events),valid_count=len(valid),mean_anomaly=float(np.mean(valid)) if valid else None,std_anomaly=float(np.mean([x for x in zs if x is not None])) if any(x is not None for x in zs) else None,rel_pct_change=float(np.mean([x for x in rel if x is not None])) if any(x is not None for x in rel) else None,positive_count=positive,negative_count=negative,zero_count=zero,same_sign_count=same,dominant_sign=1 if positive>negative else -1 if negative>positive else 0,consistency_ratio=ratio,consistency_tier=tier))
    compare(args,outputs,actual,['slice_key']+entities,['mean_anomaly','std_anomaly','rel_pct_change','consistency_ratio'],['event_count','valid_count','positive_count','negative_count','zero_count','same_sign_count','dominant_sign','consistency_tier'])

def compare(args,expected,actual,keys,floats,exact):
    key=lambda r:tuple(str(r.get(k,'')) for k in keys)
    exp={key(r):r for r in expected};got={key(r):r for r in actual}
    if set(exp)!=set(got):raise AssertionError(f'row key mismatch: missing={len(set(exp)-set(got))}, extra={len(set(got)-set(exp))}')
    for k,er in exp.items():
        ar=got[k]
        for col in exact:
            left=er.get(col);right=ar.get(col)
            if isinstance(left,int):
                right_num=num(right)
                if right_num is None or int(right_num)!=left:raise AssertionError(f'{k} {col}: expected {left}, got {right}')
            elif str(left)!=str(right):raise AssertionError(f'{k} {col}: expected {left}, got {right}')
        for col in floats:
            if not close(num(er.get(col)),num(ar.get(col))):raise AssertionError(f'{k} {col}: expected {er.get(col)}, got {ar.get(col)}')
    print(json.dumps({'status':'pass','rows':len(expected),'max_abs_tolerance':TOL},sort_keys=True))

def main():
    p=argparse.ArgumentParser();sub=p.add_subparsers(dest='mode',required=True)
    q=sub.add_parser('polygon');q.add_argument('--source',required=True);q.add_argument('--polygons',required=True);q.add_argument('--actual',required=True);q.add_argument('--id-column',default='feature_id');q.add_argument('--name-column',default='feature_name');q.add_argument('--policy',choices=['nearest-centroid','strict-empty'],default='nearest-centroid');q.set_defaults(func=verify_polygon)
    q=sub.add_parser('composite');q.add_argument('--source',required=True);q.add_argument('--events',required=True);q.add_argument('--actual',required=True);q.add_argument('--value-column',default='value');q.add_argument('--slice-column');q.add_argument('--event-year-column',default='year');q.add_argument('--event-slice-column',default='season');q.add_argument('--event-filter');q.add_argument('--baseline',choices=['fixed','rolling'],default='fixed');q.add_argument('--start-year',type=int,required=True);q.add_argument('--end-year',type=int,required=True);q.add_argument('--half-window',type=int,default=5);q.add_argument('--exclude-event-year',action='store_true');q.add_argument('--min-baseline-years',type=int,default=3);q.add_argument('--relative',action='store_true');q.add_argument('--min-baseline-abs',type=float,default=1.0);q.add_argument('--zero-epsilon',type=float,default=0.0);q.add_argument('--consistent-ratio',type=float,default=.8);q.add_argument('--leaning-ratio',type=float,default=.6);q.add_argument('--consistent-count',type=int);q.add_argument('--min-valid-events',type=int,default=3);q.set_defaults(func=verify_composite)
    args=p.parse_args()
    try:args.func(args)
    except Exception as e:print(f'FAIL: {e}',file=sys.stderr);return 1
    return 0
if __name__=='__main__':raise SystemExit(main())
