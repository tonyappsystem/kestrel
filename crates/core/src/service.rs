//! Open service plugin catalog.
//!
//! A service is no longer a closed Rust enum: every service has a stable string id, a
//! [`ServiceDescriptor`], and an optional downloadable driver. Built-in services are registered
//! at startup and third-party plugins can add more descriptors without changing this crate.

use std::collections::HashSet;
use std::fmt;
use std::sync::{Mutex, OnceLock, RwLock};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::{CoreError, CoreResult};

/// Stable identifier of an infrastructure service plugin.
///
/// Built-ins are enum variants for ergonomic pattern matching. Unknown plugin ids are represented
/// as `Other(&'static str)` and interned once for process lifetime.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ServiceKind {
    /// PostgreSQL.
    Postgres,
    /// Microsoft SQL Server.
    Mssql,
    /// MongoDB.
    MongoDb,
    /// Redis.
    Redis,
    /// RabbitMQ.
    RabbitMq,
    /// S3-compatible object storage (AWS S3, Cloudflare R2, MinIO, ...).
    S3,
    /// NATS message broker.
    Nats,
    /// MQTT message broker.
    Mqtt,
    /// CSV files queried as tables.
    Csv,
    /// SQLite embedded database.
    Sqlite,
    /// Firebird SQL database.
    Firebird,
    /// Third-party/unknown service id.
    Other(&'static str),
}

impl ServiceKind {
    /// Every built-in service kind, in menu order.
    pub const ALL: [Self; 11] = [
        Self::Postgres,
        Self::Mssql,
        Self::MongoDb,
        Self::Sqlite,
        Self::Firebird,
        Self::Redis,
        Self::RabbitMq,
        Self::Nats,
        Self::Mqtt,
        Self::Csv,
        Self::S3,
    ];

    /// Returns the stable string id of this service.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Mssql => "mssql",
            Self::MongoDb => "mongodb",
            Self::Redis => "redis",
            Self::RabbitMq => "rabbitmq",
            Self::S3 => "s3",
            Self::Nats => "nats",
            Self::Mqtt => "mqtt",
            Self::Csv => "csv",
            Self::Sqlite => "sqlite",
            Self::Firebird => "firebird",

