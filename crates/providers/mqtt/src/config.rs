//! Profile resolution for MQTT connections.
//!
//! Secrets are represented by a [`SecretKey`] here and are only resolved through the
//! [`SecretStore`] at connection time, so creating a provider never touches the OS keyring or the
//! network.

use std::fmt;

use anvil_core::{
    AuthMethod, ConnectionProfile, CoreError, CoreResult, SecretKey, SecretStore, ServiceKind,
    TlsMode,
};

/// Default MQTT TCP port.
pub const DEFAULT_PORT: u16 = 1883;

/// Virtual host name used for MQTT (MQTT has no vhost concept).
pub const DEFAULT_VHOST: &str = "default";

/// Authentication settings for an MQTT profile.
#[derive(Clone, PartialEq, Eq)]
pub enum MqttAuth {
    /// Connect anonymously.
    None,
    /// Connect with a username and a password stored in the secret store.
    Password {
        /// User name sent in CONNECT.
        username: String,
        /// Keyring entry holding the password/token.
        secret_key: SecretKey,
    },
}

impl fmt::Debug for MqttAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::Password {
                username,
                secret_key,
            } => f
                .debug_struct("Password")
                .field("username", username)
                .field("secret_key", &secret_key.as_str())
                .finish(),
        }
    }
}

/// Resolved connection settings for an MQTT profile.
#[derive(Clone)]
pub struct MqttEndpoint {
    host: String,
    port: u16,
    tls: TlsMode,
    auth: MqttAuth,
    configured_topics: Vec<String>,
}

impl MqttEndpoint {
    /// Resolves an endpoint from `profile` without touching the secret store or network.
    pub fn from_profile(profile: &ConnectionProfile) -> CoreResult<Self> {
        if profile.kind != ServiceKind::Mqtt {
            return Err(CoreError::InvalidProfile(format!(
                "the MQTT provider cannot connect {} profiles",
                profile.kind.label()
            )));
        }

        let raw_host = profile.host.trim();
        if raw_host.is_empty() {
            return Err(CoreError::InvalidProfile(
                "host must not be empty".to_string(),
            ));
        }
        if raw_host.contains("://") {
            return Err(CoreError::InvalidProfile(
                "host must be a plain host name without a URL scheme".to_string(),
            ));
        }
        if raw_host.chars().any(char::is_whitespace) {
            return Err(CoreError::InvalidProfile(
                "host must not contain whitespace".to_string(),
            ));
        }
        let host = raw_host
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
            .unwrap_or(raw_host)
            .to_string();

        let auth = match &profile.auth {
            AuthMethod::WindowsAuth | AuthMethod::None => MqttAuth::None,
            AuthMethod::Credentials {
                username,
                secret_key,
            } => MqttAuth::Password {
                username: username.clone(),
                secret_key: secret_key.clone(),
            },
            AuthMethod::ApiToken {
                username,
                secret_key,
            } => MqttAuth::Password {
                username: username.clone().unwrap_or_default(),
                secret_key: secret_key.clone(),
            },
        };

        Ok(Self {
            host,
            port: profile.port.unwrap_or(DEFAULT_PORT),
            tls: profile.tls,
            auth,
            configured_topics: parse_topics(profile.database.as_deref()),
        })
    }

    /// Host name or IP literal used for TCP/TLS connections.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// TCP port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// TLS policy from the profile.
    pub fn tls(&self) -> TlsMode {
        self.tls
    }

    /// Authentication settings (without any resolved secret value).
    pub fn auth(&self) -> &MqttAuth {
        &self.auth
    }

    /// Topics configured in the profile's `database` field, in order and deduplicated.
    pub fn topics(&self) -> &[String] {
        &self.configured_topics
    }

    /// Resolves the username/password pair from `secrets`, when authentication is configured.
    ///
    /// Returns `None` for anonymous profiles. A configured but missing secret is a hard error.
    pub fn resolve_auth(&self, secrets: &dyn SecretStore) -> CoreResult<Option<(String, String)>> {
        match &self.auth {
            MqttAuth::None => Ok(None),
            MqttAuth::Password {
                username,
                secret_key,
            } => {
                let password = secrets
                    .get(secret_key)?
                    .ok_or_else(|| CoreError::SecretNotFound(secret_key.to_string()))?;
                Ok(Some((username.clone(), password)))
            }
        }
    }
}

impl fmt::Debug for MqttEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MqttEndpoint")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("tls", &self.tls)
            .field("auth", &self.auth)
            .field("configured_topics", &self.configured_topics)
            .finish()
    }
}

/// Splits the profile's `database` field into topic filters on commas or newlines.
pub fn parse_topics(database: Option<&str>) -> Vec<String> {
    let mut topics = Vec::new();
    let Some(raw) = database else {
        return topics;
    };
    for part in raw.split([',', '\n', '\r']) {
        let topic = part.trim();
        if !topic.is_empty() && !topics.iter().any(|existing| existing == topic) {
            topics.push(topic.to_string());
        }
    }
    topics
}

#[cfg(test)]
mod tests {
    use super::*;
    use anvil_core::{Environment, InMemorySecretStore};
    use uuid::Uuid;

    fn profile(auth: AuthMethod) -> ConnectionProfile {
        ConnectionProfile::new(
            "mqtt",
            ServiceKind::Mqtt,
            Environment::Dev,
            "broker.internal",
            auth,
        )
    }

    #[test]
    fn defaults_to_mqtt_port_and_parses_topics() {
        let mut profile = profile(AuthMethod::None);
        profile.port = None;
        profile.tls = TlsMode::Disable;
        profile.database = Some(" sensors/#, devices/+/state\n\n sensors/# , alerts ".to_string());

        let endpoint = MqttEndpoint::from_profile(&profile).unwrap();
        assert_eq!(endpoint.host(), "broker.internal");
        assert_eq!(endpoint.port(), 1883);
        assert_eq!(endpoint.tls(), TlsMode::Disable);
        assert_eq!(
            endpoint.topics(),
            ["sensors/#", "devices/+/state", "alerts"]
        );
    }

    #[test]
    fn rejects_non_mqtt_profiles_and_schemes() {
        let mut wrong_kind = profile(AuthMethod::None);
        wrong_kind.kind = ServiceKind::RabbitMq;
        assert!(matches!(
            MqttEndpoint::from_profile(&wrong_kind),
            Err(CoreError::InvalidProfile(_))
        ));

        let mut with_scheme = profile(AuthMethod::None);
        with_scheme.host = "mqtt://broker".to_string();
        assert!(matches!(
            MqttEndpoint::from_profile(&with_scheme),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn resolves_credentials_lazily_from_secret_store() {
        let secret_key = SecretKey::for_profile(Uuid::new_v4());
        let profile = profile(AuthMethod::Credentials {
            username: "alice".to_string(),
            secret_key: secret_key.clone(),
        });
        let endpoint = MqttEndpoint::from_profile(&profile).unwrap();
        let store = InMemorySecretStore::new();
        assert!(matches!(
            endpoint.resolve_auth(&store),
            Err(CoreError::SecretNotFound(_))
        ));
        store.set(&secret_key, "s3cr3t").unwrap();
        assert_eq!(
            endpoint.resolve_auth(&store).unwrap(),
            Some(("alice".to_string(), "s3cr3t".to_string()))
        );
        assert!(!format!("{endpoint:?}").contains("s3cr3t"));
    }
}
