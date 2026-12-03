//! JWT access tokens — mirrors `app/core/security.py`.
//!
//! HS256, claims `sub`, `type="access"`, `scope` (`full` / `2fa_setup`),
//! `iat`, `exp = now + access_token_expire_minutes*60`,
//! `jti = token_hex(8)`. `extra` claims never overwrite the security
//! claims. Decode errors map to 401 `token_expired` / `invalid_token`,
//! and `type != "access"` is also 401 `invalid_token`.

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};

use crate::{crypto::token_hex, errors::ApiError};

pub const SCOPE_FULL: &str = "full";
pub const SCOPE_2FA_SETUP: &str = "2fa_setup";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessClaims {
    pub sub: String,
    #[serde(rename = "type")]
    pub typ: String,
    pub scope: String,
    pub iat: i64,
    pub exp: i64,
    pub jti: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sid: Option<String>,
}

impl AccessClaims {
    pub fn session_id(&self) -> Option<uuid::Uuid> {
        self.sid.as_deref().and_then(|s| s.parse().ok())
    }
}

/// `create_access_token(user_id, extra={"sid": ...}, scope=...)`.
pub fn create_access_token(
    jwt_secret: &str,
    user_id: &str,
    session_id: Option<uuid::Uuid>,
    scope: &str,
    expire_minutes: i64,
) -> Result<String, ApiError> {
    let now = chrono::Utc::now().timestamp();
    let claims = AccessClaims {
        sub: user_id.to_string(),
        typ: "access".to_string(),
        scope: scope.to_string(),
        iat: now,
        exp: now + expire_minutes * 60,
        jti: token_hex(8),
        sid: session_id.map(|s| s.to_string()),
    };
    let header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    jsonwebtoken::encode(
        &header,
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(jwt_secret.as_bytes()),
    )
    .map_err(|_| ApiError::internal())
}

/// `decode_access_token` — 401 `token_expired` / `invalid_token`.
pub fn decode_access_token(jwt_secret: &str, token: &str) -> Result<AccessClaims, ApiError> {
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256);
    validation.validate_exp = true;
    // `sub` is required by the crate's default required-spec-claims set;
    // our tokens always carry it. `iat` is not required.
    let data = jsonwebtoken::decode::<AccessClaims>(
        token,
        &jsonwebtoken::DecodingKey::from_secret(jwt_secret.as_bytes()),
        &validation,
    )
    .map_err(|err| match err.kind() {
        jsonwebtoken::errors::ErrorKind::ExpiredSignature => ApiError::new(
            StatusCode::UNAUTHORIZED,
            "token_expired",
            "توکن منقضی شده است",
        ),
        _ => ApiError::unauthorized("invalid_token", "توکن نامعتبر است"),
    })?;
    if data.claims.typ != "access" {
        return Err(ApiError::unauthorized("invalid_token", "توکن نامعتبر است"));
    }
    Ok(data.claims)
}

#[cfg(test)]
mod tests {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

    use super::*;

    const SECRET: &str = "jwt-unit-test-secret-0123456789abcdef";

    fn claims(exp_offset_s: i64, typ: &str) -> AccessClaims {
        let now = chrono::Utc::now().timestamp();
        AccessClaims {
            sub: uuid::Uuid::new_v4().to_string(),
            typ: typ.to_string(),
            scope: SCOPE_FULL.to_string(),
            iat: now,
            exp: now + exp_offset_s,
            jti: token_hex(8),
            sid: None,
        }
    }

    fn sign(alg: jsonwebtoken::Algorithm, claims: &AccessClaims, secret: &str) -> String {
        jsonwebtoken::encode(
            &jsonwebtoken::Header::new(alg),
            claims,
            &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
        )
        .expect("encode")
    }

    fn code_of(result: Result<AccessClaims, ApiError>) -> &'static str {
        match result {
            Ok(_) => "<accepted>",
            Err(err) => {
                assert_eq!(err.status, StatusCode::UNAUTHORIZED);
                err.code
            }
        }
    }

    #[test]
    fn round_trip_accepts_a_fresh_token() {
        let sid = uuid::Uuid::new_v4();
        let token = create_access_token(SECRET, "user-1", Some(sid), SCOPE_FULL, 15).unwrap();
        let decoded = decode_access_token(SECRET, &token).expect("valid token");
        assert_eq!(decoded.sub, "user-1");
        assert_eq!(decoded.typ, "access");
        assert_eq!(decoded.session_id(), Some(sid));
    }

    #[test]
    fn expired_token_is_token_expired() {
        // Well past the crate's default 60 s leeway.
        let token = sign(
            jsonwebtoken::Algorithm::HS256,
            &claims(-3600, "access"),
            SECRET,
        );
        assert_eq!(
            code_of(decode_access_token(SECRET, &token)),
            "token_expired"
        );
    }

    #[test]
    fn alg_none_is_rejected() {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims(600, "access")).unwrap());
        for token in [
            format!("{header}.{payload}."),
            format!("{header}.{payload}"),
        ] {
            assert_eq!(
                code_of(decode_access_token(SECRET, &token)),
                "invalid_token",
                "{token}"
            );
        }
        // Same with the signature of a real HS256 token glued on.
        let real = sign(
            jsonwebtoken::Algorithm::HS256,
            &claims(600, "access"),
            SECRET,
        );
        let sig = real.rsplit('.').next().unwrap();
        let forged = format!("{header}.{payload}.{sig}");
        assert_eq!(
            code_of(decode_access_token(SECRET, &forged)),
            "invalid_token"
        );
    }

    #[test]
    fn wrong_algorithm_is_rejected() {
        for alg in [
            jsonwebtoken::Algorithm::HS384,
            jsonwebtoken::Algorithm::HS512,
        ] {
            let token = sign(alg, &claims(600, "access"), SECRET);
            assert_eq!(
                code_of(decode_access_token(SECRET, &token)),
                "invalid_token",
                "{alg:?}"
            );
        }
    }

    #[test]
    fn wrong_secret_and_wrong_type_are_rejected() {
        let token = sign(
            jsonwebtoken::Algorithm::HS256,
            &claims(600, "access"),
            "another-secret-0123456789abcdef0123",
        );
        assert_eq!(
            code_of(decode_access_token(SECRET, &token)),
            "invalid_token"
        );
        let refresh = sign(
            jsonwebtoken::Algorithm::HS256,
            &claims(600, "refresh"),
            SECRET,
        );
        assert_eq!(
            code_of(decode_access_token(SECRET, &refresh)),
            "invalid_token"
        );
        assert_eq!(
            code_of(decode_access_token(SECRET, "not.a.jwt")),
            "invalid_token"
        );
    }
}
