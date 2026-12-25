//! Axum extractors for host-injected identity headers (`X-CM-*`).

use axum::extract::FromRequestParts;
use axum::http::StatusCode;
use axum::http::request::Parts;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostIdentity {
    pub user_id: String,
    pub role: String,
    pub request_id: Option<String>,
    pub generation: Option<u64>,
}

impl<S> FromRequestParts<S> for HostIdentity
where
    S: Send + Sync,
{
    type Rejection = (StatusCode, &'static str);

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let header_str = |name: &str| {
            parts
                .headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        };
        let user_id = header_str("x-cm-user-id")
            .ok_or((StatusCode::UNAUTHORIZED, "missing x-cm-user-id header"))?;
        let role = header_str("x-cm-role")
            .ok_or((StatusCode::UNAUTHORIZED, "missing x-cm-role header"))?;
        let request_id = header_str("x-cm-request-id");
        let generation = header_str("x-cm-plugin-generation").and_then(|s| s.parse::<u64>().ok());
        Ok(Self {
            user_id,
            role,
            request_id,
            generation,
        })
    }
}
