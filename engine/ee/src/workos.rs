use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::stripe::StripeConfig;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum_extra::extract::cookie::{Cookie, Key, PrivateCookieJar, SameSite};
use base64::Engine;
use cadri_core::auth::bearer_token;
use cadri_core::{ApiError, AuthFuture, Authenticated, Authenticator, Identity};

pub(crate) mod billing;
pub use billing::sign_webhook;
use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{Acquire, Row};

pub const SESSION_COOKIE: &str = "cadri_session";
const DEFAULT_API_BASE: &str = "https://api.workos.com";
const JWKS_MIN_REFETCH: Duration = Duration::from_secs(300);
const PROFILE_TTL: Duration = Duration::from_secs(300);
// Concurrent requests carrying the same expired cookie must not each spend the single-use
// refresh token.
const REFRESH_REUSE: Duration = Duration::from_secs(60);
/// How long a resolved organization id is reused for a token that still omits `org_id`.
/// Keeps a polling tab from listing memberships on every request.
const NAKED_TTL: Duration = Duration::from_secs(60);
const SESSION_MAX_AGE_DAYS: i64 = 30;

#[derive(Clone)]
pub struct Config {
    pub api_key: String,
    pub client_id: String,
    pub cookie_key: Key,
    /// No trailing slash, e.g. `https://staging.cadri.io`.
    pub public_url: String,
    /// No trailing slash; `WORKOS_API_BASE`, default `https://api.workos.com`.
    pub api_base: String,
    /// Org ids that skip the billing gate (comma-separated `CADRI_BILLING_ALLOWLIST_ORG_IDS`).
    /// Intended for staging smoke / load-test orgs only.
    pub billing_allowlist_org_ids: Vec<String>,
}

impl Config {
    pub fn from_env() -> Result<Config, String> {
        let get = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let mut missing = Vec::new();
        let mut required = |name: &'static str| {
            get(name).unwrap_or_else(|| {
                missing.push(name);
                String::new()
            })
        };
        let api_key = required("WORKOS_API_KEY");
        let client_id = required("WORKOS_CLIENT_ID");
        let cookie_key = required("CADRI_COOKIE_KEY");
        let public_url = required("CADRI_PUBLIC_URL");
        if !missing.is_empty() {
            return Err(format!(
                "missing required environment variables: {}",
                missing.join(", ")
            ));
        }
        let api_base = get("WORKOS_API_BASE").unwrap_or_else(|| DEFAULT_API_BASE.to_string());
        for (name, value) in [
            ("CADRI_PUBLIC_URL", &public_url),
            ("WORKOS_API_BASE", &api_base),
        ] {
            reqwest::Url::parse(value)
                .map_err(|err| format!("{name} is not a valid URL: {err}"))?;
        }
        let billing_allowlist_org_ids = get("CADRI_BILLING_ALLOWLIST_ORG_IDS")
            .map(|value| {
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        Ok(Config {
            api_key,
            client_id,
            cookie_key: cookie_key_from_base64(&cookie_key)?,
            public_url: public_url.trim_end_matches('/').to_string(),
            api_base: api_base.trim_end_matches('/').to_string(),
            billing_allowlist_org_ids,
        })
    }
}

pub fn cookie_key_from_base64(encoded: &str) -> Result<Key, String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|err| format!("CADRI_COOKIE_KEY is not valid base64: {err}"))?;
    if bytes.len() < 64 {
        return Err(format!(
            "CADRI_COOKIE_KEY must decode to at least 64 bytes, got {}",
            bytes.len()
        ));
    }
    Ok(Key::from(&bytes))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Session {
    pub access_token: String,
    pub refresh_token: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Invitation {
    pub email: String,
    pub state: String,
}

/// One row on the Team page. Organization comes from the session, never from the client.
#[derive(Debug, Serialize)]
pub(crate) struct TeamPerson {
    pub email: String,
    pub name: Option<String>,
    pub status: &'static str,
    pub membership_id: Option<String>,
    pub invitation_id: Option<String>,
}

/// WorkOS object ids are a single path segment. Reject anything that could change the URL.
pub(crate) fn workos_object_id(id: &str) -> Option<&str> {
    if id.is_empty()
        || id.len() > 128
        || !id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        None
    } else {
        Some(id)
    }
}

#[derive(Deserialize)]
struct WorkOsOrganization {
    id: String,
}

#[derive(Deserialize)]
struct WorkOsMembership {
    #[serde(default)]
    id: String,
    organization_id: String,
    #[serde(default)]
    status: String,
}

struct ActiveMembership {
    id: String,
    org_id: String,
}

#[derive(Deserialize)]
struct MembershipPage {
    #[serde(default)]
    data: Vec<WorkOsMembership>,
    #[serde(default)]
    list_metadata: ListMetadata,
}

#[derive(Default, Deserialize)]
struct ListMetadata {
    after: Option<String>,
}

fn empty_vec<T>() -> Vec<T> {
    Vec::new()
}

#[derive(Deserialize)]
struct Page<T> {
    #[serde(default = "empty_vec")]
    data: Vec<T>,
    #[serde(default)]
    list_metadata: ListMetadata,
}

#[derive(Deserialize)]
struct ListedMembership {
    #[serde(default)]
    id: String,
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    organization_id: String,
    #[serde(default)]
    status: String,
}

#[derive(Deserialize)]
struct ListedUser {
    #[serde(default)]
    id: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    first_name: Option<String>,
    #[serde(default)]
    last_name: Option<String>,
}

