//! Local-user Google ADC authentication for the native Zarr reader.
//! Credentials and access tokens remain in this worker process; callers must not
//! serialize `AccessContext` or include its token in diagnostics.

use super::cache::BlockCache;
use serde::{Deserialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::Read,
    path::PathBuf,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
const USERINFO_ENDPOINT: &str = "https://openidconnect.googleapis.com/v1/userinfo";
const TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const OFFLINE_CACHE_WINDOW: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthError {
    CredentialsUnavailable,
    IdentityUnverified,
    AccessDenied,
    RequestFailed,
}

impl AuthError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::CredentialsUnavailable => "credentials_unavailable",
            Self::IdentityUnverified => "identity_unverified",
            Self::AccessDenied => "access_denied",
            Self::RequestFailed => "authorization_failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthorizationState {
    Unverified,
    Verified,
}

#[derive(Clone)]
pub struct AccessContext {
    pub principal_hash: Option<String>,
    pub access_epoch: u64,
    pub expires_at: Option<SystemTime>,
    pub state: AuthorizationState,
    token: Option<String>,
    verified_at: Option<SystemTime>,
    valid: Arc<AtomicBool>,
    caches: Arc<Mutex<Vec<Weak<BlockCache>>>>,
}

impl AccessContext {
    /// Diagnostics are the only permitted operation without a verified subject.
    pub fn permits_data_access(&self) -> bool {
        self.valid.load(Ordering::Acquire)
            && self.state == AuthorizationState::Verified
            && self.token.is_some()
    }
    pub fn permits_diagnostics(&self) -> bool {
        true
    }
    pub fn is_expired(&self, now: SystemTime) -> bool {
        self.expires_at.is_some_and(|at| at <= now)
    }

    /// Last successful online identity verification time for this session.
    pub fn last_verified_at(&self) -> Option<SystemTime> {
        self.verified_at
    }

    pub(crate) fn access_token(&self) -> Option<&str> {
        self.permits_data_access()
            .then(|| self.token.as_deref())
            .flatten()
    }

    /// Offline cache access requires a live token and a recent online identity check.
    pub(crate) fn permits_offline_cache(&self, now: SystemTime) -> bool {
        if !self.permits_data_access() || self.is_expired(now) {
            return false;
        }
        let Some(expires_at) = self.expires_at else {
            return false;
        };
        let Some(verified_at) = self.verified_at else {
            return false;
        };
        let deadline = verified_at
            .checked_add(OFFLINE_CACHE_WINDOW)
            .map_or(expires_at, |window| window.min(expires_at));
        now < deadline
    }

    pub(crate) fn bind_cache(&self, cache: &Arc<BlockCache>) {
        let mut caches = self
            .caches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if caches
            .iter()
            .filter_map(Weak::upgrade)
            .any(|bound| Arc::ptr_eq(&bound, cache))
        {
            return;
        }
        caches.push(Arc::downgrade(cache));
    }

    fn clear_bound_caches(&self) {
        let mut caches = self
            .caches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        caches.retain(|weak| {
            if let Some(cache) = weak.upgrade() {
                let _ = cache.clear();
                true
            } else {
                false
            }
        });
    }

    #[cfg(test)]
    pub(crate) fn verified_for_test(
        principal_hash: String,
        expires_at: SystemTime,
        verified_at: SystemTime,
    ) -> Self {
        Self {
            principal_hash: Some(principal_hash),
            access_epoch: 1,
            expires_at: Some(expires_at),
            state: AuthorizationState::Verified,
            token: Some("test-only-token".into()),
            verified_at: Some(verified_at),
            valid: Arc::new(AtomicBool::new(true)),
            caches: Arc::new(Mutex::new(Vec::new())),
        }
    }

