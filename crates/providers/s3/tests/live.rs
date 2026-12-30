//! Live MinIO integration tests.
//!
//! These tests are ignored by default. Run them against a disposable MinIO server with:
//!
//! ```text
//! ANVIL_TEST_MINIO_URL=http://localhost:9000 \
//! ANVIL_TEST_MINIO_ACCESS_KEY=minioadmin \
//! ANVIL_TEST_MINIO_SECRET_KEY=minioadmin \
//! cargo test -p anvil-provider-s3 --test live -- --ignored
//! ```
//!
//! `ANVIL_TEST_MINIO_REGION` optionally overrides the signing region (`us-east-1`).

use anvil_core::{ConnectionProvider, ObjectStorageProvider};
use anvil_provider_s3::{DEFAULT_REGION, MinioConfig, MinioProvider};
use uuid::Uuid;

fn live_provider() -> Option<MinioProvider> {
    let endpoint = std::env::var("ANVIL_TEST_MINIO_URL").ok()?;
    let access_key =
        std::env::var("ANVIL_TEST_MINIO_ACCESS_KEY").unwrap_or_else(|_| "minioadmin".to_string());
    let secret_key =
        std::env::var("ANVIL_TEST_MINIO_SECRET_KEY").unwrap_or_else(|_| "minioadmin".to_string());
    let region =
        std::env::var("ANVIL_TEST_MINIO_REGION").unwrap_or_else(|_| DEFAULT_REGION.to_string());

    Some(
        MinioProvider::new(
            Uuid::new_v4(),
            true,
            MinioConfig::new(endpoint, region, access_key, secret_key),
        )
        .expect("valid MinIO test configuration"),
    )
}

#[tokio::test]
#[ignore = "requires ANVIL_TEST_MINIO_URL"]
async fn connects_and_lists_buckets() {
    let Some(provider) = live_provider() else {
        eprintln!("skipping: ANVIL_TEST_MINIO_URL is not set");
        return;
    };

    provider
        .test_connection()
        .await
        .expect("MinIO test connection");

    let buckets = provider.list_buckets().await.expect("list buckets");
    eprintln!("buckets: {buckets:?}");

    // Every real MinIO deployment has at least the default bucket; an empty list is still a
    // successful round-trip, so only the call itself is asserted.
    assert!(buckets.iter().all(|bucket| !bucket.is_empty()));

    provider.disconnect().await.expect("disconnect");
}
