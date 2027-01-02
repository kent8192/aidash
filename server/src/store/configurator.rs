//! Sessions of the Tenant Configurator, and the models that operators set for it. They live in the
//! Tenant's tier, out of reach of every Workspace and Run.
use super::*;
use crate::identity::{LOCAL_CREDENTIAL, find_secret, purge_credential, read_secret};
use aidash_application::{
	configurator::{
		ConfiguratorMessage, ConfiguratorRepository, ConfiguratorSession, Conversation, Engine,
		Entry, Person, Turn,
	},
	coordination::Spending,
	registry::{LentModel, OperatorModels},
	tenants::TenantState,
};
use aidash_domain::{TenantAccess, TenantId, ids::IdentityId};
use secrecy::SecretString;
use serde_json::{from_value, json, to_value};
use std::collections::BTreeMap;
use uuid::Uuid;

/// The operator's key for the model that they lend to a Tenant. No Connection has it, so nobody in
/// the Tenant sees that it exists.
pub(crate) fn lent_key_name() -> String {
	format!("{LOCAL_CREDENTIAL}configurator-model")
}

fn number<T: TryFrom<U>, U>(value: U) -> Result<T> {
	value
		.try_into()
		.map_err(|_| Error::Internal("A Configurator count outside its range".into()))
}

fn session(row: ConfiguratorSessions) -> Result<ConfiguratorSession> {
	Ok(from_value(to_value(row)?)?)
}

fn session_row(session: &ConfiguratorSession) -> Result<ConfiguratorSessions> {
	Ok(from_value(to_value(session)?)?)
}

fn entry(row: ConfiguratorMessages) -> Result<Entry> {
	// The table has all of these or none.
	let turn = row.spent_nanocredits.map(|spent_nanocredits| Turn {
		ended_at: row.ended_at,
		spending: Spending {
			spent_nanocredits,
			unknown_cost_calls: row.unknown_cost_calls.unwrap_or_default(),
			included_calls: row.included_calls.unwrap_or_default(),
			input_tokens: row.input_tokens.unwrap_or_default(),
			output_tokens: row.output_tokens.unwrap_or_default(),
		},
	});
	let engine = row
		.engine
		.zip(row.payer)
		.map(|(label, payer)| {
			Ok::<_, Error>(Engine {
				label,
				payer: from_value(json!(payer))?,
			})
		})
		.transpose()?;
	Ok(Entry {
		message: ConfiguratorMessage {
			id: row.id,
			session_id: row.session_id,
			sequence: number(row.sequence)?,
			author_kind: from_value(json!(row.author_kind))?,
			author_id: row.author_id.map(Into::into),
			engine,
			body: row.body,
			tool_calls: from_value(row.tool_calls)?,
			diffs: from_value(row.diffs)?,
			action_cards: from_value(row.action_cards)?,
			created_at: row.created_at,
		},
		turn,
	})
}

fn message_row(tenant: TenantId, entry: &Entry) -> Result<ConfiguratorMessages> {
	let Entry { message, turn } = entry;
	let turn = turn.as_ref();
	let spending = turn.map(|turn| turn.spending);
	Ok(ConfiguratorMessages {
		id: message.id,
		tenant_id: tenant.get(),
		session_id: message.session_id,
		sequence: number(message.sequence)?,
		author_kind: from_value(to_value(message.author_kind)?)?,
		author_id: message.author_id.map(|person| person.get()),
		body: message.body.clone(),
		tool_calls: to_value(&message.tool_calls)?,
		diffs: to_value(&message.diffs)?,
		action_cards: to_value(&message.action_cards)?,
		ended_at: turn.and_then(|turn| turn.ended_at),
		engine: message.engine.as_ref().map(|engine| engine.label.clone()),
		payer: message
			.engine
			.as_ref()
			.map(|engine| engine.payer.as_str().to_owned()),
		spent_nanocredits: spending.map(|sum| sum.spent_nanocredits),
		unknown_cost_calls: spending.map(|sum| sum.unknown_cost_calls),
		included_calls: spending.map(|sum| sum.included_calls),
		input_tokens: spending.map(|sum| sum.input_tokens),
		output_tokens: spending.map(|sum| sum.output_tokens),
		created_at: message.created_at,
	})
}