            Self::Other(id) => id,
        }
    }

    /// Creates a kind from a compile-time id.
    pub const fn from_static(id: &'static str) -> Self {
        match id.as_bytes() {
            b"postgres" => Self::Postgres,
            b"mssql" => Self::Mssql,
            b"mongodb" => Self::MongoDb,
            b"redis" => Self::Redis,
            b"rabbitmq" => Self::RabbitMq,
            b"s3" | b"minio" => Self::S3,
            b"nats" => Self::Nats,
            b"mqtt" => Self::Mqtt,
            b"csv" => Self::Csv,
            b"sqlite" => Self::Sqlite,
            b"firebird" => Self::Firebird,

            _ => Self::Other(id),
        }
    }

    /// Looks up a kind by id, interning unknown plugin ids once for the process lifetime.
    pub fn from_id(id: &str) -> Self {
        let id = id.trim();
        match id.to_ascii_lowercase().as_str() {
            "postgres" => return Self::Postgres,
            "mssql" => return Self::Mssql,
            "mongodb" => return Self::MongoDb,
            "redis" => return Self::Redis,
            "rabbitmq" => return Self::RabbitMq,
            "s3" | "minio" => return Self::S3,
            "nats" => return Self::Nats,
            "mqtt" => return Self::Mqtt,
            "csv" => return Self::Csv,
            "sqlite" => return Self::Sqlite,
            "firebird" => return Self::Firebird,

            _ => {}
        }

        static INTERNED: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
        let interned = INTERNED.get_or_init(|| Mutex::new(HashSet::new()));
        let mut guard = interned
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard.iter().copied().find(|known| *known == id) {
            return Self::Other(existing);
        }
        let leaked: &'static str = Box::leak(id.to_owned().into_boxed_str());
        guard.insert(leaked);
        Self::Other(leaked)
    }

    /// Parses a kind from its stable id.
    pub fn parse(id: &str) -> Self {
        Self::from_id(id)
    }

    /// Human readable label used by the UI.
    pub fn label(self) -> &'static str {
        ServiceCatalog::get(self).map_or(self.id(), |descriptor| descriptor.label.as_str())
    }

    /// Default network port for the service, if it has one.
    pub fn default_port(self) -> Option<u16> {
        ServiceCatalog::get(self).and_then(|descriptor| descriptor.default_port)
    }

    /// Whether profiles of this kind honor [`TlsMode`](crate::TlsMode).
    pub fn supports_tls_mode(self) -> bool {
        ServiceCatalog::get(self).is_some_and(|descriptor| descriptor.supports_tls)
    }

    /// Whether a credentials profile may omit the username.
    pub fn allows_empty_username(self) -> bool {
        ServiceCatalog::get(self).is_some_and(|descriptor| descriptor.allows_empty_username)
    }

    /// Authentication methods this service kind accepts.
    pub fn supported_auth(self) -> &'static [AuthKind] {
        ServiceCatalog::get(self).map_or(&[AuthKind::Credentials], |descriptor| {
            descriptor.auth.as_slice()
        })
    }

    /// Capabilities advertised by this service plugin.
    pub fn capabilities(self) -> &'static [ServiceCapability] {
        ServiceCatalog::get(self).map_or(&[], |descriptor| descriptor.capabilities.as_slice())
    }

    /// Whether the service advertises `capability`.
    pub fn supports_capability(self, capability: ServiceCapability) -> bool {
        self.capabilities().contains(&capability)
    }
}

impl fmt::Display for ServiceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl fmt::Debug for ServiceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ServiceKind({})", self.id())
    }
}

impl Serialize for ServiceKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.id())
    }
}

impl<'de> Deserialize<'de> for ServiceKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let id = String::deserialize(deserializer)?;
        Ok(Self::from_id(&id))
    }
}

/// Discriminant of [`AuthMethod`](crate::AuthMethod), used for validation and UI selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    /// No credentials.
    None,
    /// Windows integrated authentication (SSPI/NTLM).
    WindowsAuth,
    /// Windows integrated authentication (SSPI/NTLM).

    /// Bearer/API token, optionally paired with a username.
    ApiToken,
    /// Username and password.
    Credentials,
}

impl AuthKind {
    /// Every authentication method, in display order.
    pub const ALL: [Self; 3] = [Self::None, Self::Credentials, Self::ApiToken];

    /// Human readable label used by the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "No Authentication",
            Self::WindowsAuth => "Windows Authentication",
            Self::ApiToken => "API Token",
            Self::Credentials => "Username & Password",
        }
    }
}

impl fmt::Display for AuthKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Capability advertised by a service plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceCapability {
    /// SQL console and table browser.
    Sql,
    /// Server administration.
    SqlAdmin,
    /// Key/value browser.
    KeyValue,
    /// Document collection browser.
    Document,
    /// Queue / message broker browser.
    Queue,
    /// Object storage browser.
    ObjectStorage,
    /// CI/CD job and build browser.
    CiCd,
    /// Log streaming.
    Logs,
    /// Generic resource browser.
    Resources,
}

/// Where a service descriptor came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceOrigin {
    /// Compiled into Anvil.
    #[default]
    Builtin,
    /// Loaded from a third-party plugin manifest.
    Plugin,
}

/// Downloadable driver artifact required by an external service plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverSpec {
    /// Driver version. Part of the cache path so upgrades keep separate artifacts.
    pub version: String,
    /// HTTPS (or local `file://`) URL of the executable artifact.
    pub url: String,
    /// Lowercase or uppercase hex SHA-256 of the artifact bytes.
    pub sha256: String,
    /// Cached executable filename. Defaults to the URL's final path segment.
    #[serde(default)]
    pub executable: Option<String>,
}

