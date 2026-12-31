//! Sessions of the Tenant Configurator. They live in the Tenant's tier, out of reach of every
//! Workspace and Run.
use super::*;
use aidash_application::{
	configurator::{
		ConfiguratorMessage, ConfiguratorRepository, ConfiguratorSession, Conversation, Entry,
		Person, Turn,
	},
	coordination::Spending,
	tenants::TenantState,
};
use aidash_domain::{TenantAccess, TenantId, ids::IdentityId};
use serde_json::{from_value, json, to_value};
use std::collections::BTreeMap;
use uuid::Uuid;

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
		engine: row.engine,
		spending: Spending {
			spent_nanocredits,
			unknown_cost_calls: row.unknown_cost_calls.unwrap_or_default(),
			included_calls: row.included_calls.unwrap_or_default(),
			input_tokens: row.input_tokens.unwrap_or_default(),
			output_tokens: row.output_tokens.unwrap_or_default(),
		},
	});
	Ok(Entry {
		message: ConfiguratorMessage {
			id: row.id,
			session_id: row.session_id,
			sequence: number(row.sequence)?,
			author_kind: from_value(json!(row.author_kind))?,
			author_id: row.author_id.map(Into::into),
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
		engine: turn.and_then(|turn| turn.engine.clone()),
		spent_nanocredits: spending.map(|sum| sum.spent_nanocredits),
		unknown_cost_calls: spending.map(|sum| sum.unknown_cost_calls),
		included_calls: spending.map(|sum| sum.included_calls),
		input_tokens: spending.map(|sum| sum.input_tokens),
		output_tokens: spending.map(|sum| sum.output_tokens),
		created_at: message.created_at,
	})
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
		self.in_tenant(outside, tenant, async |tx| {
			let (state, now) = tenants::load(tx, tenant).await?;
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
		self.in_tenant(outside, tenant, async |tx| {
			let (mut state, now) = tenants::load(tx, tenant).await?;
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
