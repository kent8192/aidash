//! Playbook publication and Recall at the application layer (#1499).
//!
//! The fixtures are synthetic: one Agent the publisher has listed, one it has
//! not, and documents that break one publication check each.
use super::*;
use crate::marketplace::installations::tests::{Fixture, published};
use crate::ports::marketplace::{PlaybookRecallScope, PublishedPlaybook, RecalledDuty};
use aidash_domain::{
	marketplace::definitions::reference,
	marketplace::{Dependency, Version},
	registry::{Entry, Package},
};
use async_trait::async_trait;
use chrono::TimeZone as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const NODE: &str = "aidash://node";

// ---------------------------------------------------------------- documents

fn agent_seat(id: &str, reference: &str) -> Value {
	json!({"id": id, "kind": "agent", "ref": reference, "why": format!("{id} does the work.")})
}

fn open_seat(id: &str, kind: &str, description: &str) -> Value {
	json!({
		"id": id,
		"kind": kind,
		"description": description,
		"why": format!("{id} is filled from the Tenant's approved definitions.")
	})
}

/// A team of one seat, with no Thread.
fn solo(seat: Value) -> Value {
	let id = seat["id"].as_str().expect("a seat id").to_owned();
	json!({
		"participants": [seat],
		"threads": [],
		"entry_points": [id],
		"exit_points": [id],
		"why_entry_exit": "The seat receives the request and returns the result."
	})
}

/// A team whose seats pass work down a chain. A chain expands to one Thread
/// per adjacent pair, so the document must write each of them.
fn chain(seats: Vec<Value>, order: &[&str]) -> Value {
	// A person receives only questions and approvals, so an edge into a person
	// seat is not part of the expansion.
	let person = |id: &str| {
		seats
			.iter()
			.any(|seat| seat["id"] == id && seat["kind"] == "person")
	};
	let threads: Vec<Value> = order
		.windows(2)
		.map(|pair| {
			let pass = if person(pair[1]) {
				json!([])
			} else {
				json!([[pair[0], pair[1]]])
			};
			json!({
				"id": format!("handoff-{}-{}", pair[0], pair[1]),
				"participants": pair,
				"writers": pair,
				"ask": [],
				"pass": pass,
				"why": "Work is passed along the chain."
			})
		})
		.collect();
	json!({
		"participants": seats,
		"threads": threads,
		"entry_points": [order[0]],
		"exit_points": [order[order.len() - 1]],
		"why_entry_exit": "Work enters at the first seat and leaves after the last."
	})
}

fn one_task(seats: Vec<Value>, order: &[&str]) -> Value {
	json!({
		"description": "Use for turning scanned book PDFs into Skills.",
		"tasks": [{
			"id": "write",
			"deliverable": "One Skill per book.",
			"completion_criteria": "Every book in the input has a Skill folder that passes the check.",
			"topology": chain(seats, order)
		}]
	})
}

/// A Playbook of one Task whose team is one seat with no Thread.
fn solo_task(seat: Value) -> Value {
	json!({
		"description": "Use for turning scanned book PDFs into Skills.",
		"tasks": [{
			"id": "write",
			"deliverable": "One Skill per book.",
			"completion_criteria": "Every book has a Skill folder that passes the check.",
			"topology": solo(seat)
		}]
	})
}

fn two_tasks() -> Value {
	json!({
		"description": "Use for turning scanned book PDFs into Skills.",
		"tasks": [
			{
				"id": "write",
				"deliverable": "One Skill per book.",
				"completion_criteria": "Every book has a Skill folder that passes the check.",
				"topology": solo(agent_seat("writer", "book-skill-writer"))
			},
			{
				"id": "themes",
				"deliverable": "One Skill per theme.",
				"completion_criteria": "Each theme Skill cites at least two book Skills.",
				"dependencies": [
					{"producer": "write", "result": "book-skills", "confirmed_by": "conductor"}
				],
				"topology": solo(agent_seat("theme-writer", "theme-skill-writer"))
			}
		]
	})
}

/// The document a Playbook entry holds, kept as a `Value` so a test can break
/// exactly one rule of it.
fn document(scope: &mut Fixture, value: Value) -> Entry {
	let entry: Entry = serde_json::from_value(json!({
		"id": "books-to-skills",
		"version": "1.0.0",
		"kind": aidash_domain::playbook::KIND,
		"name": {"en": "Books to Skills"},
		"description": {"en": "Turns scanned books into Skills."},
		"config": value
	}))
	.expect("a Playbook entry");
	scope.entries.insert(entry.id.clone(), entry.clone());
	entry
}

