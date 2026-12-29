//! Bounded discovery of the fixed WeatherNext consolidated Zarr catalog.
use super::{
    catalog::{self, ArrayMetadata, Coordinate, GroupMetadata},
    store::{ByteRange, ObjectMetadata, RangeStore, StoreError},
};
use omo_protocol::zarr::{ObjectVersion, ZarrGroup};
use serde_json::Value;
use std::{
    any::TypeId,
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use zarrs::{
    array::{Array, ArrayMetadata as ZarrArrayMetadata, ArrayShardedExt},
    storage::{Bytes, StorageError, StoreKey},
};

const ROOT_KEY: &str = "zarr.json";
const MAX_METADATA_BYTES: u64 = 16 * 1024 * 1024;
const MAX_COORD_VALUES: usize = 1_000_000;
const MAX_COORD_BYTES: usize = 32 * 1024 * 1024;
const BUCKET: &str = "weathernext_3_0_0_statistics";

#[derive(Debug, thiserror::Error)]
pub enum RemoteCatalogError {
    #[error("remote object store failure: {0}")]
    Store(#[from] StoreError),
    #[error("remote catalog metadata is corrupt or unsupported")]
    Corrupt,
    #[error("remote catalog exceeds a configured metadata or coordinate limit")]
    Limit,
    #[error("remote catalog coordinate decoding failed")]
    Decode,
    #[error("remote catalog validation failed: {0}")]
    Invalid(#[from] catalog::CatalogError),
}

#[derive(Clone, Debug)]
pub struct LoadedArray {
    pub metadata: ZarrArrayMetadata,
    pub dimensions: Vec<String>,
    pub shape: Vec<u64>,
    pub shard_shape: Vec<u64>,
    pub inner_shape: Vec<u64>,
    pub element_bytes: usize,
}

pub struct LoadedGroup<S: RangeStore> {
    pub metadata: GroupMetadata,
    /// Decodable, sharded metrics keyed by their actual array names.
    pub arrays: BTreeMap<String, LoadedArray>,
    /// Root consolidated metadata plus every object used to decode coordinates.
    pub object_versions: Vec<ObjectVersion>,
    storage: Arc<CatalogStorage<S>>,
}

impl<S: RangeStore + 'static> LoadedGroup<S> {
    pub fn shard_key(
        &self,
        group: &str,
        array_name: &str,
        shard: &[u64],
    ) -> Result<String, RemoteCatalogError> {
        let array = self
            .arrays
            .get(array_name)
            .ok_or(RemoteCatalogError::Corrupt)?;
        let reader = Array::new_with_metadata(
            self.storage.clone(),
            &format!("/{group}/{array_name}"),
            array.metadata.clone(),
        )
        .map_err(|_| RemoteCatalogError::Corrupt)?;
        if shard.len() != reader.dimensionality() {
            return Err(RemoteCatalogError::Corrupt);
        }
        Ok(reader.chunk_key(shard).as_str().to_owned())
    }
}

/// Load one of the only supported WeatherNext groups, pinning every read to a GCS generation.
pub fn load_group<S: RangeStore + 'static>(
    store: Arc<S>,
    group: ZarrGroup,
) -> Result<LoadedGroup<S>, RemoteCatalogError> {
    let group_name = match group {
        ZarrGroup::Res0p1 => "res_0p1",
        ZarrGroup::Res0p05 => "res_0p05",
    };
    let coord_names = [
        "init_time",
        "lead_time",
        "lat",
        "lon",
        "is_processed",
        "max_lead_hours",
    ];
    let (root_fetched, prefetched_coords) = std::thread::scope(|scope| {
        let store_root = Arc::clone(&store);
        let root_handle =
            scope.spawn(move || store_root.read_small_object(ROOT_KEY, MAX_METADATA_BYTES as usize));
        let coord_handles: Vec<_> = coord_names
            .iter()
            .map(|name| {
                let store_coord = Arc::clone(&store);
                let key = format!("{group_name}/{name}/c/0");
                scope.spawn(move || {
                    let fetched = store_coord.read_small_object(&key, MAX_COORD_BYTES).ok();
                    (key, fetched)
                })
            })
            .collect();
        let root_fetched = root_handle
            .join()
            .map_err(|_| RemoteCatalogError::Corrupt)?;
        let mut prefetched = BTreeMap::new();
        for handle in coord_handles {
            if let Ok((key, Some(entry))) = handle.join() {
                prefetched.insert(key, entry);
            }
        }
        Ok::<_, RemoteCatalogError>((root_fetched, prefetched))
    })?;
    let (root, root_bytes) = match root_fetched {
        Ok((meta, bytes)) => {
            if meta.version.bucket != BUCKET {
                return Err(RemoteCatalogError::Corrupt);
            }
            if meta.version.size > MAX_METADATA_BYTES {
                return Err(RemoteCatalogError::Limit);
            }
            (meta, bytes)
        }
        Err(StoreError::InvalidRange) => {
            let root = store.object_metadata(ROOT_KEY)?;
            if root.version.bucket != BUCKET {
                return Err(RemoteCatalogError::Corrupt);
            }
            if root.version.size > MAX_METADATA_BYTES {
                return Err(RemoteCatalogError::Limit);
            }
            let bytes = read_whole(store.as_ref(), &root, MAX_METADATA_BYTES as usize)?;
            (root, bytes)
        }
        Err(error) => return Err(RemoteCatalogError::Store(error)),
    };
    let document: Value =
        serde_json::from_slice(&root_bytes).map_err(|_| RemoteCatalogError::Corrupt)?;
    let consolidated = document
        .pointer("/consolidated_metadata/metadata")
        .and_then(Value::as_object)
        .ok_or(RemoteCatalogError::Corrupt)?;
    let prefix = format!("{group_name}/");
    let mut arrays = BTreeMap::<String, ZarrArrayMetadata>::new();
    let mut raw_arrays = BTreeMap::<String, &Value>::new();
    for (key, value) in consolidated {
        if let Some(name) = key.strip_prefix(&prefix) {
            if name.contains('/') || name.is_empty() {
                return Err(RemoteCatalogError::Corrupt);
            }
            let metadata: ZarrArrayMetadata =
                serde_json::from_value(value.clone()).map_err(|_| RemoteCatalogError::Corrupt)?;
            arrays.insert(name.to_owned(), metadata);
            raw_arrays.insert(name.to_owned(), value);
        }
    }
    let versions = Arc::new(Mutex::new(BTreeMap::<String, ObjectVersion>::new()));
    let mut initial_objects = BTreeMap::new();
    let mut initial_bodies = BTreeMap::new();
    for (object_key, (meta, body)) in prefetched_coords {
        let full_key = format!("zarr/predictions.zarr/{object_key}");
        initial_objects.insert(full_key.clone(), meta);
        initial_bodies.insert(full_key, Arc::new(body));
    }
    let storage = Arc::new(CatalogStorage {
        store,
        versions: versions.clone(),
        objects: Mutex::new(initial_objects),
        bodies: Mutex::new(initial_bodies),
        total: Mutex::new(0),
        limit: MAX_COORD_BYTES,
        failure: Mutex::new(None),
    });
    let mut summaries = Vec::new();
    for (name, metadata) in &arrays {
        let array = Array::new_with_metadata(
            storage.clone(),
            &format!("/{group_name}/{name}"),
            metadata.clone(),
        )
        .map_err(|_| RemoteCatalogError::Corrupt)?;
        let shape = array.shape().iter().copied().collect::<Vec<_>>();
        let dimension_names = array
            .dimension_names()
            .as_ref()
            .ok_or(RemoteCatalogError::Corrupt)?;
        let raw = raw_arrays.get(name).ok_or(RemoteCatalogError::Corrupt)?;
        let units = raw
            .pointer("/attributes/units")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if ["init_time", "lead_time", "lat", "lon"].contains(&name.as_str()) {
            let expected = match name.as_str() {
                "init_time" => "hours since ",
                "lead_time" => "hours",
                "lat" => "degrees_north",
                "lon" => "degrees_east",
                _ => unreachable!(),
            };
            let actual = raw
                .pointer("/attributes/units")
                .and_then(Value::as_str)
                .ok_or(RemoteCatalogError::Corrupt)?;
            if (expected == "hours since " && !actual.starts_with(expected))
                || (expected != "hours since " && actual != expected)
            {
                return Err(RemoteCatalogError::Corrupt);
            }
            let dims = raw
                .get("dimension_names")
                .and_then(Value::as_array)
                .ok_or(RemoteCatalogError::Corrupt)?;
            if dims.len() != 1 || dims[0].as_str() != Some(name) {
                return Err(RemoteCatalogError::Corrupt);
            }
        }
        let codec = raw
            .get("codecs")
            .and_then(Value::as_array)
            .and_then(|v| v.first())
            .and_then(|v| v.get("name"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        summaries.push(ArrayMetadata {
            name: name.clone(),
            dimensions: dimension_names
                .iter()
                .map(|n| n.clone().ok_or(RemoteCatalogError::Corrupt))
                .collect::<Result<_, _>>()?,
            shape,
            units,
            codec,
        });
    }
    let (
        init_time,
        lead,
        latitude,
        longitude,
        processed,
        max_lead,
    ) = std::thread::scope(|scope| {
        let init = scope.spawn(|| {
            read_numeric_i64(&arrays, storage.clone(), group_name, "init_time")
        });
        let lead = scope.spawn(|| {
            read_numeric_i64(&arrays, storage.clone(), group_name, "lead_time")
        });
        let lat = scope.spawn(|| {
            read_numeric_f32(&arrays, storage.clone(), group_name, "lat")
        });
        let lon = scope.spawn(|| {
            read_numeric_f32(&arrays, storage.clone(), group_name, "lon")
        });
        let processed = scope.spawn(|| {
            read_bool(&arrays, storage.clone(), group_name, "is_processed")
        });
        let max_lead = scope.spawn(|| {
            read_numeric_f32(&arrays, storage.clone(), group_name, "max_lead_hours")
        });
        let join = |handle: std::thread::ScopedJoinHandle<
            '_,
            Result<(Vec<u64>, Vec<i64>), RemoteCatalogError>,
        >| {
            handle
                .join()
                .map_err(|_| RemoteCatalogError::Corrupt)?
        };
        let init_time = join(init)?;
        let lead = join(lead)?;
        let join_f32 = |handle: std::thread::ScopedJoinHandle<
            '_,
            Result<(Vec<u64>, Vec<f32>), RemoteCatalogError>,
        >| {
            handle
                .join()
                .map_err(|_| RemoteCatalogError::Corrupt)?
        };
        let latitude = join_f32(lat)?;
        let longitude = join_f32(lon)?;
        let processed = processed
            .join()
            .map_err(|_| RemoteCatalogError::Corrupt)??;
        let max_lead = join_f32(max_lead)?;
        Ok::<_, RemoteCatalogError>((
            init_time,
            lead,
            latitude,
            longitude,
            processed,
            max_lead,
        ))
    })?;
    let epoch = init_epoch(
        raw_arrays
            .get("init_time")
            .ok_or(RemoteCatalogError::Corrupt)?,
    )?;
    let init_time = Coordinate {
        shape: init_time.0,
        values: init_time
            .1
            .into_iter()
            .map(|hours| {
                let seconds = hours.checked_mul(3600).ok_or(RemoteCatalogError::Corrupt)?;
                let timestamp = epoch
                    .checked_add(seconds)
                    .ok_or(RemoteCatalogError::Corrupt)?;
                Ok(omo_protocol::utc::format_utc_rfc3339(timestamp))
            })
            .collect::<Result<_, RemoteCatalogError>>()?,
    };
    let max_lead_hours = convert_max_leads(&max_lead.1, &processed.1)?;
    let metadata = GroupMetadata {
        group,
        arrays: summaries,
        init_time,
        lead_hours: Coordinate {
            shape: lead.0,
            values: lead.1.into_iter().map(|n| n as f64).collect(),
        },
        latitude: Coordinate {
            shape: latitude.0,
            values: latitude.1.into_iter().map(f64::from).collect(),
        },
        longitude: Coordinate {
            shape: longitude.0,
            values: longitude.1.into_iter().map(f64::from).collect(),
        },
        is_processed: Coordinate {
            shape: processed.0,
            values: processed.1,
        },
        max_lead_hours: Coordinate {
            shape: max_lead.0,
            values: max_lead_hours,
        },
    };
    let (metrics, _, _) = catalog::parse_group(&metadata)?;
    let mut loaded_arrays = BTreeMap::new();
    for metric in metrics {
        let array_metadata = arrays
            .remove(&metric.array_name)
            .ok_or(RemoteCatalogError::Corrupt)?;
        let array = Array::new_with_metadata(
            storage.clone(),
            &format!("/{group_name}/{}", metric.array_name),
            array_metadata.clone(),
        )
        .map_err(|_| RemoteCatalogError::Corrupt)?;
        if !array.is_sharded() {
            return Err(RemoteCatalogError::Corrupt);
        }
        let shape = array.shape().to_vec();
        let dimensions = array
            .dimension_names()
            .as_ref()
            .ok_or(RemoteCatalogError::Corrupt)?
            .iter()
            .map(|name| name.clone().ok_or(RemoteCatalogError::Corrupt))
            .collect::<Result<Vec<_>, _>>()?;
        let zero_shard = vec![0; shape.len()];
        let shard_shape = array
            .chunk_shape(&zero_shard)
            .map_err(|_| RemoteCatalogError::Corrupt)?
            .iter()
            .map(|extent| extent.get())
            .collect::<Vec<_>>();
        let inner_shape = array
            .effective_subchunk_shape()
            .ok_or(RemoteCatalogError::Corrupt)?
            .iter()
            .map(|extent| extent.get())
            .collect::<Vec<_>>();
        let compatible = array.data_type().compatible_element_types();
        let element_bytes = if compatible.contains(&TypeId::of::<f32>()) {
            std::mem::size_of::<f32>()
        } else if compatible.contains(&TypeId::of::<f64>()) {
            std::mem::size_of::<f64>()
        } else {
            return Err(RemoteCatalogError::Corrupt);
        };
        loaded_arrays.insert(
            metric.array_name,
            LoadedArray {
                metadata: array_metadata,
                dimensions,
                shape,
                shard_shape,
                inner_shape,
                element_bytes,
            },
        );
    }
    let mut object_versions = vec![root.version];
    object_versions.extend(
        versions
            .lock()
            .map_err(|_| RemoteCatalogError::Corrupt)?
            .values()
            .cloned(),
    );
    object_versions.sort_by(|a, b| a.key.cmp(&b.key));
    object_versions.dedup_by(|a, b| a.key == b.key);
    Ok(LoadedGroup {
        metadata,
        arrays: loaded_arrays,
        object_versions,
        storage,
    })
}

fn init_epoch(metadata: &Value) -> Result<i64, RemoteCatalogError> {
    let units = metadata
        .pointer("/attributes/units")
        .and_then(Value::as_str)
        .ok_or(RemoteCatalogError::Corrupt)?;
    let rest = units
        .strip_prefix("hours since ")
        .ok_or(RemoteCatalogError::Corrupt)?;
    let date = rest.trim();
    let canonical = if date.contains('T') {
        date.to_owned()
    } else if let Some((day, time)) = date.split_once(' ') {
        format!("{day}T{time}Z")
    } else {
        format!("{date}T00:00:00Z")
    };
    omo_protocol::utc::parse_utc_rfc3339(&canonical).ok_or(RemoteCatalogError::Corrupt)
}

fn convert_max_leads(values: &[f32], processed: &[bool]) -> Result<Vec<u32>, RemoteCatalogError> {
    if values.len() != processed.len() {
        return Err(RemoteCatalogError::Corrupt);
    }
    values
        .iter()
        .zip(processed)
        .map(|(value, done)| {
            if value.is_nan() && !done {
                return Ok(0);
            }
            if value.is_finite()
                && *value >= 0.0
                && value.fract() == 0.0
                && f64::from(*value) <= u32::MAX as f64
            {
                return Ok(*value as u32);
            }
            Err(RemoteCatalogError::Corrupt)
        })
        .collect()
}

fn read_whole<S: RangeStore>(
    store: &S,
    object: &ObjectMetadata,
    limit: usize,
) -> Result<Vec<u8>, RemoteCatalogError> {
    const RANGE_LIMIT: u64 = 4 * 1024 * 1024;
    let size = usize::try_from(object.version.size).map_err(|_| RemoteCatalogError::Limit)?;
    if size == 0 || size > limit {
        return Err(RemoteCatalogError::Limit);
    }
    let mut bytes = Vec::with_capacity(size);
    let mut start = 0u64;
    while start < object.version.size {
        let end = (start + RANGE_LIMIT).min(object.version.size);
        let response = store.read_range(
            object,
            ByteRange {
                start,
                end_exclusive: end,
            },
        )?;
        if response.range
            != (ByteRange {
                start,
                end_exclusive: end,
            })
            || response.bytes.len() as u64 != end - start
            || response.crc32c != object.crc32c
        {
            return Err(RemoteCatalogError::Corrupt);
        }
        bytes.extend_from_slice(&response.bytes);
        start = end;
    }
    Ok(bytes)
}

struct CatalogStorage<S> {
    store: Arc<S>,
    versions: Arc<Mutex<BTreeMap<String, ObjectVersion>>>,
    objects: Mutex<BTreeMap<String, ObjectMetadata>>,
    bodies: Mutex<BTreeMap<String, Arc<Vec<u8>>>>,
    total: Mutex<usize>,
    limit: usize,
    failure: Mutex<Option<StoreError>>,
}
impl<S: RangeStore> CatalogStorage<S> {
    fn remember(&self, error: StoreError) {
        if let Ok(mut slot) = self.failure.lock() {
            if slot.is_none() {
                *slot = Some(error);
            }
        }
    }
    fn take_failure(&self) -> Option<StoreError> {
        self.failure.lock().ok()?.take()
    }
    fn record_version(&self, full_key: &str, version: &ObjectVersion) -> Result<(), StorageError> {
        let mut versions = self
            .versions
            .lock()
            .map_err(|_| StorageError::from("catalog version lock"))?;
        if versions.get(full_key).is_some_and(|old| old != version) {
            self.remember(StoreError::PreconditionFailed);
            return Err(StorageError::from("catalog object generation changed"));
        }
        versions.insert(full_key.to_owned(), version.clone());
        Ok(())
    }
    fn cached_metadata(&self, object_key: &str) -> Result<ObjectMetadata, StorageError> {
        let full_key = format!("zarr/predictions.zarr/{object_key}");
        if let Some(cached) = self
            .objects
            .lock()
            .map_err(|_| StorageError::from("catalog object cache lock"))?
            .get(&full_key)
            .cloned()
        {
            self.record_version(&full_key, &cached.version)?;
            return Ok(cached);
        }
        let object = self.store.object_metadata(object_key).map_err(|e| {
            self.remember(e);
            StorageError::from("catalog object metadata failure")
        })?;
        self.record_version(&full_key, &object.version)?;
        self.objects
            .lock()
            .map_err(|_| StorageError::from("catalog object cache lock"))?
            .insert(full_key, object.clone());
        Ok(object)
    }
}
impl<S: RangeStore> zarrs::storage::ReadableStorageTraits for CatalogStorage<S> {
    fn get_partial_many<'a>(
        &'a self,
        key: &StoreKey,
        ranges: zarrs::storage::byte_range::ByteRangeIterator<'a>,
    ) -> Result<zarrs::storage::MaybeBytesIterator<'a>, StorageError> {
        let object_key = key.as_str().trim_start_matches('/');
        let full_key = format!("zarr/predictions.zarr/{object_key}");
        let object = self.cached_metadata(object_key)?;
        let prefetched = self
            .bodies
            .lock()
            .map_err(|_| StorageError::from("catalog body cache lock"))?
            .get(&full_key)
            .cloned();
        let mut out = Vec::new();
        for r in ranges {
            let start = r.start(object.version.size);
            let end = r.end(object.version.size);
            if start >= end || end > object.version.size {
                return Err(StorageError::from("invalid catalog range"));
            }
            let len = usize::try_from(end - start)
                .map_err(|_| StorageError::from("catalog range overflow"))?;
            let mut total = self
                .total
                .lock()
                .map_err(|_| StorageError::from("catalog budget lock"))?;
            *total = total
                .checked_add(len)
                .filter(|n| *n <= self.limit)
                .ok_or_else(|| StorageError::from("catalog byte budget exceeded"))?;
            drop(total);
            if let Some(body) = &prefetched {
                if body.len() as u64 != object.version.size {
                    self.remember(StoreError::InvalidResponse);
                    return Err(StorageError::from("corrupt prefetched catalog body"));
                }
                let slice = body[start as usize..end as usize].to_vec();
                out.push(Ok(Bytes::from(slice)));
                continue;
            }
            let response = self
                .store
                .read_range(
                    &object,
                    ByteRange {
                        start,
                        end_exclusive: end,
                    },
                )
                .map_err(|e| {
                    self.remember(e);
                    StorageError::from("catalog range failure")
                })?;
            if response.range
                != (ByteRange {
                    start,
                    end_exclusive: end,
                })
                || response.bytes.len() != len
                || response.crc32c != object.crc32c
            {
                self.remember(StoreError::InvalidResponse);
                return Err(StorageError::from("corrupt catalog range"));
            }
            out.push(Ok(Bytes::from(response.bytes)));
        }
        Ok(Some(Box::new(out.into_iter())))
    }
    fn size_key(&self, key: &StoreKey) -> Result<Option<u64>, StorageError> {
        let object_key = key.as_str().trim_start_matches('/');
        let object = self.cached_metadata(object_key)?;
        Ok(Some(object.version.size))
    }
    fn supports_get_partial(&self) -> bool {
        true
    }
}

fn array<S>(
    arrays: &BTreeMap<String, ZarrArrayMetadata>,
    storage: Arc<CatalogStorage<S>>,
    group: &str,
    name: &str,
) -> Result<Array<CatalogStorage<S>>, RemoteCatalogError>
where
    S: RangeStore + 'static,
{
    let meta = arrays.get(name).ok_or(RemoteCatalogError::Corrupt)?;
    Array::new_with_metadata(storage, &format!("/{group}/{name}"), meta.clone())
        .map_err(|_| RemoteCatalogError::Corrupt)
}
fn checked_count(shape: &[u64]) -> Result<usize, RemoteCatalogError> {
    if shape.len() != 1 {
        return Err(RemoteCatalogError::Corrupt);
    }
    let n = usize::try_from(shape[0]).map_err(|_| RemoteCatalogError::Limit)?;
    if n == 0 || n > MAX_COORD_VALUES {
        return Err(RemoteCatalogError::Limit);
    }
    Ok(n)
}
fn read_numeric_i64<S: RangeStore + 'static>(
    a: &BTreeMap<String, ZarrArrayMetadata>,
    s: Arc<CatalogStorage<S>>,
    g: &str,
    n: &str,
) -> Result<(Vec<u64>, Vec<i64>), RemoteCatalogError> {
    let x = array(a, s.clone(), g, n)?;
    let shape = x.shape().to_vec();
    checked_count(&shape)?;
    let v = x
        .retrieve_array_subset::<Vec<i64>>(&x.subset_all())
        .map_err(|_| {
            s.take_failure()
                .map_or(RemoteCatalogError::Decode, RemoteCatalogError::Store)
        })?;
    Ok((shape, v))
}
fn read_numeric_f32<S: RangeStore + 'static>(
    a: &BTreeMap<String, ZarrArrayMetadata>,
    s: Arc<CatalogStorage<S>>,
    g: &str,
    n: &str,
) -> Result<(Vec<u64>, Vec<f32>), RemoteCatalogError> {
    let x = array(a, s.clone(), g, n)?;
    let shape = x.shape().to_vec();
    checked_count(&shape)?;
    let v = x
        .retrieve_array_subset::<Vec<f32>>(&x.subset_all())
        .map_err(|_| {
            s.take_failure()
                .map_or(RemoteCatalogError::Decode, RemoteCatalogError::Store)
        })?;
    Ok((shape, v))
}
fn read_bool<S: RangeStore + 'static>(
    a: &BTreeMap<String, ZarrArrayMetadata>,
    s: Arc<CatalogStorage<S>>,
    g: &str,
    n: &str,
) -> Result<(Vec<u64>, Vec<bool>), RemoteCatalogError> {
    let x = array(a, s.clone(), g, n)?;
    let shape = x.shape().to_vec();
    checked_count(&shape)?;
    let values = x
        .retrieve_array_subset::<Vec<i8>>(&x.subset_all())
        .map_err(|_| {
            s.take_failure()
                .map_or(RemoteCatalogError::Decode, RemoteCatalogError::Store)
        })?;
    Ok((shape, decode_processed(values)?))
}

fn decode_processed(values: Vec<i8>) -> Result<Vec<bool>, RemoteCatalogError> {
    values
        .into_iter()
        .map(|value| match value {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(RemoteCatalogError::Corrupt),
        })
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_drive_epoch_and_max_lead_rejects_invalid_publication() {
        let meta = serde_json::json!({"attributes":{"units":"hours since 2026-01-01 00:00:00"}});
        assert_eq!(
            init_epoch(&meta).unwrap(),
            omo_protocol::utc::parse_utc_rfc3339("2026-01-01T00:00:00Z").unwrap()
        );
        assert_eq!(
            convert_max_leads(&[f32::NAN, 12.0], &[false, true]).unwrap(),
            vec![0, 12]
        );
        assert!(convert_max_leads(&[f32::NAN], &[true]).is_err());
        assert!(convert_max_leads(&[f32::INFINITY], &[false]).is_err());
    }

    #[test]
    fn processed_flags_decode_only_int8_zero_and_one() {
        assert_eq!(
            decode_processed(vec![0, 1, 0]).unwrap(),
            vec![false, true, false]
        );
        assert!(matches!(
            decode_processed(vec![2]),
            Err(RemoteCatalogError::Corrupt)
        ));
    }
}
