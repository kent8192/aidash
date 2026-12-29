//! Collection changes serialize with membership and rule changes under the
//! Workspace lock. Replay always reads the original immutable record versions.
use super::*;
use crate::models::{
	CollectionRecordVersions as Version, CollectionRecords as Row, CollectionRules as Rule,
	CollectionUniqueValues as Unique, Collections as Collection,
};
use aidash_domain::collections::{
	self as domain, ChangeKind, CollectionName, CollectionRule, CollectionRuleKind as Kind,
	FieldPath, FieldValueType, Record, RuleViolation, extract_path, normalize_unique_key,
};
use app::collections::{
	CollectionCreateInput, CollectionRepository, CollectionRuleSetInput, RecordChange,
	RecordQueryInput, RecordWriteInput, RecordWriteOp, RuleKindInput, RuleSetAction,
	WorkspaceCollection, WriteView,
};
use async_trait::async_trait;
use reinhardt::db::orm::Model;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

mod query;

fn metadata(row: &Collection) -> Result<WorkspaceCollection> {
	Ok(WorkspaceCollection {
		workspace_id: row.workspace_id.into(),
		id: row.id,
		slug: CollectionName::parse(&row.slug)?,
		label: row.label.clone(),
		retention_days: row.retention_days,
	})
}

async fn find_live(tx: &mut Tx, ws: WorkspaceId, name: &str) -> Result<Collection> {
	Collection::objects()
		.filter(Collection::field_workspace_id().eq(ws.get()))
		.filter(Collection::field_slug().eq(name.to_owned()))
		.all_with_executor(tx)
		.await?
		.into_iter()
		.find(|r| r.deleted_at.is_none())
		.ok_or_else(|| absent("Collection"))
}

async fn live(tx: &mut Tx, ws: WorkspaceId, name: &str) -> Result<WorkspaceCollection> {
	use crate::database::lock_order::{self, SortedIds};
	let candidate = find_live(tx, ws, name).await?;
	lock_order::lock_rows::<lock_order::Collections, lock_order::Update>(
		tx,
		SortedIds::new([candidate.id]),
	)
	.await?;
	let row = Collection::objects()
		.filter(Collection::field_workspace_id().eq(ws.get()))
		.filter(Collection::field_id().eq(candidate.id))
		.all_with_executor(tx)
		.await?
		.into_iter()
		.find(|r| r.deleted_at.is_none() && r.slug == name)
		.ok_or_else(|| absent("Collection"))?;
	metadata(&row)
}

async fn live_with_optional_target(
	tx: &mut Tx,
	ws: WorkspaceId,
	name: &str,
	target: Option<&str>,
) -> Result<(WorkspaceCollection, Option<WorkspaceCollection>)> {
	use crate::database::lock_order::{self, SortedIds};
	let Some(target_name) = target else {
		return Ok((live(tx, ws, name).await?, None));
	};
	let first = find_live(tx, ws, name).await?;
	let second = find_live(tx, ws, target_name).await?;
	lock_order::lock_rows::<lock_order::Collections, lock_order::Update>(
		tx,
		SortedIds::new([first.id, second.id]),
	)
	.await?;
	let locked = Collection::objects()
		.filter(Collection::field_workspace_id().eq(ws.get()))
		.filter(Collection::field_id().is_in(vec![first.id, second.id]))
		.all_with_executor(tx)
		.await?;
	let row = locked
		.iter()
		.find(|r| r.id == first.id && r.deleted_at.is_none() && r.slug == name)
		.ok_or_else(|| absent("Collection"))?;
	let target_row = locked
		.iter()
		.find(|r| r.id == second.id && r.deleted_at.is_none() && r.slug == target_name)
		.ok_or_else(|| absent("Collection"))?;
	Ok((metadata(row)?, Some(metadata(target_row)?)))
}

async fn rows(tx: &mut Tx, ws: WorkspaceId, collection: Uuid) -> Result<Vec<Row>> {
	Ok(Row::objects()
		.filter(Row::field_workspace_id().eq(ws.get()))
		.filter(Row::field_collection_id().eq(collection))
		.all_with_executor(tx)
		.await?)
}

