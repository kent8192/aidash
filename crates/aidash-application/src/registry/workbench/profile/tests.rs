use super::*;
use crate::outside_tx::Within;
use crate::ports::registry::workbench::profile::ProfileDraftScope;
use aidash_domain::ForbiddenReason;
use aidash_domain::registry::{EntityRef, workbench::Draft};
use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use futures_util::future::BoxFuture;
use rstest::rstest;
use serde_json::{Value, json};
use std::{marker::PhantomData, sync::Mutex};
use uuid::Uuid;

async fn list(repository: &Repository, query: ProfileQuery) -> Result<Vec<ProfileSummary>> {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| super::list(repository, outside, query).await,
	))
	.await
}
#[derive(Default)]
struct State {
	active: bool,
	committed: bool,
	calls: Vec<&'static str>,
	saved: Option<Value>,
}
struct Repository {
	principal: Principal,
	state: Mutex<State>,
	authorized: bool,
	pause: bool,
	revision: i64,
	/// The hosts of the Tenant Secret `key`; none when empty.
	secret_hosts: Vec<String>,
}
impl Repository {
	fn new(principal: Principal) -> Self {
		Self {
			principal,
			state: Mutex::new(State::default()),
			authorized: true,
			pause: false,
			revision: 0,
			secret_hosts: vec![],
		}
	}
}
struct Scope<'a>(&'a Repository);
impl Drop for Scope<'_> {
	fn drop(&mut self) {
		self.0.state.lock().unwrap().active = false;
	}
}
struct Configuration {
	permitted: Vec<&'static str>,
	reads: Mutex<Vec<String>>,
}
impl Configuration {
	fn new() -> Self {
		Self {
			permitted: vec![],
			reads: Mutex::new(vec![]),
		}
	}
}
impl ProfileConfiguration for Configuration {
	fn destination(&self, endpoint: &str) -> Result<aidash_domain::keyless::Destination> {
		self.reads.lock().unwrap().push(endpoint.into());
		let permitted = aidash_domain::keyless::PermittedOrigins::parse(&self.permitted)?;
		Ok(aidash_domain::keyless::destination(endpoint, &permitted)?)
	}
}
fn reference(id: &str) -> EntityRef {
	EntityRef {
		id: id.into(),
		version: "1.0.0".into(),
	}
}
fn subject() -> Principal {
	Principal::Subject {
		tenant: "tenant".into(),
		subject: "reader".into(),
	}
}
fn rule() -> RealToolRule {
	RealToolRule {
		read_only_verified: true,
		tool: reference("tool"),
		endpoint: "https://test.example/rpc".into(),
		allowed_actions: vec!["read".into()],
		allowed_resources: vec!["fixture".into()],
		secret: None,
	}
}
fn tool() -> Entry {
	crate::test_support::http_tool("aidash://local", "tool", "lookup")
}
fn draft_entry() -> Entry {
	let mut entry = crate::test_support::agent("agent");
	entry.config["bindings"] = json!([crate::test_support::binding(
		"tool",
		"aidash://local",
		"tool"
	)]);
	entry
}

