//! Lazy authorization, storage construction, and generation-scoped run references.

use std::{collections::HashMap, time::SystemTime};

use omo_protocol::zarr::{VersionManifest, ZarrSelection};
use sha2::{Digest, Sha256};

use super::{
    auth::{self, AccessContext, AuthError},
    store::{GcsStore, StoreError},
};

const MAX_REGISTERED_RUNS: usize = 256;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ZarrServiceError {
    RemoteUnavailable,
    Authentication(AuthError),
    Store(StoreError),
    InvalidSelection,
    InvalidManifest,
    RegistryFull,
    StaleReference,
}

impl ZarrServiceError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::RemoteUnavailable => "remote_unavailable",
            Self::Authentication(AuthError::CredentialsUnavailable) => "login_required",
            Self::Authentication(AuthError::IdentityUnverified) => "identity_unverified",
            Self::Authentication(AuthError::AccessDenied) => "access_denied",
            Self::Authentication(AuthError::RequestFailed) => "reauth_required",
            Self::Store(StoreError::Unauthorized) => "reauth_required",
            Self::Store(StoreError::AccessDenied) => "access_denied",
            Self::Store(StoreError::UnverifiedIdentity) => "identity_unverified",
            Self::Store(StoreError::Timeout) => "timeout",
            Self::Store(StoreError::RetryExhausted) => "retry_exhausted",
            Self::Store(StoreError::OfflineUnavailable | StoreError::NetworkUnreachable) => {
                "remote_unavailable"
            }
            Self::Store(StoreError::Cancelled) => "cancelled",
            Self::Store(StoreError::InvalidVersion) => "source_changed",
            Self::Store(_) => "storage_failed",
            Self::InvalidSelection => "invalid_selection",
            Self::InvalidManifest => "invalid_manifest",
            Self::RegistryFull => "run_registry_full",
            Self::StaleReference => "stale_run_ref",
        }
    }
}

impl std::fmt::Display for ZarrServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for ZarrServiceError {}

#[derive(Default)]
pub struct RequestAuthState {
    refreshed_after_401: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegisteredRun {
    pub entry_id: String,
    pub selection: ZarrSelection,
    pub manifest: VersionManifest,
    pub generation: u64,
    pub access_epoch: u64,
    principal_hash: String,
}

impl RegisteredRun {
    /// Validate a derived series/map request carrying `run_ref` against this immutable run:
    /// - The request MUST specify an explicit reference time matching `manifest.reference_time_utc`
    ///   (`latest_complete` is never accepted when `run_ref` is supplied).
    /// - The derived selection MUST stay in the same group, choose a non-empty subset of metrics,
    ///   and select a closed sub-window within `self.selection.window` (no widening).
    pub fn validate_derived_selection(
        &self,
        selection: &ZarrSelection,
        explicit_reference_time_utc: Option<&str>,
    ) -> Result<(), ZarrServiceError> {
        let Some(reference_time_utc) = explicit_reference_time_utc else {
            return Err(ZarrServiceError::InvalidSelection);
        };
        let normalized = omo_protocol::utc::parse_utc_rfc3339(reference_time_utc)
            .map(omo_protocol::utc::format_utc_rfc3339);
        if normalized.as_deref() != Some(self.manifest.reference_time_utc.as_str()) {
            return Err(ZarrServiceError::StaleReference);
        }
        if self.manifest.group != self.selection.group || !self.selection.covers(selection) {
            return Err(ZarrServiceError::InvalidSelection);
        }
        Ok(())
    }
}

/// No credential or network work occurs during construction or generation changes.
#[derive(Default)]
pub struct ZarrService {
    generation: u64,
    network_enabled: bool,
    access: Option<AccessContext>,
    next_run_sequence: u64,
    runs: HashMap<String, RegisteredRun>,
}

impl ZarrService {
    pub fn new() -> Self {
        Self::default()
    }