fn agent(scope: &mut Fixture, id: &str, version: &str) -> Entry {
	let entry: Entry = serde_json::from_value(json!({
		"id": id,
		"version": version,
		"kind": "agent",
		"name": {"en": id},
		"description": {"en": "A fixture agent."},
		"config": {"model": null, "exposure":{"version":"deferred@1"},"instructions": "Fixture instructions."}
	}))
	.expect("an Agent entry");
	scope.entries.insert(entry.id.clone(), entry.clone());
	entry
}

/// List `entry` in the publisher's Marketplace, as its own publication would.
fn list(scope: &mut Fixture, entry: &Entry, package_id: &str) -> Version {
	let package = Package {
		entity: entry.clone(),
		author: "Fixture".into(),
		permissions: vec![],
		dependencies: vec![],
		secrets: vec![],
	};
	let manifest_source = serde_json::to_string(&package).expect("a package serializes");
	let version = Version {
		key: package_id.into(),
		repository: NODE.into(),
		owner_tenant: "owner".into(),
		package_id: package_id.into(),
		version: entry.version.clone(),
		kind: entry.kind.clone(),
		publisher: "publisher".into(),
		source: reference(entry),
		digest: format!("sha256:{:x}", Sha256::digest(manifest_source.as_bytes())),
		manifest_source,
		dependencies: vec![],
		lineage: Default::default(),
	};
	scope.audiences.insert(
		version.key.clone(),
		aidash_domain::marketplace::publication::initial_audience(&version),
	);
	scope.versions.insert(version.key.clone(), version.clone());
	version
}

fn digest(entry: &Entry) -> String {
	document_digest(&entry.config)
}

async fn prepare_confirmed(scope: &mut Fixture, entry: &Entry) -> Result<(Entry, Vec<Dependency>)> {
	prepare(
		scope,
		entry,
		Some(&digest(entry)),
		Confirmation::Required,
		NODE,
	)
	.await
}

/// The violations of an error that must be a document refusal.
fn violations(error: Error) -> Vec<Value> {
	let Error::InvalidDocument(violations) = error else {
		panic!("expected a document refusal, got {error:?}");
	};
	serde_json::to_value(violations)
		.unwrap_or_else(|_| panic!("violations do not serialize"))
		.as_array()
		.cloned()
		.unwrap_or_else(|| panic!("no violations"))
}

fn has(violations: &[Value], code: &str, path: &str) {
	assert!(
		violations
			.iter()
			.any(|violation| violation["code"] == code && violation["path"] == path),
		"expected {code} at {path}, got {violations:#?}"
	);
}

// ------------------------------------------------------- the six checks

#[tokio::test]
async fn a_dependency_on_an_unknown_task_or_a_cycle_is_refused() {
	// Check 3: dependencies name existing Tasks and form no cycle.
	let mut scope = published();
	let mut value = two_tasks();
	value["tasks"][1]["dependencies"] = json!([
		{"producer": "missing", "result": "book-skills", "confirmed_by": "conductor"}
	]);
	let entry = document(&mut scope, value);
	let error = prepare_confirmed(&mut scope, &entry).await.unwrap_err();
	has(
		&violations(error),
		"unknown_task_producer",
		"/tasks/themes/dependencies/0/producer",
	);

	let mut scope = published();
	let mut value = two_tasks();
	value["tasks"][0]["dependencies"] = json!([
		{"producer": "themes", "result": "themes", "confirmed_by": "conductor"}
	]);
	let entry = document(&mut scope, value);
	let error = prepare_confirmed(&mut scope, &entry).await.unwrap_err();
	assert!(
		violations(error)
			.iter()
			.any(|violation| violation["code"] == "task_dependency_cycle"),
		"the cycle is refused"
	);
}

// --------------------------------------------------------- dependencies

