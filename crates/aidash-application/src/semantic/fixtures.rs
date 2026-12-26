use aidash_domain::semantic::{
	EmbeddingConfig, VectorConfig,
	indexing::IndexingSpec,
	mutations::{Entry, Index},
};
use chrono::Utc;
use serde_json::json;
use uuid::Uuid;

pub(super) fn spec() -> IndexingSpec {
	IndexingSpec {
		embedding: EmbeddingConfig {
			provider: "openai_compatible".into(),
			endpoint: "https://provider.invalid".into(),
			provider_credential: None,
			model: "fixture".into(),
			model_version: "1".into(),
			dimensions: 2,
			inputs: [aidash_domain::semantic::EmbeddingInputKind::Text]
				.into_iter()
				.collect(),
		},
		vector: VectorConfig {
			provider: "postgres".into(),
			endpoint: "https://vectors.invalid".into(),
			credential_env: None,
		},
		enabled: true,
		auto_context: true,
		max_sources: 8,
		max_results: 2,
		max_result_tokens: 128,
		max_input_bytes: 128,
		max_image_bytes: 8 * 1024 * 1024,
		max_images: 256,
	}
}

pub(super) fn index() -> Index {
	Index {
		thread_id: Uuid::from_u128(1),
		tenant: "tenant".into(),
		revision: 4,
		spec: serde_json::to_value(spec()).unwrap(),
		collection: "collection".into(),
		updated_at: Utc::now(),
	}
}

pub(super) fn entry() -> Entry {
	Entry {
		id: Uuid::from_u128(2),
		thread_id: Uuid::from_u128(1),
		key: "key".into(),
		source: json!({"kind":"memory","text":"content"}),
		agent: None,
		metadata: json!({}),
		revision: 1,
		point_id: Uuid::from_u128(3),
		index_revision: 4,
		deleted: false,
		state: "READY".into(),
		attempts: 0,
		last_error: None,
		created_by: "original".into(),
		updated_at: Utc::now(),
	}
}