#[derive(Deserialize)]
struct StoredInvitation {
    #[serde(default)]
    email: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    organization_id: String,
    #[serde(default)]
    id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Claims {
    pub sub: String,
    pub org_id: Option<String>,
    pub sid: Option<String>,
    pub exp: i64,
    /// Stripe features copied onto the token by the WorkOS Stripe add-on.
    #[serde(default)]
    pub entitlements: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct DeviceAuthorization {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: String,
    expires_in: u64,
    interval: u64,
}

#[derive(Debug)]
pub(crate) enum WorkOsError {
    /// WorkOS answered with an error code (`error` or `code` field).
    Api(String),
    Unavailable,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TokenError {
    Expired,
    Invalid,
    Unavailable,
}

#[derive(Default, Deserialize)]
struct ErrorBody {
    error: Option<String>,
    code: Option<String>,
}

#[derive(Default)]
struct Jwks {
    keys: HashMap<String, DecodingKey>,
    fetched_at: Option<Instant>,
}

pub struct WorkOs {
    config: Config,
    http: reqwest::Client,
    stripe: Option<StripeConfig>,
    db: OnceLock<cadri_core::Database>,
    signups: OnceLock<cadri_core::Database>,
    issuers: [String; 2],
    jwks: tokio::sync::Mutex<Jwks>,
    refreshes: tokio::sync::Mutex<HashMap<String, (Instant, Session)>>,
    profiles: Mutex<HashMap<String, (Instant, Option<String>)>>,
    /// user id → when we last saw a session with no organization and no membership.
    naked: Mutex<HashMap<String, Instant>>,
    /// One provision at a time inside this process. Postgres also takes an advisory lock
    /// so two pods cannot both create a team for the same user.
    provision: tokio::sync::Mutex<()>,
}

impl WorkOs {
    pub fn new(config: Config) -> Result<WorkOs, String> {
        Self::with_stripe(config, None)
    }

    pub fn with_stripe(config: Config, stripe: Option<StripeConfig>) -> Result<WorkOs, String> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|err| format!("failed to build HTTP client: {err}"))?;
        // WorkOS documents both forms; AuthKit tokens use the per-client one.
        let issuers = [
            config.api_base.clone(),
            format!("{}/user_management/{}", config.api_base, config.client_id),
        ];
        Ok(WorkOs {
            config,
            http,
            stripe,
            db: OnceLock::new(),
            signups: OnceLock::new(),
            issuers,
            jwks: Default::default(),
            refreshes: Default::default(),
            profiles: Default::default(),
            naked: Default::default(),
            provision: tokio::sync::Mutex::new(()),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.config.api_base)
    }

    pub(crate) fn authorize_url(&self, state: &str) -> String {
        let redirect_uri = format!("{}/auth/callback", self.config.public_url);
        reqwest::Url::parse_with_params(
            &self.url("/user_management/authorize"),
            [
                ("provider", "authkit"),
                ("client_id", self.config.client_id.as_str()),
                ("redirect_uri", redirect_uri.as_str()),
                ("response_type", "code"),
                ("state", state),
            ],
        )
        .expect("WorkOS API base is a valid URL")
        .into()
    }

    pub(crate) fn logout_url(&self, session_id: &str) -> String {
        reqwest::Url::parse_with_params(
            &self.url("/user_management/sessions/logout"),
            [("session_id", session_id)],
        )
        .expect("WorkOS API base is a valid URL")
        .into()
    }

    pub(crate) fn cookie_jar(&self, headers: &HeaderMap) -> PrivateCookieJar {
        PrivateCookieJar::from_headers(headers, self.config.cookie_key.clone())
    }

    pub(crate) async fn exchange_code(&self, code: &str) -> Result<Session, WorkOsError> {
        self.authenticate_grant(json!({
            "grant_type": "authorization_code",
            "client_id": self.config.client_id,
            "client_secret": self.config.api_key,
            "code": code,
        }))
        .await
    }

    pub(crate) async fn refresh(&self, refresh_token: &str) -> Result<Session, WorkOsError> {
        self.authenticate_grant(json!({
            "grant_type": "refresh_token",
            "client_id": self.config.client_id,
            "client_secret": self.config.api_key,
            "refresh_token": refresh_token,
        }))
        .await
    }

    /// Issues a new access token that carries `organization_id`. WorkOS rotates the refresh token.
    pub(crate) async fn refresh_into(
        &self,
        refresh_token: &str,
        organization_id: &str,
    ) -> Result<Session, WorkOsError> {
        self.authenticate_grant(json!({
            "grant_type": "refresh_token",
            "client_id": self.config.client_id,
            "client_secret": self.config.api_key,
            "refresh_token": refresh_token,
            "organization_id": organization_id,
        }))
        .await
    }

    pub(crate) async fn device_token(&self, device_code: &str) -> Result<Session, WorkOsError> {
        self.authenticate_grant(json!({
            "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
            "client_id": self.config.client_id,
            "device_code": device_code,
        }))
        .await
    }

    /// Device / AuthKit tokens often omit `org_id`. Every session Cadri hands back carries one.
    ///
    /// An existing sole membership is refreshed onto the token. A person with none gets an
    /// organization named from their email, with them as admin, before the token is returned.
    /// Several memberships are rejected: there is no organization switcher.
    pub(crate) async fn bind_sole_organization(
        &self,
        session: Session,
    ) -> Result<Session, ApiError> {
        let claims = self
            .verify(&session.access_token, false)
            .await
            .map_err(token_error)?;
        if nonempty(&claims.org_id).is_some() {
            return Ok(session);
        }
        let org_id = self.resolve_org(&claims.sub, None).await?;
        self.ensure_account(&org_id, &claims.sub).await?;
        let fresh = self
            .refresh_into_shared(&session.refresh_token, &org_id)
            .await?;
        let rebound = self
            .verify(&fresh.access_token, false)
            .await
            .map_err(token_error)?;
        if nonempty(&rebound.org_id).is_none() {
            return Err(workos_unavailable());
        }
        Ok(fresh)
    }

    /// The caller's one organization. Creates it when they have none and no pending invite.
    /// `preferred_name` is the name from the team form; sign-in passes none and uses the email.
    async fn resolve_org(
        &self,
        user_id: &str,
        preferred_name: Option<&str>,
    ) -> Result<String, ApiError> {
        let _guard = self.provision.lock().await;
        if let Some(pool) = self.signups.get().and_then(|db| db.pg_pool().cloned()) {
            let mut connection = pool.acquire().await.map_err(|err| {
                cadri_core::log_during_request(format!("provision lock failed: {err}"));
                workos_unavailable()
            })?;
            let mut transaction = connection.begin().await.map_err(|err| {
                cadri_core::log_during_request(format!("provision lock failed: {err}"));
                workos_unavailable()
            })?;
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(advisory_key(user_id))
                .execute(&mut *transaction)
                .await
                .map_err(|err| {
                    cadri_core::log_during_request(format!("provision lock failed: {err}"));
                    workos_unavailable()
                })?;
            let result = self.resolve_org_locked(user_id, preferred_name).await;
            let _ = transaction.commit().await;
            return result;
        }
        self.resolve_org_locked(user_id, preferred_name).await
    }

    async fn resolve_org_locked(
        &self,
        user_id: &str,
        preferred_name: Option<&str>,
    ) -> Result<String, ApiError> {
        let (rows, more) = self.list_active(user_id).await.map_err(workos_call)?;
        if more {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "multiple_organizations",
            ));
        }
        if rows.len() > 1 {
            if let Some(org_id) = self.collapse_memberships(user_id, &rows).await? {
                return Ok(org_id);
            }
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "multiple_organizations",
            ));
        }
        if let Some(row) = rows.first() {
            return Ok(row.org_id.clone());
        }
        if self
            .has_pending_invitation(user_id)
            .await
            .map_err(workos_call)?
        {
            return Err(ApiError::new(StatusCode::CONFLICT, "pending_invitation"));
        }
        let org = self.create_team(user_id, preferred_name).await?;
        self.record_provisioned(&org.id, user_id).await;
        Ok(org.id)
    }

    /// Email local-part, or "My team" when WorkOS has no usable email.
    async fn default_team_name(&self, user_id: &str) -> String {
        let email = self
            .profile_field(format!("/user_management/users/{user_id}"), "email")
            .await;
        team_name_from_email(email.as_deref())
    }

    pub(crate) async fn device_start(&self) -> Result<DeviceAuthorization, WorkOsError> {
        let response = self
            .http
            .post(self.url("/user_management/authorize/device"))
            .json(&json!({ "client_id": self.config.client_id }))
            .send()
            .await
            .map_err(|err| unavailable("device authorization", err))?;
        parse_response(response, "device authorization").await
    }

    async fn authenticate_grant(&self, body: Value) -> Result<Session, WorkOsError> {
        let response = self
            .http
            .post(self.url("/user_management/authenticate"))
            .json(&body)
            .send()
            .await
            .map_err(|err| unavailable("authenticate", err))?;
        parse_response(response, "authenticate").await
    }

    /// Verifies signature and issuer; `exp` is checked only when `check_exp` is set.
    pub(crate) async fn verify(&self, token: &str, check_exp: bool) -> Result<Claims, TokenError> {
        let header = jsonwebtoken::decode_header(token).map_err(|_| TokenError::Invalid)?;
        let kid = header.kid.ok_or(TokenError::Invalid)?;
        let key = self.decoding_key(&kid).await?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&self.issuers);
        validation.set_required_spec_claims(&["exp", "sub", "iss"]);
        validation.validate_aud = false;
        validation.validate_exp = check_exp;
        match jsonwebtoken::decode::<Claims>(token, &key, &validation) {
            Ok(data) => Ok(data.claims),
            Err(err) if matches!(err.kind(), ErrorKind::ExpiredSignature) => {
                Err(TokenError::Expired)
            }
            Err(_) => Err(TokenError::Invalid),
        }
    }

    async fn decoding_key(&self, kid: &str) -> Result<DecodingKey, TokenError> {
        let mut jwks = self.jwks.lock().await;
        if let Some(key) = jwks.keys.get(kid) {
            return Ok(key.clone());
        }
        if jwks
            .fetched_at
            .is_some_and(|at| at.elapsed() < JWKS_MIN_REFETCH)
        {
            return Err(TokenError::Invalid);
        }
        match self.fetch_jwks().await {
            Ok(keys) => {
                jwks.keys = keys;
                jwks.fetched_at = Some(Instant::now());
            }
            Err(err) => {
                cadri_core::log_during_request(format!("WorkOS JWKS fetch failed: {err}"));
                return Err(TokenError::Unavailable);
            }
        }
        jwks.keys.get(kid).cloned().ok_or(TokenError::Invalid)
    }

    async fn fetch_jwks(&self) -> Result<HashMap<String, DecodingKey>, String> {
        let set: JwkSet = self
            .http
            .get(self.url(&format!("/sso/jwks/{}", self.config.client_id)))
            .send()
            .await
            .and_then(|response| response.error_for_status())
            .map_err(|err| err.to_string())?
            .json()
            .await
            .map_err(|err| err.to_string())?;
        Ok(set
            .keys
            .iter()
            .filter_map(|jwk| {
                let kid = jwk.common.key_id.clone()?;
                Some((kid, DecodingKey::from_jwk(jwk).ok()?))
            })
            .collect())
    }

    async fn identity(&self, claims: Claims) -> Result<Identity, ApiError> {
        let org_id = claims
            .org_id
            .filter(|org_id| !org_id.is_empty())
            .ok_or_else(|| ApiError::new(StatusCode::FORBIDDEN, "no_organization"))?;
        let (email, org_name) = tokio::join!(
            self.profile_field(format!("/user_management/users/{}", claims.sub), "email"),
            self.profile_field(format!("/organizations/{org_id}"), "name"),
        );
        Ok(Identity {
            user_id: claims.sub,
            email,
            org_id,
            org_name,
        })
    }

    async fn profile_field(&self, path: String, field: &str) -> Option<String> {
        {
            let profiles = lock(&self.profiles);
            if let Some((at, value)) = profiles.get(&path) {
                if at.elapsed() < PROFILE_TTL {
                    return value.clone();
                }
            }
        }
        let value = self.fetch_profile_field(&path, field).await;
        lock(&self.profiles).insert(path, (Instant::now(), value.clone()));
        value
    }

    async fn fetch_profile_field(&self, path: &str, field: &str) -> Option<String> {
        let response = self
            .http
            .get(self.url(path))
            .bearer_auth(&self.config.api_key)
            .send()
            .await
            .and_then(|response| response.error_for_status());
        let body: Value = match response {
            Ok(response) => response.json().await.ok()?,
            Err(err) => {
                cadri_core::log_during_request(format!("WorkOS lookup {path} failed: {err}"));
                return None;
            }
        };
        body.get(field)?.as_str().map(str::to_string)
    }

    async fn refresh_session(&self, refresh_token: &str) -> Result<Session, ApiError> {
        let mut recent = self.refreshes.lock().await;
        recent.retain(|_, (at, _)| at.elapsed() < REFRESH_REUSE);
        if let Some((_, session)) = recent.get(refresh_token) {
            return Ok(session.clone());
        }
        let session = self.refresh(refresh_token).await.map_err(refresh_error)?;
        recent.insert(refresh_token.to_string(), (Instant::now(), session.clone()));
        Ok(session)
    }

    /// Same reuse window as `refresh_session`, keyed with the organization so two tabs
    /// provisioning one expired cookie share one single-use refresh.
    async fn refresh_into_shared(
        &self,
        refresh_token: &str,
        organization_id: &str,
    ) -> Result<Session, ApiError> {
        let key = format!("{refresh_token}\n{organization_id}");
        let mut recent = self.refreshes.lock().await;
        recent.retain(|_, (at, _)| at.elapsed() < REFRESH_REUSE);
        if let Some((_, session)) = recent.get(&key) {
            return Ok(session.clone());
        }
        let session = self
            .refresh_into(refresh_token, organization_id)
            .await
            .map_err(refresh_error)?;
        recent.insert(key, (Instant::now(), session.clone()));
        Ok(session)
    }

    /// Names the signed-in user's organization and returns a session token that carries it.
    ///
    /// Sign-in already provisions an organization when the person has none, so a normal
    /// submit renames that team. A token that still has no `org_id` creates the named
    /// organization, or selects the sole membership instead of creating a second one.
    /// An invitation joins an existing organization during signup. Several memberships
    /// are rejected: there is no organization switcher.
    pub(crate) async fn establish_team(
        &self,
        headers: &HeaderMap,
        name: &str,
    ) -> Result<(Identity, Session), ApiError> {
        let session = read_session(&self.cookie_jar(headers)).ok_or_else(ApiError::unauthorized)?;
        let claims = self
            .verify(&session.access_token, false)
            .await
            .map_err(token_error)?;
        if let Some(org_id) = nonempty(&claims.org_id) {
            match self.verify(&session.access_token, true).await {
                Ok(_) => {
                    self.rename_organization(org_id, name)
                        .await
                        .map_err(workos_call)?;
                    self.ensure_account(org_id, &claims.sub).await?;
                    return self.ready(session).await;
                }
                Err(TokenError::Expired) => {
                    self.rename_organization(org_id, name)
                        .await
                        .map_err(workos_call)?;
                    self.ensure_account(org_id, &claims.sub).await?;
                    let fresh = self
                        .refresh_into_shared(&session.refresh_token, org_id)
                        .await?;
                    return self.ready(fresh).await;
                }
                Err(err) => return Err(token_error(err)),
            }
        }
        let org_id = self.resolve_org(&claims.sub, Some(name)).await?;
        self.ensure_account(&org_id, &claims.sub).await?;
        let fresh = self
            .refresh_into_shared(&session.refresh_token, &org_id)
            .await?;
        self.ready(fresh).await
    }

    /// Sends a WorkOS invitation email. The organization is the one on the session token.
    pub(crate) async fn invite_member(
        &self,
        headers: &HeaderMap,
        email: &str,
    ) -> Result<(HeaderMap, Invitation), ApiError> {
        let (authenticated, claims) = self.authenticate_session(headers).await?;
        if !self
            .access_allowed(&claims.entitlements, &authenticated.identity)
            .await?
        {
            return Err(ApiError::new(
                StatusCode::PAYMENT_REQUIRED,
                "payment_required",
            ));
        }
        let invitation = self
            .send_invitation(
                email,
                &authenticated.identity.org_id,
                &authenticated.identity.user_id,
            )
            .await
            .map_err(workos_call)?;
        Ok((authenticated.headers, invitation))
    }

    async fn ready(&self, session: Session) -> Result<(Identity, Session), ApiError> {
        let claims = self
            .verify(&session.access_token, true)
            .await
            .map_err(token_error)?;
        let identity = self.identity(claims).await?;
        Ok((identity, session))
    }

    async fn list_active(
        &self,
        user_id: &str,
    ) -> Result<(Vec<ActiveMembership>, bool), WorkOsError> {
        let url = reqwest::Url::parse_with_params(
            &self.url("/user_management/organization_memberships"),
            [("user_id", user_id), ("limit", "10")],
        )
        .expect("WorkOS API base is a valid URL");
        let response = self
            .http
            .get(url)
            .bearer_auth(&self.config.api_key)
            .send()
            .await
            .map_err(|err| unavailable("organization memberships", err))?;
        let page: MembershipPage = parse_response(response, "organization memberships").await?;
        let more = page
            .list_metadata
            .after
            .is_some_and(|cursor| !cursor.is_empty());
        let mut rows: Vec<ActiveMembership> = page
            .data
            .into_iter()
            .filter(|membership| membership.status == "active")
            .map(|membership| ActiveMembership {
                id: membership.id,
                org_id: membership.organization_id,
            })
            .collect();
        rows.sort_by(|left, right| left.org_id.cmp(&right.org_id));
        rows.dedup_by(|left, right| left.org_id == right.org_id);
        Ok((rows, more))
    }

    pub(crate) async fn set_stripe_customer(
        &self,
        organization_id: &str,
        stripe_customer_id: &str,
        name: &str,
    ) -> Result<(), WorkOsError> {
        let response = self
            .http
            .put(self.url(&format!("/organizations/{organization_id}")))
            .bearer_auth(&self.config.api_key)
            .json(&json!({
                "name": name,
                "stripe_customer_id": stripe_customer_id,
            }))
            .send()
            .await
            .map_err(|err| unavailable("set stripe customer", err))?;
        let _: Value = parse_response(response, "set stripe customer").await?;
        Ok(())
    }

    pub(crate) async fn active_member_count(
        &self,
        organization_id: &str,
    ) -> Result<u64, WorkOsError> {
        let mut count = 0u64;
        let mut after: Option<String> = None;
        for _ in 0..20 {
            let mut pairs = vec![
                ("organization_id", organization_id.to_string()),
                ("limit", "100".to_string()),
            ];
            if let Some(cursor) = &after {
                pairs.push(("after", cursor.clone()));
            }
            let url = reqwest::Url::parse_with_params(
                &self.url("/user_management/organization_memberships"),
                pairs.iter().map(|(key, value)| (key, value.as_str())),
            )
            .expect("WorkOS API base is a valid URL");
            let response = self
                .http
                .get(url)
                .bearer_auth(&self.config.api_key)
                .send()
                .await
                .map_err(|err| unavailable("organization memberships", err))?;
            let page: MembershipPage = parse_response(response, "organization memberships").await?;
            count += page
                .data
                .iter()
                .filter(|membership| membership.status == "active")
                .count() as u64;
            after = page.list_metadata.after.filter(|cursor| !cursor.is_empty());
            if after.is_none() {
                return Ok(count);
            }
        }
        Ok(count)
    }

    async fn create_organization(&self, name: &str) -> Result<WorkOsOrganization, WorkOsError> {
        let response = self
            .http
            .post(self.url("/organizations"))
            .bearer_auth(&self.config.api_key)
            .json(&json!({ "name": name }))
            .send()
            .await
            .map_err(|err| unavailable("create organization", err))?;
        parse_response(response, "create organization").await
    }

    async fn rename_organization(
        &self,
        organization_id: &str,
        name: &str,
    ) -> Result<(), WorkOsError> {
        let response = self
            .http
            .put(self.url(&format!("/organizations/{organization_id}")))
            .bearer_auth(&self.config.api_key)
            .json(&json!({ "name": name }))
            .send()
            .await
            .map_err(|err| unavailable("rename organization", err))?;
        let _: Value = parse_response(response, "rename organization").await?;
        self.forget_profile(&format!("/organizations/{organization_id}"));
        Ok(())
    }

    async fn create_admin(&self, user_id: &str, organization_id: &str) -> Result<(), WorkOsError> {
        let response = self
            .http
            .post(self.url("/user_management/organization_memberships"))
            .bearer_auth(&self.config.api_key)
            .json(&json!({
                "user_id": user_id,
                "organization_id": organization_id,
                "role_slug": "admin",
            }))
            .send()
            .await
            .map_err(|err| unavailable("create organization membership", err))?;
        let _: Value = parse_response(response, "create organization membership").await?;
        Ok(())
    }

    async fn delete_organization(&self, organization_id: &str) -> Result<(), WorkOsError> {
        let response = self
            .http
            .delete(self.url(&format!("/organizations/{organization_id}")))
            .bearer_auth(&self.config.api_key)
            .send()
            .await
            .map_err(|err| unavailable("delete organization", err))?;
        if response.status() == StatusCode::NO_CONTENT {
            return Ok(());
        }
        let _: Value = parse_response(response, "delete organization").await?;
        Ok(())
    }

    /// Creates the team and the admin membership. A rejected name tries the next candidate.
    /// If the admin membership fails, the organization is deleted so a retry does not pile up empties.
    async fn create_team(
        &self,
        user_id: &str,
        preferred_name: Option<&str>,
    ) -> Result<WorkOsOrganization, ApiError> {
        let email_name = self.default_team_name(user_id).await;
        let mut last_error = WorkOsError::Unavailable;
        for name in name_candidates(preferred_name, &email_name, user_id) {
            match self.create_organization(&name).await {
                Ok(org) => {
                    if let Err(err) = self.create_admin(user_id, &org.id).await {
                        let _ = self.delete_organization(&org.id).await;
                        return Err(workos_call(err));
                    }
                    return Ok(org);
                }
                Err(WorkOsError::Unavailable) => return Err(workos_unavailable()),
                Err(err) => last_error = err,
            }
        }
        Err(workos_call(last_error))
    }

    async fn has_pending_invitation(&self, user_id: &str) -> Result<bool, WorkOsError> {
        let Some(email) = self
            .profile_field(format!("/user_management/users/{user_id}"), "email")
            .await
        else {
            return Ok(false);
        };
        let email = email.trim();
        if email.is_empty() {
            return Ok(false);
        }
        let url = reqwest::Url::parse_with_params(
            &self.url("/user_management/invitations"),
            [("email", email), ("limit", "10")],
        )
        .expect("WorkOS API base is a valid URL");
        let response = self
            .http
            .get(url)
            .bearer_auth(&self.config.api_key)
            .send()
            .await
            .map_err(|err| unavailable("invitations", err))?;
        let page: Page<Invitation> = parse_response(response, "invitations").await?;
        Ok(page.data.iter().any(|invitation| {
            invitation.state == "pending" && invitation.email.eq_ignore_ascii_case(email)
        }))
    }

    /// Drops empty auto-created teams when the user also belongs to a real one, or when two
    /// pods created two empty teams. Returns the one organization left, if exactly one remains.
    async fn collapse_memberships(
        &self,
        user_id: &str,
        rows: &[ActiveMembership],
    ) -> Result<Option<String>, ApiError> {
        let known = self.provisioned_for_user(user_id).await;
        let known_ids: HashSet<&str> = known.iter().map(|(id, _)| id.as_str()).collect();
        let external: Vec<&ActiveMembership> = rows
            .iter()
            .filter(|row| !known_ids.contains(row.org_id.as_str()))
            .collect();
        let auto: Vec<&ActiveMembership> = rows
            .iter()
            .filter(|row| known_ids.contains(row.org_id.as_str()))
            .collect();
        let mut drop_ids = Vec::new();
        if external.len() == 1 {
            for row in &auto {
                if self.disposable(&row.org_id).await {
                    drop_ids.push(row.org_id.clone());
                }
            }
        } else if external.is_empty() && auto.len() > 1 {
            let mut ranked: Vec<(&str, i64)> = auto
                .iter()
                .map(|row| {
                    let created = known
                        .iter()
                        .find(|(id, _)| id == &row.org_id)
                        .map(|(_, at)| *at)
                        .unwrap_or(0);
                    (row.org_id.as_str(), created)
                })
                .collect();
            ranked.sort_by_key(|(_, created)| *created);
            let keep = ranked.last().map(|(id, _)| *id);
            for (id, _) in &ranked {
                if Some(*id) != keep && self.disposable(id).await {
                    drop_ids.push((*id).to_string());
                }
            }
        }
        if drop_ids.is_empty() {
            return Ok(None);
        }
        for org_id in &drop_ids {
            self.abandon_org(org_id, rows).await;
        }
        let (rows, more) = self.list_active(user_id).await.map_err(workos_call)?;
        if more || rows.len() != 1 {
            return Ok(None);
        }
        Ok(Some(rows.into_iter().next().expect("len is 1").org_id))
    }

    async fn disposable(&self, org_id: &str) -> bool {
        let Ok(count) = self.active_member_count(org_id).await else {
            return false;
        };
        count == 1 && !self.org_has_sessions(org_id).await
    }

    async fn org_has_sessions(&self, org_id: &str) -> bool {
        let Some(db) = self.signups.get() else {
            return true;
        };
        if let Some(sqlite) = db.sqlite_connection() {
            let connection = sqlite
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            return connection
                .query_row(
                    "SELECT COUNT(*) FROM sessions WHERE org_id = ?1",
                    [org_id],
                    |row| row.get::<_, i64>(0),
                )
                .map(|count| count > 0)
                .unwrap_or(true);
        }
        let Some(pool) = db.pg_pool() else {
            return true;
        };
        sqlx::query("SELECT COUNT(*) FROM sessions WHERE org_id = $1")
            .bind(org_id)
            .fetch_one(pool)
            .await
            .map(|row| row.try_get::<i64, _>(0).unwrap_or(1) > 0)
            .unwrap_or(true)
    }

    async fn abandon_org(&self, org_id: &str, rows: &[ActiveMembership]) {
        if let Some(row) = rows.iter().find(|row| row.org_id == org_id) {
            if !row.id.is_empty() {
                let _ = self.delete_membership(&row.id).await;
            }
        }
        let _ = self.delete_organization(org_id).await;
        self.forget_provisioned(org_id).await;
    }

    async fn record_provisioned(&self, org_id: &str, user_id: &str) {
        let Some(db) = self.signups.get() else {
            return;
        };
        let created = unix_now();
        if let Some(sqlite) = db.sqlite_connection() {
            let connection = sqlite
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = connection.execute(
                "INSERT OR IGNORE INTO provisioned_orgs (org_id, user_id, created_at) VALUES (?1, ?2, ?3)",
                (org_id, user_id, created),
            );
            return;
        }
        let Some(pool) = db.pg_pool() else {
            return;
        };
        let _ = sqlx::query(
            "INSERT INTO provisioned_orgs (org_id, user_id, created_at) VALUES ($1, $2, $3) ON CONFLICT (org_id) DO NOTHING",
        )
        .bind(org_id)
        .bind(user_id)
        .bind(created)
        .execute(pool)
        .await;
    }

    async fn provisioned_for_user(&self, user_id: &str) -> Vec<(String, i64)> {
        let Some(db) = self.signups.get() else {
            return Vec::new();
        };
        if let Some(sqlite) = db.sqlite_connection() {
            let connection = sqlite
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut statement = match connection
                .prepare("SELECT org_id, created_at FROM provisioned_orgs WHERE user_id = ?1")
            {
                Ok(statement) => statement,
                Err(_) => return Vec::new(),
            };
            let rows = statement.query_map([user_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            });
            return match rows {
                Ok(mapped) => mapped.filter_map(Result::ok).collect(),
                Err(_) => Vec::new(),
            };
        }
        let Some(pool) = db.pg_pool() else {
            return Vec::new();
        };
        sqlx::query("SELECT org_id, created_at FROM provisioned_orgs WHERE user_id = $1")
            .bind(user_id)
            .fetch_all(pool)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| {
                let id = row.try_get::<String, _>(0).ok()?;
                let created = row.try_get::<i64, _>(1).ok()?;
                Some((id, created))
            })
            .collect()
    }

    async fn forget_provisioned(&self, org_id: &str) {
        let Some(db) = self.signups.get() else {
            return;
        };
        if let Some(sqlite) = db.sqlite_connection() {
            let connection = sqlite
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = connection.execute("DELETE FROM provisioned_orgs WHERE org_id = ?1", [org_id]);
            return;
        }
        let Some(pool) = db.pg_pool() else {
            return;
        };
        let _ = sqlx::query("DELETE FROM provisioned_orgs WHERE org_id = $1")
            .bind(org_id)
            .execute(pool)
            .await;
    }

    async fn send_invitation(
        &self,
        email: &str,
        organization_id: &str,
        inviter_user_id: &str,
    ) -> Result<Invitation, WorkOsError> {
        let response = self
            .http
            .post(self.url("/user_management/invitations"))
            .bearer_auth(&self.config.api_key)
            .json(&json!({
                "email": email,
                "organization_id": organization_id,
                "inviter_user_id": inviter_user_id,
            }))
            .send()
            .await
            .map_err(|err| unavailable("invitation", err))?;
        parse_response(response, "invitation").await
    }

    /// Members and invitations for the organization on the session token.
    /// A caller-supplied organization id is not read.
    pub(crate) async fn list_team(
        &self,
        headers: &HeaderMap,
    ) -> Result<(HeaderMap, Vec<TeamPerson>), ApiError> {
        let (authenticated, _) = self.authenticate_session(headers).await?;
        let org_id = authenticated.identity.org_id.clone();
        let memberships = self
            .list_for_org::<ListedMembership>(
                "/user_management/organization_memberships",
                &org_id,
                "organization memberships",
            )
            .await
            .map_err(workos_call)?;
        let users = self
            .list_for_org::<ListedUser>("/user_management/users", &org_id, "users")
            .await
            .map_err(workos_call)?;
        let invitations = self
            .list_for_org::<StoredInvitation>(
                "/user_management/invitations",
                &org_id,
                "invitations",
            )
            .await
            .map_err(workos_call)?;
        let mut profiles = HashMap::new();
        for user in users {
            if let Some(profile) = known_user(&user) {
                profiles.insert(user.id, profile);
            }
        }
        for membership in &memberships {
            if membership.organization_id != org_id || profiles.contains_key(&membership.user_id) {
                continue;
            }
            let Some(user_id) = workos_object_id(&membership.user_id) else {
                continue;
            };
            if let Ok(user) = self.fetch_user(user_id).await {
                if let Some(profile) = known_user(&user) {
                    profiles.insert(user.id, profile);
                }
            }
        }
        Ok((
            authenticated.headers,
            assemble_team(&org_id, memberships, &profiles, invitations),
        ))
    }

    pub(crate) async fn remove_member(
        &self,
        headers: &HeaderMap,
        membership_id: &str,
    ) -> Result<HeaderMap, ApiError> {
        let (authenticated, _) = self.authenticate_session(headers).await?;
        let membership = self
            .get_membership(membership_id)
            .await
            .map_err(team_call)?;
        if membership.organization_id != authenticated.identity.org_id {
            return Err(not_found());
        }
        if !membership.user_id.is_empty() && membership.user_id == authenticated.identity.user_id {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "cannot_remove_self"));
        }
        self.delete_membership(membership_id)
            .await
            .map_err(team_call)?;
        Ok(authenticated.headers)
    }

    pub(crate) async fn revoke_invitation(
        &self,
        headers: &HeaderMap,
        invitation_id: &str,
    ) -> Result<(HeaderMap, Invitation), ApiError> {
        let (authenticated, _) = self.authenticate_session(headers).await?;
        let invitation = self
            .get_invitation(invitation_id)
            .await
            .map_err(team_call)?;
        if invitation.organization_id != authenticated.identity.org_id {
            return Err(not_found());
        }
        let revoked = self
            .invitation_action(invitation_id, "revoke")
            .await
            .map_err(team_call)?;
        Ok((authenticated.headers, revoked))
    }

    /// Pending and expired invitations use WorkOS resend. A revoked invitation cannot be
    /// resent, so this sends a new invitation to the same address in the session organization.
    pub(crate) async fn resend_invitation(
        &self,
        headers: &HeaderMap,
        invitation_id: &str,
    ) -> Result<(HeaderMap, Invitation), ApiError> {
        let (authenticated, claims) = self.authenticate_session(headers).await?;
        if !self
            .access_allowed(&claims.entitlements, &authenticated.identity)
            .await?
        {
            return Err(ApiError::new(
                StatusCode::PAYMENT_REQUIRED,
                "payment_required",
            ));
        }
        let invitation = self
            .get_invitation(invitation_id)
            .await
            .map_err(team_call)?;
        if invitation.organization_id != authenticated.identity.org_id {
            return Err(not_found());
        }
        let sent = if invitation.state == "revoked" {
            if invitation.email.trim().is_empty() {
                return Err(not_found());
            }
            self.send_invitation(
                invitation.email.trim(),
                &authenticated.identity.org_id,
                &authenticated.identity.user_id,
            )
            .await
            .map_err(workos_call)?
        } else {
            self.invitation_action(invitation_id, "resend")
                .await
                .map_err(team_call)?
        };
        Ok((authenticated.headers, sent))
    }

    async fn list_for_org<T: DeserializeOwned>(
        &self,
        path: &str,
        organization_id: &str,
        what: &str,
    ) -> Result<Vec<T>, WorkOsError> {
        let mut items = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..20 {
            let mut pairs = vec![
                ("organization_id", organization_id.to_string()),
                ("limit", "100".to_string()),
            ];
            if let Some(cursor) = &after {
                pairs.push(("after", cursor.clone()));
            }
            let url = reqwest::Url::parse_with_params(
                &self.url(path),
                pairs.iter().map(|(key, value)| (*key, value.as_str())),
            )
            .expect("WorkOS API base is a valid URL");
            let response = self
                .http
                .get(url)
                .bearer_auth(&self.config.api_key)
                .send()
                .await
                .map_err(|err| unavailable(what, err))?;
            let page: Page<T> = parse_response(response, what).await?;
            items.extend(page.data);
            let next = page.list_metadata.after.filter(|cursor| !cursor.is_empty());
            if next.is_none() || next == after {
                return Ok(items);
            }
            after = next;
        }
        Ok(items)
    }

    async fn fetch_user(&self, user_id: &str) -> Result<ListedUser, WorkOsError> {
        let response = self
            .http
            .get(self.url(&format!("/user_management/users/{user_id}")))
            .bearer_auth(&self.config.api_key)
            .send()
            .await
            .map_err(|err| unavailable("user", err))?;
        parse_response(response, "user").await
    }

    async fn get_membership(&self, id: &str) -> Result<ListedMembership, WorkOsError> {
        let response = self
            .http
            .get(self.url(&format!("/user_management/organization_memberships/{id}")))
            .bearer_auth(&self.config.api_key)
            .send()
            .await
            .map_err(|err| unavailable("organization membership", err))?;
        parse_response(response, "organization membership").await
    }

    async fn delete_membership(&self, id: &str) -> Result<(), WorkOsError> {
        let response = self
            .http
            .delete(self.url(&format!("/user_management/organization_memberships/{id}")))
            .bearer_auth(&self.config.api_key)
            .send()
            .await
            .map_err(|err| unavailable("delete organization membership", err))?;
        if response.status() == StatusCode::NO_CONTENT {
            return Ok(());
        }
        let _: Value = parse_response(response, "delete organization membership").await?;
        Ok(())
    }

    async fn get_invitation(&self, id: &str) -> Result<StoredInvitation, WorkOsError> {
        let response = self
            .http
            .get(self.url(&format!("/user_management/invitations/{id}")))
            .bearer_auth(&self.config.api_key)
            .send()
            .await
            .map_err(|err| unavailable("invitation", err))?;
        parse_response(response, "invitation").await
    }

    async fn invitation_action(&self, id: &str, action: &str) -> Result<Invitation, WorkOsError> {
        let response = self
            .http
            .post(self.url(&format!("/user_management/invitations/{id}/{action}")))
            .bearer_auth(&self.config.api_key)
            .send()
            .await
            .map_err(|err| unavailable("invitation", err))?;
        parse_response(response, "invitation").await
    }

    pub(crate) async fn authenticate_session(
        &self,
        headers: &HeaderMap,
    ) -> Result<(Authenticated, Claims), ApiError> {
        if let Some(token) = bearer_token(headers) {
            let mut claims = self.verify(token, true).await.map_err(token_error)?;
            // The plugin stored this access token. It has no refresh token on the request,
            // so the organization is resolved for this call. The next refresh rewrites the JWT.
            if nonempty(&claims.org_id).is_none() {
                let org_id = self.resolve_org(&claims.sub, None).await?;
                self.ensure_account(&org_id, &claims.sub).await?;
                claims.org_id = Some(org_id);
            }
            let identity = self.identity(claims.clone()).await?;
            return Ok((identity.into(), claims));
        }
        let session = read_session(&self.cookie_jar(headers)).ok_or_else(ApiError::unauthorized)?;
        match self.verify(&session.access_token, true).await {
            Ok(claims) => self.authenticate_claims(session, claims, false).await,
            Err(TokenError::Expired) => {
                // The refresh token is single-use. Persist the rotated cookie even when the
                // new access token still has no organization, or the next poll burns another
                // refresh and the browser keeps the dead one.
                let fresh = self.refresh_session(&session.refresh_token).await?;
                let claims = self
                    .verify(&fresh.access_token, true)
                    .await
                    .map_err(token_error)?;
                self.authenticate_claims(fresh, claims, true).await
            }
            Err(err) => Err(token_error(err)),
        }
    }

    /// WorkOS access tokens often omit `org_id` after login. Bind the sole team, creating
    /// one when the person has no membership, and persist that cookie.
    async fn authenticate_claims(
        &self,
        session: Session,
        claims: Claims,
        cookie_required: bool,
    ) -> Result<(Authenticated, Claims), ApiError> {
        let mut session = session;
        let mut claims = claims;
        let mut rebound = false;
        if nonempty(&claims.org_id).is_none() && !self.naked_cached(&claims.sub) {
            let bound = match self.bind_sole_organization(session.clone()).await {
                Ok(bound) => bound,
                // A spent refresh token must not be written back over the cookie the other
                // tab just saved.
                Err(err) if err.status == StatusCode::UNAUTHORIZED => return Err(err),
                Err(err) => {
                    return Err(self.cookie_on(err, &session, cookie_required));
                }
            };
            if bound.access_token == session.access_token {
                self.remember_naked(&claims.sub);
            } else {
                self.forget_naked(&claims.sub);
                claims = self
                    .verify(&bound.access_token, true)
                    .await
                    .map_err(token_error)?;
                session = bound;
                rebound = true;
            }
        }
        let send_cookie = cookie_required || rebound;
        let headers = if send_cookie {
            self.cookie_headers(&session)
        } else {
            HeaderMap::new()
        };
        match self.identity(claims.clone()).await {
            Ok(identity) => Ok((Authenticated { identity, headers }, claims)),
            Err(err) => Err(if send_cookie {
                err.with_headers(headers)
            } else {
                err
            }),
        }
    }

    fn cookie_headers(&self, session: &Session) -> HeaderMap {
        PrivateCookieJar::new(self.config.cookie_key.clone())
            .add(session_cookie(session))
            .into_response()
            .into_parts()
            .0
            .headers
    }

    fn cookie_on(&self, err: ApiError, session: &Session, cookie_required: bool) -> ApiError {
        if cookie_required {
            err.with_headers(self.cookie_headers(session))
        } else {
            err
        }
    }

    fn naked_cached(&self, user_id: &str) -> bool {
        let mut naked = lock(&self.naked);
        naked.retain(|_, at| at.elapsed() < NAKED_TTL);
        naked.contains_key(user_id)
    }

    fn remember_naked(&self, user_id: &str) {
        lock(&self.naked).insert(user_id.to_string(), Instant::now());
    }

    fn forget_naked(&self, user_id: &str) {
        lock(&self.naked).remove(user_id);
    }

    fn forget_profile(&self, path: &str) {
        lock(&self.profiles).remove(path);
    }
}