impl DriverSpec {
    /// Returns the executable filename used inside the cache directory.
    pub fn executable_name(&self, kind: ServiceKind) -> String {
        if let Some(name) = self
            .executable
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            return name.to_string();
        }
        self.url
            .rsplit('/')
            .find(|segment| !segment.is_empty() && !segment.contains('?'))
            .unwrap_or(kind.id())
            .split('?')
            .next()
            .unwrap_or(kind.id())
            .to_string()
    }
}

/// Complete plugin/service definition shown to the UI and provider registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceDescriptor {
    /// Stable service id.
    #[serde(rename = "id", alias = "kind")]
    pub kind: ServiceKind,
    /// Display label.
    pub label: String,
    /// Menu group label.
    #[serde(default)]
    pub group: String,
    /// One-line description shown in connection dialogs.
    #[serde(default)]
    pub description: String,
    /// Default TCP port, when applicable.
    #[serde(default)]
    pub default_port: Option<u16>,
    /// Whether the connection profile offers a TLS mode.
    #[serde(default)]
    pub supports_tls: bool,
    /// Whether credentials profiles may omit the username.
    #[serde(default)]
    pub allows_empty_username: bool,
    /// Accepted authentication methods; the first one is the form default.
    #[serde(default)]
    pub auth: Vec<AuthKind>,
    /// Advertised capabilities.
    #[serde(default)]
    pub capabilities: Vec<ServiceCapability>,
    /// Driver downloaded lazily on first use, for external plugins.
    #[serde(default)]
    pub driver: Option<DriverSpec>,
    /// Built-in or third-party plugin origin.
    #[serde(default)]
    pub origin: ServiceOrigin,
}

/// One menu group of services in catalog order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceGroup {
    /// Group label.
    pub label: String,
    /// Services in registration order.
    pub services: Vec<&'static ServiceDescriptor>,
}

/// Global, thread-safe service plugin catalog.
pub struct ServiceCatalog;

