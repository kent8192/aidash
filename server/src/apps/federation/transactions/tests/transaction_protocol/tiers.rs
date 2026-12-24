use super::*;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::test_root;

#[rstest::rstest]
#[tokio::test]
async fn independent_database_tiers_converge_after_partial_partition(
	#[values(3, 16)] count: usize,
	#[values(false, true)] abort: bool,
	#[future(awt)]
	#[from(tier_nodes)]
	#[with(count)]
	tier_nodes: Vec<Node>,
) {
	let mut nodes = tier_nodes;
	let mut threads = Vec::new();
	for node in &mut nodes {
		node.join().await;
		let scope = common::tenant_scope(&node.f.store, "acme").await;
		threads.push(
			node.f
				.store
				.create_thread(&scope, "alice", "Atomic tier")
				.await
				.unwrap()
				.id,
		);
	}
	// The first Node coordinates, so it and each other Node register one another.
	for index in 1..count {
		common::register_pair(
			(&nodes[0].f, &nodes[0].application, "acme"),
			(&nodes[index].f, &nodes[index].application, "acme"),
		)
		.await;
	}
	for repetition in 0..3 {
		let manifest:Manifest=serde_json::from_value(json!({"id":Uuid::new_v4(),"coordinator":nodes[0].address,
            "isolation":"serializable","deadline":Utc::now()+Duration::minutes(5),
            "participants":nodes.iter().zip(&threads).map(|(node,thread)|json!({"node_id":node.address,
                "mutations":[{"kind":"thread_title","thread_id":thread,"expected_revision":if abort {0}else{repetition},"title":"Committed"}]})).collect::<Vec<_>>() })).unwrap();
		test_root(async |outside| coordinator::submit(outside, &nodes[0].f, &manifest).await)
			.await
			.unwrap();
		steps(&nodes[0], manifest.id, count * 2).await;
		if abort {
			test_root(async |outside| coordinator::abort(outside, &nodes[0].f, manifest.id).await)
				.await
				.unwrap();
		} else {
			steps(&nodes[0], manifest.id, 1).await;
		}
		nodes[1].stop().await;
		steps(&nodes[0], manifest.id, 2).await;
		for (node, thread) in nodes.iter().zip(&threads).skip(2) {
			assert_eq!(node.get(&format!("/api/threads/{thread}")).await.0, 503);
		}
		assert!(
			!aidash_server::database::test_root(async |outside| coordinator::status(
				outside,
				&nodes[0].f,
				manifest.id
			)
			.await)
			.await
			.unwrap()
			.complete
		);
		nodes[1].restart().await;
		let restored = std::time::Instant::now();
		for _ in 0..count * 4 + 5 {
			if aidash_server::database::test_root(async |outside| {
				coordinator::advance(outside, &nodes[0].f, manifest.id).await
			})
			.await
			.unwrap()
			.complete
			{
				break;
			}
		}
		assert!(restored.elapsed() < std::time::Duration::from_secs(180));
		let result = aidash_server::database::test_root(async |outside| {
			coordinator::status(outside, &nodes[0].f, manifest.id).await
		})
		.await
		.unwrap();
		assert!(result.complete, "{result:?}");
		assert_eq!(
			result.decision.as_deref(),
			Some(if abort { "ABORT" } else { "COMMIT" })
		);
		for (node, thread) in nodes.iter().zip(&threads) {
			assert_eq!(
				aidash_server::database::test_root(async |outside| node
					.f
					.store
					.thread(outside, &TEST_FIXTURE, *thread)
					.await)
				.await
				.unwrap()
				.revision,
				if abort { 0 } else { repetition + 1 }
			);
			assert_eq!(node.get(&format!("/api/threads/{thread}")).await.0, 200);
		}
	}
	for node in nodes {
		node.cleanup().await;
	}
}

#[fixture]
fn tier_group(
	#[default(0)] _offset: usize,
	#[from(common::isolated_test_environment)] _environment: EnvironmentFuture,
	#[from(node)]
	#[with(&format!("tier-{_offset:02}"),_environment.clone())]
	a: BoxFuture<'static, Node>,
	#[from(node)]
	#[with(&format!("tier-{:02}",_offset+1),_environment.clone())]
	b: BoxFuture<'static, Node>,
	#[from(node)]
	#[with(&format!("tier-{:02}",_offset+2),_environment.clone())]
	c: BoxFuture<'static, Node>,
	#[from(node)]
	#[with(&format!("tier-{:02}",_offset+3),_environment.clone())]
	d: BoxFuture<'static, Node>,
) -> Vec<BoxFuture<'static, Node>> {
	vec![a, b, c, d]
}
#[fixture]
async fn tier_nodes(
	#[default(3)] count: usize,
	#[from(common::isolated_test_environment)] _environment: EnvironmentFuture,
	#[from(tier_group)]
	#[with(0,_environment.clone())]
	a: Vec<BoxFuture<'static, Node>>,
	#[from(tier_group)]
	#[with(4,_environment.clone())]
	b: Vec<BoxFuture<'static, Node>>,
	#[from(tier_group)]
	#[with(8,_environment.clone())]
	c: Vec<BoxFuture<'static, Node>>,
	#[from(tier_group)]
	#[with(12,_environment.clone())]
	d: Vec<BoxFuture<'static, Node>>,
) -> Vec<Node> {
	let mut nodes = Vec::new();
	for node in a.into_iter().chain(b).chain(c).chain(d).take(count) {
		nodes.push(node.await);
	}
	nodes
}
