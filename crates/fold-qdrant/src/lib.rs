//! Qdrant service for vector storage.
//!
//! Provides collection management, upsert, search, and delete operations
//! for storing and retrieving memory embeddings.

use std::collections::HashMap;
use std::sync::Arc;

use qdrant_client::qdrant::{
    condition::ConditionOneOf, r#match::MatchValue, Condition, CreateCollectionBuilder,
    DeletePointsBuilder, Distance, FieldCondition, Filter, HasIdCondition, Match, PointId,
    PointStruct, ScoredPoint, ScrollPointsBuilder, SearchPointsBuilder, UpsertPointsBuilder,
    Value as QdrantValue, VectorParamsBuilder,
};
use qdrant_client::Qdrant;
use serde_json::Value;
use std::time::Duration;
use tracing::{debug, info, warn};

/// Error types for the Qdrant service.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Vector store error: {0}")]
    VectorStore(String),
}

/// Result type for the Qdrant service.
pub type Result<T> = std::result::Result<T, Error>;

/// Configuration for the Qdrant service.
#[derive(Debug, Clone)]
pub struct QdrantConfig {
    pub url: String,
    pub collection_prefix: String,
}

impl QdrantConfig {
    /// Create a new Qdrant configuration.
    pub fn new(url: impl Into<String>, collection_prefix: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            collection_prefix: collection_prefix.into(),
        }
    }
}

/// Point payload key names
const KEY_TYPE: &str = "type";
const KEY_AUTHOR: &str = "author";
const KEY_FILE_PATH: &str = "file_path";
const KEY_PROJECT_ID: &str = "project_id";

/// Service for vector storage using Qdrant.
///
/// Manages collections per project with format: `{prefix}{project_slug}`
#[derive(Clone)]
pub struct QdrantService {
    inner: Arc<QdrantServiceInner>,
}

#[cfg(feature = "test-utils")]
type StubCollections =
    std::sync::RwLock<HashMap<String, HashMap<String, HashMap<String, Value>>>>;

struct QdrantServiceInner {
    client: Qdrant,
    prefix: String,
    #[cfg(feature = "test-utils")]
    stub_search_results: Option<Vec<VectorSearchResult>>,
    #[cfg(feature = "test-utils")]
    stub_collections: Option<StubCollections>,
}

/// Search result from Qdrant
#[derive(Debug, Clone)]
pub struct VectorSearchResult {
    pub id: String,
    pub score: f32,
    pub payload: HashMap<String, Value>,
}

impl QdrantService {
    /// Maximum number of connection retry attempts on startup.
    const MAX_CONNECT_RETRIES: u32 = 10;
    /// Initial backoff delay between retries (doubles each attempt).
    const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
    /// Maximum backoff delay between retries.
    const MAX_BACKOFF: Duration = Duration::from_secs(10);

    /// Build a client without probing the remote service.
    ///
    /// Available only to workspace tests whose routes do not exercise vector
    /// operations. Production construction must continue to use `new`, which
    /// verifies connectivity before returning.
    #[cfg(feature = "test-utils")]
    pub fn new_unchecked(config: &QdrantConfig) -> Result<Self> {
        let client = Qdrant::from_url(&config.url)
            .build()
            .map_err(|e| Error::VectorStore(format!("Failed to configure Qdrant: {}", e)))?;
        Ok(Self {
            inner: Arc::new(QdrantServiceInner {
                client,
                prefix: config.collection_prefix.clone(),
                stub_search_results: None,
                stub_collections: None,
            }),
        })
    }

    /// Build a client that answers `search` from a fixed in-memory result list
    /// without contacting a remote Qdrant server.
    ///
    /// Available only to workspace tests under `test-utils`.
    #[cfg(feature = "test-utils")]
    pub fn new_with_stub_search(
        config: &QdrantConfig,
        results: Vec<VectorSearchResult>,
    ) -> Result<Self> {
        let client = Qdrant::from_url(&config.url)
            .build()
            .map_err(|e| Error::VectorStore(format!("Failed to configure Qdrant: {}", e)))?;
        Ok(Self {
            inner: Arc::new(QdrantServiceInner {
                client,
                prefix: config.collection_prefix.clone(),
                stub_search_results: Some(results),
                stub_collections: None,
            }),
        })
    }