#[tokio::test]
async fn a_listed_seat_agent_is_a_dependency_at_the_publishers_version() {
	// Arrange: the seats name no version; the publisher has 1.2.3 of each
	// Agent and has listed both.
	let mut scope = published();
	let writer = agent(&mut scope, "book-skill-writer", "1.2.3");
	list(&mut scope, &writer, "writer-package");
	let theme = agent(&mut scope, "theme-skill-writer", "1.2.3");
	list(&mut scope, &theme, "theme-package");
	let entry = document(&mut scope, two_tasks());
	// Act
	let (_, graph) = prepare_confirmed(&mut scope, &entry)
		.await
		.expect("the Playbook is publishable");
	// Assert: the package records the exact version, not the seat's blank one.
	let writer = dependency(&graph, "book-skill-writer");
	assert_eq!(writer.reference.version, "1.2.3");
	assert_eq!(writer.kind, "agent");
	assert_eq!(writer.package.as_deref(), Some("writer-package"));
	assert_eq!(
		dependency(&graph, "theme-skill-writer").reference.version,
		"1.2.3"
	);
}

fn dependency<'a>(graph: &'a [Dependency], id: &str) -> &'a Dependency {
	graph
		.iter()
		.find(|dependency| dependency.reference.id == id)
		.unwrap_or_else(|| {
			panic!(
				"{id} is a dependency: {:?}",
				graph
					.iter()
					.map(|dependency| &dependency.reference)
					.collect::<Vec<_>>()
			)
		})
}

// -------------------------------------------------------------- digests

#[tokio::test]
async fn a_digest_that_does_not_match_the_document_is_refused() {
	// A Playbook of Built-in Agents needs no dependency, so only the digest
	// stands between it and its package.
	let mut scope = published();
	let value = solo_task(agent_seat("writer", "aidash.writer-translator@1.0.0"));
	let entry = document(&mut scope, value);
	// The publisher saw another document than the one that would publish.
	let error = prepare(
		&mut scope,
		&entry,
		Some("sha256:not-the-document"),
		Confirmation::Required,
		NODE,
	)
	.await
	.unwrap_err();
	assert!(
		matches!(&error, Error::Invalid(text) if text.contains("changed since it was shown")),
		"{error:?}"
	);
	// No confirmation at all is refused too.
	let error = prepare(&mut scope, &entry, None, Confirmation::Required, NODE)
		.await
		.unwrap_err();
	assert!(
		matches!(&error, Error::Invalid(text) if text.contains("digest of the document")),
		"{error:?}"
	);
	// The digest the preview shows is the one that publishes.
	let shown = document_digest(&entry.config);
	prepare(
		&mut scope,
		&entry,
		Some(&shown),
		Confirmation::Required,
		NODE,
	)
	.await
	.expect("the document the publisher was shown publishes");
}

// ------------------------------------------------------------- installation

// ---------------------------------------------------------------- recall

#[derive(Default)]
struct Recalls {
	published: BTreeMap<String, PublishedPlaybook>,
	/// Each Registry reference and the published version it resolves to.
	versions: BTreeMap<(String, String), (String, String)>,
	recalls: BTreeMap<(String, String), PlaybookRecall>,
	duties: Vec<RecalledDuty>,
	/// What each noticed Duty's Requester reads: `(requester, reason)`.
	notices: BTreeMap<uuid::Uuid, (String, String)>,
}

impl Recalls {
	fn published(&mut self, key: &str, package: &str, version: &str, reference: EntityRef) {
		self.versions.insert(
			(reference.id.clone(), reference.version.clone()),
			(package.to_owned(), version.to_owned()),
		);
		self.published.insert(
			key.to_owned(),
			PublishedPlaybook {
				package_id: package.to_owned(),
				version: version.to_owned(),
				reference,
			},
		);
	}
}

#[async_trait]
impl PlaybookRecallScope for Recalls {
	async fn published_playbook(&mut self, key: &str) -> Result<Option<PublishedPlaybook>> {
		Ok(self.published.get(key).cloned())
	}
	async fn recall_of(&mut self, reference: &EntityRef) -> Result<Option<PlaybookRecall>> {
		let Some((package, version)) = self
			.versions
			.get(&(reference.id.clone(), reference.version.clone()))
		else {
			return Ok(None);
		};
		Ok(self
			.recalls
			.get(&(package.clone(), version.clone()))
			.cloned())
	}
	async fn record_recall(
		&mut self,
		recall: &PlaybookRecall,
		recalled_by: &str,
	) -> Result<(PlaybookRecall, bool)> {
		let key = (recall.package_id.clone(), recall.version.clone());
		if let Some(stored) = self.recalls.get(&key) {
			return Ok((stored.clone(), false));
		}
		self.recalls.insert(key, recall.clone());
		let _ = recalled_by;
		Ok((recall.clone(), true))
	}
	async fn duties_starting(&mut self, recall: &PlaybookRecall) -> Result<Vec<RecalledDuty>> {
		Ok(self
			.duties
			.iter()
			.filter(|duty| {
				self.versions
					.get(&(duty.reference.id.clone(), duty.reference.version.clone()))
					.is_some_and(|(package, version)| {
						package == &recall.package_id && version == &recall.version
					})
			})
			.cloned()
			.collect())
	}
	async fn notice_recall(&mut self, duty: &RecalledDuty, recall: &PlaybookRecall) -> Result<()> {
		self.notices
			.insert(duty.id, (duty.requester.clone(), recall.reason.clone()));
		Ok(())
	}
}