    #[cfg(test)]
    pub(crate) fn unverified_for_test() -> Self {
        Self {
            principal_hash: None,
            access_epoch: 1,
            expires_at: None,
            state: AuthorizationState::Unverified,
            token: None,
            verified_at: None,
            valid: Arc::new(AtomicBool::new(false)),
            caches: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

fn expires_at(expires_in: u64) -> Result<SystemTime, AuthError> {
    SystemTime::now()
        .checked_add(Duration::from_secs(expires_in))
        .ok_or(AuthError::RequestFailed)
}
fn next_epoch(previous: Option<u64>) -> Result<u64, AuthError> {
    match previous {
        Some(epoch) => epoch.checked_add(1).ok_or(AuthError::RequestFailed),
        None => Ok(1),
    }
}

fn revoke(context: &mut AccessContext) -> Result<(), AuthError> {
    context.valid.store(false, Ordering::Release);
    context.clear_bound_caches();
    context.token = None;
    context.principal_hash = None;
    context.expires_at = None;
    context.state = AuthorizationState::Unverified;
    context.access_epoch = context
        .access_epoch
        .checked_add(1)
        .ok_or(AuthError::RequestFailed)?;
    Ok(())
}

#[derive(Deserialize)]
struct Adc {
    #[serde(rename = "type")]
    kind: String,
    client_id: String,
    client_secret: String,
    refresh_token: String,
    #[serde(default)]
    token_uri: Option<String>,
}
#[derive(Deserialize)]
struct TokenReply {
    access_token: String,
    #[serde(default)]
    expires_in: u64,
}
#[derive(Deserialize)]
struct UserInfo {
    sub: String,
}

fn adc_path() -> Result<PathBuf, AuthError> {
    // An application/project must never redirect credential lookup to an arbitrary path.
    if env::var_os("GOOGLE_APPLICATION_CREDENTIALS").is_some() {
        return Err(AuthError::CredentialsUnavailable);
    }
    let home = PathBuf::from(env::var_os("HOME").ok_or(AuthError::CredentialsUnavailable)?);
    if !home.is_absolute() {
        return Err(AuthError::CredentialsUnavailable);
    }
    Ok(home.join(".config/gcloud/application_default_credentials.json"))
}

fn load_adc() -> Result<Adc, AuthError> {
    let bytes = fs::read(adc_path()?).map_err(|_| AuthError::CredentialsUnavailable)?;
    let adc: Adc = serde_json::from_slice(&bytes).map_err(|_| AuthError::CredentialsUnavailable)?;
    if adc.kind != "authorized_user"
        || adc.client_id.trim().is_empty()
        || adc.client_secret.trim().is_empty()
        || adc.refresh_token.trim().is_empty()
        || adc.token_uri.as_deref().is_some_and(|uri| uri != TOKEN_URI)
    {
        return Err(AuthError::CredentialsUnavailable);
    }
    Ok(adc)
}

fn agent() -> ureq::Agent {
    static AGENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
        ureq::Agent::config_builder()
            .max_redirects(0)
            .build()
            .into()
    });
    AGENT.clone()
}

fn read_json_body<T: DeserializeOwned>(
    body: ureq::Body,
    failure: AuthError,
) -> Result<T, AuthError> {
    const MAX_BODY_BYTES: u64 = 64 * 1024;
    let mut bytes = Vec::new();
    body.into_reader()
        .take(MAX_BODY_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| failure.clone())?;
    if bytes.len() as u64 > MAX_BODY_BYTES {
        return Err(failure);
    }
    serde_json::from_slice(&bytes).map_err(|_| failure)
}

fn refresh(adc: &Adc) -> Result<TokenReply, AuthError> {
    let reply = agent()
        .post(TOKEN_ENDPOINT)
        .send_form([
            ("grant_type", "refresh_token"),
            ("client_id", adc.client_id.as_str()),
            ("client_secret", adc.client_secret.as_str()),
            ("refresh_token", adc.refresh_token.as_str()),
        ])
        .map_err(|error| match error {
            ureq::Error::StatusCode(403) => AuthError::AccessDenied,
            _ => AuthError::RequestFailed,
        })?;
    let reply: TokenReply = read_json_body(reply.into_body(), AuthError::RequestFailed)?;
    if reply.access_token.trim().is_empty() || reply.expires_in == 0 {
        return Err(AuthError::RequestFailed);
    }
    Ok(reply)
}

fn subject(token: &str) -> Result<String, AuthError> {
    let reply = agent()
        .get(USERINFO_ENDPOINT)
        .header("Authorization", &format!("Bearer {token}"))
        .call()
        .map_err(|e| match e {
            ureq::Error::StatusCode(403) => AuthError::AccessDenied,
            _ => AuthError::IdentityUnverified,
        })?;
    let user: UserInfo = read_json_body(reply.into_body(), AuthError::IdentityUnverified)?;
    if user.sub.trim().is_empty() {
        return Err(AuthError::IdentityUnverified);
    }
    Ok(user.sub)
}

fn principal_hash(sub: &str) -> String {
    // Include the fixed issuer namespace so subjects from another issuer cannot collide.
    let mut h = Sha256::new();
    h.update(b"https://accounts.google.com\0");
    h.update(sub.as_bytes());
    format!("{:x}", h.finalize())
}

/// Load trusted user ADC and establish a verified access context. A missing or
/// unverifiable UserInfo identity returns a diagnostics-only context, not a token.
pub fn authenticate(previous: Option<&AccessContext>) -> Result<AccessContext, AuthError> {
    let adc = match load_adc() {
        Ok(adc) => adc,
        Err(error) => {
            if let Some(previous) = previous {
                previous.valid.store(false, Ordering::Release);
                previous.clear_bound_caches();
            }
            return Err(error);
        }
    };
    let token = match refresh(&adc) {
        Ok(token) => token,
        Err(error) => {
            if let Some(previous) = previous {
                previous.valid.store(false, Ordering::Release);
                previous.clear_bound_caches();
            }
            return Err(error);
        }
    };
    let subject = match subject(&token.access_token) {
        Ok(s) => s,
        Err(AuthError::AccessDenied) => {
            if let Some(previous) = previous {
                previous.valid.store(false, Ordering::Release);
                previous.clear_bound_caches();
            }
            return Err(AuthError::AccessDenied);
        }
        Err(_) => {
            if let Some(previous) = previous {
                previous.valid.store(false, Ordering::Release);
                previous.clear_bound_caches();
            }
            return Ok(AccessContext {
                principal_hash: None,
                access_epoch: next_epoch(previous.map(|context| context.access_epoch))?,
                expires_at: Some(expires_at(token.expires_in)?),
                state: AuthorizationState::Unverified,
                token: None,
                verified_at: None,
                valid: Arc::new(AtomicBool::new(false)),
                caches: Arc::new(Mutex::new(Vec::new())),
            });
        }
    };
    let hash = principal_hash(&subject);
    let same_principal = previous.is_some_and(|context| {
        context.principal_hash.as_deref() == Some(&hash) && context.permits_data_access()
    });
    let epoch = match previous {
        None => 1,
        Some(context) if same_principal => context.access_epoch,
        Some(context) => {
            context.valid.store(false, Ordering::Release);
            context.clear_bound_caches();
            next_epoch(Some(context.access_epoch))?
        }
    };
    let verified_at = SystemTime::now();
    let (valid, caches) = if same_principal {
        let context = previous.expect("same_principal requires a previous context");
        (context.valid.clone(), context.caches.clone())
    } else {
        (
            Arc::new(AtomicBool::new(true)),
            Arc::new(Mutex::new(Vec::new())),
        )
    };
    Ok(AccessContext {
        principal_hash: Some(hash),
        access_epoch: epoch,
        expires_at: Some(expires_at(token.expires_in)?),
        state: AuthorizationState::Verified,
        token: Some(token.access_token),
        verified_at: Some(verified_at),
        valid,
        caches,
    })
}

/// Refreshes after exactly one 401 and verifies that the stable subject did not change.
/// A 403 revokes the context immediately; all other errors are sanitized.
pub fn refresh_after_status(context: &mut AccessContext, status: u16) -> Result<(), AuthError> {
    if status == 403 {
        revoke(context)?;
        return Err(AuthError::AccessDenied);
    }
    if status != 401 {
        return Ok(());
    }
    if context.principal_hash.is_none() {
        revoke(context)?;
        return Err(AuthError::IdentityUnverified);
    }
    let adc = match load_adc() {
        Ok(adc) => adc,
        Err(error) => {
            revoke(context)?;
            return Err(error);
        }
    };
    let reply = match refresh(&adc) {
        Ok(reply) => reply,
        Err(error) => {
            revoke(context)?;
            return Err(error);
        }
    };
    let sub = match subject(&reply.access_token) {
        Ok(subject) => subject,
        Err(error) => {
            revoke(context)?;
            return Err(error);
        }
    };
    install_refreshed_token(context, &reply.access_token, reply.expires_in, &sub)
}

fn install_refreshed_token(
    context: &mut AccessContext,
    access_token: &str,
    expires_in: u64,
    subject: &str,
) -> Result<(), AuthError> {
    let new_hash = principal_hash(subject);
    if context.principal_hash.as_deref() != Some(new_hash.as_str()) {
        revoke(context)?;
        return Err(AuthError::IdentityUnverified);
    }
    let expires_at = expires_at(expires_in)?;
    context.token = Some(access_token.to_owned());
    context.expires_at = Some(expires_at);
    context.verified_at = Some(SystemTime::now());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verified_context(hash: &str) -> AccessContext {
        AccessContext {
            principal_hash: Some(hash.into()),
            access_epoch: 4,
            expires_at: Some(SystemTime::now() + Duration::from_secs(3600)),
            state: AuthorizationState::Verified,
            token: Some("secret".into()),
            verified_at: Some(SystemTime::now()),
            valid: Arc::new(AtomicBool::new(true)),
            caches: Arc::new(Mutex::new(Vec::new())),
        }
    }

    #[test]
    fn zarr_access_transitions_revoke_and_bump_epoch() {
        let mut c = verified_context("stable");
        assert!(c.permits_data_access());
        assert_eq!(
            refresh_after_status(&mut c, 403),
            Err(AuthError::AccessDenied)
        );
        assert!(!c.permits_data_access());
        assert_eq!(c.access_epoch, 5);
        assert!(c.permits_diagnostics());
    }
    #[test]
    fn zarr_unverified_context_is_diagnostics_only() {
        let c = AccessContext {
            principal_hash: None,
            access_epoch: 1,
            expires_at: None,
            state: AuthorizationState::Unverified,
            token: None,
            verified_at: None,
            valid: Arc::new(AtomicBool::new(false)),
            caches: Arc::new(Mutex::new(Vec::new())),
        };
        assert!(!c.permits_data_access());
        assert_eq!(c.access_token(), None);
        assert!(c.permits_diagnostics());
    }
    #[test]
    fn zarr_subject_digest_is_stable_and_not_plain_subject() {
        assert_eq!(principal_hash("subject"), principal_hash("subject"));
        assert_ne!(principal_hash("subject"), "subject");
    }

    #[test]
    fn zarr_refresh_preserves_epoch_for_same_verified_subject() {
        let mut context = verified_context(&principal_hash("user-a"));
        install_refreshed_token(&mut context, "new-token", 3600, "user-a").unwrap();
        assert_eq!(context.access_epoch, 4);
        assert_eq!(context.token.as_deref(), Some("new-token"));
        assert!(context.permits_data_access());
        assert!(context.verified_at.is_some());
    }

    #[test]
    fn zarr_refresh_revokes_if_subject_changes() {
        let mut context = verified_context(&principal_hash("user-a"));
        assert_eq!(
            install_refreshed_token(&mut context, "other-token", 3600, "user-b"),
            Err(AuthError::IdentityUnverified)
        );
        assert_eq!(context.access_epoch, 5);
        assert!(!context.permits_data_access());
        assert_eq!(context.token, None);
    }

    #[test]
    fn zarr_fault_offline_cache_deadline_is_earlier_of_token_and_verification() {
        let verified = SystemTime::now();
        let access = AccessContext::verified_for_test(
            "principal".into(),
            verified + Duration::from_secs(600),
            verified,
        );
        assert!(access.permits_offline_cache(verified + Duration::from_secs(299)));
        assert!(!access.permits_offline_cache(verified + Duration::from_secs(300)));

        let expiring = AccessContext::verified_for_test(
            "principal".into(),
            verified + Duration::from_secs(60),
            verified,
        );
        assert!(expiring.permits_offline_cache(verified + Duration::from_secs(59)));
        assert!(!expiring.permits_offline_cache(verified + Duration::from_secs(60)));
    }

    #[test]
    fn zarr_revocation_clears_bound_cache_and_invalidates_clones() {
        let cache = Arc::new(BlockCache::memory_only());
        let mut context = verified_context("principal");
        context.bind_cache(&cache);
        let clone = context.clone();
        let key = super::super::cache::BlockKey {
            principal_hash: "principal".into(),
            bucket: "bucket".into(),
            object_key: "object".into(),
            generation: "1".into(),
            metadata_digest: [1; 32],
            inner_indices: vec![0],
        };
        assert!(cache.put(&key, b"retained").unwrap());
        assert_eq!(
            refresh_after_status(&mut context, 403),
            Err(AuthError::AccessDenied)
        );
        assert!(cache.get(&key).unwrap().is_none());
        assert!(!clone.permits_data_access());
    }
}
