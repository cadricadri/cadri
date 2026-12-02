use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::http::{header, HeaderMap};
use serde::Serialize;
use subtle::ConstantTimeEq;

use crate::ApiError;
use crate::Database;

pub const DEFAULT_ORG: &str = "default";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Identity {
    pub user_id: String,
    pub email: Option<String>,
    pub org_id: String,
    pub org_name: Option<String>,
}

/// A successful authentication plus headers (e.g. a refreshed `Set-Cookie`) to append to the
/// response.
#[derive(Debug)]
pub struct Authenticated {
    pub identity: Identity,
    pub headers: HeaderMap,
}

impl From<Identity> for Authenticated {
    fn from(identity: Identity) -> Self {
        Authenticated {
            identity,
            headers: HeaderMap::new(),
        }
    }
}

pub type AuthFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Authenticated, ApiError>> + Send + 'a>>;

pub trait Authenticator: Send + Sync {
    /// Reported by `GET /api/auth/config`: "none", "token" or "workos".
    fn mode(&self) -> &'static str;
    fn authenticate<'a>(&'a self, headers: &'a HeaderMap) -> AuthFuture<'a>;

    /// The hosted edition stores subscription state in the engine database. Other editions ignore it.
    fn bind_db(&self, _db: &Database) {}

    /// `authenticate`, then any edition-specific access check for `path`.
    /// The default allows every authenticated caller.
    fn authorize<'a>(&'a self, headers: &'a HeaderMap, path: &'a str) -> AuthFuture<'a> {
        let _ = path;
        self.authenticate(headers)
    }
}

pub struct NoAuth;

impl Authenticator for NoAuth {
    fn mode(&self) -> &'static str {
        "none"
    }

    fn authenticate<'a>(&'a self, _headers: &'a HeaderMap) -> AuthFuture<'a> {
        Box::pin(async { Ok(default_identity("default").into()) })
    }
}

pub struct TokenAuth {
    token: String,
}

impl TokenAuth {
    pub fn new(token: impl Into<String>) -> Self {
        TokenAuth {
            token: token.into(),
        }
    }
}

impl Authenticator for TokenAuth {
    fn mode(&self) -> &'static str {
        "token"
    }

    fn authenticate<'a>(&'a self, headers: &'a HeaderMap) -> AuthFuture<'a> {
        Box::pin(async move {
            let presented = bearer_token(headers).ok_or_else(ApiError::unauthorized)?;
            if bool::from(presented.as_bytes().ct_eq(self.token.as_bytes())) {
                Ok(default_identity("token").into())
            } else {
                Err(ApiError::unauthorized())
            }
        })
    }
}

/// Local / Tart VM only. Maps bearer tokens (and optional `x-cadri-*` headers) to
/// distinct identities so project ACL can be exercised without WorkOS.
///
/// Enable with `CADRI_TEST_HEADER_AUTH=1`. Default tokens: `ada` → `user_ada` and
/// `sam` → `user_sam` in org `org_vm`. Override with
/// `CADRI_TEST_TOKENS=ada=org_vm:user_ada,sam=org_vm:user_sam`.
pub struct TestHeaderAuth {
    tokens: Vec<(String, Identity)>,
}

impl TestHeaderAuth {
    pub fn from_env_map() -> Self {
        let raw = std::env::var("CADRI_TEST_TOKENS").unwrap_or_default();
        let mut tokens = parse_test_tokens(&raw);
        if tokens.is_empty() {
            tokens = vec![
                (
                    "ada".into(),
                    Identity {
                        user_id: "user_ada".into(),
                        email: Some("ada@cadri.test".into()),
                        org_id: "org_vm".into(),
                        org_name: Some("VM Org".into()),
                    },
                ),
                (
                    "sam".into(),
                    Identity {
                        user_id: "user_sam".into(),
                        email: Some("sam@cadri.test".into()),
                        org_id: "org_vm".into(),
                        org_name: Some("VM Org".into()),
                    },
                ),
            ];
        }
        Self { tokens }
    }

    fn identity_for_token(&self, presented: &str) -> Option<&Identity> {
        self.tokens.iter().find_map(|(token, identity)| {
            bool::from(presented.as_bytes().ct_eq(token.as_bytes())).then_some(identity)
        })
    }
}

impl Authenticator for TestHeaderAuth {
    fn mode(&self) -> &'static str {
        "token"
    }

    fn authenticate<'a>(&'a self, headers: &'a HeaderMap) -> AuthFuture<'a> {
        Box::pin(async move {
            if let (Some(org), user) = (
                header_value(headers, "x-cadri-org"),
                header_value(headers, "x-cadri-user"),
            ) {
                let user_id = user.unwrap_or_else(|| format!("user-{org}"));
                return Ok(Identity {
                    user_id,
                    email: None,
                    org_id: org,
                    org_name: None,
                }
                .into());
            }
            let presented = bearer_token(headers).ok_or_else(ApiError::unauthorized)?;
            self.identity_for_token(presented)
                .cloned()
                .map(Authenticated::from)
                .ok_or_else(ApiError::unauthorized)
        })
    }
}

fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// `token=org:user` pairs, comma-separated. Empty / invalid pairs are skipped.
pub fn parse_test_tokens(raw: &str) -> Vec<(String, Identity)> {
    raw.split(',')
        .filter_map(|pair| {
            let pair = pair.trim();
            if pair.is_empty() {
                return None;
            }
            let (token, rest) = pair.split_once('=')?;
            let (org, user) = rest.split_once(':')?;
            let token = token.trim();
            let org = org.trim();
            let user = user.trim();
            if token.is_empty() || org.is_empty() || user.is_empty() {
                return None;
            }
            Some((
                token.to_string(),
                Identity {
                    user_id: user.to_string(),
                    email: None,
                    org_id: org.to_string(),
                    org_name: None,
                },
            ))
        })
        .collect()
}

fn default_identity(user_id: &str) -> Identity {
    Identity {
        user_id: user_id.to_string(),
        email: None,
        org_id: DEFAULT_ORG.to_string(),
        org_name: None,
    }
}

fn test_header_auth_enabled() -> bool {
    matches!(
        std::env::var("CADRI_TEST_HEADER_AUTH")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Auth selection for the core engine binary.
///
/// 1. `CADRI_TEST_HEADER_AUTH=1` → [`TestHeaderAuth`] (local / Tart only)
/// 2. `CADRI_API_TOKEN` set → [`TokenAuth`]
/// 3. else → [`NoAuth`] with a loud warning
pub fn from_env() -> Arc<dyn Authenticator> {
    if test_header_auth_enabled() {
        eprintln!("**********************************************************************");
        eprintln!("WARNING: CADRI_TEST_HEADER_AUTH is on. Bearer tokens `ada`/`sam` (or");
        eprintln!("CADRI_TEST_TOKENS) and x-cadri-org / x-cadri-user map to fake identities.");
        eprintln!("Do not enable this outside local / Tart VM testing.");
        eprintln!("**********************************************************************");
        return Arc::new(TestHeaderAuth::from_env_map());
    }
    match std::env::var("CADRI_API_TOKEN") {
        Ok(token) if !token.trim().is_empty() => Arc::new(TokenAuth::new(token.trim())),
        _ => {
            eprintln!("**********************************************************************");
            eprintln!("WARNING: CADRI_API_TOKEN is not set; the API accepts unauthenticated");
            eprintln!("requests. Anyone who can reach this server can read and write data.");
            eprintln!("**********************************************************************");
            Arc::new(NoAuth)
        }
    }
}

pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(authorization: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(authorization).unwrap(),
        );
        headers
    }

    #[test]
    fn bearer_token_parses_the_scheme_case_insensitively() {
        assert_eq!(bearer_token(&headers("Bearer abc")), Some("abc"));
        assert_eq!(bearer_token(&headers("bearer  abc ")), Some("abc"));
        assert_eq!(bearer_token(&headers("Basic abc")), None);
        assert_eq!(bearer_token(&headers("Bearer ")), None);
        assert_eq!(bearer_token(&HeaderMap::new()), None);
    }

    #[tokio::test]
    async fn token_auth_requires_the_exact_token() {
        let auth = TokenAuth::new("secret");
        assert!(auth.authenticate(&headers("Bearer secret")).await.is_ok());
        assert!(auth.authenticate(&headers("Bearer secre")).await.is_err());
        assert!(auth.authenticate(&headers("Bearer secret2")).await.is_err());
        assert!(auth.authenticate(&HeaderMap::new()).await.is_err());
    }

    #[test]
    fn parse_test_tokens_reads_org_and_user() {
        let parsed =
            parse_test_tokens("ada=org_a:user_ada, sam=org_a:user_sam, bad,=x:y,a=:u,t=o:");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].0, "ada");
        assert_eq!(parsed[0].1.user_id, "user_ada");
        assert_eq!(parsed[0].1.org_id, "org_a");
        assert_eq!(parsed[1].0, "sam");
        assert_eq!(parsed[1].1.user_id, "user_sam");
    }

    #[tokio::test]
    async fn test_header_auth_accepts_mapped_tokens_and_headers() {
        let auth = TestHeaderAuth {
            tokens: parse_test_tokens("ada=org_vm:user_ada,sam=org_vm:user_sam"),
        };
        let ada = auth.authenticate(&headers("Bearer ada")).await.unwrap();
        assert_eq!(ada.identity.user_id, "user_ada");
        assert_eq!(ada.identity.org_id, "org_vm");
        assert!(auth.authenticate(&headers("Bearer nope")).await.is_err());

        let mut named = HeaderMap::new();
        named.insert("x-cadri-org", HeaderValue::from_static("org_x"));
        named.insert("x-cadri-user", HeaderValue::from_static("user_x"));
        let via_headers = auth.authenticate(&named).await.unwrap();
        assert_eq!(via_headers.identity.user_id, "user_x");
        assert_eq!(via_headers.identity.org_id, "org_x");
    }
}
