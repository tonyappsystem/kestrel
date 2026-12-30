//! Demo providers used by `ANVIL_DEMO=1`.
//!
//! The demo mode replaces the network providers with deterministic in-process factories so the UI
//! can be inspected without a live service. It seeds every built-in service kind, including two
//! Postgres profiles, and can stream realistic build logs.

pub mod ai;
#[cfg(feature = "provider-csv")]
pub mod csv;
#[cfg(feature = "provider-s3")]
pub mod minio;
#[cfg(feature = "provider-mongodb")]
pub mod mongodb;
#[cfg(feature = "provider-mqtt")]
pub mod mqtt;
#[cfg(feature = "provider-nats")]
pub mod nats;
#[cfg(feature = "provider-postgres")]
pub mod postgres;
#[cfg(feature = "provider-rabbitmq")]
pub mod rabbitmq;
#[cfg(feature = "provider-redis")]
pub mod redis;
#[cfg(feature = "provider-sqlite")]
pub mod sqlite;

pub use ai::DemoAiAssistant;
#[cfg(feature = "provider-csv")]
pub use csv::DemoCsvFactory;
#[cfg(feature = "provider-s3")]
pub use minio::DemoMinioFactory;
#[cfg(feature = "provider-mongodb")]
pub use mongodb::DemoMongoDbFactory;
#[cfg(feature = "provider-mqtt")]
pub use mqtt::DemoMqttFactory;
#[cfg(feature = "provider-nats")]
pub use nats::DemoNatsFactory;
#[cfg(feature = "provider-postgres")]
pub use postgres::{DEMO_QUERY, DemoPostgresFactory};
#[cfg(feature = "provider-rabbitmq")]
pub use rabbitmq::DemoRabbitMqFactory;
#[cfg(feature = "provider-redis")]
pub use redis::DemoRedisFactory;
#[cfg(feature = "provider-sqlite")]
pub use sqlite::DemoSqliteFactory;

use anvil_core::ConnectionProfile;

/// Every profile seeded by the demo mode.
pub fn profiles() -> Vec<ConnectionProfile> {
    let mut profiles = Vec::new();
    #[cfg(feature = "provider-postgres")]
    {
        profiles.extend(postgres::profiles());
    }
    #[cfg(feature = "provider-redis")]
    profiles.push(redis::profile());
    #[cfg(feature = "provider-rabbitmq")]
    profiles.push(rabbitmq::profile());
    #[cfg(feature = "provider-s3")]
    profiles.push(minio::profile());
    #[cfg(feature = "provider-mongodb")]
    profiles.push(mongodb::profile());
    #[cfg(feature = "provider-sqlite")]
    profiles.push(sqlite::profile());
    #[cfg(feature = "provider-csv")]
    profiles.push(csv::profile());
    #[cfg(feature = "provider-nats")]
    profiles.push(nats::profile());
    #[cfg(feature = "provider-mqtt")]
    profiles.push(mqtt::profile());
    profiles
}

#[cfg(all(
    test,
    feature = "provider-postgres",
    feature = "provider-redis",
    feature = "provider-rabbitmq",
    feature = "provider-s3",
    feature = "provider-mongodb",
    feature = "provider-sqlite",
    feature = "provider-csv",
    feature = "provider-nats",
    feature = "provider-mqtt"
))]
mod tests {
    use std::collections::BTreeSet;

    use anvil_core::{AuthMethod, ServiceKind};

    use super::profiles;

    #[test]
    fn demo_profiles_cover_every_service_and_validate() {
        let profiles = profiles();
        assert_eq!(profiles.len(), 10);
        let names: BTreeSet<&str> = profiles
            .iter()
            .map(|profile| profile.name.as_str())
            .collect();
        let ids: BTreeSet<_> = profiles.iter().map(|profile| profile.id).collect();
        let kinds: BTreeSet<ServiceKind> = profiles.iter().map(|profile| profile.kind).collect();
        assert_eq!(
            names.len(),
            profiles.len(),
            "demo profile names must be unique"
        );
        assert_eq!(ids.len(), profiles.len(), "demo profile ids must be unique");
        for expected in [
            "score",
            "billing-prod",
            "cache-prod",
            "mq-dev",
            "storage-dev",
            "catalog-dev",
            "sqlite-local",
            "csv-reports",
            "nats-dev",
            "mqtt-iot",
        ] {
            assert!(names.contains(expected), "missing demo profile {expected}");
        }
        for kind in ServiceKind::ALL {
            assert!(kinds.contains(&kind), "missing demo profile for {kind:?}");
        }
        for profile in &profiles {
            profile
                .validate()
                .unwrap_or_else(|err| panic!("{} failed validation: {err}", profile.name));
        }
        for profile in &profiles {
            if matches!(profile.kind, ServiceKind::Sqlite | ServiceKind::Csv) {
                assert!(
                    matches!(profile.auth, AuthMethod::None),
                    "{} must use no authentication",
                    profile.name
                );
            }
        }
    }
}