    /// Build a test client that records upserted point IDs per collection so
    /// indexing + search + project deletion tests run without a Qdrant server.
    #[cfg(feature = "test-utils")]
    pub fn new_stub_store(config: &QdrantConfig) -> Result<Self> {
        let client = Qdrant::from_url(&config.url)
            .build()
            .map_err(|e| Error::VectorStore(format!("Failed to configure Qdrant: {}", e)))?;
        Ok(Self {
            inner: Arc::new(QdrantServiceInner {
                client,
                prefix: config.collection_prefix.clone(),
                stub_search_results: None,
                stub_collections: Some(std::sync::RwLock::new(HashMap::new())),
            }),
        })
    }

    /// Create a new Qdrant service.
    ///
    /// Retries the connection with exponential backoff if Qdrant is not yet
    /// ready (common in sidecar / docker-compose deployments where both
    /// services start concurrently).
    pub async fn new(config: &QdrantConfig) -> Result<Self> {
        let client = Qdrant::from_url(&config.url)
            .build()
            .map_err(|e| Error::VectorStore(format!("Failed to connect to Qdrant: {}", e)))?;

        // Test connection with retry + exponential backoff
        let mut delay = Self::INITIAL_BACKOFF;
        let mut last_err = String::new();

        for attempt in 1..=Self::MAX_CONNECT_RETRIES {
            match client.list_collections().await {
                Ok(_) => {
                    if attempt > 1 {
                        info!(url = %config.url, attempt, "Qdrant connection succeeded after retry");
                    }
                    // Connection successful — break out of retry loop
                    info!(url = %config.url, prefix = %config.collection_prefix, "Qdrant service connected");

                    return Ok(Self {
                        inner: Arc::new(QdrantServiceInner {
                            client,
                            prefix: config.collection_prefix.clone(),
                            #[cfg(feature = "test-utils")]
                            stub_search_results: None,
                            #[cfg(feature = "test-utils")]
                            stub_collections: None,
                        }),
                    });
                }
                Err(e) => {
                    last_err = e.to_string();
                    if attempt < Self::MAX_CONNECT_RETRIES {
                        warn!(
                            url = %config.url,
                            attempt,
                            max_retries = Self::MAX_CONNECT_RETRIES,
                            retry_in = ?delay,
                            error = %last_err,
                            "Qdrant not ready, retrying..."
                        );
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(Self::MAX_BACKOFF);
                    }
                }
            }
        }

        Err(Error::VectorStore(format!(
            "Qdrant connection test failed after {} attempts: {}",
            Self::MAX_CONNECT_RETRIES,
            last_err
        )))
    }

    /// Get the collection name for a project
    pub fn collection_name(&self, project_slug: &str) -> String {
        format!("{}{}", self.inner.prefix, project_slug)
    }

    /// Create a collection for a project if it doesn't exist.
    /// If the collection exists but has a different dimension, it will be
    /// deleted and recreated with the correct dimension.
    pub async fn create_collection(&self, project_slug: &str, dimension: usize) -> Result<()> {
        let collection_name = self.collection_name(project_slug);
        #[cfg(feature = "test-utils")]
        if let Some(ref cols) = self.inner.stub_collections {
            cols.write().unwrap().entry(collection_name).or_default();
            return Ok(());
        }

        // Check if collection exists
        let exists = self
            .inner
            .client
            .collection_exists(&collection_name)
            .await
            .map_err(|e| Error::VectorStore(format!("Failed to check collection: {}", e)))?;

        if exists {
            // Check if the existing collection has the right dimension
            let info = self
                .inner
                .client
                .collection_info(&collection_name)
                .await
                .map_err(|e| Error::VectorStore(format!("Failed to get collection info: {}", e)))?;

            // Extract vector dimension from collection config
            let existing_dim = info
                .result
                .as_ref()
                .and_then(|r| r.config.as_ref())
                .and_then(|c| c.params.as_ref())
                .and_then(|p| p.vectors_config.as_ref())
                .and_then(|vc| match vc.config.as_ref() {
                    Some(qdrant_client::qdrant::vectors_config::Config::Params(params)) => {
                        Some(params.size as usize)
                    }
                    _ => None,
                })
                .unwrap_or(0);

            if existing_dim == dimension {
                debug!(collection = %collection_name, dimension, "Collection already exists with correct dimension");
                return Ok(());
            }

            // Dimension mismatch - delete and recreate
            info!(
                collection = %collection_name,
                existing_dim,
                new_dim = dimension,
                "Collection dimension mismatch - recreating"
            );

            self.inner
                .client
                .delete_collection(&collection_name)
                .await
                .map_err(|e| {
                    Error::VectorStore(format!("Failed to delete mismatched collection: {}", e))
                })?;
        }

        // Create collection using builder
        self.inner
            .client
            .create_collection(
                CreateCollectionBuilder::new(&collection_name)
                    .vectors_config(VectorParamsBuilder::new(dimension as u64, Distance::Cosine)),
            )
            .await
            .map_err(|e| Error::VectorStore(format!("Failed to create collection: {}", e)))?;

        info!(collection = %collection_name, dimension, "Created Qdrant collection");

        Ok(())
    }