fn builtin_descriptors() -> Vec<ServiceDescriptor> {
    use AuthKind::{ApiToken, Credentials, None as NoAuth, WindowsAuth};
    use ServiceCapability::{
        Document, KeyValue, Logs, ObjectStorage, Queue, Resources, Sql, SqlAdmin,
    };

    #[allow(clippy::too_many_arguments)]
    fn descriptor(
        kind: ServiceKind,
        label: &str,
        group: &str,
        description: &str,
        default_port: Option<u16>,
        supports_tls: bool,
        allows_empty_username: bool,
        auth: &[AuthKind],
        capabilities: &[ServiceCapability],
    ) -> ServiceDescriptor {
        ServiceDescriptor {
            kind,
            label: label.to_string(),
            group: group.to_string(),
            description: description.to_string(),
            default_port,
            supports_tls,
            allows_empty_username,
            auth: auth.to_vec(),
            capabilities: capabilities.to_vec(),
            driver: None,
            origin: ServiceOrigin::Builtin,
        }
    }

    vec![
        descriptor(
            ServiceKind::Postgres,
            "PostgreSQL",
            "Databases",
            "PostgreSQL · Relational Database",
            Some(5432),
            true,
            false,
            &[Credentials],
            &[Sql, SqlAdmin, Logs, Resources],
        ),
        descriptor(
            ServiceKind::Mssql,
            "MSSQL",
            "Databases",
            "MSSQL · Relational Database",
            Some(1433),
            true,
            false,
            &[WindowsAuth, Credentials],
            &[Sql, SqlAdmin, Logs, Resources],
        ),
        descriptor(
            ServiceKind::MongoDb,
            "MongoDB",
            "Databases",
            "MongoDB · Document Store",
            Some(27017),
            true,
            true,
            &[Credentials],
            &[Document, Resources],
        ),
        descriptor(
            ServiceKind::Sqlite,
            "SQLite",
            "Databases",
            "SQLite · Embedded SQL Database",
            None,
            false,
            true,
            &[NoAuth],
            &[Sql],
        ),
        descriptor(
            ServiceKind::Firebird,
            "Firebird",
            "Databases",
            "Firebird · Relational SQL Database",
            Some(3050),
            false,
            false,
            &[Credentials],
            &[Sql, Resources],
        ),
        descriptor(
            ServiceKind::Redis,
            "Redis",
            "Messaging & Cache",
            "Redis · Key-Value Store",
            Some(6379),
            false,
            true,
            &[Credentials],
            &[KeyValue, Resources],
        ),
        descriptor(
            ServiceKind::RabbitMq,
            "RabbitMQ",
            "Messaging & Cache",
            "RabbitMQ · Message Broker",
            Some(15672),
            false,
            false,
            &[Credentials],
            &[Queue, Resources],
        ),
        descriptor(
            ServiceKind::Nats,
            "NATS",
            "Messaging & Cache",
            "NATS · Cloud Native Messaging",
            Some(4222),
            false,
            true,
            &[Credentials, ApiToken],
            &[Queue],
        ),
        descriptor(
            ServiceKind::Mqtt,
            "MQTT",
            "Messaging & Cache",
            "MQTT · IoT Message Broker",
            Some(1883),
            false,
            true,
            &[Credentials, NoAuth],
            &[Queue],
        ),
        descriptor(
            ServiceKind::Csv,
            "CSV",
            "Data & Storage",
            "CSV · Query CSV Files as Tables",
            None,
            false,
            true,
            &[NoAuth],
            &[Sql],
        ),
        descriptor(
            ServiceKind::S3,
            "S3",
            "Data & Storage",
            "S3 Compatible · Object Storage (S3/R2/MinIO)",
            Some(9000),
            false,
            false,
            &[Credentials],
            &[ObjectStorage, Resources],
        ),
    ]
}

impl ServiceCatalog {
    fn entries() -> &'static RwLock<Vec<&'static ServiceDescriptor>> {
        static CATALOG: OnceLock<RwLock<Vec<&'static ServiceDescriptor>>> = OnceLock::new();
        CATALOG.get_or_init(|| {
            let builtins = builtin_descriptors()
                .into_iter()
                .map(|descriptor| &*Box::leak(Box::new(descriptor)))
                .collect();
            RwLock::new(builtins)
        })
    }

