//! CSV files on disk served through the native CSV provider in demo mode.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use anvil_core::{
    AuthMethod, ConnectionProfile, ConnectionProvider, CoreResult, Environment, ProviderFactory,
    SecretStore, ServiceKind,
};
use anvil_provider_csv::CsvProvider;
use async_trait::async_trait;

const ORDERS_CSV: &str = "id,customer,status,total,created_at\n1,Acme Corp,paid,1299.00,2026-11-02\n2,Globex,pending,480.50,2026-11-03\n3,Acme Corp,paid,240.75,2026-11-05\n4,Initech,refunded,89.99,2026-11-08\n";
const CUSTOMERS_CSV: &str = "id,name,plan,region\n1,Acme Corp,enterprise,us-east\n2,Globex,growth,eu-west\n3,Initech,starter,ap-south\n";
const PRODUCTS_CSV: &str = "sku,name,price,category\nSKU-1,Widget,19.99,hardware\nSKU-2,Gadget,49.50,hardware\nSKU-3,Support Plan,99.00,service\n";

/// Directory where the demo CSV files are materialized.
pub fn demo_csv_dir() -> PathBuf {
    std::env::temp_dir().join("anvil-demo-csv")
}

fn ensure_files() -> CoreResult<()> {
    let dir = demo_csv_dir();
    fs::create_dir_all(&dir)?;
    for (name, contents) in [
        ("orders.csv", ORDERS_CSV),
        ("customers.csv", CUSTOMERS_CSV),
        ("products.csv", PRODUCTS_CSV),
    ] {
        let path = dir.join(name);
        if !path.exists() {
            fs::write(path, contents)?;
        }
    }
    Ok(())
}

/// Demo factory that seeds the CSV directory on first connect.
#[derive(Debug, Default, Clone, Copy)]
pub struct DemoCsvFactory;

#[async_trait]
impl ProviderFactory for DemoCsvFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Csv
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        ensure_files()?;
        let provider = CsvProvider::open(profile.id, &profile.host)?;
        Ok(Arc::new(provider))
    }
}

/// The CSV profile seeded by the demo mode.
pub fn profile() -> ConnectionProfile {
    ConnectionProfile::new(
        "csv-reports",
        ServiceKind::Csv,
        Environment::Dev,
        demo_csv_dir().to_string_lossy().into_owned(),
        AuthMethod::None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use anvil_core::{InMemorySecretStore, QueryRequest};

    #[tokio::test]
    async fn demo_csv_directory_materializes_and_queries() {
        let profile = profile();
        assert!(profile.validate().is_ok());
        let provider = DemoCsvFactory
            .connect(&profile, Arc::new(InMemorySecretStore::new()))
            .await
            .unwrap();
        let sql = provider.clone().as_sql().expect("sql");
        let tables = sql.list_tables(None).await.unwrap();
        for name in ["orders", "customers", "products"] {
            assert!(tables.iter().any(|table| table.name == name), "{name}");
        }
        let result = sql
            .execute(QueryRequest::new(
                "SELECT COUNT(*) FROM orders WHERE status = 'paid'",
            ))
            .await
            .unwrap();
        assert!(matches!(
            result.rows.first().and_then(|row| row.first()),
            Some(anvil_core::CellValue::Int(2))
        ));
        let err = sql
            .execute(QueryRequest::new("DELETE FROM orders"))
            .await
            .unwrap_err();
        assert!(matches!(err, anvil_core::CoreError::ReadOnlyViolation(_)));
    }
}