impl WorkOs {
    fn prepare_signups(&self, db: &cadri_core::Database) {
        if let Some(sqlite) = db.sqlite_connection() {
            let connection = sqlite
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Err(err) = connection.execute_batch(&cadri_core::schema::sqlite_script(
                &cadri_core::schema::SEEN_USERS,
                true,
            )) {
                cadri_core::log_during_request(format!("signup table setup failed: {err}"));
                return;
            }
            if let Err(err) =
                cadri_core::schema::check_sqlite(&connection, &cadri_core::schema::SEEN_USERS)
            {
                cadri_core::log_during_request(format!("signup table setup failed: {err}"));
                return;
            }
            if let Err(err) = connection.execute_batch(&cadri_core::schema::sqlite_script(
                &cadri_core::schema::PROVISIONED_ORGS,
                true,
            )) {
                cadri_core::log_during_request(format!("provision table setup failed: {err}"));
                return;
            }
        }
        let _ = self.signups.set(db.clone());
    }

    /// Counts a user once. Later logins insert nothing and do not increment the counter.
    pub(crate) async fn note_signup(&self, user_id: &str) {
        let Some(user_id) = workos_object_id(user_id) else {
            return;
        };
        let Some(db) = self.signups.get() else {
            return;
        };
        if let Some(pool) = db.pg_pool() {
            match billing::record_signup(pool, user_id).await {
                Ok(true) => cadri_core::observe_signup(),
                Ok(false) => {}
                Err(err) => cadri_core::log_during_request(format!("signup count failed: {err:?}")),
            }
            return;
        }
        let Some(sqlite) = db.sqlite_connection() else {
            return;
        };
        let Ok(connection) = sqlite.lock() else {
            return;
        };
        let inserted = connection.execute(
            &cadri_core::schema::insert_seen_user(cadri_core::schema::Dialect::Sqlite),
            [user_id],
        );
        if matches!(inserted, Ok(1)) {
            cadri_core::observe_signup();
        }
    }
}