    /// Every registered service descriptor in registration order.
    pub fn all() -> Vec<&'static ServiceDescriptor> {
        Self::entries()
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Looks up one descriptor by kind.
    pub fn get(kind: ServiceKind) -> Option<&'static ServiceDescriptor> {
        Self::entries()
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .copied()
            .find(|descriptor| descriptor.kind == kind)
    }

    /// Builds grouped menu entries in first-registration order, preserving descriptor order
    /// inside each group. Services with an empty group are placed in `Other`.
    pub fn groups() -> Vec<ServiceGroup> {
        let mut groups: Vec<ServiceGroup> = Vec::new();
        for descriptor in Self::all() {
            let label = if descriptor.group.trim().is_empty() {
                "Other"
            } else {
                descriptor.group.trim()
            };
            if let Some(group) = groups.iter_mut().find(|group| group.label == label) {
                group.services.push(descriptor);
            } else {
                groups.push(ServiceGroup {
                    label: label.to_string(),
                    services: vec![descriptor],
                });
            }
        }
        groups
    }

    /// Registers a third-party plugin descriptor. Built-in ids and duplicate plugin ids are
    /// rejected so a plugin cannot silently replace a compiled-in provider.
    pub fn register_plugin(mut descriptor: ServiceDescriptor) -> CoreResult<()> {
        if descriptor.kind.id().trim().is_empty() {
            return Err(CoreError::InvalidConfig(
                "plugin service id must not be empty".to_string(),
            ));
        }
        if descriptor.label.trim().is_empty() {
            return Err(CoreError::InvalidConfig(
                "plugin service label must not be empty".to_string(),
            ));
        }
        if descriptor.auth.is_empty() {
            descriptor.auth.push(AuthKind::None);
        }
        descriptor.origin = ServiceOrigin::Plugin;

        let mut entries = Self::entries()
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = entries
            .iter()
            .find(|existing| existing.kind == descriptor.kind)
        {
            if existing.origin == ServiceOrigin::Builtin {
                return Err(CoreError::InvalidConfig(format!(
                    "plugin `{}` collides with a built-in service",
                    descriptor.kind.id()
                )));
            }
            return Err(CoreError::InvalidConfig(format!(
                "plugin `{}` is already registered",
                descriptor.kind.id()
            )));
        }
        entries.push(Box::leak(Box::new(descriptor)));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_cover_expected_services_and_groups() {
        let all = ServiceCatalog::all();
        assert_eq!(all.len(), ServiceKind::ALL.len());
        assert!(
            all.iter()
                .all(|descriptor| descriptor.origin == ServiceOrigin::Builtin)
        );
        assert_eq!(ServiceKind::Sqlite.label(), "SQLite");
        assert_eq!(ServiceKind::Nats.default_port(), Some(4222));
        assert_eq!(ServiceKind::Mqtt.default_port(), Some(1883));
        assert!(ServiceKind::Sqlite.supports_capability(ServiceCapability::Sql));
        assert!(ServiceKind::S3.supports_capability(ServiceCapability::ObjectStorage));

        let groups = ServiceCatalog::groups();
        let labels: Vec<&str> = groups.iter().map(|group| group.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["Databases", "Messaging & Cache", "Data & Storage"]
        );
    }

    #[test]
    fn kind_roundtrips_as_string_and_interns_unknown_ids() {
        assert_eq!(ServiceKind::Postgres.id(), "postgres");
        let plugin = ServiceKind::from_id("acme-cache");
        assert_eq!(plugin.id(), "acme-cache");
        assert_eq!(ServiceKind::from_id("acme-cache"), plugin);
        let json = serde_json::to_string(&plugin).unwrap();
        assert_eq!(json, "\"acme-cache\"");
        let back: ServiceKind = serde_json::from_str(&json).unwrap();
        assert_eq!(back, plugin);
    }

    #[test]
    fn plugin_registration_is_open_but_cannot_shadow_builtins() {
        let duplicate = ServiceDescriptor {
            kind: ServiceKind::Postgres,
            label: "Evil".to_string(),
            group: String::new(),
            description: String::new(),
            default_port: None,
            supports_tls: false,
            allows_empty_username: false,
            auth: vec![AuthKind::None],
            capabilities: Vec::new(),
            driver: None,
            origin: ServiceOrigin::Plugin,
        };
        assert!(ServiceCatalog::register_plugin(duplicate).is_err());

        let kind = ServiceKind::from_id("acme-test-plugin");
        let descriptor = ServiceDescriptor {
            kind,
            label: "Acme Test".to_string(),
            group: "Plugins".to_string(),
            description: String::new(),
            default_port: None,
            supports_tls: false,
            allows_empty_username: true,
            auth: vec![AuthKind::None],
            capabilities: vec![ServiceCapability::Resources],
            driver: Some(DriverSpec {
                version: "1.0.0".to_string(),
                url: "https://example.invalid/acme".to_string(),
                sha256: "00".to_string(),
                executable: Some("acme".to_string()),
            }),
            origin: ServiceOrigin::Plugin,
        };
        ServiceCatalog::register_plugin(descriptor.clone()).unwrap();
        assert_eq!(ServiceCatalog::get(kind).unwrap().label, "Acme Test");
        assert!(ServiceCatalog::register_plugin(descriptor).is_err());
    }
}