    /// Delete a collection.
    pub async fn delete_collection(&self, project_slug: &str) -> Result<()> {
        let collection_name = self.collection_name(project_slug);
        #[cfg(feature = "test-utils")]
        if let Some(ref cols) = self.inner.stub_collections {
            cols.write().unwrap().remove(&collection_name);
            return Ok(());
        }

        let exists = self
            .inner
            .client
            .collection_exists(&collection_name)
            .await
            .map_err(|e| Error::VectorStore(format!("Failed to check collection: {}", e)))?;

        if !exists {
            return Ok(());
        }

        self.inner
            .client
            .delete_collection(&collection_name)
            .await
            .map_err(|e| Error::VectorStore(format!("Failed to delete collection: {}", e)))?;

        info!(collection = %collection_name, "Deleted Qdrant collection");

        Ok(())
    }

    /// Upsert a single point.
    pub async fn upsert(
        &self,
        project_slug: &str,
        id: &str,
        vector: Vec<f32>,
        payload: HashMap<String, Value>,
    ) -> Result<()> {
        self.upsert_batch(project_slug, vec![(id.to_string(), vector, payload)])
            .await
    }

    /// Upsert multiple points in a batch.
    pub async fn upsert_batch(
        &self,
        project_slug: &str,
        points: Vec<(String, Vec<f32>, HashMap<String, Value>)>,
    ) -> Result<()> {
        if points.is_empty() {
            return Ok(());
        }

        let collection_name = self.collection_name(project_slug);
        #[cfg(feature = "test-utils")]
        if let Some(ref cols) = self.inner.stub_collections {
            let mut guard = cols.write().unwrap();
            let col = guard.entry(collection_name).or_default();
            for (id, _, payload) in points {
                col.insert(id, payload);
            }
            return Ok(());
        }

        let qdrant_points: Vec<PointStruct> = points
            .into_iter()
            .map(|(id, vector, payload)| {
                let qdrant_payload: HashMap<String, QdrantValue> = payload
                    .into_iter()
                    .filter_map(|(k, v)| json_to_qdrant_value(v).map(|qv| (k, qv)))
                    .collect();

                PointStruct::new(id, vector, qdrant_payload)
            })
            .collect();

        let count = qdrant_points.len();

        self.inner
            .client
            .upsert_points(UpsertPointsBuilder::new(&collection_name, qdrant_points))
            .await
            .map_err(|e| Error::VectorStore(format!("Failed to upsert points: {}", e)))?;

        debug!(collection = %collection_name, count, "Upserted points");

        Ok(())
    }

