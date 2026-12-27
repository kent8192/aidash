use super::*;
use crate::ports::federation::inbound::ReceivingKeys;
use aidash_capability::federation::rollover::{RolloverClaims, mint_transition};
use aidash_capability::{
	InMemorySigner,
	federation::{FederationClaims, body_digest},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	identity::peer_mapping::Mapping,
	nodes::{
		DeploymentId, DeploymentKeyId, NodeName,
		registration::{NodeRegistration, PinnedKey},
	},
};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;
use secrecy::ExposeSecret;
use std::sync::Mutex;

const OWN: &str = "aidash://receiver";
const OTHER: &str = "aidash://sender";
const NOW: u64 = 100_000;

fn node(name: &str) -> NodeName {
	NodeName::parse(name).unwrap()
}

fn address(deployment: &str, name: &str) -> NodeAddress {
	NodeAddress::parse(&format!("{deployment}/{name}")).unwrap()
}

fn tenant(name: &str) -> TenantName {
	TenantName::new(name).unwrap()
}

// Node names are `<adjective>-<noun>-<8 characters>`.
const RECEIVING: &str = "calm-heron-aaaaaaaa";
const SIBLING: &str = "calm-heron-bbbbbbbb";
const NEIGHBOUR: &str = "brave-otter-cccccccc";
const SENDING: &str = "brave-otter-dddddddd";
const TENANT: &str = "calm-heron-t1t1t1t1";
const NEIGHBOURS: &str = "brave-otter-t2t2t2t2";

fn signer(seed: u8) -> InMemorySigner {
	let provisional = InMemorySigner::new("kid".into(), [seed; 32]);
	InMemorySigner::new(key_id(&provisional).to_string(), [seed; 32])
}

fn key_id(signer: &InMemorySigner) -> DeploymentKeyId {
	DeploymentKeyId::of_public_key(&signer.public_key().to_bytes())
}

/// `(tenant, receiver, sending deployment, jti, expires_at)` of a recorded token.
type RecordedToken = (TenantName, NodeName, DeploymentId, Uuid, u64);

struct World {
	own: DeploymentId,
	nodes: Vec<(NodeName, TenantName)>,
	deleted: Vec<TenantName>,
	registrations: Vec<NodeRegistration>,
	mappings: Vec<Mapping>,
	may_use: bool,
	enabled: bool,
	key: bool,
	trust: Mutex<Vec<(ReceivingKeyOwner, ReceivingKeys)>>,
	cas_conflict: bool,
	asked: Mutex<Vec<&'static str>>,
	/// Each token seen.
	recorded: Mutex<Vec<RecordedToken>>,
	record_fails: bool,
}

impl World {
	fn new() -> Self {
		Self {
			own: DeploymentId::parse(OWN).unwrap(),
			nodes: vec![
				(node(RECEIVING), tenant(TENANT)),
				(node(SIBLING), tenant(TENANT)),
				(node(NEIGHBOUR), tenant(NEIGHBOURS)),
			],
			deleted: vec![],
			registrations: vec![],
			mappings: vec![],
			may_use: true,
			enabled: true,
			key: true,
			trust: Mutex::new(vec![]),
			cas_conflict: false,
			asked: Mutex::new(vec![]),
			recorded: Mutex::new(vec![]),
			record_fails: false,
		}
	}

	fn register(&mut self, sender: NodeAddress, counterpart: Counterpart, enabled: bool) {
		if let Counterpart::OtherDeployment { key, .. } = &counterpart {
			self.trust.get_mut().unwrap().push((
				ReceivingKeyOwner::Registration {
					tenant: tenant(TENANT),
					node: node(RECEIVING),
					source_node: sender.clone(),
				},
				ReceivingKeys {
					keys: super::super::registrations::trusted_keys(key).unwrap(),
					keys_revision: 1,
				},
			));
		}
		self.registrations.push(NodeRegistration {
			tenant: tenant(TENANT),
			node: node(RECEIVING),
			source_node: sender,
			counterpart,
			dashboard_origin: None,
			atomic_transactions: false,
			enabled,
			revision: 1,
			actor: "test".into(),
			created_at: Utc::now(),
			updated_at: Utc::now(),
			tool_request: Default::default(),
			tool_allowance: Default::default(),
			tool_block: Default::default(),
		});
	}