impl Authenticator for WorkOs {
    fn mode(&self) -> &'static str {
        "workos"
    }

    fn bind_db(&self, db: &cadri_core::Database) {
        self.prepare_signups(db);
        self.prepare_billing(db);
        if self.stripe.is_some() {
            let gauges = db.clone();
            cadri_core::set_scrape_hook(move || {
                let gauges = gauges.clone();
                async move {
                    billing::refresh_org_gauges(&gauges).await;
                }
            });
        }
    }

    fn authenticate<'a>(&'a self, headers: &'a HeaderMap) -> AuthFuture<'a> {
        Box::pin(async move {
            self.authenticate_session(headers)
                .await
                .map(|(authenticated, _)| authenticated)
        })
    }

    fn authorize<'a>(&'a self, headers: &'a HeaderMap, path: &'a str) -> AuthFuture<'a> {
        Box::pin(async move {
            let (authenticated, claims) = self.authenticate_session(headers).await?;
            if path == "/api/me"
                || self
                    .access_allowed(&claims.entitlements, &authenticated.identity)
                    .await?
            {
                return Ok(authenticated);
            }
            Err(ApiError::new(
                StatusCode::PAYMENT_REQUIRED,
                "payment_required",
            ))
        })
    }
}

pub(crate) fn read_session(jar: &PrivateCookieJar) -> Option<Session> {
    serde_json::from_str(jar.get(SESSION_COOKIE)?.value()).ok()
}

