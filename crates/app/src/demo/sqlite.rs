//! In-memory SQLite demo database.

use std::sync::Arc;

use anvil_core::{
    AuthMethod, ConnectionProfile, ConnectionProvider, CoreResult, Environment, ProviderFactory,
    QueryRequest, SecretStore, ServiceKind,
};
use anvil_provider_sqlite::SqliteProvider;
use async_trait::async_trait;

const SEED_STATEMENTS: [&str; 7] = [
    "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, plan TEXT NOT NULL, region TEXT NOT NULL)",
    "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER NOT NULL, status TEXT NOT NULL, total REAL NOT NULL, created_at TEXT NOT NULL)",
    "INSERT INTO customers (id, name, plan, region) VALUES (1, 'Acme Corp', 'enterprise', 'us-east'), (2, 'Globex', 'growth', 'eu-west'), (3, 'Initech', 'starter', 'ap-south')",
    "INSERT INTO orders (id, customer_id, status, total, created_at) VALUES (1, 1, 'paid', 1299.00, '2026-11-02'), (2, 2, 'pending', 480.50, '2026-11-03'), (3, 1, 'paid', 240.75, '2026-11-05'), (4, 3, 'refunded', 89.99, '2026-11-08')",
    "CREATE VIEW order_totals AS SELECT customer_id, COUNT(*) AS orders, SUM(total) AS revenue FROM orders GROUP BY customer_id",
    "CREATE TABLE audit_log (id INTEGER PRIMARY KEY, action TEXT NOT NULL, at TEXT NOT NULL)",
    "INSERT INTO audit_log (id, action, at) VALUES (1, 'demo.seeded', '2026-11-08T12:00:00Z')",
];

/// Demo factory that creates a fresh seeded in-memory SQLite database per connection.
#[derive(Debug, Default, Clone, Copy)]
pub struct DemoSqliteFactory;

async fn seed(provider: Arc<SqliteProvider>) -> CoreResult<()> {
    let sql = <SqliteProvider as ConnectionProvider>::as_sql(provider)
        .expect("SQLite provider exposes SQL");
    for statement in SEED_STATEMENTS {
        sql.execute(QueryRequest::new(statement)).await?;
    }
    Ok(())
}

#[async_trait]
impl ProviderFactory for DemoSqliteFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Sqlite
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        let provider = Arc::new(SqliteProvider::new(
            profile.id,
            ":memory:",
            profile.read_only,
        ));
        if !profile.read_only {
            seed(provider.clone()).await?;
        }
        Ok(provider)
    }
}

/// The SQLite profile seeded by the demo mode.
pub fn profile() -> ConnectionProfile {
    ConnectionProfile::new(
        "sqlite-local",
        ServiceKind::Sqlite,
        Environment::Dev,
        ":memory:",
        AuthMethod::None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use anvil_core::{CellValue, InMemorySecretStore, TableRef};

    #[tokio::test]
    async fn seeded_schema_and_rows_are_queryable() {
        let profile = profile();
        assert!(profile.validate().is_ok());
        let provider = DemoSqliteFactory
            .connect(&profile, Arc::new(InMemorySecretStore::new()))
            .await
            .unwrap();
        let sql = provider.clone().as_sql().expect("sql");
        let tables = sql.list_tables(Some("main")).await.unwrap();
        assert!(tables.iter().any(|table| table.name == "customers"));
        assert!(tables.iter().any(|table| table.name == "orders"));
        let columns = sql
            .describe_table(&TableRef {
                schema: Some("main".to_string()),
                name: "orders".to_string(),
                kind: "table".to_string(),
                row_estimate: None,
            })
            .await
            .unwrap();
        assert_eq!(columns.len(), 5);

        let result = sql
            .execute(QueryRequest::new("SELECT COUNT(*) AS n FROM orders"))
            .await
            .unwrap();
        assert_eq!(result.rows.len(), 1);
        assert!(matches!(result.rows[0][0], CellValue::Int(4)));
    }
}
