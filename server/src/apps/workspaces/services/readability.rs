//! Thread-level, advisory attachment readability; no file bytes or authority grants.
use super::{ChannelAttachment, access::Lease};
use crate::Result;
use aidash_domain::{
	model::ModelConfig,
	registry::{Entry, bindings::BindingKind},
};
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, JoinType, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	TableRef,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

fn may_convert_to_wav(media_type: &str) -> bool {
	media_type.starts_with("audio/") && !matches!(media_type, "audio/wav" | "audio/x-wav")
}

struct Reader {
	select: bool,
	copy: bool,
	model: Option<ModelConfig>,
}
impl Reader {
	fn reads(&self, media_type: &str, duration_ms: Option<i64>) -> bool {
		if !media_type.starts_with("image/") && !media_type.starts_with("audio/") {
			return self.copy;
		}
		if !self.select {
			return false;
		}
		let Some(model) = &self.model else {
			return false;
		};
		if model.require_media_types([media_type]).is_ok() {
			return true;
		}
		may_convert_to_wav(media_type)
			// Any audio the decoder reads converts (#1168): its WAV size follows
			// from the decoder's duration bound.
			&& duration_ms.is_some_and(|ms| {
				u64::try_from(ms).is_ok_and(|ms| ms <= aidash_integrations::media::MAX_AUDIO_MILLIS)
			}) && model.require_media_types(["audio/wav"]).is_ok()
	}
	fn from_entry(
		agent: &Entry,
		node: &str,
		definitions: &HashMap<(String, String), Entry>,
	) -> Self {
		let select = agent
			.supports_thread_attachment_selection(node)
			.unwrap_or(false);
		let copy = agent.normalized_bindings(node).is_ok_and(|items| {
			items.iter().any(|b| {
				b.binding.kind == BindingKind::Tool
					&& b.binding.target.registry_deployment == node
					&& b.binding.target.id == "aidash.attachment_copy"
					&& matches!(
						b.binding.target.version.as_str(),
						"1.0.0" | "1.0.1" | "1.1.0"
					)
			})
		});
		let model = agent
			.config
			.get("model")
			.and_then(|r| {
				Some((
					r.get("id")?.as_str()?.to_owned(),
					r.get("version")?.as_str()?.to_owned(),
				))
			})
			.and_then(|key| definitions.get(&key))
			.and_then(|e| ModelConfig::from_stored(e.config.clone()).ok());
		Self {
			select,
			copy,
			model,
		}
	}
}