pub(crate) fn session_cookie(session: &Session) -> Cookie<'static> {
    let value = serde_json::to_string(session).expect("session serializes");
    Cookie::build((SESSION_COOKIE, value))
        .http_only(true)
        .secure(true)
        .same_site(SameSite::Lax)
        .path("/")
        .max_age(cookie::time::Duration::days(SESSION_MAX_AGE_DAYS))
        .build()
}

pub(crate) fn workos_unavailable() -> ApiError {
    ApiError::new(StatusCode::BAD_GATEWAY, "workos_unavailable")
}

/// Local-part of the email, limited to letters, numbers, and a few separators.
/// Anything empty or punctuation-only becomes "My team".
fn team_name_from_email(email: Option<&str>) -> String {
    let local = email
        .and_then(|email| email.split_once('@').map(|(local, _)| local))
        .unwrap_or("");
    sanitize_team_name(local).unwrap_or_else(|| "My team".to_string())
}

fn sanitize_team_name(raw: &str) -> Option<String> {
    let mut name = String::new();
    for ch in raw.chars() {
        if name.chars().count() >= 100 {
            break;
        }
        if ch.is_alphanumeric() || matches!(ch, ' ' | '-' | '_' | '\'' | '&' | '.') {
            name.push(ch);
        }
    }
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let name = name.trim_matches(|ch: char| matches!(ch, '-' | '_' | '\'' | '&' | '.'));
    if name.chars().any(|ch| ch.is_alphanumeric()) {
        Some(name.to_string())
    } else {
        None
    }
}