    /// A new worker generation invalidates all authorization and source references.
    pub fn set_generation(&mut self, generation: u64) {
        self.generation = generation;
        self.network_enabled = false;
        self.access = None;
        self.next_run_sequence = 0;
        self.runs.clear();
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
    /// Return a snapshot only while the cached authorization is currently valid.
    /// Callers may use the principal digest for cache partitioning, but must never
    /// serialize or log this context.
    pub fn verified_access_context(&mut self) -> Result<AccessContext, ZarrServiceError> {
        let context = self.ensure_authorized()?;
        if !context.permits_data_access() || context.is_expired(SystemTime::now()) {
            return Err(ZarrServiceError::Authentication(
                AuthError::IdentityUnverified,
            ));
        }
        Ok(context.clone())
    }

    /// Return only a verified context still inside the offline window; never authenticates.
    pub fn cached_offline_context(&self) -> Result<AccessContext, ZarrServiceError> {
        let context = self
            .access
            .as_ref()
            .ok_or(ZarrServiceError::RemoteUnavailable)?;
        if !context.permits_offline_cache(SystemTime::now()) {
            return Err(ZarrServiceError::RemoteUnavailable);
        }
        Ok(context.clone())
    }

    /// Authorization context for local Zarr result bindings (SQL, query, display, export).
    /// Inside the offline window (or offline mode) uses the cached verified context without
    /// authenticating. Past the offline window in online mode, re-verifies identity online so
    /// fresh online tokens are not locked out of local SQL/export by a stale `verified_at`.
    pub fn result_access_context(&mut self) -> Result<AccessContext, ZarrServiceError> {
        if let Ok(context) = self.cached_offline_context() {
            return Ok(context);
        }
        if !self.network_enabled {
            return self.cached_offline_context();
        }
        let previous_principal = self
            .access
            .as_ref()
            .and_then(|access| access.principal_hash.clone());
        let refreshed = match auth::authenticate(self.access.as_ref()) {
            Ok(access) => access,
            Err(error) => {
                self.access = None;
                self.runs.clear();
                return Err(ZarrServiceError::Authentication(error));
            }
        };
        if previous_principal.as_deref() != refreshed.principal_hash.as_deref()
            || !refreshed.permits_data_access()
        {
            self.runs.clear();
        }
        let verified = refreshed.permits_data_access() && refreshed.principal_hash.is_some();
        self.access = Some(refreshed);
        if !verified {
            return Err(ZarrServiceError::Authentication(
                AuthError::IdentityUnverified,
            ));
        }
        self.cached_offline_context()
    }

    /// Whether the current verified identity is within the private-cache retention window.
    pub fn cache_retention_allowed(&mut self) -> Result<bool, ZarrServiceError> {
        let context = self.ensure_authorized()?;
        Ok(context.permits_offline_cache(SystemTime::now()))
    }

    pub fn set_network_enabled(&mut self, enabled: bool) {
        if !enabled
            && self
                .access
                .as_ref()
                .is_none_or(|access| !access.permits_offline_cache(SystemTime::now()))
        {
            self.access = None;
            self.runs.clear();
        }
        self.network_enabled = enabled;
    }

    /// Advertise compiled support without performing login or storage requests.
    pub fn ready_capabilities(&self) -> serde_json::Value {
        serde_json::json!({ "zarr_statistics": self.network_enabled })
    }

    /// Construct a storage client only when a request actually needs remote data.
    pub fn store(&mut self) -> Result<GcsStore, ZarrServiceError> {
        let access = self.ensure_authorized()?;
        GcsStore::new(access).map_err(ZarrServiceError::Store)
    }

    /// Refresh once per request after 401. A denial or changed identity invalidates refs.
    pub fn refresh_after_status(
        &mut self,
        request_auth: &mut RequestAuthState,
        status: u16,
    ) -> Result<(), ZarrServiceError> {
        if !self.network_enabled {
            return Err(ZarrServiceError::RemoteUnavailable);
        }
        if status != 401 && status != 403 {
            return Ok(());
        }
        if status == 401 && request_auth.refreshed_after_401 {
            self.access = None;
            self.runs.clear();
            return Err(ZarrServiceError::Authentication(AuthError::RequestFailed));
        }
        if status == 401 {
            request_auth.refreshed_after_401 = true;
        }
        let Some(context) = self.access.as_mut() else {
            return Err(ZarrServiceError::Authentication(
                AuthError::IdentityUnverified,
            ));
        };
        if let Err(error) = auth::refresh_after_status(context, status) {
            self.access = None;
            self.runs.clear();
            return Err(ZarrServiceError::Authentication(error));
        }
        if !context.permits_data_access() {
            self.access = None;
            self.runs.clear();
            return Err(ZarrServiceError::Authentication(
                AuthError::IdentityUnverified,
            ));
        }
        Ok(())
    }

    pub fn register_run(
        &mut self,
        entry_id: impl Into<String>,
        selection: ZarrSelection,
        manifest: VersionManifest,
    ) -> Result<String, ZarrServiceError> {
        let entry_id = entry_id.into();
        if entry_id.trim().is_empty() || selection.validate(u32::MAX).is_err() {
            return Err(ZarrServiceError::InvalidSelection);
        }
        if manifest.validate().is_err()
            || manifest.group != selection.group
            || manifest.metrics != selection.metrics
        {
            return Err(ZarrServiceError::InvalidManifest);
        }
        if self.runs.len() >= MAX_REGISTERED_RUNS {
            return Err(ZarrServiceError::RegistryFull);
        }
        let (access_epoch, principal_hash) = {
            let access = self.ensure_authorized()?;
            let Some(principal_hash) = access.principal_hash.clone() else {
                return Err(ZarrServiceError::Authentication(
                    AuthError::IdentityUnverified,
                ));
            };
            (access.access_epoch, principal_hash)
        };
        let sequence = self.next_run_sequence;
        self.next_run_sequence = sequence
            .checked_add(1)
            .ok_or(ZarrServiceError::RegistryFull)?;
        let run_ref = run_reference(
            self.generation,
            access_epoch,
            sequence,
            &entry_id,
            &manifest.manifest_id,
        );
        self.runs.insert(
            run_ref.clone(),
            RegisteredRun {
                entry_id,
                selection,
                manifest,
                generation: self.generation,
                access_epoch,
                principal_hash,
            },
        );
        Ok(run_ref)
    }

    /// Resolve only references bound to this generation, verified subject, and access epoch.
    pub fn resolve_run(
        &mut self,
        run_ref: &str,
        entry_id: &str,
    ) -> Result<&RegisteredRun, ZarrServiceError> {
        let (access_epoch, principal_hash) = {
            let access = self.ensure_authorized()?;
            let Some(principal_hash) = access.principal_hash.as_deref() else {
                return Err(ZarrServiceError::Authentication(
                    AuthError::IdentityUnverified,
                ));
            };
            (access.access_epoch, principal_hash.to_owned())
        };
        let run = self
            .runs
            .get(run_ref)
            .ok_or(ZarrServiceError::StaleReference)?;
        if run.generation != self.generation
            || run.entry_id != entry_id
            || run.access_epoch != access_epoch
            || run.principal_hash != principal_hash
        {
            return Err(ZarrServiceError::StaleReference);
        }
        Ok(run)
    }

    fn ensure_authorized(&mut self) -> Result<&AccessContext, ZarrServiceError> {
        if !self.network_enabled {
            return Err(ZarrServiceError::RemoteUnavailable);
        }
        if self.access.as_ref().is_some_and(|access| {
            access.permits_data_access() && !access.is_expired(SystemTime::now())
        }) {
            return self.access.as_ref().ok_or(ZarrServiceError::Authentication(
                AuthError::IdentityUnverified,
            ));
        }

        let previous_principal = self
            .access
            .as_ref()
            .and_then(|access| access.principal_hash.clone());
        let refreshed = match auth::authenticate(self.access.as_ref()) {
            Ok(access) => access,
            Err(error) => {
                self.access = None;
                self.runs.clear();
                return Err(ZarrServiceError::Authentication(error));
            }
        };
        if previous_principal.as_deref() != refreshed.principal_hash.as_deref()
            || !refreshed.permits_data_access()
        {
            self.runs.clear();
        }
        let verified = refreshed.permits_data_access();
        self.access = Some(refreshed);
        if !verified {
            return Err(ZarrServiceError::Authentication(
                AuthError::IdentityUnverified,
            ));
        }
        self.access.as_ref().ok_or(ZarrServiceError::Authentication(
            AuthError::IdentityUnverified,
        ))
    }
}

fn run_reference(
    generation: u64,
    access_epoch: u64,
    sequence: u64,
    entry_id: &str,
    manifest_id: &str,
) -> String {
    let mut digest = Sha256::new();
    digest.update(generation.to_be_bytes());
    digest.update(access_epoch.to_be_bytes());
    digest.update(sequence.to_be_bytes());
    digest.update(entry_id.as_bytes());
    digest.update(manifest_id.as_bytes());
    format!("zr-{:x}", digest.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use omo_protocol::zarr::{ZarrGroup, ZarrMetric, ZarrStatistic};

    fn sample_run() -> RegisteredRun {
        let metric = ZarrMetric {
            group: ZarrGroup::Res0p1,
            array_name: "temperature_2m_mean".into(),
            variable: "temperature_2m".into(),
            statistic: ZarrStatistic::Mean,
        };
        RegisteredRun {
            entry_id: "wn3_zarr.res_0p1".into(),
            selection: ZarrSelection {
                group: ZarrGroup::Res0p1,
                metrics: vec![metric.clone()],
                window: omo_protocol::zarr::ZarrLeadWindow {
                    start_h: 1,
                    end_h: 48,
                },
            },
            manifest: VersionManifest {
                manifest_id: "a".repeat(64),
                group: ZarrGroup::Res0p1,
                reference_time_utc: "2026-12-22T00:00:00Z".into(),
                metrics: vec![metric],
                objects: Vec::new(),
                checked_at_utc: "2026-12-22T00:01:00Z".into(),
            },
            generation: 1,
            access_epoch: 1,
            principal_hash: "test-subject".into(),
        }
    }

    #[test]
    fn startup_and_generation_changes_do_not_authenticate_or_retain_refs() {
        let mut service = ZarrService::new();
        assert_eq!(service.ready_capabilities()["zarr_statistics"], false);
        service.set_network_enabled(true);
        service.runs.insert("stale".into(), sample_run());
        service.set_generation(4);
        assert_eq!(service.generation(), 4);
        assert!(service.runs.is_empty());
        assert!(service.access.is_none());
        assert_eq!(service.ready_capabilities()["zarr_statistics"], false);
    }

    #[test]
    fn disabled_service_rejects_storage_without_network_work() {
        let mut service = ZarrService::new();
        assert!(matches!(
            service.store(),
            Err(ZarrServiceError::RemoteUnavailable)
        ));
    }

    #[test]
    fn request_auth_state_blocks_a_second_401_refresh() {
        let mut service = ZarrService::new();
        service.set_network_enabled(true);
        let mut request_auth = RequestAuthState::default();
        assert_eq!(
            service.refresh_after_status(&mut request_auth, 401),
            Err(ZarrServiceError::Authentication(
                AuthError::IdentityUnverified
            ))
        );
        assert_eq!(
            service.refresh_after_status(&mut request_auth, 401),
            Err(ZarrServiceError::Authentication(AuthError::RequestFailed))
        );
    }

    #[test]
    fn zarr_result_access_offline_mode_never_authenticates_and_enforces_window() {
        use std::time::Duration;
        let now = SystemTime::now();
        let mut service = ZarrService::new();
        service.set_network_enabled(false);
        service.access = Some(AccessContext::verified_for_test(
            "principal".to_owned(),
            now + Duration::from_secs(600),
            now - Duration::from_secs(60),
        ));
        assert!(service.result_access_context().is_ok());

        // Past min(token expiry, verified_at + 5min), offline mode refuses without calling ADC/network.
        service.access = Some(AccessContext::verified_for_test(
            "principal".to_owned(),
            now + Duration::from_secs(600),
            now - Duration::from_secs(301),
        ));
        assert!(matches!(
            service.result_access_context(),
            Err(ZarrServiceError::RemoteUnavailable)
        ));

        // Even inside window, expired token still refuses in offline mode.
        service.access = Some(AccessContext::verified_for_test(
            "principal".to_owned(),
            now - Duration::from_secs(1),
            now - Duration::from_secs(60),
        ));
        assert!(matches!(
            service.result_access_context(),
            Err(ZarrServiceError::RemoteUnavailable)
        ));
    }

    #[test]
    fn zarr_run_ref_allows_metric_subset_and_subwindow_and_rejects_latest_or_widening() {
        let mut run = sample_run();
        let wind = ZarrMetric {
            group: ZarrGroup::Res0p1,
            array_name: "wind_speed_100m_p90".into(),
            variable: "wind_speed_100m".into(),
            statistic: ZarrStatistic::P90,
        };
        run.selection.metrics.push(wind.clone());
        run.manifest.metrics.push(wind.clone());

        // Exact selection with matching explicit run passes.
        assert!(
            run.validate_derived_selection(&run.selection, Some("2026-12-22T00:00:00Z"))
                .is_ok()
        );

        // Derived metric subset + narrower sub-window passes.
        let subset = ZarrSelection {
            group: ZarrGroup::Res0p1,
            metrics: vec![wind],
            window: omo_protocol::zarr::ZarrLeadWindow {
                start_h: 6,
                end_h: 24,
            },
        };
        assert!(
            run.validate_derived_selection(&subset, Some("2026-12-22T00:00:00Z"))
                .is_ok()
        );

        // Carrying run_ref with `latest_complete` (None) is rejected.
        assert_eq!(
            run.validate_derived_selection(&subset, None),
            Err(ZarrServiceError::InvalidSelection)
        );

        // Mismatched explicit reference time is rejected.
        assert_eq!(
            run.validate_derived_selection(&subset, Some("2026-12-21T00:00:00Z")),
            Err(ZarrServiceError::StaleReference)
        );

        // Widening the window beyond the resolved run is rejected.
        let wider = ZarrSelection {
            window: omo_protocol::zarr::ZarrLeadWindow {
                start_h: 1,
                end_h: 49,
            },
            ..subset.clone()
        };
        assert_eq!(
            run.validate_derived_selection(&wider, Some("2026-12-22T00:00:00Z")),
            Err(ZarrServiceError::InvalidSelection)
        );

        // Adding an unselected metric is rejected.
        let mut extra = subset;
        extra.metrics.push(ZarrMetric {
            group: ZarrGroup::Res0p1,
            array_name: "temperature_2m_p90".into(),
            variable: "temperature_2m".into(),
            statistic: ZarrStatistic::P90,
        });
        assert_eq!(
            run.validate_derived_selection(&extra, Some("2026-12-22T00:00:00Z")),
            Err(ZarrServiceError::InvalidSelection)
        );
    }
}