/// The models that operators set for the Configurator of `tenant`. A Worker cannot read them.
pub(super) async fn operator(tx: &mut Tx, tenant: TenantId) -> Result<OperatorModels> {
	let Some(row) = ConfiguratorModels::rows(tx, tenant.get()).await?.pop() else {
		return Ok(OperatorModels::default());
	};
	let deployment = match (
		row.deployment_label,
		row.deployment_provider,
		row.deployment_model,
	) {
		(Some(label), Some(provider), Some(model)) => {
			Some(LentModel::new(&label, &provider, &model)?)
		}
		_ => None,
	};
	Ok(OperatorModels {
		deployment,
		tenant: row.tenant_model_id,
	})
}

async fn write_operator(
	tx: &mut Tx,
	tenant: TenantId,
	operator: &OperatorModels,
	now: DateTime<Utc>,
) -> Result<()> {
	let lent = operator.deployment.as_ref();
	let row = ConfiguratorModels {
		tenant_id: tenant.get(),
		tenant_model_id: operator.tenant,
		deployment_label: lent.map(|lent| lent.label.clone()),
		deployment_provider: lent.map(|lent| lent.provider.id().to_owned()),
		deployment_model: lent.map(|lent| lent.slug.clone()),
		updated_at: crate::database::postgres_timestamp(now),
	};
	if ConfiguratorModels::rows(tx, tenant.get()).await?.is_empty() {
		row.add(tx).await
	} else {
		row.put(tx).await
	}
}

/// Keep the choice of an administrator. What the deployment lends is not theirs to change.
pub(super) async fn save_operator(
	tx: &mut Tx,
	tenant: TenantId,
	before: &OperatorModels,
	after: &OperatorModels,
	now: DateTime<Utc>,
) -> Result<()> {
	if before.deployment != after.deployment {
		return Err(Error::Internal(
			"A Tenant changed the model that the deployment lends".into(),
		));
	}
	if before == after {
		return Ok(());
	}
	write_operator(tx, tenant, after, now).await
}

impl Store {
	/// Lend the Configurator of `tenant` a model of the operator's with their key for it, or take it
	/// back. Only Host Access gets here.
	pub(crate) async fn lend_model(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		lent: Option<(LentModel, SecretString)>,
	) -> app::Result<()> {
		self.in_tenant(outside, tenant, async |tx| {
			let name = lent_key_name();
			let mut operator = operator(tx, tenant).await?;
			operator.deployment = match &lent {
				Some((model, key)) => {
					// A model that nobody could call is refused here, not at the first prompt.
					model.definition()?;
					let row = find_secret(tx, tenant, &name)
						.await?
						.unwrap_or_else(|| crate::identity::secret_resource(tenant, name.clone()));
					crate::identity::write_secret(self, tx, row, key).await?;
					Some(model.clone())
				}
				None => {
					purge_credential(tx, tenant, &name).await?;
					None
				}
			};
			let now = clock(tx).await?;
			write_operator(tx, tenant, &operator, now).await
		})
		.await
	}

	pub(crate) async fn lent_model(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
	) -> app::Result<Option<LentModel>> {
		self.tenant_tx(outside, tenant, async |tx| {
			tenants::read_tenant(tx, tenant).await?;
			Ok(operator(tx, tenant).await?.deployment)
		})
		.await
	}

	/// The operator's key, for a call to `endpoint` that was admitted already. The model that the
	/// key belongs to is read with it, so a key never goes to the provider of an earlier model.
	pub(crate) async fn lent_key(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		endpoint: &str,
	) -> app::Result<SecretString> {
		self.in_tenant(outside, tenant, async |tx| {
			let lent = operator(tx, tenant).await?.deployment;
			let is_its_own = lent
				.and_then(|lent| lent.definition().ok())
				.is_some_and(|definition| definition.endpoint == endpoint);
			if !is_its_own {
				return Err(app::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				)
				.into());
			}
			read_secret(self, tx, tenant, &lent_key_name()).await
		})
		.await
	}
}

async fn load(tx: &mut Tx, tenant: TenantId, id: Uuid) -> Result<Conversation> {
	let stored = ConfiguratorSessions::objects()
		.filter(ConfiguratorSessions::field_tenant_id().eq(tenant.get()))
		.filter(ConfiguratorSessions::field_id().eq(id))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or_else(|| Error::NotFound("Configurator session".into()))?;
	let mut messages = ConfiguratorMessages::objects()
		.filter(ConfiguratorMessages::field_tenant_id().eq(tenant.get()))
		.filter(ConfiguratorMessages::field_session_id().eq(id))
		.all_with_executor(tx)
		.await?;
	messages.sort_unstable_by_key(|row| row.sequence);
	Ok(Conversation {
		session: session(stored)?,
		messages: messages.into_iter().map(entry).collect::<Result<_>>()?,
	})
}