	fn map(&mut self, sender: NodeAddress, subject: &str, enabled: bool) {
		self.mappings.push(Mapping {
			node: node(RECEIVING),
			source_node: sender,
			source_subject: subject.into(),
			tenant: TENANT.into(),
			credential_id: Uuid::from_u128(7),
			enabled,
			revision: 1,
			actor: "test".into(),
			updated_at: Utc::now(),
		});
	}
}

#[async_trait]
impl InboundRepository for World {
	fn deployment(&self) -> &DeploymentId {
		&self.own
	}
	fn federation_enabled(&self) -> bool {
		self.enabled
	}
	fn holds_key(&self) -> bool {
		self.key
	}
	fn now(&self) -> u64 {
		NOW
	}
	async fn node_tenant(
		&self,
		_outside: &mut crate::OutsideTx,
		name: &NodeName,
	) -> Result<Option<TenantName>> {
		self.asked.lock().unwrap().push("node_tenant");
		Ok(self
			.nodes
			.iter()
			.find(|(held, _)| held == name)
			.map(|(_, tenant)| tenant.clone()))
	}
	async fn tenant_live(
		&self,
		_outside: &mut crate::OutsideTx,
		tenant: &TenantName,
	) -> Result<bool> {
		Ok(!self.deleted.contains(tenant))
	}
	async fn node_live(
		&self,
		_outside: &mut crate::OutsideTx,
		tenant: &TenantName,
		node: &NodeName,
	) -> Result<bool> {
		Ok(self.nodes.contains(&(node.clone(), tenant.clone())) && !self.deleted.contains(tenant))
	}
	async fn closed_node_request(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &TenantName,
		_: &NodeAddress,
		_: &NodeAddress,
		_: &str,
		_: &RequestDigest<'_>,
	) -> Result<bool> {
		// This authority fixture has no durable transaction participants.
		Ok(false)
	}
	async fn registration(
		&self,
		_outside: &mut crate::OutsideTx,
		tenant: &TenantName,
		receiver: &NodeName,
		sender: &NodeAddress,
	) -> Result<Option<NodeRegistration>> {
		self.asked.lock().unwrap().push("registration");
		Ok(self
			.registrations
			.iter()
			.find(|row| {
				row.tenant == *tenant && row.node == *receiver && row.source_node == *sender
			})
			.cloned())
	}
	async fn mapping(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &TenantName,
		receiver: &NodeName,
		sender: &NodeAddress,
		subject: &str,
	) -> Result<Option<Mapping>> {
		self.asked.lock().unwrap().push("mapping");
		Ok(self
			.mappings
			.iter()
			.find(|row| {
				row.node == *receiver && row.source_node == *sender && row.source_subject == subject
			})
			.cloned())
	}
	async fn subject_may_use(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &TenantName,
		_: &NodeName,
		_: &str,
	) -> Result<bool> {
		self.asked.lock().unwrap().push("policy");
		Ok(self.may_use)
	}
	async fn receiving_keys(
		&self,
		_outside: &mut crate::OutsideTx,
		owner: &ReceivingKeyOwner,
	) -> Result<Option<ReceivingKeys>> {
		Ok(self
			.trust
			.lock()
			.unwrap()
			.iter()
			.find(|(held, _)| held == owner)
			.map(|(_, keys)| keys.clone()))
	}
	async fn record_token(
		&self,
		_outside: &mut crate::OutsideTx,
		tenant: &TenantName,
		receiver: &NodeName,
		sender: &DeploymentId,
		jti: Uuid,
		expires_at: u64,
	) -> Result<bool> {
		if self.record_fails {
			return Err(Error::Internal("the jti store is down".into()));
		}
		let mut recorded = self.recorded.lock().unwrap();
		if recorded
			.iter()
			.any(|(t, n, d, j, _)| t == tenant && n == receiver && d == sender && *j == jti)
		{
			return Ok(false);
		}
		recorded.push((
			tenant.clone(),
			receiver.clone(),
			sender.clone(),
			jti,
			expires_at,
		));
		Ok(true)
	}
	async fn advance_recovery_keys(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &ReceivingKeyOwner,
		_: i64,
		_: i64,
		_: &aidash_domain::nodes::keys::TrustedDeploymentKeys,
		_: &str,
		_: &RequestDigest<'_>,
	) -> Result<bool> {
		// This World has no durable journal; real recovery is owned by HTTP/PG.
		Ok(false)
	}

