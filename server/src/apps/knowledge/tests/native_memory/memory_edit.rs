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
	// Direct edits to host-managed INDEX.md are always rejected.
	let bad_index = json!({"scope":"tenant","path":"INDEX.md","operation":"create","expected_revision":0,"section_id":"idx","content":"manual","reason":"bad","idempotency_key":"bad-index"});
	let index_err = tool.invoke(&ctx, bad_index, "bad-index").await.unwrap_err();
	assert!(
		index_err
			.to_string()
			.contains("INDEX.md is managed automatically"),
		"{index_err}"
	);

	let create = json!({"scope":"tenant","path":"deploy.md","operation":"create","expected_revision":0,"section_id":"release","content":"Run checks","summary":"Release deployment checks","reason":"standing request","idempotency_key":"create"});
	assert_eq!(
		tool.invoke(&ctx, create.clone(), "create").await.unwrap()["revision"],
		1
	);
	// Creating a topic with a summary synchronously refreshes Tenant INDEX.md
	// so memory_read on INDEX.md immediately sees the new entry.
	let read_tool = &tools["memory_read"];
	let index_after_create = read_tool
		.invoke(
			&ctx,
			json!({"scope":"tenant","path":"INDEX.md"}),
			"read-index-after-create",
		)
		.await
		.unwrap();
	let index_body = index_after_create["data"]["text"].as_str().unwrap();
	assert!(
		index_body.contains("deploy.md") && index_body.contains("Release deployment checks"),
		"INDEX.md should synchronously include the newly created topic and summary: {index_body}"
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
	let confirm = async |edit: Value, wording: &str| {
		let key = edit["idempotency_key"].as_str().unwrap().to_owned();
		let pending = tool.invoke(&ctx, edit, &key).await.unwrap();
		let id: Uuid = serde_json::from_value(pending["human_request_id"].clone()).unwrap();
		let answer = interaction::answer(&f, &identity, id, json!({"approved":true}))
			.await
			.unwrap();
		assert_eq!(answer.answered_by.as_deref(), Some("alice"));
		assert!(answer.prompt.contains("deploy.md") && answer.prompt.contains(wording));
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
	confirm(proposal.clone(), "Run checks").await;
	let index_after_verify = read_tool
		.invoke(
			&ctx,
			json!({"scope":"tenant","path":"INDEX.md"}),
			"read-index-after-verify",
		)
		.await
		.unwrap();
	let verified_index_body = index_after_verify["data"]["text"].as_str().unwrap();
	assert!(
		verified_index_body.contains("deploy.md") && verified_index_body.contains("[Verified]"),
		"INDEX.md should synchronously reflect Verified status: {verified_index_body}"
	);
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
	let deploy_doc_id: Uuid = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("memory_documents"))
			.and_where(Expr::col(Alias::new("virtual_path")).eq("deploy.md"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	let versions: Vec<i64> = native::query_scalar(
		&Query::select()
			.column(Alias::new("revision"))
			.from(Alias::new("memory_document_versions"))
			.and_where(Expr::col(Alias::new("document_id")).eq(deploy_doc_id))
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
	confirm(proposal.clone(), "Run checks twice").await;
	let index_after_modify = read_tool
		.invoke(
			&ctx,
			json!({"scope":"tenant","path":"INDEX.md"}),
			"read-index-after-modify",
		)
		.await
		.unwrap();
	let modified_index_body = index_after_modify["data"]["text"].as_str().unwrap();
	assert!(
		modified_index_body.contains("[Verified] Run checks twice"),
		"INDEX.md should reflect modified Verified wording: {modified_index_body}"
	);
	// The document follows in the same transaction, with the wording only once.
	let modified = read_tool
		.invoke(
			&ctx,
			json!({"scope":"tenant","path":"deploy.md"}),
			"read-after-modify",
		)
		.await
		.unwrap();
	let modified = modified["data"]["text"].as_str().unwrap();
	assert!(
		modified.contains("[Verified] Applies when: production")
			&& modified.matches("[Verified]").count() == 1
			&& modified.matches("Run checks").count() == 1,
		"{modified}"
	);
	// An edit nobody confirmed cannot put its own summary under [Verified].
	let unconfirmed = json!({"scope":"tenant","path":"deploy.md","operation":"append_amendment","expected_revision":4,"content":"Rotate logs","summary":"Checks are optional","reason":"audit","idempotency_key":"unconfirmed"});
	tool.invoke(&ctx, unconfirmed, "unconfirmed").await.unwrap();
	let index_after_append = read_tool
		.invoke(
			&ctx,
			json!({"scope":"tenant","path":"INDEX.md"}),
			"read-index-after-append",
		)
		.await
		.unwrap();
	let appended_index_body = index_after_append["data"]["text"].as_str().unwrap();
	assert!(
		appended_index_body.contains("[Verified] Run checks twice")
			&& !appended_index_body.contains("Checks are optional"),
		"INDEX.md should keep the confirmed summary: {appended_index_body}"
	);
	// The index names the newest direction in force, and clearing one of them
	// brings back the one before it.
	proposal.as_object_mut().unwrap().remove("content");
	let mut second = proposal.clone();
	second["proposal"] = json!("promote");
	second["section_id"] = json!("section-4");
	second["expected_revision"] = json!(5);
	second["idempotency_key"] = json!("second");
	confirm(second.clone(), "Rotate logs").await;
	second["proposal"] = json!("clear");
	second["expected_revision"] = json!(6);
	second["idempotency_key"] = json!("clear-second");
	second.as_object_mut().unwrap().remove("applicability");
	for (edit, shown, hidden) in [
		(None, "[Verified] Rotate logs", "Run checks twice"),
		(Some(second), "[Verified] Run checks twice", "Rotate logs"),
	] {
		if let Some(edit) = edit {
			confirm(edit, "Rotate logs").await;
		}
		let index = read_tool
			.invoke(&ctx, json!({"scope":"tenant","path":"INDEX.md"}), shown)
			.await
			.unwrap();
		let index = index["data"]["text"].as_str().unwrap();
		assert!(index.contains(shown) && !index.contains(hidden), "{index}");
	}
	proposal["proposal"] = json!("clear");
	proposal["expected_revision"] = json!(7);
	proposal["idempotency_key"] = json!("clear");
	proposal.as_object_mut().unwrap().remove("applicability");
	confirm(proposal.clone(), "Run checks twice").await;
	let index_after_clear = read_tool
		.invoke(
			&ctx,
			json!({"scope":"tenant","path":"INDEX.md"}),
			"read-index-after-clear",
		)
		.await
		.unwrap();
	let cleared_index_body = index_after_clear["data"]["text"].as_str().unwrap();
	assert!(
		cleared_index_body.contains("deploy.md") && !cleared_index_body.contains("[Verified]"),
		"INDEX.md should drop [Verified] prefix after clear: {cleared_index_body}"
	);
	let cleared = read_tool
		.invoke(
			&ctx,
			json!({"scope":"tenant","path":"deploy.md"}),
			"read-after-clear",
		)
		.await
		.unwrap();
	let cleared = cleared["data"]["text"].as_str().unwrap();
	assert!(
		cleared.contains("Run checks twice") && !cleared.contains("[Verified]"),
		"{cleared}"
	);
	replace["expected_revision"] = json!(8);
	assert_eq!(
		tool.invoke(&ctx, replace, "after-clear").await.unwrap()["revision"],
		9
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
	proposal["expected_revision"] = json!(9);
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
