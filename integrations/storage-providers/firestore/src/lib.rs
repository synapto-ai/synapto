#![recursion_limit = "256"]

use async_trait::async_trait;
use firestore::{
    FirestoreDb, FirestoreFindNearestDistanceMeasure, FirestoreQueryDirection, FirestoreQueryOrder,
    FirestoreVector,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use synapto_credentials_google::GoogleCloudTarget;
use synapto_interface::storage::{
    FileStore, KeyValueStore, RecordStore, StorageConnection, VectorStore,
};
use tokio_stream::StreamExt;

#[derive(Deserialize, Debug, Clone)]
pub struct FirestoreConfig {
    pub google_project_id: String,
}

struct FirestoreProvider {
    db: Arc<FirestoreDb>,
}
impl synapto_interface::storage::StorageProviderPool for FirestoreProvider {}

#[derive(Clone)]
pub struct FirestoreStorage {
    db: Arc<FirestoreDb>,
    plugin_namespace: String,
}

impl FirestoreStorage {
    fn parent_path(&self) -> Result<String, String> {
        Ok(self
            .db
            .parent_path("namespaces", &self.plugin_namespace)
            .map_err(|e| e.to_string())?
            .to_string())
    }
}

fn compute_gcloud_token_expiry(
    expires_at: Option<std::time::SystemTime>,
    now: chrono::DateTime<chrono::Utc>,
) -> chrono::DateTime<chrono::Utc> {
    match expires_at {
        // gcloud_sdk refreshes tokens 15s before Token.expiry, while GoogleCredentials refreshes
        // cached tokens 60s before actual expiry. Subtracting 30s triggers gcloud_sdk refresh
        // at 45s remaining, inside GoogleCredentials' 60s window, so it does not re-stamp a
        // stale cached token.
        Some(ts) => chrono::DateTime::<chrono::Utc>::from(ts) - chrono::Duration::seconds(30),
        None => now + chrono::Duration::seconds(30),
    }
}

#[async_trait]
impl StorageConnection for FirestoreStorage {
    type Config = FirestoreConfig;

    async fn connect(
        config: Self::Config,
        storage_handle: &synapto_interface::storage::StorageHandle,
        plugin_namespace: &str,
    ) -> Result<Self, String> {
        let credentials = storage_handle.credentials().clone();
        let provider = storage_handle
            .get_or_init_pool(|| async move {
                let token_source = gcloud_sdk::ExternalJwtFunctionSource::new(move || {
                    let credentials = credentials.clone();
                    Box::pin(async move {
                        let target = GoogleCloudTarget {
                            scopes: vec![
                                "https://www.googleapis.com/auth/cloud-platform".to_string(),
                                "https://www.googleapis.com/auth/datastore".to_string(),
                            ],
                            subject: None,
                        };
                        let join_handle =
                            tokio::spawn(
                                async move { credentials.resolve_bearer_token(&target).await },
                            );
                        let bearer = join_handle
                            .await
                            .map_err(|e| {
                                gcloud_sdk::error::Error::from(
                                    gcloud_sdk::error::ErrorKind::ExternalCredsSourceError(
                                        e.to_string(),
                                    ),
                                )
                            })?
                            .map_err(|e| {
                                gcloud_sdk::error::Error::from(
                                    gcloud_sdk::error::ErrorKind::ExternalCredsSourceError(e),
                                )
                            })?;
                        let token_str = bearer.expose_secret();
                        let expiry =
                            compute_gcloud_token_expiry(bearer.expires_at, chrono::Utc::now());
                        Ok(gcloud_sdk::Token::new(
                            "Bearer".to_string(),
                            gcloud_sdk::SecretValue::from(token_str.as_str()),
                            expiry,
                        ))
                    })
                });
                let token_source_type =
                    gcloud_sdk::TokenSourceType::ExternalSource(Box::new(token_source));
                let db = firestore::FirestoreDb::with_options_token_source(
                    firestore::FirestoreDbOptions::new(config.google_project_id),
                    vec![
                        "https://www.googleapis.com/auth/cloud-platform".to_string(),
                        "https://www.googleapis.com/auth/datastore".to_string(),
                    ],
                    token_source_type,
                )
                .await
                .map_err(|e| e.to_string())?;

                Ok(FirestoreProvider { db: Arc::new(db) })
            })
            .await?;

        Ok(Self {
            db: provider.db.clone(),
            plugin_namespace: plugin_namespace.to_string(),
        })
    }
}

#[async_trait]
impl RecordStore for FirestoreStorage {
    async fn upsert_record<T>(&self, collection: &str, key: &str, value: T) -> Result<(), String>
    where
        T: Serialize + Send + Sync + 'static,
    {
        let parent = self.parent_path()?;
        let val = serde_json::to_value(&value).map_err(|e| e.to_string())?;
        self.db
            .fluent()
            .update()
            .in_col(collection)
            .document_id(key)
            .parent(&parent)
            .object(&val)
            .execute::<serde_json::Value>()
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn get_ordered_records<T>(
        &self,
        collection: &str,
        limit: Option<usize>,
        order: synapto_interface::storage::SortOrder,
    ) -> Result<Vec<(String, T)>, String>
    where
        T: serde::de::DeserializeOwned + Send + Sync + 'static,
    {
        let parent = self.parent_path()?;
        let direction = match order {
            synapto_interface::storage::SortOrder::Descending => {
                FirestoreQueryDirection::Descending
            }
            synapto_interface::storage::SortOrder::Ascending => FirestoreQueryDirection::Ascending,
        };

        let mut builder = self
            .db
            .fluent()
            .select()
            .from(collection)
            .parent(&parent)
            .order_by([FirestoreQueryOrder::new(
                firestore::path!(firestore::FirestoreDocument::name),
                direction,
            )]);

        if let Some(limit) = limit {
            builder = builder.limit(limit as u32);
        }

        let stream = builder
            .stream_query_with_metadata()
            .await
            .map_err(|e| e.to_string())?;

        let mut stream = Box::pin(stream);
        let mut results = Vec::new();

        while let Some(item_res) = stream.next().await {
            match item_res {
                Ok(item) => {
                    if let Some(doc) = item.document {
                        let id = doc
                            .name
                            .split('/')
                            .next_back()
                            .unwrap_or_default()
                            .to_string();
                        if let Ok(obj) = firestore::FirestoreDb::deserialize_doc_to::<T>(&doc) {
                            results.push((id, obj));
                        }
                    }
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(results)
    }

    async fn delete_record(&self, collection: &str, key: &str) -> Result<(), String> {
        let parent = self.parent_path()?;
        self.db
            .fluent()
            .delete()
            .from(collection)
            .document_id(key)
            .parent(&parent)
            .execute()
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn trim_records_before(&self, collection: &str, cutoff_key: &str) -> Result<(), String> {
        // Find documents with ID < cutoff_key
        let parent = self.parent_path()?;
        let stream = self
            .db
            .fluent()
            .select()
            .from(collection)
            .parent(&parent)
            .filter(|q| {
                q.for_all([q
                    .field(firestore::path!(firestore::FirestoreDocument::name))
                    .less_than(cutoff_key)])
            })
            .stream_query_with_metadata()
            .await
            .map_err(|e| e.to_string())?;

        let mut stream = Box::pin(stream);
        while let Some(item_res) = stream.next().await {
            if let Ok(item) = item_res
                && let Some(doc) = item.document
            {
                let id = doc.name.split('/').next_back().unwrap_or_default();
                if let Err(e) = self.delete_record(collection, id).await {
                    tracing::error!(
                        "Failed to delete record '{id}' during trim in collection '{collection}': {e}"
                    );
                }
            }
        }

        Ok(())
    }
}

#[async_trait]
impl KeyValueStore for FirestoreStorage {
    async fn set<T>(&self, collection: &str, key: &str, value: T) -> Result<(), String>
    where
        T: Serialize + Send + Sync + 'static,
    {
        let parent = self.parent_path()?;
        let val = serde_json::to_value(&value).map_err(|e| e.to_string())?;
        self.db
            .fluent()
            .update()
            .in_col(collection)
            .document_id(key)
            .parent(&parent)
            .object(&val)
            .execute::<serde_json::Value>()
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn get<T>(&self, collection: &str, key: &str) -> Result<Option<T>, String>
    where
        T: serde::de::DeserializeOwned + Send + Sync + 'static,
    {
        let parent = self.parent_path()?;
        self.db
            .fluent()
            .select()
            .by_id_in(collection)
            .parent(&parent)
            .obj::<T>()
            .one(key)
            .await
            .map_err(|e| e.to_string())
    }

    async fn delete(&self, collection: &str, key: &str) -> Result<(), String> {
        let parent = self.parent_path()?;
        self.db
            .fluent()
            .delete()
            .from(collection)
            .document_id(key)
            .parent(&parent)
            .execute()
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn get_all<T>(&self, collection: &str) -> Result<Vec<T>, String>
    where
        T: serde::de::DeserializeOwned + Send + Sync + 'static,
    {
        let parent = self.parent_path()?;
        let stream = self
            .db
            .fluent()
            .list()
            .from(collection)
            .parent(&parent)
            .obj::<T>()
            .stream_all()
            .await
            .map_err(|e| e.to_string())?;

        let mut results = Vec::new();
        let mut stream = Box::pin(stream);
        while let Some(item) = stream.next().await {
            results.push(item);
        }
        Ok(results)
    }
}

#[async_trait]
impl FileStore for FirestoreStorage {
    async fn save_file(
        &self,
        collection: &str,
        file_id: &str,
        content: Vec<u8>,
    ) -> Result<(), String> {
        #[derive(Serialize, Deserialize)]
        struct Record {
            file: Vec<u8>,
        }
        let parent = self.parent_path()?;
        self.db
            .fluent()
            .update()
            .in_col(collection)
            .document_id(file_id)
            .parent(&parent)
            .object(&Record { file: content })
            .execute::<serde_json::Value>()
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn get_file(&self, collection: &str, file_id: &str) -> Result<Option<Vec<u8>>, String> {
        #[derive(Deserialize)]
        struct Record {
            file: Vec<u8>,
        }
        let parent = self.parent_path()?;
        let record = self
            .db
            .fluent()
            .select()
            .by_id_in(collection)
            .parent(&parent)
            .obj::<Record>()
            .one(file_id)
            .await
            .map_err(|e| e.to_string())?;

        Ok(record.map(|r| r.file))
    }

    async fn delete_file(&self, collection: &str, file_id: &str) -> Result<(), String> {
        let parent = self.parent_path()?;
        self.db
            .fluent()
            .delete()
            .from(collection)
            .document_id(file_id)
            .parent(&parent)
            .execute()
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[async_trait]
impl VectorStore for FirestoreStorage {
    // Using default implementation since Firestore natively handles vector indexing.

    async fn insert_vectors<T>(&self, collection: &str, records: Vec<T>) -> Result<(), String>
    where
        T: Serialize + Send + Sync + 'static,
    {
        for record in records {
            let key = uuid::Uuid::new_v4().to_string();
            self.upsert_record(collection, &key, record).await?;
        }
        Ok(())
    }

    async fn search_vectors<T>(
        &self,
        collection: &str,
        vector: Vec<f32>,
        limit: u32,
    ) -> Result<Vec<T>, String>
    where
        T: serde::de::DeserializeOwned + Send + Sync + 'static,
    {
        let parent = self.parent_path()?;
        let query_vector = FirestoreVector(vector.into_iter().map(|f| f as f64).collect());

        let stream = self
            .db
            .fluent()
            .select()
            .from(collection)
            .parent(&parent)
            .find_nearest(
                "embedding", // In our ecosystem, embedding fields are consistently named "embedding"
                query_vector,
                FirestoreFindNearestDistanceMeasure::Cosine,
                limit,
            )
            .obj::<T>()
            .stream_query()
            .await
            .map_err(|e| e.to_string())?;

        let mut results = Vec::new();
        let mut stream = Box::pin(stream);
        while let Some(item) = stream.next().await {
            results.push(item);
        }
        Ok(results)
    }

    async fn delete_vectors(
        &self,
        collection: &str,
        filter_field: &str,
        filter_value: &str,
    ) -> Result<(), String> {
        let parent = self.parent_path()?;
        let stream = self
            .db
            .fluent()
            .select()
            .from(collection)
            .parent(&parent)
            .filter(|q| q.for_all([q.field(filter_field).eq(filter_value)]))
            .stream_query()
            .await
            .map_err(|e| e.to_string())?;

        let mut stream = Box::pin(stream);
        while let Some(doc) = stream.next().await {
            if let Some(id) = doc.name.split('/').next_back() {
                self.db
                    .fluent()
                    .delete()
                    .from(collection)
                    .document_id(id)
                    .parent(&parent)
                    .execute()
                    .await
                    .inspect_err(|e| {
                        tracing::error!("Failed to delete Firestore vector document: {:?}", e)
                    })
                    .ok();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compute_gcloud_token_expiry_with_timestamp() {
        let now = chrono::Utc::now();
        let real_expiry_sys =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let real_expiry_dt = chrono::DateTime::<chrono::Utc>::from(real_expiry_sys);

        let computed = compute_gcloud_token_expiry(Some(real_expiry_sys), now);
        assert_eq!(computed, real_expiry_dt - chrono::Duration::seconds(30));
    }

    #[test]
    fn test_compute_gcloud_token_expiry_without_timestamp() {
        let now = chrono::Utc::now();

        let computed = compute_gcloud_token_expiry(None, now);
        assert_eq!(computed, now + chrono::Duration::seconds(30));
    }
}