fn unpack_rule(row: &Rule) -> Result<CollectionRule> {
	let kind = match row.kind.as_str() {
		"unique" => Kind::Unique,
		"required" => Kind::Required,
		"type" => Kind::Type(FieldValueType::parse(
			row.value_type.as_deref().unwrap_or_default(),
		)?),
		"reference" => Kind::Reference {
			target_collection_id: row
				.target_collection_id
				.ok_or_else(|| invalid("missing target"))?,
			target_collection_name: None,
		},
		_ => return Err(invalid("invalid Collection rule")),
	};
	Ok(CollectionRule {
		id: row.id,
		collection_id: row.collection_id,
		field_path: FieldPath::parse(&row.field_path)?,
		kind,
		created_by: row.created_by.clone(),
		created_at: row.created_at,
	})
}

async fn rules(tx: &mut Tx, ws: WorkspaceId, id: Uuid) -> Result<Vec<CollectionRule>> {
	Rule::objects()
		.filter(Rule::field_workspace_id().eq(ws.get()))
		.filter(Rule::field_collection_id().eq(id))
		.all_with_executor(tx)
		.await?
		.iter()
		.map(unpack_rule)
		.collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
	field_path: FieldPath,
	kind: Kind,
}

impl Definition {
	async fn prepare(
		self,
		tx: &mut Tx,
		ws: WorkspaceId,
		id: Uuid,
		by: &str,
		now: DateTime<Utc>,
	) -> Result<Rule> {
		let mut row = Rule {
			id: Uuid::now_v7(),
			workspace_id: ws.get(),
			collection_id: id,
			field_path: self.field_path.into_string(),
			kind: self.kind.as_str().into(),
			value_type: None,
			target_collection_id: None,
			created_by: by.into(),
			created_at: now,
		};
		match self.kind {
			Kind::Type(ty) => row.value_type = Some(ty.to_string()),
			Kind::Reference {
				target_collection_id,
				..
			} => {
				if !Collection::rows(tx, ws.get())
					.await?
					.iter()
					.any(|c| c.id == target_collection_id && c.deleted_at.is_none())
				{
					return Err(absent("reference Collection"));
				}
				row.target_collection_id = Some(target_collection_id);
			}
			_ => {}
		}
		Ok(row)
	}
}

fn view(row: &Collection, rules: &[CollectionRule]) -> Value {
	json!({"id":row.id,"slug":row.slug,"label":row.label,
        "created_at":row.created_at,"rules":rules,"retention_days":row.retention_days})
}

async fn create(
	tx: &mut Tx,
	by: Actor<'_>,
	item: &WorkspaceCollection,
	definitions: Vec<Definition>,
) -> Result<Value> {
	let ws = item.workspace_id;
	let now = crate::lock_workspace(tx, ws).await?;
	let person = Principal::of(by, ws)?.check(tx, ws, now).await?;
	if item.label.trim().is_empty() || item.retention_days.is_some_and(|n| n < 1) {
		return Err(invalid(
			"Collection needs a label and a positive retention period",
		));
	}
	if Collection::rows(tx, ws.get())
		.await?
		.iter()
		.any(|c| c.deleted_at.is_none() && c.slug == item.slug.as_str())
	{
		return Err(Error::Conflict("Collection already exists".into()));
	}
	let row = Collection {
		id: item.id,
		workspace_id: ws.get(),
		slug: item.slug.as_str().into(),
		label: item.label.clone(),
		retention_days: item.retention_days,
		created_by: person.clone(),
		created_at: now,
		updated_at: now,
		deleted_by: None,
		deleted_at: None,
		purge_after: None,
	};
	row.add(tx).await?;
	let mut names = BTreeSet::new();
	let mut rules = Vec::new();
	for definition in definitions {
		let rule = definition.prepare(tx, ws, item.id, &person, now).await?;
		if !names.insert((rule.field_path.clone(), rule.kind.clone())) {
			return Err(invalid("duplicate Collection rule"));
		}
		rules.push(unpack_rule(&rule)?);
		rule.add(tx).await?;
	}
	Ok(view(&row, &rules))
}

