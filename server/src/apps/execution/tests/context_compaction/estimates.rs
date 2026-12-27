//! Only provider-reported tokens populate new Usage Records (ADR 0245).
use super::*;

/// Main Usage Records of one Run: estimator, estimate, byte basis and reported input.
async fn estimates(
	l: &LongRun,
	run: Uuid,
) -> Vec<(Option<String>, Option<i64>, Option<i64>, Option<i64>)> {
	sqlx::query_as(
		"SELECT estimator, estimated_tokens, byte_basis, input_tokens FROM inference_usage \
		 WHERE run_id = $1 AND purpose = 'main' ORDER BY created_at, attempt_id",
	)
	.bind(run)
	.fetch_all(l.f.store.pool.fixture_driver())
	.await
	.unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn the_registry_refuses_an_active_tokenizer_override(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	let l = LongRun::new(runtime, json!({})).await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut model = aidash_server::database::test_root(async |outside| {
		l.f.registry.get(outside, &tenant, "small", "1.0.0").await
	})
	.await
	.unwrap();
	model.version = "1.0.1".into();
	model.config["request_estimator"] = json!({"tokenized": "o200k_base"});
	let (status, body) = common::post(&l.app, &l.token, "/api/registry", json!(model)).await;
	assert_eq!(status, 400, "{body}");
	assert!(body.to_string().contains("request_estimator"), "{body}");
	l.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_keyless_model_records_provider_usage_without_estimates(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	let l = LongRun::new(runtime, json!({})).await;
	let run = l.delegate().await;
	l.reply(json!({"role":"assistant","content":"Finished"}), 120);

	// Act
	l.complete(run.id).await;

	assert_eq!(
		estimates(&l, run.id).await,
		vec![(None, None, None, Some(120))]
	);
	let wire = &l.inferences()[0];
	assert!(wire.get("max_tokens").is_none() && wire.get("max_output_tokens").is_none());
	l.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn silent_keyless_inference_has_no_estimates_no_cap_and_no_synthetic_token_counts(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	let l = LongRun::new(
		runtime,
		json!({"provider_max_output_tokens":null,"compaction_threshold":1}),
	)
	.await;
	let run = l.delegate().await;
	l.raw(json!({"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"Finished"}}]}));
	let done = l.complete(run.id).await;
	let usage = done.context.usage.unwrap();
	assert_eq!((usage.input_tokens, usage.output_tokens), (None, None));
	assert!(done.context.input_anchor.is_none());
	assert_eq!(estimates(&l, run.id).await, vec![(None, None, None, None)]);
	assert_eq!(l.model_calls().len(), 1);
	let wire = &l.inferences()[0];
	assert!(wire.get("max_tokens").is_none() && wire.get("max_output_tokens").is_none());
	l.close().await;
}
