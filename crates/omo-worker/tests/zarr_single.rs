use omo_protocol::zarr::ObjectVersion;
use omo_worker::zarr::{
    reader::{Reader, ReaderError, Sample, Selection},
    store::{ByteRange, ObjectMetadata, RangeResponse, RangeStore, StoreError},
};
use std::sync::{Arc, Mutex};
use zarrs::{
    array::{ArrayBuilder, ArrayMetadata, data_type},
    storage::{ReadableStorageTraits, store::MemoryStore},
};

const ROOT: &str = "zarr/predictions.zarr/";
const BUCKET: &str = "weathernext_3_0_0_statistics";
const PATH: &str = "/res_0p1/temperature_2m_mean";

#[derive(Clone)]
struct MemoryRanges {
    object: ObjectMetadata,
    bytes: Vec<u8>,
    fault: Arc<Mutex<Option<Fault>>>,
}
#[derive(Clone, Copy)]
enum Fault {
    Stale,
    BadRange,
    BadEncoding,
}
impl RangeStore for MemoryRanges {
    fn object_metadata(&self, _: &str) -> Result<ObjectMetadata, StoreError> {
        Ok(self.object.clone())
    }
    fn read_range(
        &self,
        object: &ObjectMetadata,
        range: ByteRange,
    ) -> Result<RangeResponse, StoreError> {
        if matches!(*self.fault.lock().unwrap(), Some(Fault::Stale))
            || object.version != self.object.version
        {
            return Err(StoreError::PreconditionFailed);
        }
        let mut actual = range;
        if matches!(*self.fault.lock().unwrap(), Some(Fault::BadRange)) {
            actual.end_exclusive += 1;
        }
        let start = range.start as usize;
        let end = range.end_exclusive.min(self.bytes.len() as u64) as usize;
        let mut bytes = self.bytes[start..end].to_vec();
        if matches!(*self.fault.lock().unwrap(), Some(Fault::BadEncoding)) && !bytes.is_empty() {
            bytes[0] ^= 0xff;
        }
        Ok(RangeResponse {
            range: actual,
            bytes,
            crc32c: self.object.crc32c.clone(),
        })
    }
}

fn fixture() -> (ArrayMetadata, ObjectMetadata, MemoryRanges) {
    let memory = Arc::new(MemoryStore::new());
    let mut builder = ArrayBuilder::new(vec![1, 49], vec![1, 64], data_type::float32(), -999.0f32);
    builder
        .subchunk_shape(vec![1, 16])
        .dimension_names(["init", "lead"].into());
    let array = builder.build(memory.clone(), PATH).unwrap();
    let mut values = [-999.0f32; 64];
    values[48] = 48.0;
    array.store_chunk(&[0, 0], &values).unwrap();
    let key = array.chunk_key(&[0, 0]);
    let bytes = memory.get(&key).unwrap().unwrap().to_vec();
    let object = ObjectMetadata {
        version: ObjectVersion {
            bucket: BUCKET.into(),
            key: format!("{ROOT}{}", key.as_str()),
            generation: "19".into(),
            size: bytes.len() as u64,
        },
        crc32c: "fixture-crc".into(),
    };
    let store = MemoryRanges {
        object: object.clone(),
        bytes,
        fault: Arc::new(Mutex::new(None)),
    };
    (array.metadata().clone(), object, store)
}
fn selection(lead: u64) -> Selection {
    Selection {
        dimensions: vec!["init".into(), "lead".into()],
        shape: vec![1, 49],
        indices: vec![("init".into(), 0), ("lead".into(), lead)],
        inner_shape: vec![1, 16],
    }
}

#[test]
fn zarr_single_reads_lead_boundary_and_last_partial_inner_block() {
    let (meta, object, store) = fixture();
    let reader = Reader::new(Arc::new(store));
    let (value, _) = reader
        .read_scalar(
            meta.clone(),
            &selection(48),
            PATH,
            object.clone(),
            &object.version,
            &[0, 0],
        )
        .unwrap();
    assert_eq!(value, Sample::Value(48.0));
    let (missing, _) = reader
        .read_scalar(
            meta,
            &selection(47),
            PATH,
            object.clone(),
            &object.version,
            &[0, 0],
        )
        .unwrap();
    assert_eq!(missing, Sample::Missing);
}

#[test]
fn zarr_fault_rejects_stale_generation_versions_and_bad_ranges() {
    let (meta, object, store) = fixture();
    let mut stale = object.version.clone();
    stale.generation = "20".into();
    assert!(matches!(
        Reader::new(Arc::new(store.clone())).read_scalar(
            meta.clone(),
            &selection(48),
            PATH,
            object.clone(),
            &stale,
            &[0, 0]
        ),
        Err(ReaderError::SourceChanged)
    ));
    *store.fault.lock().unwrap() = Some(Fault::Stale);
    assert!(matches!(
        Reader::new(Arc::new(store.clone())).read_scalar(
            meta.clone(),
            &selection(48),
            PATH,
            object.clone(),
            &object.version,
            &[0, 0]
        ),
        Err(ReaderError::SourceChanged)
    ));
    *store.fault.lock().unwrap() = Some(Fault::BadRange);
    assert!(matches!(
        Reader::new(Arc::new(store.clone())).read_scalar(
            meta.clone(),
            &selection(48),
            PATH,
            object.clone(),
            &object.version,
            &[0, 0]
        ),
        Err(ReaderError::CorruptRange)
    ));
    *store.fault.lock().unwrap() = Some(Fault::BadEncoding);
    assert!(
        Reader::new(Arc::new(store))
            .read_scalar(
                meta,
                &selection(48),
                PATH,
                object.clone(),
                &object.version,
                &[0, 0]
            )
            .is_err()
    );
}