async fn validate_existing(
	tx: &mut Tx,
	ws: WorkspaceId,
	id: Uuid,
	rules: &[CollectionRule],
) -> Result<(Vec<RuleViolation>, Vec<Unique>)> {
	let mut violations = vec![];
	let mut index = vec![];
	let mut keys = BTreeSet::new();
	let records = rows(tx, ws, id).await?;
	let mut targets = BTreeSet::new();
	for rule in rules {
		if let Kind::Reference {
			target_collection_id,
			..
		} = rule.kind
		{
			targets.extend(
				rows(tx, ws, target_collection_id)
					.await?
					.into_iter()
					.filter(|r| r.deleted_at.is_none())
					.map(|r| (target_collection_id, r.id)),
			);
		}
	}
	for row in records.iter().filter(|row| row.deleted_at.is_none()) {
		violations.extend(domain::validate_record(&row.data, rules));
		for rule in rules {
			let Some(value) = extract_path(&row.data, &rule.field_path).filter(|v| !v.is_null())
			else {
				continue;
			};
			let problem = match rule.kind {
				Kind::Unique => {
					let normalized_value = normalize_unique_key(value)
						.ok_or_else(|| invalid("invalid unique value"))?;
					if keys.insert((rule.id, normalized_value.clone())) {
						index.push(Unique {
							rule_id: rule.id,
							record_id: row.id,
							workspace_id: ws.get(),
							collection_id: id,
							normalized_value,
						});
						continue;
					}
					"duplicate value"
				}
				Kind::Reference {
					target_collection_id,
					..
				} => {
					if value
						.as_str()
						.and_then(|s| Uuid::parse_str(s).ok())
						.is_none_or(|record| targets.contains(&(target_collection_id, record)))
					{
						continue;
					}
					"missing reference"
				}
				_ => continue,
			};
			violations.push(RuleViolation {
				rule_id: rule.id,
				field_path: rule.field_path.to_string(),
				rule_kind: rule.kind.as_str().into(),
				message: format!("{problem} in record {}", row.id),
			});
		}
	}
	Ok((violations, index))
}

async fn edit_rule(
	tx: &mut Tx,
	ws: WorkspaceId,
	by: Actor<'_>,
	request: &CollectionRuleSetInput,
) -> Result<Vec<RuleViolation>> {
	let now = crate::lock_workspace(tx, ws).await?;
	let person = Principal::of(by, ws)?.check(tx, ws, now).await?;
	let reference_target = if matches!(request.action, RuleSetAction::Add)
		&& matches!(request.rule_kind, Some(RuleKindInput::Reference))
	{
		Some(
			request
				.target_collection
				.as_deref()
				.ok_or_else(|| invalid("missing target"))?,
		)
	} else {
		None
	};
	let (source, locked_target) =
		live_with_optional_target(tx, ws, &request.collection, reference_target).await?;
	let id = source.id;
	let mut existing = rules(tx, ws, id).await?;
	match request.action {
		RuleSetAction::Remove => {
			let row = Rule::rows(tx, ws.get())
				.await?
				.into_iter()
				.find(|r| Some(r.id) == request.rule_id && r.collection_id == id)
				.ok_or_else(|| absent("rule"))?;
			row.remove(tx).await?;
			Ok(vec![])
		}
		RuleSetAction::ListViolations => {
			if let Some(path) = &request.field_path {
				existing.retain(|r| r.field_path.as_str() == path);
			}
			Ok(validate_existing(tx, ws, id, &existing).await?.0)
		}
		RuleSetAction::Add => {
			let kind = match request
				.rule_kind
				.ok_or_else(|| invalid("missing rule kind"))?
			{
				RuleKindInput::Unique => Kind::Unique,
				RuleKindInput::Required => Kind::Required,
				RuleKindInput::Type => Kind::Type(
					request
						.value_type
						.ok_or_else(|| invalid("missing field type"))?,
				),
				RuleKindInput::Reference => {
					let target = reference_target.ok_or_else(|| invalid("missing target"))?;
					let target_item = locked_target.ok_or_else(|| absent("Collection"))?;
					Kind::Reference {
						target_collection_id: target_item.id,
						target_collection_name: Some(target.into()),
					}
				}
			};
			let field_path = FieldPath::parse(request.field_path.as_deref().unwrap_or_default())?;
			if existing
				.iter()
				.any(|r| r.field_path == field_path && r.kind.as_str() == kind.as_str())
			{
				return Err(Error::Conflict("Collection rule already exists".into()));
			}
			let rule = Definition { field_path, kind }
				.prepare(tx, ws, id, &person, now)
				.await?;
			let (errors, index) = validate_existing(tx, ws, id, &[unpack_rule(&rule)?]).await?;
			if errors.is_empty() {
				rule.add(tx).await?;
				for row in index {
					row.add(tx).await?;
				}
			}
			Ok(errors)
		}
	}
}

