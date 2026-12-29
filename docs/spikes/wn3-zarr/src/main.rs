//! Read-only WeatherNext 3 experiment. Fixed run, grid, variables and bounded workload.
use anyhow::{Result, ensure};
use rayon::prelude::*;
use reqwest::blocking::Client;
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    process::Command,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use zarrs::{
    array::Array,
    storage::{
        Bytes, MaybeBytesIterator, ReadableStorageTraits, StorageError, StoreKey,
        byte_range::{ByteRange, ByteRangeIterator},
    },
};

const URL: &str =
    "https://storage.googleapis.com/weathernext_3_0_0_statistics/zarr/predictions.zarr";
type Index = Arc<OnceLock<Result<Bytes, String>>>;
#[derive(Default)]
struct Stats {
    gets: usize,
    bytes: usize,
    retries: usize,
    tails: usize,
}
struct Gcs {
    client: Client,
    token: String,
    stats: Mutex<Stats>,
    tails: Mutex<HashMap<String, Index>>,
}
impl Gcs {
    fn fetch(&self, key: &str, range: ByteRange) -> Result<Bytes> {
        let header = match range {
            ByteRange::FromStart(0, None) => None,
            ByteRange::FromStart(start, Some(len)) => {
                Some(format!("bytes={start}-{}", start + len - 1))
            }
            ByteRange::FromStart(start, None) => Some(format!("bytes={start}-")),
            ByteRange::Suffix(len) => Some(format!("bytes=-{len}")),
        };
        ensure!(
            !key.contains("_mean/c/") || header.is_some(),
            "full shard requested for {key}"
        );
        for i in 0..=4 {
            let mut req = self
                .client
                .get(format!("{URL}/{key}"))
                .bearer_auth(self.token.trim());
            if let Some(h) = &header {
                req = req.header("Range", h);
            }
            let resp = req.send()?;
            if matches!(resp.status().as_u16(), 429 | 500 | 502 | 503 | 504) && i < 4 {
                self.stats.lock().unwrap().retries += 1;
                std::thread::sleep(Duration::from_millis(500 << i));
                continue;
            }
            let resp = resp.error_for_status()?;
            ensure!(
                header.is_none() || resp.status() == 206,
                "range ignored for {key}"
            );
            let b = resp.bytes()?;
            let mut s = self.stats.lock().unwrap();
            s.gets += 1;
            s.bytes += b.len();
            s.tails += usize::from(matches!(range, ByteRange::Suffix(_)));
            return Ok(b);
        }
        unreachable!()
    }
    fn get_range(&self, key: &str, r: ByteRange) -> Result<Bytes, StorageError> {
        let fetch = || self.fetch(key, r).map_err(|e| format!("{e:#}"));
        if let ByteRange::Suffix(n) = r {
            let cell = self
                .tails
                .lock()
                .unwrap()
                .entry(format!("{key}:{n}"))
                .or_default()
                .clone();
            cell.get_or_init(fetch).clone().map_err(StorageError::Other)
        } else {
            fetch().map_err(StorageError::Other)
        }
    }
    fn log(&self, label: &str, start: Instant, blocks: usize) {
        let s = std::mem::take(&mut *self.stats.lock().unwrap());
        let rss = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|t| {
                t.lines()
                    .find(|l| l.starts_with("VmHWM:"))?
                    .split_whitespace()
                    .nth(1)?
                    .parse::<u64>()
                    .ok()
            });
        println!(
            "{}",
            json!({"case":label,"ms":start.elapsed().as_secs_f64()*1000.,"gets":s.gets,"bytes":s.bytes,"tails":s.tails,"retries":s.retries,"new_blocks":blocks,"peak_kib":rss})
        );
    }
}
impl ReadableStorageTraits for Gcs {
    fn supports_get_partial(&self) -> bool {
        true
    }
    fn size_key(&self, _: &StoreKey) -> Result<Option<u64>, StorageError> {
        Err(StorageError::Other("unexpected size probe".into()))
    }
    fn get_partial_many<'a>(
        &'a self,
        key: &StoreKey,
        ranges: ByteRangeIterator<'a>,
    ) -> Result<MaybeBytesIterator<'a>, StorageError> {
        let path = key.to_string();
        Ok(Some(Box::new(
            ranges.map(move |r| self.get_range(&path, r)),
        )))
    }
}

