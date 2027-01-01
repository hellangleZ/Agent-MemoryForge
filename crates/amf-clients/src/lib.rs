mod decision;
mod jina;
mod muse;
mod neo4j;
mod qdrant;

pub use decision::{DecisionClient, DecisionOutcome, DecisionTuning, DEFAULT_DECISION_URL};
pub use jina::{cosine_normalized, JinaClient, RerankResult};
pub use muse::{MuseClient, MuseConfig};
pub use neo4j::{GraphEdge, Neo4jClient};
pub use qdrant::{QdrantClient, QdrantPoint};

use reqwest::Client;
use std::{sync::Arc, time::Duration};

#[derive(Clone)]
pub struct ClientBundle {
    pub http: Client,
    pub jina: Arc<JinaClient>,
    pub decision: Arc<DecisionClient>,
    pub muse: Arc<MuseClient>,
    pub qdrant: Arc<QdrantClient>,
    pub neo4j: Arc<Neo4jClient>,
}

pub fn build_http_client(timeout_s: u64, max_idle_per_host: usize) -> Client {
    Client::builder()
        .pool_max_idle_per_host(max_idle_per_host)
        .pool_idle_timeout(Duration::from_secs(90))
        .connect_timeout(Duration::from_secs(6))
        .timeout(Duration::from_secs(timeout_s))
        .redirect(reqwest::redirect::Policy::none())
        .tcp_keepalive(Duration::from_secs(30))
        .tcp_nodelay(true)
        .build()
        .expect("reqwest client build")
}

impl ClientBundle {
    pub fn from_env() -> Self {
        let http = build_http_client(90, 64);
        Self {
            jina: Arc::new(JinaClient::from_env(http.clone())),
            decision: Arc::new(DecisionClient::from_env(http.clone())),
            muse: Arc::new(MuseClient::from_env(http.clone())),
            qdrant: Arc::new(QdrantClient::from_env(http.clone())),
            neo4j: Arc::new(Neo4jClient::from_env(http.clone())),
            http,
        }
    }
}