type History = BTreeMap<(Uuid, i64), Version>;

/// Current records need the initial creator and the latest editor. Keep
/// immutable intermediate versions off the ordinary list and write paths.
async fn snapshots(tx: &mut Tx, ws: WorkspaceId, id: Uuid, rows: &[Row]) -> Result<History> {
	if rows.is_empty() {
		return Ok(History::new());
	}
	let ids = rows.iter().map(|r| r.id).collect::<Vec<_>>();
	let versions = rows
		.iter()
		.map(|r| r.version)
		.chain([1])
		.collect::<BTreeSet<_>>();
	Ok(Version::objects()
		.filter(Version::field_workspace_id().eq(ws.get()))
		.filter(Version::field_collection_id().eq(id))
		.filter(Version::field_record_id().is_in(ids))
		.filter(Version::field_version().is_in(versions))
		.all_with_executor(tx)
		.await?
		.into_iter()
		.map(|v| ((v.record_id, v.version), v))
		.collect())
}

fn record(history: &History, row: &Row) -> Result<Record> {
	let snapshot = history
		.get(&(row.id, row.version))
		.ok_or_else(|| Error::Internal("missing record version".into()))?;
	version_record(history, snapshot)
}

fn version_record(history: &History, v: &Version) -> Result<Record> {
	let first = history
		.get(&(v.record_id, 1))
		.ok_or_else(|| Error::Internal("missing initial version".into()))?;
	let deleted = v.change_kind == "deleted";
	Ok(Record {
		id: v.record_id,
		collection_id: v.collection_id,
		version: v.version,
		data: v.data.clone(),
		created_by: first.changed_by.clone(),
		created_at: first.changed_at,
		updated_by: v.changed_by.clone(),
		updated_at: v.changed_at,
		deleted_at: deleted.then_some(v.changed_at),
		deleted_by: deleted.then(|| v.changed_by.clone()),
	})
}

fn prior(history: &History, v: &Version) -> Result<RecordChange> {
	Ok(RecordChange {
		workspace_id: v.workspace_id.into(),
		record: version_record(history, v)?,
		change_kind: ChangeKind::parse(&v.change_kind)?,
		changed_fields: serde_json::from_value(v.changed_fields.clone())?,
		evidence: serde_json::from_value(v.evidence.clone())?,
		run_id: v.run_id.map(Into::into),
		script_call_id: v.script_call_id,
		request_key: v
			.request_key
			.clone()
			.ok_or_else(|| invalid("missing record key"))?,
		request_sha256: v
			.request_sha256
			.clone()
			.ok_or_else(|| invalid("missing record digest"))?,
	})
}

async fn persist(tx: &mut Tx, change: &RecordChange, rules: &[CollectionRule]) -> Result<()> {
	let r = &change.record;
	let ws = change.workspace_id.get();
	let row = Row {
		id: r.id,
		workspace_id: ws,
		collection_id: r.collection_id,
		version: r.version,
		data: r.data.clone(),
		created_at: r.created_at,
		updated_at: r.updated_at,
		deleted_at: r.deleted_at,
		purge_after: r
			.deleted_at
			.map(|at| at + chrono::Duration::days(domain::RECORD_RESTORE_DAYS)),
	};
	if r.version == 1 {
		row.add(tx).await?;
	} else {
		row.put(tx).await?;
		let obsolete = Unique::objects()
			.filter(Unique::field_workspace_id().eq(ws))
			.filter(Unique::field_collection_id().eq(r.collection_id))
			.filter(Unique::field_record_id().eq(r.id))
			.all_with_executor(tx)
			.await?;
		for key in obsolete {
			key.remove(tx).await?;
		}
	}
	Version {
		record_id: r.id,
		version: r.version,
		workspace_id: ws,
		collection_id: r.collection_id,
		change_kind: change.change_kind.to_string(),
		data: r.data.clone(),
		changed_fields: json!(change.changed_fields),
		evidence: json!(change.evidence),
		changed_by: r.updated_by.clone(),
		run_id: change.run_id.map(Into::into),
		script_call_id: change.script_call_id,
		request_key: Some(change.request_key.clone()),
		request_sha256: Some(change.request_sha256.clone()),
		changed_at: r.updated_at,
	}
	.add(tx)
	.await?;
	if r.deleted_at.is_none() {
		for rule in rules.iter().filter(|r| r.kind == Kind::Unique) {
			if let Some(normalized_value) =
				extract_path(&r.data, &rule.field_path).and_then(normalize_unique_key)
			{
				Unique {
					rule_id: rule.id,
					record_id: r.id,
					workspace_id: ws,
					collection_id: r.collection_id,
					normalized_value,
				}
				.add(tx)
				.await?;
			}
		}
	}
	Ok(())
}