fn reference_of(id: &str, version: &str) -> EntityRef {
	EntityRef {
		id: id.into(),
		version: version.into(),
	}
}

fn now() -> chrono::DateTime<chrono::Utc> {
	chrono::Utc.with_ymd_and_hms(2026, 12, 11, 9, 0, 0).unwrap()
}

#[tokio::test]
async fn a_recalled_version_is_unusable_and_its_duty_requester_reads_the_notice() {
	// Arrange: one Duty that starts new Tasks with the version.
	let duty = uuid::Uuid::nil();
	let reference = reference_of("books-to-skills", "1.0.0");
	let mut scope = Recalls::default();
	scope.published("key-1", "books-to-skills", "1.0.0", reference.clone());
	scope.duties.push(RecalledDuty {
		id: duty,
		tenant: "acme".into(),
		requester: "alice".into(),
		reference: reference.clone(),
	});
	playbook_usable(&mut scope, &reference)
		.await
		.expect("an unrecalled version is usable");
	// Act
	let recall = recall(
		&mut scope,
		"key-1",
		"The Skill format changed.",
		"root",
		now(),
	)
	.await
	.expect("a Deployment Administrator may recall it");
	// Assert: the version is refused, another version is not, and the Duty's
	// Requester has the notice.
	assert_eq!(recall.package_id, "books-to-skills");
	assert_eq!(recall.version, "1.0.0");
	assert_eq!(recall.reason, "The Skill format changed.");
	let error = playbook_usable(&mut scope, &reference).await.unwrap_err();
	assert!(
		matches!(&error, Error::Invalid(text) if text.starts_with("PLAYBOOK_RECALLED")),
		"{error:?}"
	);
	assert!(
		playbook_usable(&mut scope, &reference_of("books-to-skills", "1.1.0"))
			.await
			.is_ok()
	);
	assert_eq!(
		scope.notices[&duty],
		("alice".to_owned(), "The Skill format changed.".to_owned())
	);
}

// ------------------------------------------------------------------- types

#[tokio::test]
async fn playbook_publication_pins_each_seat_and_refuses_unlisted_or_missing_versions() {
	let mut scope = published();
	let old = agent(&mut scope, "writer", "1.0.0");
	scope.entries.insert("old-writer".into(), old.clone());
	list(&mut scope, &old, "writer-one");
	let new = agent(&mut scope, "writer", "2.0.0");
	let entry = document(
		&mut scope,
		one_task(
			vec![
				agent_seat("fixed", "writer@1.0.0"),
				agent_seat("latest", "writer"),
			],
			&["fixed", "latest"],
		),
	);
	let error = prepare(&mut scope, &entry, None, Confirmation::Preview, NODE)
		.await
		.unwrap_err();
	has(
		&violations(error),
		"missing_agent_dependency",
		"/tasks/write/topology/participants/latest/ref",
	);
	list(&mut scope, &new, "writer-two");
	let (mut frozen, graph) = prepare(&mut scope, &entry, None, Confirmation::Preview, NODE)
		.await
		.unwrap();
	assert_eq!(graph.len(), 2);
	let bindings = graph
		.iter()
		.map(|d| aidash_domain::marketplace::DependencyBinding {
			source: d.reference.clone(),
			target: reference_of(d.package.as_deref().unwrap(), "1.0.0"),
		})
		.collect::<Vec<_>>();
	aidash_domain::marketplace::definitions::rewrite(&mut frozen, &bindings, NODE).unwrap();
	let seats = &frozen.config["tasks"][0]["topology"]["participants"];
	assert_eq!(seats[0]["ref"], "writer-one@1.0.0");
	assert_eq!(seats[1]["ref"], "writer-two@1.0.0");
	let mut broken = entry;
	for seat in broken.config["tasks"][0]["topology"]["participants"]
		.as_array_mut()
		.unwrap()
	{
		seat["ref"] = json!("writer@3.0.0");
	}
	let error = prepare(&mut scope, &broken, None, Confirmation::Preview, NODE)
		.await
		.unwrap_err();
	let errors = violations(error);
	for id in ["fixed", "latest"] {
		has(
			&errors,
			"missing_agent_dependency",
			&format!("/tasks/write/topology/participants/{id}/ref"),
		);
	}
}

