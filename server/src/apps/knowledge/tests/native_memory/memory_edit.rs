//! A real Run, Tool dispatch and authenticated HumanRequest answer in one Cell.
use super::*;
use aidash_server::{
	authorization::{
		execution::Step,
		interaction,
		models::{AuthorizationRunRead, TenantExecutionSettings},
		states::AuthorizationRunReadResourceKind,
	},
	database::native,
	tool::ToolContext,
};
use serde_json::Value;

#[rstest]
#[tokio::test]
async fn memory_amend_confirmation_and_source_boundary(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	runtime_controls: RuntimeControls,
) {
	let database = database.await;
	let (f, run, identity) = memory_run(&database, bounds, runtime_controls).await;
	let step = Step::begin(&f, &run).await.unwrap();
	let ctx = ToolContext {
		home: step.home(f.clone()),
		store: f.store.clone(),
		run: run.clone(),
		scope: aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
	};
	step.commit().await.unwrap();
	let tools = aidash_server::tool::builtins();
	let tool = &tools["memory_amend"];
	let create = json!({"scope":"tenant","path":"deploy.md","operation":"create","expected_revision":0,"section_id":"release","content":"Run checks","reason":"standing request","idempotency_key":"create"});
	assert_eq!(
		tool.invoke(&ctx, create.clone(), "create").await.unwrap()["revision"],
		1
	);
	let append = json!({"scope":"tenant","path":"deploy.md","operation":"append_amendment","expected_revision":1,"content":"Retain logs","reason":"audit","idempotency_key":"append"});
	let result = tool.invoke(&ctx, append.clone(), "append").await.unwrap();
	assert_eq!(result["revision"], 2);
	let retry = tool.invoke(&ctx, append.clone(), "retry").await.unwrap();
	assert_eq!(retry["revision"], 2);
	assert_eq!(retry["replayed"], true);
	let mut stale = append;
	stale["idempotency_key"] = json!("stale");
	let conflict = tool.invoke(&ctx, stale, "stale").await.unwrap();
	assert_eq!(conflict["error"]["kind"], "revision_conflict");
	assert_eq!(conflict["error"]["current_revision"], 2);

	let mut proposal = json!({"scope":"tenant","path":"deploy.md","operation":"propose_verification","expected_revision":2,"section_id":"release","reason":"team policy","idempotency_key":"confirm","applicability":"production"});
	let confirm = async |edit: Value| {
		let key = edit["idempotency_key"].as_str().unwrap().to_owned();
		let pending = tool.invoke(&ctx, edit, &key).await.unwrap();
		let id: Uuid = serde_json::from_value(pending["human_request_id"].clone()).unwrap();
		let answer = interaction::answer(&f, &identity, id, json!({"approved":true}))
			.await
			.unwrap();
		assert_eq!(answer.answered_by.as_deref(), Some("alice"));
		assert!(answer.prompt.contains("deploy.md") && answer.prompt.contains("Run checks"));
	};
	// Declining a pending proposal leaves the same revision open for editing.
	let mut declined = proposal.clone();
	declined["idempotency_key"] = json!("decline");
	let pending = tool
		.invoke(&ctx, declined.clone(), "decline")
		.await
		.unwrap();
	assert_eq!(
		pending,
		tool.invoke(&ctx, declined, "retry-decline").await.unwrap()
	);
	let id = serde_json::from_value(pending["human_request_id"].clone()).unwrap();
	interaction::answer(&f, &identity, id, json!({"approved":false}))
		.await
		.unwrap();

	let mut outdated = proposal.clone();
	outdated["idempotency_key"] = json!("outdated");
	let pending = tool.invoke(&ctx, outdated, "outdated").await.unwrap();
	let stale_id = serde_json::from_value(pending["human_request_id"].clone()).unwrap();
	confirm(proposal.clone()).await;
	let stale = interaction::answer(&f, &identity, stale_id, json!({"approved":true}))
		.await
		.unwrap_err();
	assert!(stale.to_string().contains("Memory changed"), "{stale}");
	assert_eq!(
		tool.invoke(&ctx, proposal.clone(), "repeat").await.unwrap()["revision"],
		3
	);
	let mut tx = f.store.pool.begin(&ctx.scope).await.unwrap();
	let rows = native::query(
		&Query::select()
			.columns(
				[
					"exact_wording",
					"applicability",
					"confirmed_by",
					"inherited_provenance",
				]
				.map(Alias::new),
			)
			.from(Alias::new("memory_amendments"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await
	.unwrap();
	assert_eq!(rows.len(), 1);
	assert_eq!(
		rows[0].try_get::<String>("exact_wording").unwrap(),
		"Run checks"
	);
	assert_eq!(
		rows[0].try_get::<String>("applicability").unwrap(),
		"production"
	);
	assert_eq!(rows[0].try_get::<String>("confirmed_by").unwrap(), "alice");
	assert!(
		!rows[0]
			.try_get::<Value>("inherited_provenance")
			.unwrap()
			.as_array()
			.unwrap()
			.is_empty()
	);
	let versions: Vec<i64> = native::query_scalar(
		&Query::select()
			.column(Alias::new("revision"))
			.from(Alias::new("memory_document_versions"))
			.order_by(Alias::new("revision"), reinhardt::query::Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await
	.unwrap();
	assert_eq!(versions, [1, 2, 3]);
	tx.commit().await.unwrap();

	let mut replace = create.clone();
	replace["operation"] = json!("replace_section");
	replace["content"] = json!("Skip checks");
	replace["expected_revision"] = json!(3);
	replace["idempotency_key"] = json!("replace");
	let refused = tool
		.invoke(&ctx, replace.clone(), "replace")
		.await
		.unwrap_err();
	assert!(refused.to_string().contains("human confirmation"));
	proposal["proposal"] = json!("modify");
	proposal["content"] = json!("Run checks twice");
	proposal["expected_revision"] = json!(3);
	proposal["idempotency_key"] = json!("modify");
	confirm(proposal.clone()).await;
	proposal["proposal"] = json!("clear");
	proposal["expected_revision"] = json!(4);
	proposal["idempotency_key"] = json!("clear");
	proposal.as_object_mut().unwrap().remove("content");
	proposal.as_object_mut().unwrap().remove("applicability");
	confirm(proposal.clone()).await;
	replace["expected_revision"] = json!(5);
	assert_eq!(
		tool.invoke(&ctx, replace, "after-clear").await.unwrap()["revision"],
		6
	);

	// Wildcard authority still cannot publish what was read in a limited Thread.
	let limited = f
		.store
		.create_thread(&ctx.scope, "alice", "Limited")
		.await
		.unwrap();
	let message = f
		.store
		.message_record(&ctx.scope, limited.id, "other", "Confidential", None)
		.await
		.unwrap();
	f.store
		.pool
		.atomic(&ctx.scope, async |tx| {
			AuthorizationRunRead::objects()
				.create_with_conn(
					tx,
					&AuthorizationRunRead {
						tenant: "acme".into(),
						run_id: run.id,
						thread_id: limited.id,
						resource_kind: AuthorizationRunReadResourceKind::Message,
						resource_id: message.id,
					},
				)
				.await?;
			Ok(())
		})
		.await
		.unwrap();
	let mut next = create.clone();
	next["path"] = json!("other.md");
	for scope in ["node", "tenant"] {
		next["scope"] = json!(scope);
		let err = tool.invoke(&ctx, next.clone(), scope).await.unwrap_err();
		assert!(err.to_string().contains("cannot be published"), "{err}");
	}
	// Human confirmation is not a publication bypass, even on an existing path.
	proposal["proposal"] = json!("promote");
	proposal["expected_revision"] = json!(6);
	proposal["idempotency_key"] = json!("restricted-confirm");
	proposal["applicability"] = json!("production");
	let refused = tool
		.invoke(&ctx, proposal, "restricted-confirm")
		.await
		.unwrap_err();
	assert!(
		refused.to_string().contains("cannot be published"),
		"{refused}"
	);
	next["scope"] = json!("personal");
	assert_eq!(
		tool.invoke(&ctx, next.clone(), "personal").await.unwrap()["revision"],
		1
	);
	f.store
		.pool
		.atomic(&ctx.scope, async |tx| {
			TenantExecutionSettings::objects()
				.create_with_conn(
					tx,
					&TenantExecutionSettings {
						tenant: "acme".into(),
						lease_recovery_limit: 3,
						archived_thread_retention_days: 365,
						topology_max_rounds: 32,
						disabled_preinstalled_tools: Some(json!(["aidash.memory_edit"]).into()),
						task_pod: None,
						revision: 1,
						updated_at: chrono::Utc::now(),
						updated_by: "alice".into(),
					},
				)
				.await?;
			Ok(())
		})
		.await
		.unwrap();
	next["path"] = json!("disabled.md");
	assert!(tool.invoke(&ctx, next, "disabled").await.is_err());
}
