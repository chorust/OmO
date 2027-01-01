//! Pure validation and resolution of published WeatherNext runs.

use omo_protocol::{
    series::RunSelector,
    utc::{format_utc_rfc3339, parse_utc_rfc3339},
    zarr::{RunRef, SelectionId, ZarrLeadWindow, ZarrMetric, ZarrSelection},
};
use sha2::{Digest, Sha256};

use super::catalog::CandidateRun;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkippedReason {
    NotProcessed,
    LeadLimitTooShort {
        requested_end_h: u32,
        max_lead_hours: u32,
    },
    LeadCoordinateMissing {
        lead_h: u32,
    },
    TargetCoverageMissing,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkippedCandidate {
    pub reference_time_utc: String,
    pub reason: SkippedReason,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EvidenceFailure {
    Transport,
    Corrupt,
    VersionChanged,
}

/// Result of checking the data shards required by a selection in one candidate run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EvidenceError {
    /// The source positively confirms that publication or required target coverage is absent.
    MissingPublication,
    /// An I/O, corruption, or object-version failure; these must abort resolution.
    Failure(EvidenceFailure),
}

/// Confirms that every requested metric/lead target shard is present and readable.
pub trait TargetReadEvidence {
    fn check_target_coverage(
        &self,
        run: &CandidateRun,
        metrics: &[ZarrMetric],
        window: ZarrLeadWindow,
    ) -> Result<(), EvidenceError>;
}

impl<F> TargetReadEvidence for F
where
    F: Fn(&CandidateRun, &[ZarrMetric], ZarrLeadWindow) -> Result<(), EvidenceError>,
{
    fn check_target_coverage(
        &self,
        run: &CandidateRun,
        metrics: &[ZarrMetric],
        window: ZarrLeadWindow,
    ) -> Result<(), EvidenceError> {
        self(run, metrics, window)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedRun {
    pub reference_time_utc: String,
    pub skipped: Vec<SkippedCandidate>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResolveError {
    InvalidSelection,
    MetricUnavailable,
    ExplicitRunNotFound,
    RunIncomplete,
    NoCompleteRun,
    Evidence(EvidenceFailure),
}

/// Derive a per-read identity from the service-registered run and serialized concrete request.
/// Length-prefixing keeps the input unambiguous; no request fields are exposed in the identifier.
pub fn derive_selection_id(run_ref: &RunRef, serialized_request_identity: &[u8]) -> SelectionId {
    let mut hasher = Sha256::new();
    hasher.update(b"omo-zarr-selection-id-v1\0");
    hasher.update((run_ref.0.len() as u64).to_be_bytes());
    hasher.update(run_ref.0.as_bytes());
    hasher.update((serialized_request_identity.len() as u64).to_be_bytes());
    hasher.update(serialized_request_identity);
    let hash = hasher.finalize();
    SelectionId(hex_digest(&hash))
}

/// Resolve one requested run. Candidate order is irrelevant: latest selection always scans newest
/// first, and only confirmed publication/coverage gaps are skipped.
pub fn resolve<E: TargetReadEvidence>(
    selection: &ZarrSelection,
    choice: &RunSelector,
    candidates: &[CandidateRun],
    available_metrics: &[ZarrMetric],
    evidence: &E,
) -> Result<ResolvedRun, ResolveError> {
    if selection.metrics.is_empty() {
        return Err(ResolveError::InvalidSelection);
    }
    if selection
        .metrics
        .iter()
        .any(|metric| metric.group != selection.group || !available_metrics.contains(metric))
    {
        return Err(ResolveError::MetricUnavailable);
    }
    // Validate basic window and metric uniqueness independent of candidate publication caps.
    if omo_protocol::zarr::ZarrSelection::validate_fields(
        selection.group,
        &selection.metrics,
        selection.window,
        u32::MAX,
    )
    .is_err()
    {
        return Err(ResolveError::InvalidSelection);
    }

    let explicit = match choice {
        RunSelector::LatestComplete(value) if value == "latest_complete" => None,
        RunSelector::LatestComplete(_) => return Err(ResolveError::InvalidSelection),
        RunSelector::Explicit { reference_time_utc } => {
            let Some(seconds) = parse_utc_rfc3339(reference_time_utc) else {
                return Err(ResolveError::InvalidSelection);
            };
            Some(format_utc_rfc3339(seconds))
        }
    };

    let mut ordered: Vec<&CandidateRun> = match explicit.as_deref() {
        Some(reference) => candidates
            .iter()
            .filter(|candidate| {
                canonical_time(&candidate.reference_time_utc).as_deref() == Some(reference)
            })
            .take(1)
            .collect(),
        None => candidates.iter().collect(),
    };
    if explicit.is_some() && ordered.is_empty() {
        return Err(ResolveError::ExplicitRunNotFound);
    }
    if explicit.is_none() {
        ordered.sort_by(|left, right| {
            parse_utc_rfc3339(&right.reference_time_utc)
                .cmp(&parse_utc_rfc3339(&left.reference_time_utc))
        });
    }

    let mut skipped = Vec::new();
    for candidate in ordered {
        let Some(reference_time_utc) = canonical_time(&candidate.reference_time_utc) else {
            return Err(ResolveError::InvalidSelection);
        };
        let gap = if !candidate.is_processed {
            Some(SkippedReason::NotProcessed)
        } else if selection.window.end_h > candidate.max_lead_hours {
            Some(SkippedReason::LeadLimitTooShort {
                requested_end_h: selection.window.end_h,
                max_lead_hours: candidate.max_lead_hours,
            })
        } else if let Some(lead_h) = missing_lead(candidate, selection.window) {
            Some(SkippedReason::LeadCoordinateMissing { lead_h })
        } else {
            None
        };
        if let Some(reason) = gap {
            if explicit.is_some() {
                return Err(ResolveError::RunIncomplete);
            }
            skipped.push(SkippedCandidate {
                reference_time_utc,
                reason,
            });
            continue;
        }

        match evidence.check_target_coverage(candidate, &selection.metrics, selection.window) {
            Ok(()) => {
                return Ok(ResolvedRun {
                    reference_time_utc,
                    skipped,
                });
            }
            Err(EvidenceError::MissingPublication) if explicit.is_none() => {
                skipped.push(SkippedCandidate {
                    reference_time_utc,
                    reason: SkippedReason::TargetCoverageMissing,
                });
            }
            Err(EvidenceError::MissingPublication) => return Err(ResolveError::RunIncomplete),
            Err(EvidenceError::Failure(failure)) => return Err(ResolveError::Evidence(failure)),
        }
    }
    Err(ResolveError::NoCompleteRun)
}

fn missing_lead(candidate: &CandidateRun, window: ZarrLeadWindow) -> Option<u32> {
    let mut expected = u64::from(window.start_h);
    let end = u64::from(window.end_h);
    for &lead in &candidate.lead_hours {
        let lead = u64::from(lead);
        if lead < expected || lead > end {
            continue;
        }
        if lead != expected {
            return Some(expected as u32);
        }
        expected += 1;
        if expected > end {
            return None;
        }
    }
    (expected <= end).then_some(expected as u32)
}

fn canonical_time(value: &str) -> Option<String> {
    parse_utc_rfc3339(value).map(format_utc_rfc3339)
}

fn hex_digest(hash: &[u8]) -> String {
    let mut result = String::with_capacity(hash.len() * 2);
    for byte in hash {
        use std::fmt::Write as _;
        write!(&mut result, "{byte:02x}").expect("writing to String cannot fail");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use omo_protocol::zarr::{ZarrGroup, ZarrStatistic};

    fn candidate(time: &str, processed: bool, max: u32, leads: Vec<u32>) -> CandidateRun {
        CandidateRun {
            reference_time_utc: time.into(),
            is_processed: processed,
            max_lead_hours: max,
            lead_hours: leads,
        }
    }

    fn make_selection(start: u32, end: u32) -> (ZarrSelection, Vec<ZarrMetric>) {
        let metric = ZarrMetric {
            group: ZarrGroup::Res0p1,
            array_name: "temperature_2m_mean".into(),
            variable: "temperature_2m".into(),
            statistic: ZarrStatistic::Mean,
        };
        (
            ZarrSelection {
                group: ZarrGroup::Res0p1,
                metrics: vec![metric.clone()],
                window: ZarrLeadWindow {
                    start_h: start,
                    end_h: end,
                },
            },
            vec![metric],
        )
    }

    fn ok(_: &CandidateRun, _: &[ZarrMetric], _: ZarrLeadWindow) -> Result<(), EvidenceError> {
        Ok(())
    }

    #[test]
    fn zarr_run_checks_full_window_and_48_to_49_cap() {
        let (selection, metrics) = make_selection(1, 49);
        let result = resolve(
            &selection,
            &RunSelector::latest_complete(),
            &[candidate(
                "2026-12-22T00:00:00Z",
                true,
                48,
                (1..=48).collect(),
            )],
            &metrics,
            &ok,
        );
        assert_eq!(result, Err(ResolveError::NoCompleteRun));
        let (selection, metrics) = make_selection(1, 48);
        assert!(
            resolve(
                &selection,
                &RunSelector::latest_complete(),
                &[candidate(
                    "2026-12-22T00:00:00Z",
                    true,
                    48,
                    (1..=48).collect()
                )],
                &metrics,
                &ok
            )
            .is_ok()
        );
    }

    #[test]
    fn zarr_run_rejects_gapped_actual_lead_coordinate() {
        let (selection, metrics) = make_selection(1, 3);
        let result = resolve(
            &selection,
            &RunSelector::latest_complete(),
            &[candidate("2026-12-22T00:00:00Z", true, 3, vec![1, 3])],
            &metrics,
            &ok,
        )
        .unwrap_err();
        assert_eq!(result, ResolveError::NoCompleteRun);
    }

    #[test]
    fn zarr_run_explicit_incomplete_does_not_fall_back() {
        let (selection, metrics) = make_selection(1, 49);
        let runs = [
            candidate("2026-12-21T00:00:00Z", true, 49, (1..=49).collect()),
            candidate("2026-12-22T00:00:00Z", true, 48, (1..=48).collect()),
        ];
        assert_eq!(
            resolve(
                &selection,
                &RunSelector::explicit("2026-12-22T00:00:00Z"),
                &runs,
                &metrics,
                &ok
            ),
            Err(ResolveError::RunIncomplete)
        );
    }

    #[test]
    fn zarr_run_latest_skips_confirmed_incomplete_candidate() {
        let (selection, metrics) = make_selection(1, 2);
        let runs = [
            candidate("2026-12-22T00:00:00Z", true, 2, vec![1, 2]),
            candidate("2026-12-21T00:00:00Z", true, 2, vec![1, 2]),
        ];
        let evidence = |run: &CandidateRun, _: &[ZarrMetric], _: ZarrLeadWindow| {
            if run.reference_time_utc.starts_with("2026-12-22") {
                Err(EvidenceError::MissingPublication)
            } else {
                Ok(())
            }
        };
        let resolved = resolve(
            &selection,
            &RunSelector::latest_complete(),
            &runs,
            &metrics,
            &evidence,
        )
        .unwrap();
        assert_eq!(resolved.reference_time_utc, "2026-12-21T00:00:00Z");
        assert_eq!(
            resolved.skipped[0].reason,
            SkippedReason::TargetCoverageMissing
        );
    }

    #[test]
    fn zarr_run_aborts_on_target_read_failure() {
        let (selection, metrics) = make_selection(1, 1);
        let runs = [
            candidate("2026-12-22T00:00:00Z", true, 1, vec![1]),
            candidate("2026-12-21T00:00:00Z", true, 1, vec![1]),
        ];
        let failure = |_: &CandidateRun, _: &[ZarrMetric], _: ZarrLeadWindow| {
            Err(EvidenceError::Failure(EvidenceFailure::Transport))
        };
        assert_eq!(
            resolve(
                &selection,
                &RunSelector::latest_complete(),
                &runs,
                &metrics,
                &failure
            ),
            Err(ResolveError::Evidence(EvidenceFailure::Transport))
        );
    }

    #[test]
    fn zarr_run_rejects_missing_metric() {
        let (selection, _) = make_selection(1, 1);
        assert_eq!(
            resolve(&selection, &RunSelector::latest_complete(), &[], &[], &ok),
            Err(ResolveError::MetricUnavailable)
        );
    }

    #[test]
    fn zarr_run_resolution_is_canonical_and_selection_ids_are_request_scoped() {
        let (selection, metrics) = make_selection(1, 2);
        let runs = [candidate("2026-12-22T00:00:00Z", true, 2, vec![1, 2])];
        let first = resolve(
            &selection,
            &RunSelector::explicit("2026-12-22T00:00:00"),
            &runs,
            &metrics,
            &ok,
        )
        .unwrap();
        let second = resolve(
            &selection,
            &RunSelector::explicit("2026-12-22T00:00:00Z"),
            &runs,
            &metrics,
            &ok,
        )
        .unwrap();
        assert_eq!(first, second);
        assert_eq!(first.reference_time_utc, "2026-12-22T00:00:00Z");

        let registered_run = RunRef("service-registered-reference".into());
        let station_request = br#"{"kind":"station","station_id":"a"}"#;
        let region_request = br#"{"kind":"region","bbox":[1,2,3,4]}"#;
        let station_id = derive_selection_id(&registered_run, station_request);
        let other_station_id =
            derive_selection_id(&registered_run, br#"{"kind":"station","station_id":"b"}"#);
        let region_id = derive_selection_id(&registered_run, region_request);
        assert_ne!(station_id, other_station_id);
        assert_ne!(station_id, region_id);
        assert_eq!(
            station_id,
            derive_selection_id(&registered_run, station_request)
        );
        assert_eq!(station_id.0.len(), 64);
    }
}