fn name_candidates(preferred: Option<&str>, email_name: &str, user_id: &str) -> Vec<String> {
    let mut names = Vec::new();
    let push = |names: &mut Vec<String>, name: &str| {
        let Some(name) = sanitize_team_name(name) else {
            return;
        };
        if !names.iter().any(|existing| existing == &name) {
            names.push(name);
        }
    };
    if let Some(name) = preferred {
        push(&mut names, name);
    }
    push(&mut names, email_name);
    push(&mut names, "My team");
    let suffix: String = user_id
        .chars()
        .rev()
        .take(6)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    push(&mut names, &format!("Team {suffix}"));
    if names.is_empty() {
        names.push("My team".to_string());
    }
    names
}

fn advisory_key(user_id: &str) -> i64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in user_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    // Keep this off the schema-migration lock key.
    (hash as i64) ^ 0x5a17_0000_0000_0000u64 as i64
}

fn refresh_error(err: WorkOsError) -> ApiError {
    match err {
        WorkOsError::Api(_) => ApiError::unauthorized(),
        WorkOsError::Unavailable => workos_unavailable(),
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

fn nonempty(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

struct KnownUser {
    email: String,
    name: Option<String>,
}

fn known_user(user: &ListedUser) -> Option<KnownUser> {
    let email = user.email.trim();
    if email.is_empty() {
        return None;
    }
    Some(KnownUser {
        email: email.to_string(),
        name: person_name(
            user.first_name.as_deref().unwrap_or(""),
            user.last_name.as_deref().unwrap_or(""),
        ),
    })
}

fn person_name(first: &str, last: &str) -> Option<String> {
    let name = [first.trim(), last.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

fn membership_status(status: &str) -> Option<&'static str> {
    match status {
        "active" => Some("joined"),
        "inactive" => Some("inactive"),
        "pending" => Some("invited"),
        _ => None,
    }
}

fn invitation_status(state: &str) -> Option<&'static str> {
    match state {
        "pending" => Some("invited"),
        "expired" => Some("expired"),
        "revoked" => Some("revoked"),
        _ => None,
    }
}

fn email_key(email: &str) -> String {
    email.trim().to_lowercase()
}

fn owned_id(id: &str) -> Option<String> {
    workos_object_id(id).map(str::to_string)
}

fn assemble_team(
    org_id: &str,
    memberships: Vec<ListedMembership>,
    users: &HashMap<String, KnownUser>,
    invitations: Vec<StoredInvitation>,
) -> Vec<TeamPerson> {
    let mut invitation_emails = HashSet::new();
    let mut people = Vec::new();
    for invitation in invitations {
        if invitation.organization_id != org_id {
            continue;
        }
        let Some(status) = invitation_status(&invitation.state) else {
            continue;
        };
        let email = invitation.email.trim();
        if email.is_empty() {
            continue;
        }
        invitation_emails.insert(email_key(email));
        people.push(TeamPerson {
            email: email.to_string(),
            name: None,
            status,
            membership_id: None,
            invitation_id: owned_id(&invitation.id),
        });
    }
    for membership in memberships {
        if membership.organization_id != org_id {
            continue;
        }
        let Some(status) = membership_status(&membership.status) else {
            continue;
        };
        let Some(user) = users.get(&membership.user_id) else {
            continue;
        };
        if status == "invited" && invitation_emails.contains(&email_key(&user.email)) {
            continue;
        }
        people.push(TeamPerson {
            email: user.email.clone(),
            name: user.name.clone(),
            status,
            membership_id: owned_id(&membership.id),
            invitation_id: None,
        });
    }
    people
}

fn not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_found")
}

fn team_call(err: WorkOsError) -> ApiError {
    if let WorkOsError::Api(code) = &err {
        if code == "http_404" || code == "entity_not_found" || code == "not_found" {
            return not_found();
        }
    }
    workos_call(err)
}

fn workos_call(err: WorkOsError) -> ApiError {
    match err {
        WorkOsError::Unavailable => workos_unavailable(),
        WorkOsError::Api(code) => {
            cadri_core::log_during_request(format!("WorkOS rejected the request: {code}"));
            match code.as_str() {
                "user_already_organization_member" => {
                    ApiError::new(StatusCode::CONFLICT, "already_member")
                }
                "invitation_already_exists" | "invite_already_sent" | "email_already_invited" => {
                    ApiError::new(StatusCode::CONFLICT, "already_invited")
                }
                _ => ApiError::new(StatusCode::BAD_GATEWAY, "workos_rejected"),
            }
        }
    }
}

fn token_error(err: TokenError) -> ApiError {
    match err {
        TokenError::Expired | TokenError::Invalid => ApiError::unauthorized(),
        TokenError::Unavailable => workos_unavailable(),
    }
}

fn unavailable(what: &str, err: impl Display) -> WorkOsError {
    cadri_core::log_during_request(format!("WorkOS {what} request failed: {err}"));
    WorkOsError::Unavailable
}

async fn parse_response<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    what: &str,
) -> Result<T, WorkOsError> {
    let status = response.status();
    // An outage or rate limit is not an answer about the credentials. Mapping it to
    // Api would turn a WorkOS blip into a 401 and sign the user out.
    if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(unavailable(what, format!("HTTP {}", status.as_u16())));
    }
    if !status.is_success() {
        let body: ErrorBody = response.json().await.unwrap_or_default();
        let code = body
            .error
            .or(body.code)
            .unwrap_or_else(|| format!("http_{}", status.as_u16()));
        return Err(WorkOsError::Api(code));
    }
    response.json().await.map_err(|err| unavailable(what, err))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