	async fn advance_keys(
		&self,
		_outside: &mut crate::OutsideTx,
		owner: &ReceivingKeyOwner,
		expected_keys_revision: i64,
		expected_authorization_revision: i64,
		keys: &aidash_domain::nodes::keys::TrustedDeploymentKeys,
	) -> Result<bool> {
		let authorization = match owner {
			ReceivingKeyOwner::Registration {
				tenant,
				node,
				source_node,
			} => self
				.registrations
				.iter()
				.find(|row| {
					&row.tenant == tenant && &row.node == node && &row.source_node == source_node
				})
				.filter(|row| row.enabled)
				.map(|row| row.revision),
		};
		if self.cas_conflict || authorization != Some(expected_authorization_revision) {
			return Ok(false);
		}
		let mut trust = self.trust.lock().unwrap();
		let Some((_, stored)) = trust.iter_mut().find(|(held, _)| held == owner) else {
			return Ok(false);
		};
		if stored.keys_revision != expected_keys_revision || stored.keys.quarantined {
			return Ok(false);
		}
		stored.keys = keys.clone();
		stored.keys_revision += 1;
		Ok(true)
	}
}

fn digest() -> RequestDigest<'static> {
	RequestDigest {
		method: "POST",
		path: "/scoped/discover",
		body: b"{}",
	}
}

fn local(sender: NodeAddress, subject: &str) -> Inbound {
	Inbound {
		receiver: address(OWN, RECEIVING),
		sender,
		subject: subject.into(),
		proof: Proof::InProcess,
	}
}

async fn token(
	signer: &InMemorySigner,
	sender: &NodeAddress,
	subject: &str,
	change: impl FnOnce(&mut FederationClaims),
) -> Inbound {
	let mut claims = FederationClaims {
		iss: OTHER.into(),
		sub: sender.to_string(),
		aud: address(OWN, RECEIVING).to_string(),
		subject: subject.into(),
		iat: NOW,
		exp: NOW + 60,
		jti: Uuid::new_v4(),
		kid: key_id(signer).as_str().into(),
		protocol: CURRENT.into(),
		method: "POST".into(),
		path: "/scoped/discover".into(),
		body: body_digest(b"{}"),
		transition: None,
	};
	change(&mut claims);
	let signing = InMemorySigner::new(key_id(signer).as_str().into(), seed_of(signer));
	let raw = claims
		.mint(&signing)
		.await
		.unwrap()
		.expose_secret()
		.to_owned();
	Inbound {
		receiver: address(OWN, RECEIVING),
		sender: sender.clone(),
		subject: subject.into(),
		proof: Proof::Token(raw),
	}
}

fn seed_of(signer: &InMemorySigner) -> [u8; 32] {
	// The test signers are built from one repeated byte.
	let public = signer.public_key().to_bytes();
	[1, 2, 3, 4, 5, 6, 7, 8]
		.into_iter()
		.map(|seed| (seed, InMemorySigner::new("k".into(), [seed; 32])))
		.find(|(_, candidate)| candidate.public_key().to_bytes() == public)
		.map(|(seed, _)| [seed; 32])
		.expect("a test signer")
}

fn remote(world: &mut World, signer: &InMemorySigner) -> NodeAddress {
	let sender = address(OTHER, SENDING);
	world.register(
		sender.clone(),
		Counterpart::OtherDeployment {
			endpoint: "https://sender.example.com".into(),
			key: PinnedKey {
				key_id: key_id(signer),
				public_key_pem: signer.public_key_pem(),
			},
		},
		true,
	);
	sender
}

#[tokio::test]
async fn a_request_for_a_node_of_another_deployment_is_refused() {
	let world = World::new();
	let mut inbound = local(address(OWN, NEIGHBOUR), "alice");
	inbound.receiver = address("aidash://elsewhere", RECEIVING);
	assert!(matches!(
		crate::OutsideTx::test_root(
			async |outside| accept(outside, inbound, &digest(), &world).await
		)
		.await,
		Err(Error::Unauthorized)
	));
}

#[tokio::test]
async fn an_unknown_receiving_node_and_a_deleted_tenant_look_alike() {
	let mut world = World::new();
	let mut unknown = local(address(OWN, NEIGHBOUR), "alice");
	unknown.receiver = address(OWN, "calm-heron-zzzzzzzz");
	assert!(matches!(
		crate::OutsideTx::test_root(
			async |outside| accept(outside, unknown, &digest(), &world).await
		)
		.await,
		Err(Error::Unauthorized)
	));
	world.deleted.push(tenant(TENANT));
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| accept(
			outside,
			local(address(OWN, NEIGHBOUR), "alice"),
			&digest(),
			&world
		)
		.await)
		.await,
		Err(Error::Unauthorized)
	));
}

