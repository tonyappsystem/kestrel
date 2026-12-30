//! Connection target resolution for NATS profiles.
//!
//! Credentials are resolved from the [`SecretStore`] only when a profile is connected and are
//! redacted from every `Debug` representation, following the same pattern as the HTTP target.

use std::fmt;

use anvil_core::{
    AuthMethod, ConnectionProfile, CoreError, CoreResult, SecretStore, ServiceKind, TlsMode,
};

/// Default NATS client port, used when neither the profile nor the service kind provides one.
pub const DEFAULT_NATS_PORT: u16 = 4222;

/// Resolved NATS authentication material.
#[derive(Clone, PartialEq, Eq)]
pub enum NatsAuth {
    /// Anonymous access.
    None,
    /// User name and password (`user` / `pass` in NATS CONNECT).
    UserPass {
        /// User name.
        username: String,
        /// Password. Never printed by `Debug`.
        password: String,
    },
    /// Token authentication (`auth_token` in NATS CONNECT).
    Token(String),
}

impl fmt::Debug for NatsAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::UserPass { username, .. } => f
                .debug_struct("UserPass")
                .field("username", username)
                .field("password", &"<redacted>")
                .finish(),
            Self::Token(_) => f.write_str("Token(<redacted>)"),
        }
    }
}

/// Resolved endpoint and authentication of a NATS connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NatsTarget {
    /// Host name or IP address without brackets.
    pub host: String,
    /// TCP port (defaults to [`DEFAULT_NATS_PORT`]).
    pub port: u16,
    /// Resolved credentials.
    pub auth: NatsAuth,
    /// TLS enforcement mode from the profile.
    pub tls: TlsMode,
    /// Optional default subject taken from `profile.database`.
    pub default_subject: Option<String>,
}

impl NatsTarget {
    /// Resolves endpoint, TLS mode and credentials for `profile`.
    ///
    /// Only the secret referenced by the profile's [`AuthMethod`] is read from `secrets`.
    pub fn from_profile(
        profile: &ConnectionProfile,
        secrets: &dyn SecretStore,
    ) -> CoreResult<Self> {
        let raw = profile.host.trim();
        if raw.is_empty() {
            return Err(CoreError::InvalidProfile(
                "host must not be empty".to_string(),
            ));
        }
        if raw.contains("://") {
            return Err(CoreError::InvalidProfile(
                "NATS host must be a host name or IP address, not a URL".to_string(),
            ));
        }
        if raw.chars().any(char::is_whitespace) {
            return Err(CoreError::InvalidProfile(
                "NATS host must not contain whitespace".to_string(),
            ));
        }
        let host = raw
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .unwrap_or(raw)
            .to_string();
        if host.is_empty() {
            return Err(CoreError::InvalidProfile(
                "host must include a host name".to_string(),
            ));
        }

        let port = profile
            .port
            .or_else(|| profile.kind.default_port())
            .or_else(|| (profile.kind == ServiceKind::Nats).then_some(DEFAULT_NATS_PORT))
            .unwrap_or(DEFAULT_NATS_PORT);

        let auth = match &profile.auth {
            AuthMethod::WindowsAuth | AuthMethod::None => NatsAuth::None,
            AuthMethod::Credentials {
                username,
                secret_key,
            } => {
                let password = secrets
                    .get(secret_key)?
                    .ok_or_else(|| CoreError::SecretNotFound(secret_key.to_string()))?;
                NatsAuth::UserPass {
                    username: username.clone(),
                    password,
                }
            }
            AuthMethod::ApiToken { secret_key, .. } => {
                let token = secrets
                    .get(secret_key)?
                    .ok_or_else(|| CoreError::SecretNotFound(secret_key.to_string()))?;
                NatsAuth::Token(token)
            }
        };

        let default_subject = profile
            .database
            .as_deref()
            .map(str::trim)
            .filter(|subject| !subject.is_empty())
            .map(str::to_string);

        Ok(Self {
            host,
            port,
            auth,
            tls: profile.tls,
            default_subject,
        })
    }