    /// Search for similar vectors.
    pub async fn search(
        &self,
        project_slug: &str,
        vector: Vec<f32>,
        limit: usize,
        filter: Option<SearchFilter>,
    ) -> Result<Vec<VectorSearchResult>> {
        #[cfg(feature = "test-utils")]
        if let Some(results) = &self.inner.stub_search_results {
            return Ok(results.iter().take(limit).cloned().collect());
        }
        #[cfg(feature = "test-utils")]
        if let Some(ref cols) = self.inner.stub_collections {
            let guard = cols.read().unwrap();
            let Some(col) = guard.get(&self.collection_name(project_slug)) else {
                return Ok(vec![]);
            };
            return Ok(col
                .iter()
                .take(limit)
                .map(|(id, payload)| VectorSearchResult {
                    id: id.clone(),
                    score: 1.0,
                    payload: payload.clone(),
                })
                .collect());
        }

        let collection_name = self.collection_name(project_slug);

        let mut builder =
            SearchPointsBuilder::new(&collection_name, vector, limit as u64).with_payload(true);

        if let Some(f) = filter {
            builder = builder.filter(f.to_qdrant_filter());
        }

        let response = match self
            .inner
            .client
            .search_points(builder)
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                let err_lower = e.to_string().to_lowercase();
                if err_lower.contains("not found")
                    || err_lower.contains("does not exist")
                    || err_lower.contains("not_found")
                    || err_lower.contains("doesn't exist")
                    || err_lower.contains("collection")
                        && (err_lower.contains("missing") || err_lower.contains("no such"))
                {
                    tracing::warn!(collection = %collection_name, "Collection not found, returning empty results");
                    return Ok(vec![]);
                }
                return Err(Error::VectorStore(format!("Search failed: {}", e)));
            }
        };

        let results = response
            .result
            .into_iter()
            .map(scored_point_to_result)
            .collect();

        Ok(results)
    }

    /// Delete a point by ID.
    pub async fn delete(&self, project_slug: &str, id: &str) -> Result<()> {
        self.delete_batch(project_slug, vec![id.to_string()]).await
    }

    /// Delete multiple points by ID.
    pub async fn delete_batch(&self, project_slug: &str, ids: Vec<String>) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }

        let collection_name = self.collection_name(project_slug);
        #[cfg(feature = "test-utils")]
        if let Some(ref cols) = self.inner.stub_collections {
            if let Some(col) = cols.write().unwrap().get_mut(&collection_name) {
                for id in ids {
                    col.remove(&id);
                }
            }
            return Ok(());
        }

        let point_ids: Vec<PointId> = ids.into_iter().map(PointId::from).collect();

        self.inner
            .client
            .delete_points(DeletePointsBuilder::new(&collection_name).points(point_ids))
            .await
            .map_err(|e| Error::VectorStore(format!("Failed to delete points: {}", e)))?;

        Ok(())
    }

    /// Delete points matching a filter.
    /// Note: Uses scroll + delete batch since DeletePointsBuilder doesn't support filter directly.
    pub async fn delete_by_filter(&self, project_slug: &str, filter: SearchFilter) -> Result<()> {
        // Scroll to find all matching points, then delete by ID
        let (results, _) = self.scroll(project_slug, 1000, None, Some(filter)).await?;

        if results.is_empty() {
            return Ok(());
        }

        let ids: Vec<String> = results.into_iter().map(|r| r.id).collect();
        self.delete_batch(project_slug, ids).await
    }

    /// Get collection info.
    pub async fn collection_info(&self, project_slug: &str) -> Result<CollectionInfo> {
        let collection_name = self.collection_name(project_slug);
        #[cfg(feature = "test-utils")]
        if let Some(ref cols) = self.inner.stub_collections {
            let guard = cols.read().unwrap();
            let points = guard.get(&collection_name).map(|col| col.len() as u64);
            return Ok(CollectionInfo {
                name: collection_name,
                exists: points.is_some(),
                points_count: points.unwrap_or(0),
                dimension: 0,
            });
        }

        let exists = self
            .inner
            .client
            .collection_exists(&collection_name)
            .await
            .map_err(|e| Error::VectorStore(format!("Failed to check collection: {}", e)))?;

        if !exists {
            return Ok(CollectionInfo {
                name: collection_name,
                exists: false,
                points_count: 0,
                dimension: 0,
            });
        }

        let info = self
            .inner
            .client
            .collection_info(&collection_name)
            .await
            .map_err(|e| Error::VectorStore(format!("Failed to get collection info: {}", e)))?;

        let dim = info
            .result
            .as_ref()
            .and_then(|r| r.config.as_ref())
            .and_then(|c| c.params.as_ref())
            .and_then(|p| p.vectors_config.as_ref())
            .and_then(|vc| match vc.config.as_ref() {
                Some(qdrant_client::qdrant::vectors_config::Config::Params(params)) => {
                    Some(params.size as usize)
                }
                _ => None,
            })
            .unwrap_or(0);

        Ok(CollectionInfo {
            name: collection_name,
            exists: true,
            points_count: info
                .result
                .map(|r| r.points_count.unwrap_or(0))
                .unwrap_or(0),
            dimension: dim,
        })
    }

    /// Aggregate stats across all collections: (collection count, total points).
    ///
    /// One RPC to list collections, then one `collection_info` call per
    /// collection. Intended for the /status endpoint; with tens of
    /// collections on an internal network this stays well under 100 ms.
    pub async fn aggregate_stats(&self) -> Result<(u32, u64)> {
        let resp = self
            .inner
            .client
            .list_collections()
            .await
            .map_err(|e| Error::VectorStore(format!("Failed to list collections: {}", e)))?;

        let count = resp.collections.len() as u32;
        let mut total_points: u64 = 0;
        for collection in &resp.collections {
            if let Ok(info) = self.inner.client.collection_info(&collection.name).await {
                total_points += info.result.and_then(|r| r.points_count).unwrap_or(0);
            }
        }

        Ok((count, total_points))
    }

    /// Scroll through all points in a collection.
    pub async fn scroll(
        &self,
        project_slug: &str,
        limit: usize,
        offset: Option<String>,
        filter: Option<SearchFilter>,
    ) -> Result<(Vec<VectorSearchResult>, Option<String>)> {
        let collection_name = self.collection_name(project_slug);

        // The stub store pages its point ids in sorted order; filters are
        // not modelled, so a filtered scroll still goes to the client.
        #[cfg(feature = "test-utils")]
        if let (Some(ref cols), None) = (&self.inner.stub_collections, &filter) {
            let guard = cols.read().unwrap();
            let mut ids: Vec<&String> = guard
                .get(&collection_name)
                .map(|col| col.keys().collect())
                .unwrap_or_default();
            ids.sort();
            let start = offset.as_ref().map_or(0, |off| {
                ids.partition_point(|id| id.as_str() < off.as_str())
            });
            let page: Vec<VectorSearchResult> = ids
                .iter()
                .skip(start)
                .take(limit)
                .map(|id| VectorSearchResult {
                    id: (*id).clone(),
                    score: 1.0,
                    payload: guard[&collection_name][*id].clone(),
                })
                .collect();
            let next = ids.get(start + limit).map(|id| (*id).clone());
            return Ok((page, next));
        }

        let mut builder = ScrollPointsBuilder::new(&collection_name)
            .limit(limit as u32)
            .with_payload(true);

        if let Some(off) = offset {
            builder = builder.offset(PointId::from(off));
        }

        if let Some(f) = filter {
            builder = builder.filter(f.to_qdrant_filter());
        }

        let response = self
            .inner
            .client
            .scroll(builder)
            .await
            .map_err(|e| Error::VectorStore(format!("Scroll failed: {}", e)))?;

        let results: Vec<VectorSearchResult> = response
            .result
            .into_iter()
            .map(|point| {
                let id = match point.id {
                    Some(PointId {
                        point_id_options:
                            Some(qdrant_client::qdrant::point_id::PointIdOptions::Uuid(uuid)),
                    }) => uuid,
                    Some(PointId {
                        point_id_options:
                            Some(qdrant_client::qdrant::point_id::PointIdOptions::Num(num)),
                    }) => num.to_string(),
                    _ => String::new(),
                };

                let payload = point
                    .payload
                    .into_iter()
                    .filter_map(|(k, v)| qdrant_value_to_json(v).map(|jv| (k, jv)))
                    .collect();

                VectorSearchResult {
                    id,
                    score: 1.0,
                    payload,
                }
            })
            .collect();

        let next_offset = response
            .next_page_offset
            .and_then(|id| match id.point_id_options {
                Some(qdrant_client::qdrant::point_id::PointIdOptions::Uuid(uuid)) => Some(uuid),
                Some(qdrant_client::qdrant::point_id::PointIdOptions::Num(num)) => {
                    Some(num.to_string())
                }
                _ => None,
            });

        Ok((results, next_offset))
    }
}