async fn save(
	tx: &mut Tx,
	tenant: TenantId,
	before: &Conversation,
	after: &Conversation,
) -> Result<()> {
	if before.session != after.session {
		session_row(&after.session)?.put(tx).await?;
	}
	for (index, entry) in after.messages.iter().enumerate() {
		match before.messages.get(index) {
			None => message_row(tenant, entry)?.add(tx).await?,
			Some(old) if old != entry => message_row(tenant, entry)?.put(tx).await?,
			_ => {}
		}
	}
	Ok(())
}

#[async_trait::async_trait]
impl ConfiguratorRepository for Store {
	async fn sessions(
		&self,
		outside: &mut OutsideTx,
		by: TenantAccess,
	) -> app::Result<Vec<ConfiguratorSession>> {
		let tenant = by.tenant_id().get();
		Ok(self
			.pool
			.atomic_with(outside, &DatabaseScope::Tenant(tenant), async |tx| {
				let mut rows = ConfiguratorSessions::rows(tx, tenant).await?;
				rows.sort_unstable_by_key(|row| std::cmp::Reverse((row.updated_at, row.id)));
				rows.into_iter().map(session).collect::<Result<_>>()
			})
			.await?)
	}

	async fn open_session(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		open: impl for<'a> FnOnce(&'a TenantState, DateTime<Utc>) -> app::Result<ConfiguratorSession>
		+ Send,
	) -> app::Result<ConfiguratorSession> {
		let store = self.clone();
		self.in_tenant(outside, tenant, async |tx| {
			let (mut state, now) = tenants::load(tx, tenant).await?;
			state.isolation =
				store.isolation_for_tenant_workspaces(tenant, state.workspaces.keys().copied());
			let mut new = open(&state, now)?;
			if new.tenant_id != tenant {
				return Err(Error::Internal("A session of another Tenant".into()));
			}
			new.created_at = crate::database::postgres_timestamp(new.created_at);
			new.updated_at = crate::database::postgres_timestamp(new.updated_at);
			session_row(&new)?.add(tx).await?;
			Ok(new)
		})
		.await
	}

	async fn transact_session<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		id: Uuid,
		change: impl for<'a> FnOnce(
			&'a mut TenantState,
			&'a mut Conversation,
			DateTime<Utc>,
		) -> app::Result<T>
		+ Send,
	) -> app::Result<T> {
		let store = self.clone();
		self.in_tenant(outside, tenant, async |tx| {
			let (mut state, now) = tenants::load(tx, tenant).await?;
			state.isolation =
				store.isolation_for_tenant_workspaces(tenant, state.workspaces.keys().copied());
			let mut conversation = load(tx, tenant, id).await?;
			let (before, earlier) = (state.clone(), conversation.clone());
			let output = change(&mut state, &mut conversation, now)?;
			save(tx, tenant, &earlier, &conversation).await?;
			tenants::save(tx, &before, &state, now).await?;
			Ok(output)
		})
		.await
	}

	/// The messages of a session only grow, so an older session beside a newer Tenant is still one
	/// that was there. What the Tenant permits is looked at last.
	async fn read_session<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		id: Uuid,
		inspect: impl for<'a> FnOnce(&'a TenantState, &'a Conversation, DateTime<Utc>) -> app::Result<T>
		+ Send,
	) -> app::Result<T> {
		let conversation = self
			.tenant_tx(outside, tenant, async |tx| load(tx, tenant, id).await)
			.await?;
		self.read_tenant(outside, tenant, |state, now| {
			inspect(state, &conversation, now)
		})
		.await
	}

	async fn people(
		&self,
		outside: &mut OutsideTx,
		by: TenantAccess,
	) -> app::Result<BTreeMap<IdentityId, Person>> {
		let tenant = by.tenant_id().get();
		Ok(self
			.pool
			.atomic_with(outside, &DatabaseScope::Tenant(tenant), async |tx| {
				let ids = TenantMembers::rows(tx, tenant)
					.await?
					.into_iter()
					.map(|member| member.identity_id)
					.collect::<Vec<_>>();
				Ok(Identities::objects()
					.filter(Identities::field_id().is_in(ids))
					.all_with_executor(tx)
					.await?
					.into_iter()
					.map(|row| {
						let person = Person {
							display_name: row.display_name,
							email: row.verified_email,
						};
						(row.id.into(), person)
					})
					.collect())
			})
			.await?)
	}
}