    /// Host suitable for `TcpStream::connect` and TLS server-name parsing (no IPv6 brackets).
    pub(crate) fn connect_host(&self) -> &str {
        &self.host
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use anvil_core::{Environment, InMemorySecretStore, SecretKey};

    fn profile(auth: AuthMethod) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "nats",
            ServiceKind::Nats,
            Environment::Dev,
            "broker.internal",
            auth,
        );
        profile.port = None;
        profile
    }

    #[test]
    fn defaults_to_port_4222() {
        let target =
            NatsTarget::from_profile(&profile(AuthMethod::None), &InMemorySecretStore::new())
                .unwrap();
        assert_eq!(target.port, 4222);
        assert_eq!(target.host, "broker.internal");
        assert_eq!(target.auth, NatsAuth::None);
    }

    #[test]
    fn uses_explicit_port_and_database_subject() {
        let mut profile = profile(AuthMethod::None);
        profile.port = Some(5222);
        profile.database = Some("  orders.created  ".to_string());
        let target = NatsTarget::from_profile(&profile, &InMemorySecretStore::new()).unwrap();
        assert_eq!(target.port, 5222);
        assert_eq!(target.default_subject.as_deref(), Some("orders.created"));

        profile.database = Some("   ".to_string());
        let target = NatsTarget::from_profile(&profile, &InMemorySecretStore::new()).unwrap();
        assert_eq!(target.default_subject, None);
    }

    #[test]
    fn resolves_credentials_from_secret_store() {
        let store = InMemorySecretStore::new();
        let key = SecretKey::for_profile(Uuid::new_v4());
        store.set(&key, "s3cret").unwrap();
        let profile = profile(AuthMethod::Credentials {
            username: "nats-user".to_string(),
            secret_key: key,
        });
        let target = NatsTarget::from_profile(&profile, &store).unwrap();
        assert_eq!(
            target.auth,
            NatsAuth::UserPass {
                username: "nats-user".to_string(),
                password: "s3cret".to_string(),
            }
        );
        assert!(!format!("{target:?}").contains("s3cret"));
        assert!(format!("{target:?}").contains("<redacted>"));
    }

    #[test]
    fn resolves_api_token_from_secret_store() {
        let store = InMemorySecretStore::new();
        let key = SecretKey::for_profile(Uuid::new_v4());
        store.set(&key, "t0ken").unwrap();
        let profile = profile(AuthMethod::ApiToken {
            username: None,
            secret_key: key,
        });
        let target = NatsTarget::from_profile(&profile, &store).unwrap();
        assert_eq!(target.auth, NatsAuth::Token("t0ken".to_string()));
        assert!(!format!("{target:?}").contains("t0ken"));
    }

    #[test]
    fn missing_secret_is_reported_at_connect_time() {
        let key = SecretKey::for_profile(Uuid::new_v4());
        let profile = profile(AuthMethod::Credentials {
            username: "user".to_string(),
            secret_key: key.clone(),
        });
        let err = NatsTarget::from_profile(&profile, &InMemorySecretStore::new()).unwrap_err();
        assert!(matches!(err, CoreError::SecretNotFound(name) if name == key.as_str()));
    }

    #[test]
    fn rejects_invalid_hosts() {
        for host in ["", "   ", "nats://localhost", "host with space"] {
            let mut profile = profile(AuthMethod::None);
            profile.host = host.to_string();
            let err = NatsTarget::from_profile(&profile, &InMemorySecretStore::new()).unwrap_err();
            assert!(
                matches!(err, CoreError::InvalidProfile(_)),
                "{host:?}: {err:?}"
            );
        }
    }

    #[test]
    fn strips_ipv6_brackets() {
        let mut profile = profile(AuthMethod::None);
        profile.host = "[::1]".to_string();
        let target = NatsTarget::from_profile(&profile, &InMemorySecretStore::new()).unwrap();
        assert_eq!(target.host, "::1");
    }
}
