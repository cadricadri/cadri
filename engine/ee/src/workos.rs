use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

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

pub const SESSION_COOKIE: &str = "cadri_session";
const DEFAULT_API_BASE: &str = "https://api.workos.com";
const JWKS_MIN_REFETCH: Duration = Duration::from_secs(300);
const PROFILE_TTL: Duration = Duration::from_secs(300);
// Concurrent requests carrying the same expired cookie must not each spend the single-use
// refresh token.
const REFRESH_REUSE: Duration = Duration::from_secs(60);
/// A cookie with no org and no membership stays forbidden. Remember that briefly so a
/// tab polling /api/sessions does not call WorkOS on every request.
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

enum Membership {
    None,
    One(String),
    Many,
}

#[derive(Deserialize)]
struct WorkOsOrganization {
    id: String,
}

#[derive(Deserialize)]
struct WorkOsMembership {
    organization_id: String,
    #[serde(default)]
    status: String,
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

    /// Device / AuthKit tokens often omit `org_id` even when the user already has a team.
    /// Bind the sole membership onto the token so CLI and cookie sessions can call the API.
    /// No membership → leave the naked token (web shows Name your team). Several → reject.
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
        let org_id = match self.memberships(&claims.sub).await.map_err(workos_call)? {
            Membership::None => return Ok(session),
            Membership::One(org_id) => org_id,
            Membership::Many => {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "multiple_organizations",
                ))
            }
        };
        self.ensure_account(&org_id, &claims.sub).await?;
        self.refresh_into(&session.refresh_token, &org_id)
            .await
            .map_err(workos_call)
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
        let session = self.refresh(refresh_token).await.map_err(|err| match err {
            WorkOsError::Api(_) => ApiError::unauthorized(),
            WorkOsError::Unavailable => workos_unavailable(),
        })?;
        recent.insert(refresh_token.to_string(), (Instant::now(), session.clone()));
        Ok(session)
    }

    /// Gives the signed-in user one organization and a session token that carries it.
    ///
    /// AuthKit can register a user who was not invited. That access token has no `org_id`, and
    /// Cadri stores every session under the organization on the token. This creates the
    /// organization they name and adds them as its admin. An email invitation joins an existing
    /// organization during signup, so the invitee never reaches here. A token that already names
    /// an organization is not given a second one. Someone with several memberships is rejected:
    /// there is no organization switcher.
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
                    return Err(ApiError::new(
                        StatusCode::CONFLICT,
                        "already_in_organization",
                    ))
                }
                Err(TokenError::Expired) => {
                    self.ensure_account(org_id, &claims.sub).await?;
                    let fresh = self
                        .refresh_into(&session.refresh_token, org_id)
                        .await
                        .map_err(workos_call)?;
                    return self.ready(fresh).await;
                }
                Err(err) => return Err(token_error(err)),
            }
        }
        let org_id = match self.memberships(&claims.sub).await.map_err(workos_call)? {
            Membership::None => {
                let org = self.create_organization(name).await.map_err(workos_call)?;
                self.create_admin(&claims.sub, &org.id)
                    .await
                    .map_err(workos_call)?;
                org.id
            }
            Membership::One(org_id) => org_id,
            Membership::Many => {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "multiple_organizations",
                ))
            }
        };
        self.ensure_account(&org_id, &claims.sub).await?;
        let fresh = self
            .refresh_into(&session.refresh_token, &org_id)
            .await
            .map_err(workos_call)?;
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

    async fn memberships(&self, user_id: &str) -> Result<Membership, WorkOsError> {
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
        let mut orgs: Vec<String> = page
            .data
            .into_iter()
            .filter(|membership| membership.status == "active")
            .map(|membership| membership.organization_id)
            .collect();
        orgs.sort();
        orgs.dedup();
        let more = page
            .list_metadata
            .after
            .is_some_and(|cursor| !cursor.is_empty());
        Ok(match (orgs.len(), more) {
            (0, false) => Membership::None,
            (1, false) => Membership::One(orgs.remove(0)),
            _ => Membership::Many,
        })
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
            let claims = self.verify(token, true).await.map_err(token_error)?;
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

    /// WorkOS access tokens often omit `org_id` after login. A person who already has one
    /// team should land in it; someone with none stays on Name your team.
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