/// Collection information
#[derive(Debug, Clone)]
pub struct CollectionInfo {
    pub name: String,
    pub exists: bool,
    pub points_count: u64,
    pub dimension: usize,
}

/// Search filter for Qdrant queries
#[derive(Debug, Clone, Default)]
pub struct SearchFilter {
    pub memory_type: Option<String>,
    pub author: Option<String>,
    pub file_path: Option<String>,
    pub project_id: Option<String>,
    pub memory_ids: Option<Vec<String>>,
}

impl SearchFilter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_type(mut self, memory_type: &str) -> Self {
        self.memory_type = Some(memory_type.to_string());
        self
    }

    pub fn with_author(mut self, author: &str) -> Self {
        self.author = Some(author.to_string());
        self
    }

    pub fn with_file_path(mut self, path: &str) -> Self {
        self.file_path = Some(path.to_string());
        self
    }

    pub fn with_project_id(mut self, project_id: &str) -> Self {
        self.project_id = Some(project_id.to_string());
        self
    }

    pub fn with_memory_ids(mut self, memory_ids: Vec<String>) -> Self {
        self.memory_ids = Some(memory_ids);
        self
    }

    fn to_qdrant_filter(&self) -> Filter {
        let mut conditions = Vec::new();

        if let Some(ref t) = self.memory_type {
            conditions.push(make_match_condition(KEY_TYPE, t));
        }

        if let Some(ref a) = self.author {
            conditions.push(make_match_condition(KEY_AUTHOR, a));
        }

        if let Some(ref p) = self.file_path {
            conditions.push(make_match_condition(KEY_FILE_PATH, p));
        }

        if let Some(ref pid) = self.project_id {
            conditions.push(make_match_condition(KEY_PROJECT_ID, pid));
        }

        if let Some(ref memory_ids) = self.memory_ids {
            conditions.push(
                HasIdCondition {
                    has_id: memory_ids.iter().cloned().map(PointId::from).collect(),
                }
                .into(),
            );
        }

        Filter {
            must: conditions,
            ..Default::default()
        }
    }
}