#[tokio::test]
async fn installing_just_the_playbook_stages_the_listed_writer_once_before_the_parent() {
	use crate::marketplace::installations::{
		install,
		tests::{input, validation},
	};
	let mut scope = published();
	let nested = agent(&mut scope, "nested", "1.0.0");
	let bridge: Entry = serde_json::from_value(json!({
		"id":"bridge","version":"1.0.0","kind":"tool","name":{"en":"Bridge"},
		"description":{"en":"Ask the nested writer."},
		"config":{"registry_deployment":NODE,"provider":"integration.agent@1",
			"operation":"invoke","default_alias":"delegate","tier":"integration",
			"transport":{"transport":"agent","node_id":NODE,"agent":reference(&nested)}}
	}))
	.unwrap();
	scope.entries.insert(bridge.id.clone(), bridge.clone());
	let mut writer = agent(&mut scope, "writer", "1.0.0");
	writer.config["bindings"] = json!([{"kind":"tool","target":{
		"registry_deployment":NODE,"id":"bridge","version":"1.0.0"},"narrow":{}}]);
	scope.entries.insert(writer.id.clone(), writer.clone());
	for dependency in [&nested, &bridge, &writer] {
		let graph =
			crate::marketplace::definitions::publication_graph(&mut scope, dependency, &[], NODE)
				.await
				.unwrap();
		let package = list(
			&mut scope,
			dependency,
			&format!("{}-package", dependency.id),
		);
		scope.versions.get_mut(&package.key).unwrap().dependencies = graph;
	}
	let entry = document(&mut scope, solo_task(agent_seat("write", "writer@1.0.0")));
	let (frozen, dependencies) = prepare(&mut scope, &entry, None, Confirmation::Preview, NODE)
		.await
		.unwrap();
	let mut book = list(&mut scope, &frozen, "book-package");
	book.dependencies = dependencies;
	scope.versions.insert(book.key.clone(), book.clone());
	// The receiving Tenant has its own Node defaults but none of the
	// publisher's definitions. Resolving the Agent loads its built-in bindings.
	scope.entries.clear();
	for entry in crate::test_support::builtin_entries(NODE) {
		scope.entries.entry(entry.id.clone()).or_insert(entry);
	}
	assert!(!scope.entries.contains_key(&writer.id));
	let mut command = input(&scope);
	command.digest = book.digest.clone();
	let result = install(&mut scope, &validation(), &book.key, &command, NODE)
		.await
		.unwrap();
	let installed = scope
		.revisions
		.values()
		.find(|rev| rev.source.source.id == "writer")
		.unwrap();
	let copy = |id: &str| {
		&scope
			.revisions
			.values()
			.find(|rev| rev.source.source.id == id)
			.unwrap()
			.entry
	};
	assert_eq!(
		installed.entry.config["bindings"][0]["target"]["id"],
		copy("bridge").id
	);
	assert_eq!(
		copy("bridge").config["transport"]["agent"],
		json!(reference(copy("nested")))
	);
	let expected = format!("{}@{}", installed.entry.id, installed.entry.version);
	assert_eq!(
		result.entry.config["tasks"][0]["topology"]["participants"][0]["ref"],
		expected
	);
	assert!(
		scope
			.installations
			.values()
			.all(|i| i.active_revision.is_none())
	);
	// Even the exact installed target cannot be submitted as a binding
	// for an indirect edge. Only the host maps the frozen package tree.
	let mut indirect = command.clone();
	indirect.idempotency_key = uuid::Uuid::new_v4();
	indirect
		.bindings
		.push(aidash_domain::marketplace::DependencyBinding {
			source: reference(&nested),
			target: reference(copy("nested")),
		});
	assert!(matches!(
		install(&mut scope, &validation(), &book.key, &indirect, NODE).await,
		Err(Error::ForbiddenBecause(_))
	));
	let replay = install(&mut scope, &validation(), &book.key, &command, NODE)
		.await
		.unwrap();
	assert_eq!(replay.entry, result.entry);
	assert_eq!(scope.revisions.len(), 4);
	assert_eq!(scope.allocation, 4);
}