fn input() -> ProfileInput {
	ProfileInput {
		expected_revision: 0,
		enabled: true,
		rules: vec![rule()],
	}
}
fn profile(id: &str, enabled: bool, rules: Value) -> TestProfile {
	TestProfile {
		tenant: "tenant".into(),
		id: id.into(),
		revision: 7,
		enabled,
		rules,
		updated_at: Utc.timestamp_opt(100, 0).unwrap(),
	}
}
#[async_trait]
impl ProfileRepository for Repository {
	fn principal(&self) -> Principal {
		self.principal.clone()
	}
	fn with_draft<'o>(
		&'o self,
		_outside: &'o mut OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn ProfileDraftScope,
					Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			{
				let mut s = self.state.lock().unwrap();
				s.active = true;
				s.calls.push("begin");
			}
			let mut scope = Scope(self);
			let result = work(&mut scope, PhantomData).await;
			if result.is_ok() {
				let mut s = self.state.lock().unwrap();
				s.committed = true;
				s.calls.push("commit");
			}
			drop(scope);
			result
		})
	}
	async fn page(
		&self,
		_outside: &mut crate::OutsideTx,
		tenant: &str,
	) -> Result<Vec<TestProfile>> {
		assert_eq!(tenant, "tenant");
		let mut s = self.state.lock().unwrap();
		assert!(!s.active);
		s.calls.push("page");
		assert!(s.committed);
		let mut foreign = rule();
		foreign.tool = reference("other");
		Ok(vec![
			profile("allowed", true, json!([rule()])),
			profile("disabled", false, json!([rule()])),
			profile("foreign", true, json!([foreign.clone()])),
			profile("empty", true, json!([])),
			profile("invalid", true, json!({"malformed":true})),
			profile("partial", true, json!([rule(), foreign])),
		])
	}
	async fn administered(
		&self,
		_outside: &mut crate::OutsideTx,
		tenant: &str,
		_after: Option<&str>,
	) -> Result<Vec<TestProfile>> {
		assert_eq!(tenant, "tenant");
		self.state.lock().unwrap().calls.push("administered");
		if !self.authorized {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		Ok(vec![profile("allowed", true, json!([rule()]))])
	}
	async fn authorize_update(
		&self,
		_outside: &mut crate::OutsideTx,
		tenant: &str,
		id: &str,
	) -> Result<()> {
		assert_eq!((tenant, id), ("tenant", "profile"));
		self.state.lock().unwrap().calls.push("authorize");
		if !self.authorized {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		Ok(())
	}
	async fn tenant_secret_hosts(
		&self,
		_outside: &mut crate::OutsideTx,
		tenant: &str,
		name: &str,
	) -> Result<Option<Vec<String>>> {
		assert_eq!(tenant, "tenant");
		self.state.lock().unwrap().calls.push("secret");
		Ok((name == "key" && !self.secret_hosts.is_empty()).then(|| self.secret_hosts.clone()))
	}
	async fn definition(
		&self,
		_outside: &mut crate::OutsideTx,
		tenant: &str,
		entry: &EntityRef,
	) -> Result<Entry> {
		assert_eq!((tenant, entry), ("tenant", &reference("tool")));
		self.state.lock().unwrap().calls.push("definition");
		Ok(tool())
	}
	async fn save(
		&self,
		_outside: &mut crate::OutsideTx,
		tenant: &str,
		id: &str,
		input: &ProfileInput,
	) -> Result<TestProfile> {
		assert_eq!(tenant, "tenant");
		assert_eq!(id, "profile");
		let mut s = self.state.lock().unwrap();
		s.calls.push("save");
		// The repository decides `workbench.test_profile.update` with the write.
		if !self.authorized {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		if input.expected_revision != self.revision {
			return Err(Error::Conflict("test profile changed".into()));
		}
		let rules = serde_json::to_value(&input.rules)?;
		s.saved = Some(rules.clone());
		let mut row = profile(id, input.enabled, rules);
		row.revision = self.revision + 1;
		Ok(row)
	}
}
#[async_trait]
impl ProfileDraftScope for Scope<'_> {
	async fn bindings(
		&mut self,
		entry: &aidash_domain::registry::Entry,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
		Ok(crate::test_support::resolve(
			"aidash://local",
			entry,
			false,
			vec![tool()],
		))
	}

	async fn draft(&mut self, id: Uuid) -> Result<Draft> {
		assert_eq!(id, Uuid::from_u128(1));
		self.0.state.lock().unwrap().calls.push("draft");
		Ok(Draft {
			id,
			tenant: "tenant".into(),
			owner: "owner".into(),
			revision: 5,
			entry: json!(draft_entry()),
			documents: json!([]),
			release_notes: String::new(),
			source_id: None,
			source_version: None,
			archived: false,
			updated_at: Utc.timestamp_opt(100, 0).unwrap(),
		})
	}
	async fn authorize(&mut self, draft: &Draft, action: &str, shares: bool) -> Result<()> {
		assert_eq!(draft.id, Uuid::from_u128(1));
		assert_eq!(action, "agent_draft.test");
		assert!(shares);
		self.0.state.lock().unwrap().calls.push("authority");
		if self.0.pause {
			std::future::pending::<()>().await;
		}
		if self.0.authorized {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		}
	}
}
#[rstest]
#[tokio::test]
async fn profile_listing_retains_subject_rule_matching() {
	let r = Repository::new(subject());
	let rows = list(
		&r,
		ProfileQuery {
			tenant: Some("tenant".into()),
			draft_id: Some(Uuid::from_u128(1)),
		},
	)
	.await
	.unwrap();
	assert_eq!(
		rows.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
		vec!["allowed"]
	);
	assert_eq!(
		r.state.lock().unwrap().calls,
		vec!["begin", "draft", "authority", "commit", "page"]
	);
	let wire = serde_json::to_value(&rows[0]).unwrap();
	assert_eq!(wire.as_object().unwrap().len(), 3);
	assert_eq!(wire["revision"], 7);
}
#[rstest]
#[tokio::test]
async fn a_deployment_administrator_reads_and_writes_no_test_profile() {
	let r = Repository::new(Principal::DeploymentAdministrator);
	assert!(matches!(
		list(
			&r,
			ProfileQuery {
				tenant: Some("tenant".into()),
				draft_id: None,
			}
		)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed))
	));
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| administered(
			outside,
			&r,
			"tenant".into(),
			None
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed))
	));
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| put(
			outside,
			&r,
			&Configuration::new(),
			"tenant".into(),
			"profile".into(),
			input()
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed))
	));
	assert!(r.state.lock().unwrap().calls.is_empty());
}
#[rstest]
#[case("tenant")]
#[case("missing_draft")]
#[case("authority")]
#[tokio::test]
async fn subject_profiles_are_not_read_without_current_draft_test_authority(#[case] denial: &str) {
	let mut r = Repository::new(subject());
	let mut query = ProfileQuery {
		tenant: Some("tenant".into()),
		draft_id: Some(Uuid::from_u128(1)),
	};
	match denial {
		"tenant" => query.tenant = Some("other".into()),
		"missing_draft" => query.draft_id = None,
		_ => r.authorized = false,
	}
	assert!(list(&r, query).await.is_err());
	let s = r.state.lock().unwrap();
	assert!(!s.active && !s.committed);
	assert!(!s.calls.contains(&"page"));
	if denial != "authority" {
		assert!(s.calls.is_empty());
	}
}
#[tokio::test]
async fn a_subject_writes_no_other_tenants_profile_and_reads_nothing_first() {
	let r = Repository::new(Principal::Subject {
		tenant: "other".into(),
		subject: "admin".into(),
	});
	let config = Configuration::new();
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| put(
			outside,
			&r,
			&config,
			"tenant".into(),
			"profile".into(),
			input()
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert!(r.state.lock().unwrap().calls.is_empty());
	assert!(config.reads.lock().unwrap().is_empty());
}
#[rstest]
#[case(true)]
#[case(false)]
#[tokio::test]
async fn a_subject_writes_its_tenants_profile_under_the_action(#[case] authorized: bool) {
	let mut r = Repository::new(subject());
	r.authorized = authorized;
	let result = crate::OutsideTx::test_root(async |outside| {
		put(
			outside,
			&r,
			&Configuration::new(),
			"tenant".into(),
			"profile".into(),
			input(),
		)
		.await
	})
	.await;
	assert_eq!(result.is_ok(), authorized);
	assert_eq!(r.state.lock().unwrap().saved.is_some(), authorized);
	// A refused caller is refused before any definition is read.
	assert_eq!(
		r.state.lock().unwrap().calls.contains(&"definition"),
		authorized
	);
}
#[rstest]
#[case("duplicate")]
#[case("no_action")]
#[case("no_resource")]
#[case("many_actions")]
#[case("large_resource")]
#[tokio::test]
async fn rule_identity_and_allowlist_bounds_gate_atomic_save(#[case] boundary: &str) {
	let r = Repository::new(subject());
	let config = Configuration::new();
	let mut input = input();
	match boundary {
		"duplicate" => input.rules.push(rule()),
		"no_action" => input.rules[0].allowed_actions.clear(),
		"no_resource" => input.rules[0].allowed_resources.clear(),
		"many_actions" => input.rules[0].allowed_actions = vec!["read".into(); 65],
		_ => input.rules[0].allowed_resources = vec!["a".repeat(201)],
	}
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| put(
			outside,
			&r,
			&config,
			"tenant".into(),
			"profile".into(),
			input
		)
		.await)
		.await,
		Err(Error::Invalid(_))
	));
	let s = r.state.lock().unwrap();
	assert!(!s.calls.contains(&"save"));
	assert!(s.saved.is_none());
}
#[rstest]
#[case(0, true)]
#[case(1, false)]
#[tokio::test]
async fn validated_profiles_forward_the_original_atomic_revision_fence(
	#[case] expected: i64,
	#[case] success: bool,
) {
	let r = Repository::new(subject());
	let config = Configuration::new();
	let mut input = input();
	input.expected_revision = expected;
	let result = crate::OutsideTx::test_root(async |outside| {
		put(
			outside,
			&r,
			&config,
			"tenant".into(),
			"profile".into(),
			input,
		)
		.await
	})
	.await;
	assert_eq!(result.is_ok(), success);
	if success {
		assert_eq!(result.unwrap().revision, 1);
	} else {
		assert!(matches!(result, Err(Error::Conflict(_))));
	}
	assert_eq!(
		config.reads.lock().unwrap().as_slice(),
		["https://test.example/rpc"]
	);
	assert_eq!(r.state.lock().unwrap().saved.is_some(), success);
}
#[rstest]
#[case("insecure")]
#[case("production_endpoint")]
#[case("write_tool")]
#[case("non_http")]
#[case("non_tool")]
#[case("loopback")]
#[case("private_address")]
fn real_rule_preserves_endpoint_and_replay_isolation(#[case] denial: &str) {
	let mut rule = rule();
	let mut tool = tool();
	match denial {
		"insecure" => rule.endpoint = "http://test.example/rpc".into(),
		"production_endpoint" => rule.endpoint = "https://production.example/rpc".into(),
		"write_tool" => rule.read_only_verified = false,
		"non_http" => tool.config = json!({"transport":"native","operation":"read"}),
		"non_tool" => tool.kind = "model".into(),
		"loopback" => rule.endpoint = "https://127.0.0.1/rpc".into(),
		_ => rule.endpoint = "https://10.0.0.7/rpc".into(),
	}
	assert!(validate_real_rule(&Configuration::new(), &rule, &tool).is_err());
}
#[rstest]
#[case("https://test.example/rpc", vec![])]
#[case("http://127.0.0.1:8080/rpc", vec!["http://127.0.0.1:8080"])]
#[case("http://test.lan/rpc", vec!["http://test.lan"])]
fn test_endpoints_are_public_or_at_an_origin_the_deployment_permits(
	#[case] endpoint: &str,
	#[case] permitted: Vec<&'static str>,
) {
	let config = Configuration {
		permitted,
		reads: Mutex::new(vec![]),
	};
	let mut rule = rule();
	rule.endpoint = endpoint.into();
	validate_real_rule(&config, &rule, &tool()).unwrap();
	assert_eq!(config.reads.lock().unwrap().as_slice(), [endpoint]);
}
#[rstest]
#[tokio::test]
async fn cancelling_current_draft_authority_releases_the_uncommitted_scope() {
	let mut r = Repository::new(subject());
	r.pause = true;
	let mut future = Box::pin(list(
		&r,
		ProfileQuery {
			tenant: None,
			draft_id: Some(Uuid::from_u128(1)),
		},
	));
	assert!(futures_util::poll!(&mut future).is_pending());
	assert!(r.state.lock().unwrap().active);
	drop(future);
	let s = r.state.lock().unwrap();
	assert!(!s.active && !s.committed);
	assert!(!s.calls.contains(&"page"));
}
#[rstest]
#[case::writer(subject(), true, true)]
#[case::without_the_action(subject(), false, false)]
#[case::another_tenant(Principal::Subject { tenant: "other".into(), subject: "admin".into() }, true, false)]
#[tokio::test]
async fn profile_writers_read_their_tenants_profiles_with_rules(
	#[case] principal: Principal,
	#[case] authorized: bool,
	#[case] reads: bool,
) {
	let mut r = Repository::new(principal);
	r.authorized = authorized;
	let result = crate::OutsideTx::test_root(async |outside| {
		administered(outside, &r, "tenant".into(), None).await
	})
	.await;
	assert_eq!(result.is_ok(), reads);
	if reads {
		assert_eq!(result.unwrap()[0].rules, json!([rule()]));
	}
}

#[rstest]
#[case::recorded_host(&["test.example"], true)]
#[case::other_host(&["production.example"], false)]
#[case::no_such_secret(&[], false)]
#[tokio::test]
async fn a_rule_may_send_a_tenant_secret_only_to_one_of_its_recorded_hosts(
	#[case] hosts: &[&str],
	#[case] accepted: bool,
) {
	let mut r = Repository::new(subject());
	r.secret_hosts = hosts.iter().map(|h| (*h).to_owned()).collect();
	let mut input = input();
	input.rules[0].secret = Some("key".into());
	let result = crate::OutsideTx::test_root(async |outside| {
		put(
			outside,
			&r,
			&Configuration::new(),
			"tenant".into(),
			"profile".into(),
			input,
		)
		.await
	})
	.await;
	assert_eq!(result.is_ok(), accepted, "{result:?}");
	assert_eq!(r.state.lock().unwrap().saved.is_some(), accepted);
	if accepted {
		assert_eq!(
			r.state.lock().unwrap().saved.as_ref().unwrap()[0]["secret"],
			"key"
		);
	}
}