/// Resolve all Thread assignments and definitions in bounded query batches.
pub(crate) async fn annotate(
	lease: &mut Lease<'_>,
	thread: Uuid,
	node: &str,
	attachments: &mut [&mut ChannelAttachment],
) -> Result<()> {
	if attachments.is_empty() {
		return Ok(());
	}
	let tenant = lease.access_mut().identity.tenant.clone();
	let rows: Vec<(String, String, String)> = crate::database::native::query_as(
		&Query::select()
			.columns([
				(Alias::new("d"), Alias::new("node_id")),
				(Alias::new("d"), Alias::new("agent_id")),
				(Alias::new("d"), Alias::new("agent_version")),
			])
			.from_as(Alias::new("delegations"), Alias::new("d"))
			.join(
				JoinType::InnerJoin,
				TableRef::table_alias(Alias::new("tasks"), Alias::new("t")),
				Expr::col((Alias::new("t"), Alias::new("id")))
					.equals((Alias::new("d"), Alias::new("task_id"))),
			)
			.and_where(
				Expr::col((Alias::new("t"), Alias::new("thread_id"))).eq(Expr::value(thread)),
			)
			.and_where(
				Expr::col((Alias::new("d"), Alias::new("tenant"))).eq(Expr::value(tenant.clone())),
			)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["node_id", "agent_id", "agent_version"])
	.fetch_all(&mut **lease.tx())
	.await?;
	let mut local = HashSet::new();
	let mut readers = Vec::new();
	// Delegations are recorded only on this Deployment's own Nodes.
	for (assigned_node, id, version) in rows {
		if aidash_domain::nodes::same_deployment(&assigned_node, node) {
			local.insert((id, version));
		}
	}
	let targets: Vec<String> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("target"))
			.from(Alias::new("conversations"))
			.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant.clone())))
			.and_where(Expr::col(Alias::new("target_kind")).eq("agent"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **lease.tx())
	.await?;
	for target in targets {
		if let Some((id, version)) = target.rsplit_once('@') {
			local.insert((id.to_owned(), version.to_owned()));
		}
	}
	let ids: Vec<_> = local.iter().map(|(id, _)| id.clone()).collect();
	let mut definitions = HashMap::new();
	if !ids.is_empty() {
		let values: Vec<Value> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("metadata"))
				.from(Alias::new("registry"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant.clone())))
				.and_where(Expr::col(Alias::new("id")).is_in(ids.into_iter().map(Expr::value)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut **lease.tx())
		.await?;
		for value in values {
			let entry: Entry = serde_json::from_value(value)?;
			definitions.insert((entry.id.clone(), entry.version.clone()), entry);
		}
		let models: Vec<_> = local
			.iter()
			.filter_map(|key| definitions.get(key))
			.filter_map(|entry| entry.config["model"]["id"].as_str().map(str::to_owned))
			.collect();
		if !models.is_empty() {
			let values: Vec<Value> = crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("metadata"))
					.from(Alias::new("registry"))
					.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
					.and_where(
						Expr::col(Alias::new("id")).is_in(models.into_iter().map(Expr::value)),
					)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_all(&mut **lease.tx())
			.await?;
			for value in values {
				let entry: Entry = serde_json::from_value(value)?;
				definitions.insert((entry.id.clone(), entry.version.clone()), entry);
			}
		}
		for key in local {
			if let Some(agent) = definitions.get(&key) {
				readers.push(Reader::from_entry(agent, node, &definitions));
			}
		}
	}
	let ids: Vec<_> = attachments
		.iter()
		.filter(|a| may_convert_to_wav(&a.media_type))
		.map(|a| a.id)
		.collect();
	let durations: Vec<(Uuid, Option<i64>)> = if ids.is_empty() {
		Vec::new()
	} else {
		// orm-query-exception: Project only IDs and durations on the lease without loading file bytes.
		crate::database::native::query_as(
			&Query::select()
				.columns([Alias::new("id"), Alias::new("duration_ms")])
				.from(Alias::new("channel_attachments"))
				.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)))
				.and_where(Expr::col(Alias::new("id")).is_in(ids.into_iter().map(Expr::value)))
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["id", "duration_ms"])
		.fetch_all(&mut **lease.tx())
		.await?
	};
	let durations: HashMap<_, _> = durations.into_iter().collect();
	for attachment in attachments {
		attachment.no_assigned_agent_can_read = !readers.iter().any(|reader| {
			reader.reads(
				&attachment.media_type,
				durations.get(&attachment.id).copied().flatten(),
			)
		});
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		apps::{
			execution::test_database::{DatabaseFixture, database},
			identity::services::access::Access,
			workspaces::repositories::topology::test_fixtures::FixtureEnv,
		},
		database::fixture::AccessFixture as _,
		egress_tests::statements::recorded,
	};
	use chrono::{Duration, Utc};
	use serde_json::json;

	#[rstest::rstest]
	#[tokio::test]
	async fn only_conversion_candidates_trigger_duration_reads(
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		let env = FixtureEnv::new(&database, "readability").await;
		let mut lease = Lease::from_access(Access::begin(&env.store, &env.alice).await.unwrap());
		let thread = Uuid::new_v4();
		let node = env.node.as_str();
		let mut items = [
			"image/png",
			"application/pdf",
			"audio/wav",
			"audio/x-wav",
			"audio/ogg",
		]
		.map(|media_type| ChannelAttachment {
			id: Uuid::new_v4(),
			filename: "file".into(),
			media_type: media_type.into(),
			size_bytes: 1,
			no_assigned_agent_can_read: false,
			description: None,
			index_state: None,
		});

		// Even with no duration lookup, every file in this unassigned Thread must warn.
		let mut files: Vec<_> = items[..4].iter_mut().collect();
		let (result, statements) = recorded(annotate(&mut lease, thread, node, &mut files)).await;
		result.unwrap();
		assert!(files.iter().all(|file| file.no_assigned_agent_can_read));
		assert!(!statements.iter().any(|sql| sql.contains("duration_ms")));

		let mut mixed: Vec<_> = items.iter_mut().collect();
		let (result, statements) = recorded(annotate(&mut lease, thread, node, &mut mixed)).await;
		result.unwrap();
		assert!(mixed.iter().all(|file| file.no_assigned_agent_can_read));
		let mut reads = statements.iter().filter(|sql| sql.contains("duration_ms"));
		let read = reads.next().expect("one duration read for the Ogg file");
		assert!(reads.next().is_none());
		assert!(read.contains(&items[4].id.to_string()));
		assert!(
			items[..4]
				.iter()
				.all(|file| !read.contains(&file.id.to_string()))
		);
		lease.finish(Ok(())).await.unwrap();
	}

	fn fixture() -> (Entry, HashMap<(String, String), Entry>) {
		let mut agent: Entry = serde_json::from_value(json!({"id":"agent", "version":"1.0.0", "kind":"agent", "name":{"en":"Agent"}, "description":{"en":"Agent"}, "schema":{}, "config":{"instructions":"Work", "model":{"id":"model", "version":"1.0.0"}, "exposure":{"version":"deferred@1"}}})).unwrap();
		agent.normalize_agent("aidash://local").unwrap();
		let model: Entry = serde_json::from_value(json!({"id":"model", "version":"1.0.0", "kind":"model", "name":{"en":"Model"}, "description":{"en":"Model"}, "schema":{}, "config":{"provider":"openai_compatible", "model_id":"example", "endpoint":"https://example.com", "context_window":128000, "provider_max_output_tokens": 1024, "modalities":["text","image","audio"], "media_routes":[{"tag":"route", "formats":["image/png", "wav"], "source":"fixture", "verified_at":Utc::now()-Duration::hours(1), "expires_at":Utc::now()+Duration::hours(1)}], "cost":{}}})).unwrap();
		(
			agent,
			[((model.id.clone(), model.version.clone()), model)].into(),
		)
	}
	#[test]
	fn pinned_tools_modalities_and_routes_control_readability() {
		let (mut agent, mut definitions) = fixture();
		let reader = Reader::from_entry(&agent, "aidash://local", &definitions);
		assert!(reader.reads("image/png", None));
		assert!(reader.reads("application/pdf", None));
		assert!(reader.reads("audio/ogg", Some(1000)));
		let too_long = i64::try_from(aidash_integrations::media::MAX_AUDIO_MILLIS).unwrap() + 1;
		assert!(reader.reads("audio/ogg", Some(too_long - 1)));
		assert!(!reader.reads("audio/ogg", Some(-1)));
		assert!(!reader.reads("audio/ogg", Some(too_long)));
		assert!(!reader.reads("audio/ogg", None));
		let mut expired = definitions.clone();
		expired
			.get_mut(&("model".into(), "1.0.0".into()))
			.unwrap()
			.config["media_routes"][0]["expires_at"] = json!(Utc::now() - Duration::minutes(1));
		assert!(!Reader::from_entry(&agent, "aidash://local", &expired).reads("image/png", None));
		definitions
			.get_mut(&("model".into(), "1.0.0".into()))
			.unwrap()
			.config["modalities"] = json!(["text"]);
		assert!(
			!Reader::from_entry(&agent, "aidash://local", &definitions).reads("image/png", None)
		);
		definitions
			.get_mut(&("model".into(), "1.0.0".into()))
			.unwrap()
			.config["modalities"] = json!(["text", "image"]);
		let saved = agent.binding_normalization.as_mut().unwrap();
		saved
			.bindings
			.retain(|b| b.binding.target.id != "aidash.attachment_copy");
		for b in &mut saved.bindings {
			if matches!(
				b.binding.target.id.as_str(),
				"aidash.workspace_read" | "aidash.workspace_observe" | "aidash.workspace_message"
			) {
				b.binding.target.version = "1.0.0".into();
			}
		}
		let legacy = Reader::from_entry(&agent, "aidash://local", &definitions);
		assert!(!legacy.reads("image/png", None));
		assert!(!legacy.reads("application/pdf", None));
	}
}