#[tokio::test]
async fn a_deleted_sending_tenant_is_refused_inside_the_deployment() {
	let mut world = World::new();
	let sender = address(OWN, NEIGHBOUR);
	world.register(sender.clone(), Counterpart::SameDeployment, true);
	world.deleted.push(tenant(NEIGHBOURS));
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| accept(
			outside,
			local(sender, ""),
			&digest(),
			&world
		)
		.await)
		.await,
		Err(Error::Unauthorized)
	));
}

#[tokio::test]
async fn a_token_never_comes_from_this_deployment_and_a_process_never_speaks_for_another() {
	let mut world = World::new();
	let signer = signer(1);
	let sender = remote(&mut world, &signer);
	let from_here = token(&signer, &address(OWN, NEIGHBOUR), "alice", |_| {}).await;
	assert!(matches!(
		crate::OutsideTx::test_root(
			async |outside| accept(outside, from_here, &digest(), &world).await
		)
		.await,
		Err(Error::Unauthorized)
	));
	let mut other = local(sender, "alice");
	other.proof = Proof::InProcess;
	assert!(matches!(
			crate::OutsideTx::test_root(
				async |outside|
		accept(outside,other, &digest(), &world).await
			)
			.await,
		Err(Error::Unauthorized)
	));
}

#[tokio::test]
async fn another_tenant_inside_the_deployment_needs_a_registration_and_a_mapping() {
	let mut world = World::new();
	let sender = address(OWN, NEIGHBOUR);
	let unregistered = crate::OutsideTx::test_root(async |outside| {
		accept(outside, local(sender.clone(), "alice"), &digest(), &world).await
	})
	.await;
	assert!(
		matches!(unregistered, Err(Error::Unauthorized)),
		"{unregistered:?}"
	);

	world.register(sender.clone(), Counterpart::SameDeployment, true);
	let unmapped = crate::OutsideTx::test_root(async |outside| {
		accept(outside, local(sender.clone(), "alice"), &digest(), &world).await
	})
	.await;
	assert!(
		matches!(
			unmapped,
			Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
		),
		"{unmapped:?}"
	);

	world.map(sender.clone(), "alice", false);
	let disabled = crate::OutsideTx::test_root(async |outside| {
		accept(outside, local(sender.clone(), "alice"), &digest(), &world).await
	})
	.await;
	assert!(
		matches!(
			disabled,
			Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
		),
		"{disabled:?}"
	);

	world.mappings.clear();
	world.map(sender.clone(), "alice", true);
	let admitted = crate::OutsideTx::test_root(async |outside| {
		accept(outside, local(sender.clone(), "alice"), &digest(), &world).await
	})
	.await
	.unwrap();
	assert_eq!(
		admitted,
		Admitted {
			tenant: tenant(TENANT),
			receiver: address(OWN, RECEIVING),
			sender: sender.clone(),
			acting: Acting::Mapped {
				credential_id: Uuid::from_u128(7),
				subject: "alice".into()
			},
		}
	);
	assert_eq!(admitted.subject(), Some("alice"));
	let node = crate::OutsideTx::test_root(async |outside| {
		accept(outside, local(sender.clone(), ""), &digest(), &world).await
	})
	.await
	.unwrap();
	assert_eq!(node.acting, Acting::Node);
	assert_eq!(node.subject(), None);
	world.registrations[0].enabled = false;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| accept(
			outside,
			local(sender, "alice"),
			&digest(),
			&world
		)
		.await)
		.await,
		Err(Error::Unauthorized)
	));
}