fn addressed(input: &RecordWriteInput) -> (&str, usize, Vec<Uuid>) {
	use RecordWriteInput::*;
	match input {
		Batch {
			collection,
			operations,
			..
		} => (
			collection,
			operations.len(),
			operations
				.iter()
				.filter_map(|op| match op {
					RecordWriteOp::Insert { id, .. } => *id,
					RecordWriteOp::Update { id, .. }
					| RecordWriteOp::Delete { id, .. }
					| RecordWriteOp::Restore { id, .. } => Some(*id),
				})
				.collect(),
		),
		Insert { collection, id, .. } => (collection, 1, id.iter().copied().collect()),
		Update { collection, id, .. }
		| Delete { collection, id, .. }
		| Restore { collection, id, .. } => (collection, 1, vec![*id]),
	}
}

async fn index_dependencies(
	tx: &mut Tx,
	ws: WorkspaceId,
	state: &mut WriteView,
	preview: &[RecordChange],
) -> Result<()> {
	for rule in &state.rules {
		let values = preview
			.iter()
			.filter(|c| c.record.deleted_at.is_none())
			.filter_map(|c| extract_path(&c.record.data, &rule.field_path));
		match rule.kind {
			Kind::Unique => {
				let keys = values
					.filter_map(normalize_unique_key)
					.collect::<BTreeSet<_>>();
				if keys.is_empty() {
					continue;
				}
				let holders = Unique::objects()
					.filter(Unique::field_workspace_id().eq(ws.get()))
					.filter(Unique::field_rule_id().eq(rule.id))
					.filter(Unique::field_normalized_value().is_in(keys))
					.all_with_executor(tx)
					.await?;
				state.unique.extend(
					holders
						.into_iter()
						.map(|r| ((r.rule_id, r.normalized_value), r.record_id)),
				);
			}
			Kind::Reference {
				target_collection_id,
				..
			} => {
				let ids = values
					.filter_map(Value::as_str)
					.filter_map(|s| Uuid::parse_str(s).ok())
					.collect::<BTreeSet<_>>();
				if ids.is_empty() {
					continue;
				}
				let target = Collection::objects()
					.filter(Collection::field_workspace_id().eq(ws.get()))
					.filter(Collection::field_id().eq(target_collection_id))
					.all_with_executor(tx)
					.await?
					.pop();
				if target.is_none_or(|row| row.deleted_at.is_some()) {
					continue;
				}
				let records = Row::objects()
					.filter(Row::field_workspace_id().eq(ws.get()))
					.filter(Row::field_collection_id().eq(target_collection_id))
					.filter(Row::field_id().is_in(ids))
					.all_with_executor(tx)
					.await?;
				state.live.extend(
					records
						.into_iter()
						.filter(|r| r.deleted_at.is_none())
						.map(|r| (target_collection_id, r.id)),
				);
			}
			_ => {}
		}
	}
	Ok(())
}