type Block = (usize, usize, usize);
type Cache = HashMap<Block, Vec<f32>>;
// Fixed unsplit time axis per inner block and 45 x 45 tiles in this 0.1 degree sample.
fn query(
    array: &Array<Gcs>,
    init: usize,
    points: &[[usize; 2]],
    leads: std::ops::Range<usize>,
    cache: &mut Cache,
) -> Result<Vec<f32>> {
    let mut missing = BTreeSet::new();
    for &[y, x] in points {
        for t in leads.start / 48..=(leads.end - 1) / 48 {
            let key = (t, y / 45, x / 45);
            if !cache.contains_key(&key) {
                missing.insert(key);
            }
        }
    }
    let blocks = missing
        .into_par_iter()
        .map(|key @ (t, y, x)| -> Result<_> {
            let ranges = [
                init..init + 1,
                t * 48..((t + 1) * 48).min(360),
                y * 45..(y + 1) * 45,
                x * 45..(x + 1) * 45,
            ]
            .map(|r| r.start as u64..r.end as u64);
            Ok((key, array.retrieve_array_subset::<Vec<f32>>(&ranges)?))
        })
        .collect::<Result<Vec<_>>>()?;
    cache.extend(blocks);
    let mut out = Vec::with_capacity(points.len() * leads.len());
    for &[y, x] in points {
        for t in leads.clone() {
            out.push(cache[&(t / 48, y / 45, x / 45)][(t % 48 * 45 + y % 45) * 45 + x % 45]);
        }
    }
    Ok(out)
}
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let oracle: Value = serde_json::from_slice(&std::fs::read(&args[1])?)?;
    let rounds: usize = args[2].parse()?;
    ensure!(rounds > 0);
    rayon::ThreadPoolBuilder::new()
        .num_threads(8)
        .build_global()?;
    let start = Instant::now();
    let auth = Command::new("gcloud")
        .args(["auth", "print-access-token"])
        .output()?;
    ensure!(auth.status.success(), "gcloud access failed");
    let store = Arc::new(Gcs {
        client: Client::builder().timeout(Duration::from_secs(30)).build()?,
        token: String::from_utf8(auth.stdout)?,
        stats: Mutex::default(),
        tails: Mutex::default(),
    });
    store.log("auth", start, 0);
    let start = Instant::now();
    let meta: Value =
        serde_json::from_slice(&store.fetch("zarr.json", ByteRange::FromStart(0, None))?)?;
    let open = |name: &str| -> Result<_> {
        let key = format!("res_0p1/{name}");
        let m = &meta["consolidated_metadata"]["metadata"][&key];
        Ok(Array::new_with_metadata(
            store.clone(),
            &format!("/{key}"),
            serde_json::from_value(m.clone())?,
        )?)
    };
    let temp = open("temperature_2m_mean")?;
    let wind = open("wind_speed_100m_mean")?;
    for arr in [&temp, &wind] {
        ensure!(arr.shape()[1..] == [360, 1801, 3600]);
    }
    store.log("metadata", start, 0);
    let start = Instant::now();
    let read_floats = |name: &str| -> Result<_> {
        let a = open(name)?;
        Ok(a.retrieve_array_subset::<Vec<f32>>(&a.subset_all())?)
    };
    let read_times = |name: &str| -> Result<_> {
        let a = open(name)?;
        Ok(a.retrieve_array_subset::<Vec<i64>>(&a.subset_all())?)
    };
    let ((lat, lon), (init, lead)) = rayon::join(
        || rayon::join(|| read_floats("lat"), || read_floats("lon")),
        || rayon::join(|| read_times("init_time"), || read_times("lead_time")),
    );
    let (lat, lon) = (lat?, lon?);
    let init = init?.iter().position(|t| *t == 26064).unwrap();
    ensure!(lead?.into_iter().eq(1..=360));
    let nearest = |a: &[f32], x: f64| {
        a.iter()
            .enumerate()
            .min_by(|(_, u), (_, v)| (**u as f64 - x).abs().total_cmp(&(**v as f64 - x).abs()))
            .unwrap()
            .0
    };
    let point = [[nearest(&lat, 34.3), nearest(&lon, 108.9)]];
    let positions: Vec<[f64; 2]> = serde_json::from_value(oracle["positions"].clone())?;
    let stations: Vec<_> = positions
        .iter()
        .map(|&[y, x]| [nearest(&lat, y), nearest(&lon, x)])
        .collect();
    ensure!(stations.len() == 50 && json!(stations) == oracle["indices"]);
    let bbox: Vec<_> = (nearest(&lat, 31.)..=nearest(&lat, 40.))
        .flat_map(|y| (nearest(&lon, 105.)..=nearest(&lon, 112.)).map(move |x| [y, x]))
        .collect();
    ensure!(bbox.len() == 6461);
    store.log("coords", start, 0);
    for _ in 0..rounds {
        for (case, arr, pts, leads, reference) in [
            ("point48", &temp, point.as_slice(), 0..48, "point"),
            ("point360", &temp, &point[..], 0..360, "point"),
            ("stations", &temp, stations.as_slice(), 0..360, "stations"),
            ("bbox24", &temp, bbox.as_slice(), 23..24, "bbox"),
            ("wind48", &wind, &point[..], 0..48, "wind"),
        ] {
            store.tails.lock().unwrap().clear();
            let mut cache = Cache::new();
            let start = Instant::now();
            let values = query(arr, init, pts, leads.clone(), &mut cache)?;
            store.log(case, start, cache.len());
            let expected = oracle[reference].as_array().unwrap();
            ensure!(
                values.len()
                    == if case == "point48" {
                        48
                    } else {
                        expected.len()
                    }
            );
            for (i, (&v, e)) in values.iter().zip(expected).enumerate() {
                ensure!(
                    if e.is_null() {
                        v.is_nan()
                    } else {
                        v == e.as_f64().unwrap() as f32
                    },
                    "{case} mismatch {i}: {v} vs {e}"
                );
            }
            if case == "wind48" {
                eprintln!("wind lead 1 = {} m/s", values[0]);
            }
            let start = Instant::now();
            let repeat = query(arr, init, pts, leads, &mut cache)?;
            ensure!(
                repeat
                    .iter()
                    .zip(&values)
                    .all(|(a, b)| a.to_bits() == b.to_bits())
            );
            if case == "bbox24" {
                let next = query(arr, init, pts, 24..25, &mut cache)?;
                ensure!(next.iter().any(|v| v.is_finite()));
            }
            ensure!(store.stats.lock().unwrap().gets == 0);
            store.log(&format!("{case}_hot"), start, 0);
        }
    }
    eprintln!("all reference values matched");
    Ok(())
}