#[tokio::test]
async fn within_a_tenant_the_policy_decides_and_nothing_is_registered() {
	let mut world = World::new();
	let sender = address(OWN, SIBLING);
	let admitted = crate::OutsideTx::test_root(async |outside| {
		accept(outside, local(sender.clone(), "alice"), &digest(), &world).await
	})
	.await
	.unwrap();
	assert_eq!(
		admitted.acting,
		Acting::SameTenant {
			subject: "alice".into()
		}
	);
	assert!(
		!world.asked.lock().unwrap().contains(&"registration"),
		"no registration is read within a Tenant"
	);
	assert!(
		!world.asked.lock().unwrap().contains(&"mapping"),
		"no Peer Mapping is read within a Tenant"
	);
	assert_eq!(
		crate::OutsideTx::test_root(async |outside| accept(
			outside,
			local(sender.clone(), ""),
			&digest(),
			&world
		)
		.await)
		.await
		.unwrap()
		.acting,
		Acting::Node
	);
	world.may_use = false;
	assert!(matches!(
		crate::OutsideTx::test_root(async |outside| accept(
			outside,
			local(sender, "alice"),
			&digest(),
			&world
		)
		.await)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
}

#[tokio::test]
async fn a_token_signed_with_the_pinned_key_for_this_request_is_admitted() {
	let mut world = World::new();
	let signer = signer(1);
	let sender = remote(&mut world, &signer);
	world.map(sender.clone(), "alice", true);
	let admitted = crate::OutsideTx::test_root(async |outside| {
		accept(
			outside,
			token(&signer, &sender, "alice", |_| {}).await,
			&digest(),
			&world,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(admitted.sender, sender);
	assert_eq!(
		admitted.acting,
		Acting::Mapped {
			credential_id: Uuid::from_u128(7),
			subject: "alice".into()
		}
	);
	let node = crate::OutsideTx::test_root(async |outside| {
		accept(
			outside,
			token(&signer, &sender, "", |_| {}).await,
			&digest(),
			&world,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(node.acting, Acting::Node);
}

#[tokio::test]
async fn every_way_a_token_can_be_wrong_answers_unauthorized() {
	let mut world = World::new();
	let signer = signer(1);
	let sender = remote(&mut world, &signer);
	world.map(sender.clone(), "alice", true);
	let other = self::signer(2);
	let wrong_body = RequestDigest {
		body: b"{\"search\":{}}",
		..digest()
	};
	let wrong_path = RequestDigest {
		path: "/scoped/execution/inspect",
		..digest()
	};
	let cases: Vec<(&str, Inbound, RequestDigest<'_>)> = vec![
		(
			"another key",
			token(&other, &sender, "alice", |_| {}).await,
			digest(),
		),
		(
			"another body",
			token(&signer, &sender, "alice", |_| {}).await,
			wrong_body,
		),
		(
			"another path",
			token(&signer, &sender, "alice", |_| {}).await,
			wrong_path,
		),
		(
			"expired",
			token(&signer, &sender, "alice", |claims| {
				claims.iat = NOW - 120;
				claims.exp = NOW - 60;
			})
			.await,
			digest(),
		),
		(
			"issued by another Deployment",
			token(&signer, &sender, "alice", |claims| {
				claims.iss = "aidash://stranger".into()
			})
			.await,
			digest(),
		),
		(
			"another receiver",
			token(&signer, &sender, "alice", |claims| {
				claims.aud = address(OWN, SIBLING).to_string()
			})
			.await,
			digest(),
		),
		(
			"another subject",
			token(&signer, &sender, "alice", |claims| {
				claims.subject = "mallory".into()
			})
			.await,
			digest(),
		),
	];
	for (name, inbound, request) in cases {
		let result = crate::OutsideTx::test_root(async |outside| {
			accept(outside, inbound, &request, &world).await
		})
		.await;
		assert!(
			matches!(result, Err(Error::Unauthorized)),
			"{name}: {result:?}"
		);
	}
}

#[tokio::test]
async fn the_switch_and_the_key_gate_every_token() {
	let signer = signer(1);
	for (enabled, key) in [(false, true), (true, false)] {
		let mut world = World::new();
		let sender = remote(&mut world, &signer);
		world.map(sender.clone(), "alice", true);
		world.enabled = enabled;
		world.key = key;
		let result = crate::OutsideTx::test_root(async |outside| {
			accept(
				outside,
				token(&signer, &sender, "alice", |_| {}).await,
				&digest(),
				&world,
			)
			.await
		})
		.await;
		assert!(
			matches!(result, Err(Error::Unauthorized)),
			"{enabled} {key}: {result:?}"
		);
	}
	let mut world = World::new();
	let sender = remote(&mut world, &signer);
	world.enabled = false;
	let local_only = address(OWN, NEIGHBOUR);
	world.register(local_only.clone(), Counterpart::SameDeployment, true);
	world.map(local_only.clone(), "alice", true);
	assert!(
		crate::OutsideTx::test_root(async |outside| accept(
			outside,
			local(local_only, "alice"),
			&digest(),
			&world
		)
		.await)
		.await
		.is_ok(),
		"exchange inside the Deployment needs neither the switch nor a key"
	);
	let _ = sender;
}

#[tokio::test]
async fn an_unregistered_sender_and_a_missing_mapping_differ_only_after_the_signature() {
	let mut world = World::new();
	let signer = signer(1);
	let sender = address(OTHER, SENDING);
	let unregistered = crate::OutsideTx::test_root(async |outside| {
		accept(
			outside,
			token(&signer, &sender, "alice", |_| {}).await,
			&digest(),
			&world,
		)
		.await
	})
	.await;
	assert!(matches!(unregistered, Err(Error::Unauthorized)));
	let _ = remote(&mut world, &signer);
	let unmapped = crate::OutsideTx::test_root(async |outside| {
		accept(
			outside,
			token(&signer, &sender, "alice", |_| {}).await,
			&digest(),
			&world,
		)
		.await
	})
	.await;
	assert!(matches!(
		unmapped,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	));
}

// Owner-boundary regression: a valid successor request must reach admission
// without looking up the public endpoint; capability owns proof cryptography.
#[tokio::test]
async fn a_successor_request_advances_receiving_trust_without_discovery() {
	let predecessor = signer(1);
	let successor = signer(2);
	let mut world = World::new();
	let sender = remote(&mut world, &predecessor);
	// Different values detect accidentally binding CAS to the wrong revision.
	world.registrations[0].revision = 3;
	world.trust.get_mut().unwrap()[0].1.keys_revision = 7;
	let transition = transition(&predecessor, &successor).await;
	let admitted = crate::OutsideTx::test_root(async |outside| {
		accept(
			outside,
			token(&successor, &sender, "", |claims| {
				claims.transition = Some(transition);
			})
			.await,
			&digest(),
			&world,
		)
		.await
	})
	.await;
	assert!(admitted.is_ok(), "{admitted:?}");
	let stored = world.trust.lock().unwrap()[0].1.clone();
	assert_eq!(stored.keys.current.key_id, key_id(&successor));
	assert_eq!(stored.keys_revision, 8);
	assert_eq!(world.registrations[0].revision, 3);
	let retry = crate::OutsideTx::test_root(async |outside| {
		accept(
			outside,
			token(&successor, &sender, "", |_| {}).await,
			&digest(),
			&world,
		)
		.await
	})
	.await;
	assert!(retry.is_ok(), "{retry:?}");
	assert_eq!(world.trust.lock().unwrap()[0].1.keys_revision, 8);
}

async fn transition(predecessor: &InMemorySigner, successor: &InMemorySigner) -> String {
	mint_transition(
		&RolloverClaims {
			deployment: OTHER.into(),
			predecessor_kid: key_id(predecessor).to_string(),
			successor_kid: key_id(successor).to_string(),
			successor_public_key: URL_SAFE_NO_PAD.encode(successor.public_key().to_bytes()),
			published_at: NOW - 86_400,
			activates_at: NOW,
			retires_at: NOW + 604_800,
		},
		predecessor,
	)
	.await
	.unwrap()
}

// This owns orchestration, not proof cryptography or PostgreSQL CAS semantics:
// persisting before full owner/subject admission or ignoring CAS false is a bug.
#[tokio::test]
async fn rejected_successor_requests_never_replace_receiving_trust() {
	let predecessor = signer(1);
	let successor = signer(2);
	let transition = transition(&predecessor, &successor).await;
	for refusal in [
		"binding",
		"audience",
		"mapping",
		"quarantine",
		"cas_conflict",
	] {
		let mut world = World::new();
		let sender = remote(&mut world, &predecessor);
		if refusal == "quarantine" {
			world.trust.get_mut().unwrap()[0].1.keys.quarantine();
		}
		world.cas_conflict = refusal == "cas_conflict";
		let before = world.trust.lock().unwrap()[0].1.clone();
		let subject = if refusal == "mapping" { "alice" } else { "" };
		let inbound = token(&successor, &sender, subject, |claims| {
			claims.transition = Some(transition.clone());
			if refusal == "binding" {
				claims.path = "/wrong".into();
			}
			if refusal == "audience" {
				claims.aud = address(OWN, SIBLING).to_string();
			}
		})
		.await;
		let result = crate::OutsideTx::test_root(async |outside| {
			accept(outside, inbound, &digest(), &world).await
		})
		.await;
		if refusal == "mapping" {
			assert!(
				matches!(
					result,
					Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
				),
				"{refusal}: {result:?}"
			);
		} else {
			assert!(
				matches!(result, Err(Error::Unauthorized)),
				"{refusal}: {result:?}"
			);
		}
		assert_eq!(world.trust.lock().unwrap()[0].1, before, "{refusal}");
	}
}

#[tokio::test]
async fn a_token_is_recorded_until_thirty_seconds_after_it_expires() {
	let mut world = World::new();
	let signer = signer(1);
	let sender = remote(&mut world, &signer);
	world.map(sender.clone(), "alice", true);
	let inbound = token(&signer, &sender, "alice", |claims| {
		claims.jti = Uuid::from_u128(42);
	})
	.await;
	crate::OutsideTx::test_root(async |outside| accept(outside, inbound, &digest(), &world).await)
		.await
		.unwrap();
	assert_eq!(
		*world.recorded.lock().unwrap(),
		vec![(
			tenant(TENANT),
			node(RECEIVING),
			DeploymentId::parse(OTHER).unwrap(),
			Uuid::from_u128(42),
			NOW + 60 + TOKEN_RECORD_GRACE_SECS,
		)]
	);
}

#[tokio::test]
async fn a_token_seen_before_is_refused_with_the_uniform_unauthorized() {
	let mut world = World::new();
	let signer = signer(1);
	let sender = remote(&mut world, &signer);
	world.map(sender.clone(), "alice", true);
	let inbound = token(&signer, &sender, "alice", |_| {}).await;
	crate::OutsideTx::test_root(async |outside| {
		accept(outside, inbound.clone(), &digest(), &world).await
	})
	.await
	.unwrap();
	let replay = crate::OutsideTx::test_root(async |outside| {
		accept(outside, inbound, &digest(), &world).await
	})
	.await;
	assert!(matches!(replay, Err(Error::Unauthorized)), "{replay:?}");
	// A new token for the same request carries a new `jti`.
	crate::OutsideTx::test_root(async |outside| {
		accept(
			outside,
			token(&signer, &sender, "alice", |_| {}).await,
			&digest(),
			&world,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(world.recorded.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_token_whose_jti_cannot_be_recorded_is_refused() {
	let mut world = World::new();
	let signer = signer(1);
	let sender = remote(&mut world, &signer);
	world.map(sender.clone(), "alice", true);
	world.record_fails = true;
	let result = crate::OutsideTx::test_root(async |outside| {
		accept(
			outside,
			token(&signer, &sender, "alice", |_| {}).await,
			&digest(),
			&world,
		)
		.await
	})
	.await;
	assert!(matches!(result, Err(Error::Internal(_))), "{result:?}");
	assert!(world.recorded.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_request_refused_for_another_reason_records_no_jti() {
	let mut world = World::new();
	let signer = signer(1);
	let sender = remote(&mut world, &signer);
	// No Peer Mapping: the signature verifies, then the mapping check refuses.
	let unmapped = crate::OutsideTx::test_root(async |outside| {
		accept(
			outside,
			token(&signer, &sender, "alice", |_| {}).await,
			&digest(),
			&world,
		)
		.await
	})
	.await;
	assert!(
		matches!(
			unmapped,
			Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
		),
		"{unmapped:?}"
	);
	// A token for another audience fails its claims binding before any record.
	let wrong_audience = crate::OutsideTx::test_root(async |outside| {
		accept(
			outside,
			token(&signer, &sender, "alice", |claims| {
				claims.aud = address(OWN, SIBLING).to_string();
			})
			.await,
			&digest(),
			&world,
		)
		.await
	})
	.await;
	assert!(matches!(wrong_audience, Err(Error::Unauthorized)));
	assert!(world.recorded.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_process_inside_the_deployment_records_no_jti() {
	let mut world = World::new();
	let sender = address(OWN, NEIGHBOUR);
	world.register(sender.clone(), Counterpart::SameDeployment, true);
	world.map(sender.clone(), "alice", true);
	crate::OutsideTx::test_root(async |outside| {
		accept(outside, local(sender, "alice"), &digest(), &world).await
	})
	.await
	.unwrap();
	assert!(world.recorded.lock().unwrap().is_empty());
}