async fn write(
	tx: &mut Tx,
	ws: WorkspaceId,
	by: Actor<'_>,
	script: Option<Uuid>,
	key: &str,
	input: &RecordWriteInput,
) -> Result<Vec<RecordChange>> {
	let now = crate::lock_workspace(tx, ws).await?;
	Principal::of(by, ws)?.check(tx, ws, now).await?;
	if let Some(parent) = script {
		super::sdk::active(tx, ws, parent, "records:write", now).await?;
	}
	let (name, count, mut ids) = addressed(input);
	let item = live(tx, ws, name).await?;
	let id = item.id;
	let rules = rules(tx, ws, id).await?;
	let mut state = WriteView {
		rules: rules.clone(),
		..Default::default()
	};

	if count == 0 {
		return Err(invalid("empty batch"));
	}
	let keys = (0..count)
		.map(|index| Some(WriteView::version_key(key, index)))
		.collect::<Vec<_>>();
	let previous = Version::objects()
		.filter(Version::field_workspace_id().eq(ws.get()))
		.filter(Version::field_collection_id().eq(id))
		.filter(Version::field_request_key().is_in(keys))
		.all_with_executor(tx)
		.await?;
	let replay = !previous.is_empty();
	ids.extend(previous.iter().map(|v| v.record_id));
	if !ids.is_empty() {
		let current = Row::objects()
			.filter(Row::field_workspace_id().eq(ws.get()))
			.filter(Row::field_collection_id().eq(id))
			.filter(Row::field_id().is_in(ids))
			.all_with_executor(tx)
			.await?;
		let history = snapshots(tx, ws, id, &current).await?;
		for v in previous {
			let prior = prior(&history, &v)?;
			state.prior.insert(prior.request_key.clone(), prior);
		}
		for row in current {
			state.current.insert(row.id, record(&history, &row)?);
		}
	}
	if !replay {
		if let RecordWriteInput::Update {
			id,
			expected_version,
			..
		} = input
		{
			let actual = state
				.current
				.get(id)
				.filter(|r| r.deleted_at.is_none())
				.ok_or_else(|| absent("Record"))?;
			if actual.version != *expected_version {
				return Err(Error::RecordChanged(actual.version));
			}
		}
		if let RecordWriteInput::Insert { id: Some(id), .. } = input
			&& let Some(actual) = state.current.get(id)
		{
			return Err(Error::RecordChanged(actual.version));
		}
	}
	if !replay && !rules.is_empty() {
		// Apply merge patches and batch order through the same pure code,
		// with no indexes yet. Fetch only the keys those snapshots can touch.
		let preview = WriteView {
			current: state.current.clone(),
			..Default::default()
		}
		.apply(&item, by, script, key, input.clone(), now)?;
		let mut violations: Vec<_> = preview
			.iter()
			.filter(|change| change.record.deleted_at.is_none())
			.flat_map(|change| domain::validate_record(&change.record.data, &rules))
			.collect();
		index_dependencies(tx, ws, &mut state, &preview).await?;
		if let [change] = preview.as_slice()
			&& change.record.deleted_at.is_none()
		{
			for rule in &rules {
				let Kind::Reference {
					target_collection_id,
					..
				} = rule.kind
				else {
					continue;
				};
				let Some(target) = extract_path(&change.record.data, &rule.field_path)
					.and_then(Value::as_str)
					.and_then(|s| Uuid::parse_str(s).ok())
				else {
					continue;
				};
				if !state.live.contains(&(target_collection_id, target))
					&& (target_collection_id, target) != (item.id, change.record.id)
				{
					violations.push(RuleViolation {
						rule_id: rule.id,
						field_path: rule.field_path.to_string(),
						rule_kind: rule.kind.as_str().into(),
						message: format!("missing reference at {}", rule.field_path),
					});
				}
			}
		}
		if !violations.is_empty() {
			return Err(Error::RecordViolations(violations));
		}
	}
	let changes = state.apply(&item, by, script, key, input.clone(), now)?;
	if !replay {
		for change in &changes {
			persist(tx, change, &rules).await?;
		}
	}
	Ok(changes)
}