/// Create a match condition for a field
fn make_match_condition(key: &str, value: &str) -> Condition {
    Condition {
        condition_one_of: Some(ConditionOneOf::Field(FieldCondition {
            key: key.to_string(),
            r#match: Some(Match {
                match_value: Some(MatchValue::Keyword(value.to_string())),
            }),
            ..Default::default()
        })),
    }
}

/// Convert JSON value to Qdrant value
fn json_to_qdrant_value(value: Value) -> Option<QdrantValue> {
    match value {
        Value::Null => None,
        Value::Bool(b) => Some(QdrantValue::from(b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(QdrantValue::from(i))
            } else {
                n.as_f64().map(QdrantValue::from)
            }
        }
        Value::String(s) => Some(QdrantValue::from(s)),
        Value::Array(arr) => {
            let values: Vec<QdrantValue> =
                arr.into_iter().filter_map(json_to_qdrant_value).collect();
            if values.is_empty() {
                None
            } else {
                Some(QdrantValue::from(values))
            }
        }
        Value::Object(_) => {
            // Qdrant doesn't support nested objects directly, serialize to string
            Some(QdrantValue::from(value.to_string()))
        }
    }
}

/// Convert Qdrant value to JSON value
fn qdrant_value_to_json(value: QdrantValue) -> Option<Value> {
    use qdrant_client::qdrant::value::Kind;

    match value.kind {
        Some(Kind::NullValue(_)) => Some(Value::Null),
        Some(Kind::BoolValue(b)) => Some(Value::Bool(b)),
        Some(Kind::IntegerValue(i)) => Some(Value::Number(i.into())),
        Some(Kind::DoubleValue(d)) => serde_json::Number::from_f64(d).map(Value::Number),
        Some(Kind::StringValue(s)) => Some(Value::String(s)),
        Some(Kind::ListValue(list)) => {
            let values: Vec<Value> = list
                .values
                .into_iter()
                .filter_map(qdrant_value_to_json)
                .collect();
            Some(Value::Array(values))
        }
        Some(Kind::StructValue(obj)) => {
            let map: serde_json::Map<String, Value> = obj
                .fields
                .into_iter()
                .filter_map(|(k, v)| qdrant_value_to_json(v).map(|jv| (k, jv)))
                .collect();
            Some(Value::Object(map))
        }
        None => None,
    }
}

/// Convert scored point to search result
fn scored_point_to_result(point: ScoredPoint) -> VectorSearchResult {
    let id = match point.id {
        Some(PointId {
            point_id_options: Some(qdrant_client::qdrant::point_id::PointIdOptions::Uuid(uuid)),
        }) => uuid,
        Some(PointId {
            point_id_options: Some(qdrant_client::qdrant::point_id::PointIdOptions::Num(num)),
        }) => num.to_string(),
        _ => String::new(),
    };

    let payload = point
        .payload
        .into_iter()
        .filter_map(|(k, v)| qdrant_value_to_json(v).map(|jv| (k, jv)))
        .collect();

    VectorSearchResult {
        id,
        score: point.score,
        payload,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_filter_combines_type_and_memory_ids() {
        let filter = SearchFilter::new()
            .with_type("codebase")
            .with_memory_ids(vec![
                "00000000-0000-0000-0000-000000000001".to_string(),
                "00000000-0000-0000-0000-000000000002".to_string(),
            ])
            .to_qdrant_filter();

        assert_eq!(filter.must.len(), 2);
        let Some(ConditionOneOf::HasId(has_id)) = &filter.must[1].condition_one_of else {
            panic!("expected a has_id condition");
        };
        assert_eq!(has_id.has_id.len(), 2);
    }
}
