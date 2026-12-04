//! The object store against a real provider, not only the S3-compatible store the other tests
//! use: AWS S3 checks things RustFS doesn't (2.8.0's unsigned Content-MD5 was refused by every
//! AWS bucket and passed every test). Runs when HEXDB_REAL_S3_BUCKET is set, with
//! HEXDB_REAL_S3_ENDPOINT, HEXDB_REAL_S3_REGION, HEXDB_REAL_S3_KEY and HEXDB_REAL_S3_SECRET:
//! a bucket of its own whose keys can put, get, list and delete. CI sets them from secrets.

use anyhow::Result;
use hexdb_core::objstore::{ObjectStore, StoreConfig};

fn store_config() -> Option<StoreConfig> {
    let bucket = std::env::var("HEXDB_REAL_S3_BUCKET").ok().filter(|b| !b.is_empty())?;
    let region = std::env::var("HEXDB_REAL_S3_REGION").unwrap_or_else(|_| "us-east-1".into());
    Some(StoreConfig {
        endpoint: std::env::var("HEXDB_REAL_S3_ENDPOINT").unwrap_or_else(|_| format!("https://s3.{}.amazonaws.com", region)),
        bucket,
        region,
        access_key_id: std::env::var("HEXDB_REAL_S3_KEY").unwrap_or_default(),
        secret_access_key: std::env::var("HEXDB_REAL_S3_SECRET").unwrap_or_default(),
    })
}

#[test]
fn puts_gets_lists_and_deletes_on_a_real_provider() -> Result<()> {
    let Some(config) = store_config() else { return Ok(()) };
    tokio::runtime::Runtime::new()?.block_on(async {
        let store = ObjectStore::new(config)?;
        let prefix = format!("ci/{}", ulid::Ulid::generate().to_string().to_ascii_lowercase());
        // Bytes that aren't text, and a key that needs encoding.
        let body: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let key = format!("{}/a file+with spaces.bin", prefix);
        store.put(&key, body.clone()).await?;
        assert!(store.get(&key).await?.as_deref() == Some(&body[..]), "the object, byte for byte");
        let listed = store.list(&prefix).await?;
        assert_eq!(listed.len(), 1, "{:?}", listed);
        store.delete(&key).await?;
        assert!(store.get(&key).await?.is_none());
        assert!(store.get(&format!("{}/missing", prefix)).await?.is_none());
        Ok(())
    })
}
