//! Canonical source manifests and overlap identity checks.

use omo_protocol::zarr::{ObjectVersion, VersionManifest, ZarrGroup};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ManifestError {
    #[error(transparent)]
    Invalid(#[from] omo_protocol::zarr::ZarrValidationError),
    #[error("duplicate object key {0:?} has conflicting versions")]
    ConflictingObject(String),
    #[error("canonical manifest serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
}

/// Build a validated manifest with stable identity independent of verification time.
pub fn build_manifest(
    group: ZarrGroup,
    reference_time_utc: impl Into<String>,
    metrics: Vec<omo_protocol::zarr::ZarrMetric>,
    mut objects: Vec<ObjectVersion>,
    checked_at_utc: impl Into<String>,
) -> Result<VersionManifest, ManifestError> {
    objects.sort_by(|a, b| a.key.cmp(&b.key).then_with(|| a.bucket.cmp(&b.bucket)));
    let mut keys = BTreeMap::new();
    for object in &objects {
        object.validate()?;
        if let Some(previous) = keys.insert(object.key.clone(), object) {
            if previous != object {
                return Err(ManifestError::ConflictingObject(object.key.clone()));
            }
        }
    }
    let reference_time_utc = reference_time_utc.into();
    let identity = CanonicalIdentity {
        group,
        reference_time_utc: &reference_time_utc,
        objects: &objects,
    };
    let bytes = serde_json::to_vec(&identity)?;
    let manifest_id = format!("{:x}", Sha256::digest(bytes));
    let manifest = VersionManifest {
        manifest_id,
        group,
        reference_time_utc,
        metrics,
        objects,
        checked_at_utc: checked_at_utc.into(),
    };
    manifest.validate()?;
    Ok(manifest)
}

#[derive(Serialize)]
struct CanonicalIdentity<'a> {
    group: ZarrGroup,
    reference_time_utc: &'a str,
    objects: &'a [ObjectVersion],
}

/// Inputs that determine whether one decoded source sample is reusable in another view.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SampleIdentity {
    pub group: ZarrGroup,
    pub reference_time_utc: String,
    pub array_name: String,
    pub source_indices: Vec<u64>,
    pub decoder_metadata_digest: String,
    pub coordinate_objects: Vec<ObjectVersion>,
    pub data_shards: Vec<ObjectVersion>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverlapComparison {
    Same,
    DifferentSample,
}

/// Compare only sample-relevant identity; unrelated manifest objects are deliberately absent.
/// A shared object key at different generations is a hard conflict, not reusable data.
pub fn compare_overlapping_sample(
    left: &SampleIdentity,
    right: &SampleIdentity,
) -> Result<OverlapComparison, ManifestError> {
    for a in left.coordinate_objects.iter().chain(&left.data_shards) {
        for b in right.coordinate_objects.iter().chain(&right.data_shards) {
            if a.key == b.key && a != b {
                return Err(ManifestError::ConflictingObject(a.key.clone()));
            }
        }
    }
    let same = left.group == right.group
        && left.reference_time_utc == right.reference_time_utc
        && left.array_name == right.array_name
        && left.source_indices == right.source_indices
        && left.decoder_metadata_digest == right.decoder_metadata_digest
        && same_versions(&left.coordinate_objects, &right.coordinate_objects)
        && same_versions(&left.data_shards, &right.data_shards);
    Ok(if same {
        OverlapComparison::Same
    } else {
        OverlapComparison::DifferentSample
    })
}

fn same_versions(left: &[ObjectVersion], right: &[ObjectVersion]) -> bool {
    let by_key: BTreeMap<_, _> = left
        .iter()
        .map(|version| {
            (
                &version.key,
                (&version.bucket, &version.generation, version.size),
            )
        })
        .collect();
    by_key.len() == left.len()
        && right.len() == left.len()
        && right.iter().all(|version| {
            by_key.get(&version.key).is_some_and(|identity| {
                identity.0 == &version.bucket
                    && identity.1 == &version.generation
                    && identity.2 == version.size
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use omo_protocol::zarr::{ZarrMetric, ZarrStatistic};

    fn object(key: &str, generation: &str) -> ObjectVersion {
        ObjectVersion {
            bucket: "fixed".into(),
            key: key.into(),
            generation: generation.into(),
            size: 10,
        }
    }

    fn manifest(objects: Vec<ObjectVersion>, checked: &str) -> VersionManifest {
        build_manifest(
            ZarrGroup::Res0p1,
            "2026-01-01T00:00:00Z",
            vec![ZarrMetric {
                group: ZarrGroup::Res0p1,
                array_name: "temperature_2m_mean".into(),
                variable: "temperature_2m".into(),
                statistic: ZarrStatistic::Mean,
            }],
            objects,
            checked,
        )
        .unwrap()
    }

    fn sample() -> SampleIdentity {
        SampleIdentity {
            group: ZarrGroup::Res0p1,
            reference_time_utc: "2026-01-01T00:00:00Z".into(),
            array_name: "temperature_2m_mean".into(),
            source_indices: vec![0, 1, 2, 3],
            decoder_metadata_digest: "abc".into(),
            coordinate_objects: vec![object("lat", "1"), object("lon", "1")],
            data_shards: vec![object("data/0", "8")],
        }
    }

    #[test]
    fn zarr_manifest_sorts_objects_by_key() {
        let a = manifest(
            vec![object("z", "2"), object("a", "1")],
            "2026-01-01T00:00:00Z",
        );
        let b = manifest(
            vec![object("a", "1"), object("z", "2")],
            "2026-01-01T00:00:00Z",
        );
        assert_eq!(
            a.objects.iter().map(|v| v.key.as_str()).collect::<Vec<_>>(),
            vec!["a", "z"]
        );
        assert_eq!(a.manifest_id, b.manifest_id);
    }

    #[test]
    fn zarr_manifest_excludes_checked_at_from_identity() {
        assert_eq!(
            manifest(vec![object("a", "1")], "2026-01-01T00:00:00Z").manifest_id,
            manifest(vec![object("a", "1")], "2026-01-02T00:00:00Z").manifest_id
        );
    }

    #[test]
    fn zarr_overlap_ignores_unrelated_objects() {
        let left = sample();
        let right = sample();
        let first_manifest = manifest(vec![object("data/0", "8")], "2026-01-01T00:00:00Z");
        let second_manifest = manifest(
            vec![object("data/0", "8"), object("other", "99")],
            "2026-01-01T00:00:00Z",
        );
        assert_ne!(first_manifest.manifest_id, second_manifest.manifest_id);
        assert_eq!(
            compare_overlapping_sample(&left, &right).unwrap(),
            OverlapComparison::Same
        );
    }

    #[test]
    fn zarr_overlap_rejects_changed_generation() {
        let left = sample();
        let mut right = sample();
        right.data_shards[0].generation = "9".into();
        assert!(matches!(
            compare_overlapping_sample(&left, &right),
            Err(ManifestError::ConflictingObject(_))
        ));
    }

    #[test]
    fn zarr_overlap_rejects_changed_size_for_same_generation() {
        let left = sample();
        let mut right = sample();
        right.data_shards[0].size += 1;
        assert!(matches!(
            compare_overlapping_sample(&left, &right),
            Err(ManifestError::ConflictingObject(_))
        ));
    }
}