#[async_trait]
impl CollectionRepository for Store {
	async fn create(
		&self,
		outside: &mut OutsideTx,
		by: Actor<'_>,
		item: &WorkspaceCollection,
	) -> app::Result<()> {
		self.pool
			.atomic_with(outside, &DatabaseScope::of(item.workspace_id), async |tx| {
				create(tx, by, item, vec![]).await?;
				Ok(())
			})
			.await
			.map_err(Into::into)
	}
	async fn list(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		by: Actor<'_>,
	) -> app::Result<Vec<WorkspaceCollection>> {
		self.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let now = crate::lock_workspace(tx, ws).await?;
				Principal::of(by, ws)?.check(tx, ws, now).await?;
				Collection::rows(tx, ws.get())
					.await?
					.iter()
					.filter(|c| c.deleted_at.is_none())
					.map(metadata)
					.collect()
			})
			.await
			.map_err(Into::into)
	}
	async fn rules(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		by: Actor<'_>,
		request: &CollectionRuleSetInput,
	) -> app::Result<Vec<RuleViolation>> {
		self.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				edit_rule(tx, ws, by, request).await
			})
			.await
			.map_err(Into::into)
	}
	async fn query(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		by: Actor<'_>,
		request: &RecordQueryInput,
	) -> app::Result<Value> {
		self.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let now = crate::lock_workspace(tx, ws).await?;
				Principal::of(by, ws)?.check(tx, ws, now).await?;
				query::records(tx, ws, request).await
			})
			.await
			.map_err(Into::into)
	}
	async fn write(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		by: Actor<'_>,
		key: &str,
		input: &RecordWriteInput,
	) -> app::Result<Vec<RecordChange>> {
		self.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				write(tx, ws, by, None, key, input).await
			})
			.await
			.map_err(Into::into)
	}
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewCollection {
	slug: String,
	label: String,
	retention_days: Option<i32>,
	#[serde(default)]
	rules: Vec<Definition>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewRecord {
	id: Option<Uuid>,
	data: Value,
	expected_version: i64,
	idempotency_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch {
	patch: Value,
	expected_version: i64,
	idempotency_key: String,
}

pub(super) async fn route(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	by: Actor<'_>,
	script: Option<Uuid>,
	path: &[&str],
	req: &Request,
) -> Result<Value> {
	let method = req.method.as_str();
	store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			if method == "GET" {
				let now = crate::lock_workspace(tx, ws).await?;
				Principal::of(by, ws)?.check(tx, ws, now).await?;
				if let Some(parent) = script {
					super::sdk::active(tx, ws, parent, "records:read", now).await?;
				}
			}
			let (input, key) = match (method, path) {
				("GET", ["collections"]) => {
					let mut items = vec![];
					for row in Collection::rows(tx, ws.get())
						.await?
						.iter()
						.filter(|r| r.deleted_at.is_none())
					{
						items.push(view(row, &rules(tx, ws, row.id).await?));
					}
					return Ok(Value::Array(items));
				}
				("POST", ["collections"]) if script.is_none() => {
					let input: NewCollection = serde_json::from_value(req.json()?)?;
					let mut item = CollectionCreateInput {
						name: input.slug,
						retention_days: input.retention_days,
					}
					.prepare(ws)?;
					item.label = input.label;
					return create(tx, by, &item, input.rules).await;
				}
				("GET", ["collections", slug, "records"]) => {
					let number = |key: &str| {
						req.query
							.get(key)
							.map(|v| {
								v.parse::<usize>()
									.map_err(|_| invalid("invalid pagination"))
							})
							.transpose()
					};
					let request = serde_json::from_value(
						json!({"collection":slug,"limit":number("limit")?,"offset":number("offset")?}),
					)?;
					return query::records(tx, ws, &request).await;
				}
				("POST", ["collections", slug, "records"]) => {
					let input: NewRecord = serde_json::from_value(req.json()?)?;
					if input.expected_version != 0 {
						return Err(Error::RecordChanged(0));
					}
					(
						RecordWriteInput::Insert {
							collection: (*slug).into(),
							id: input.id,
							data: input.data,
							evidence: vec![],
						},
						input.idempotency_key,
					)
				}
				("PATCH", ["collections", slug, "records", record]) => {
					let input: Patch = serde_json::from_value(req.json()?)?;
					if !input.patch.is_object() {
						return Err(invalid("expected a merge patch object"));
					}
					(
						RecordWriteInput::Update {
							collection: (*slug).into(),
							id: id(record)?,
							expected_version: input.expected_version,
							patch: input.patch,
							evidence: vec![],
						},
						input.idempotency_key,
					)
				}
				_ => return Err(absent("route")),
			};
			let changes = write(tx, ws, by, script, &key, &input).await?;
			Ok(serde_json::to_value(&changes[0].record)?)
		})
		.await
}
