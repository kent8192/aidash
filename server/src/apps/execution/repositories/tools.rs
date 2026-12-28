//! Native, identity-bound ports for portable tool execution.
use aidash_application::{
	Result,
	ports::{execution::CallRecord, tools::ToolOperations},
};
use aidash_domain::{
	HumanRequest, NewTask, Task,
	exposure::DirectSkill,
	provider::ToolSpec,
	registry::{EntityRef, Search, SkillFile},
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;
mod configurator;
pub mod script;
pub(crate) struct Operations(pub(crate) crate::tool::ToolContext);
impl Operations {
	/// The person at the root of the Run's chain.
	async fn owner(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Option<aidash_application::plan_connections::Owner>> {
		self.beside(outside, move |ctx, outside| {
			Box::pin(async move {
				crate::apps::identity::repositories::oauth_connections::owner_of_run(
					outside, &ctx.store, &ctx.run,
				)
				.await
			})
		})
		.await?
		.map_err(Into::into)
	}
	/// Run work of a tool [beside the step](super::agent::beside_step), which can
	/// hold its authority lease while the tool runs. A tool that gives the lease
	/// up itself works on the step's token instead.
	async fn beside<T: Send + 'static>(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		work: impl for<'a> FnOnce(
			crate::tool::ToolContext,
			&'a mut aidash_application::OutsideTx,
		) -> futures_util::future::BoxFuture<'a, T>
		+ Send
		+ 'static,
	) -> Result<T> {
		let ctx = self.0.clone();
		super::agent::output_beside_step(move |outside| work(ctx, outside)).await
	}
	/// Run `work`, which begins transactions of its own, without the step's lease.
	async fn without_lease<T, E: From<crate::Error>>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		work: impl AsyncFnOnce(&mut aidash_application::OutsideTx) -> std::result::Result<T, E>,
	) -> std::result::Result<T, E> {
		match self.0.home.tool_authority() {
			Some(authority) => authority.outside_transaction(outside, work).await?,
			None => work(outside).await,
		}
	}
}
/// Only a conflict is an input refusal here. The harness needs the typed authority reason
/// and distinguishes missing resources from invalid input (ADR 0258).
pub(crate) fn operation_error(error: crate::Error) -> aidash_application::Error {
	match error {
		crate::Error::Conflict(_) => aidash_application::Error::Invalid(error.to_string()),
		other => other.into(),
	}
}
fn observed_media_type(run: &aidash_domain::Run, id: &str) -> Option<String> {
	run.context.history.iter().rev().find_map(|entry| {
		let aidash_domain::context::ContextEvent::Tool { call, result, .. } = &entry.event else {
			return None;
		};
		let result = aidash_domain::agent_result::payload(result);
		if aidash_domain::tool::thread_tools::is(&call.name, "thread_read")
			&& result["metadata"]["id"].as_str() == Some(id)
		{
			return result["metadata"]["media_type"].as_str().map(str::to_owned);
		}
		if aidash_domain::tool::thread_tools::is(&call.name, "thread_read")
			&& result["kind"] == "message"
			&& result["offset"] == 0
			&& result["next_offset"].is_null()
		{
			let record: Value = serde_json::from_str(result["content"].as_str()?).ok()?;
			return record["attachments"]
				.as_array()?
				.iter()
				.find_map(|attachment| {
					(attachment["id"].as_str() == Some(id))
						.then(|| attachment["media_type"].as_str().map(str::to_owned))
						.flatten()
				});
		}
		if !aidash_domain::tool::thread_tools::is(&call.name, "thread_observe") {
			return None;
		}
		result["messages"].as_array()?.iter().find_map(|message| {
			message["attachments"]
				.as_array()?
				.iter()
				.find_map(|attachment| {
					(attachment["id"].as_str() == Some(id))
						.then(|| attachment["media_type"].as_str().map(str::to_owned))
						.flatten()
				})
		})
	})
}

pub(crate) fn run_model(run: &aidash_domain::Run) -> Result<aidash_domain::model::ModelConfig> {
	let snapshot =
		run.context
			.binding_snapshot
			.as_ref()
			.ok_or(aidash_application::Error::Internal(
				"a Run has no Binding snapshot".into(),
			))?;
	let agent = aidash_domain::registry::AgentConfig::from_snapshot(snapshot)?;
	let model = snapshot
		.definitions
		.iter()
		.find(|entry| {
			Some(entry.identity.local()) == agent.model
				&& entry.identity.registry_deployment == snapshot.agent.registry_deployment
		})
		.ok_or(aidash_application::Error::Internal(
			"the Run's model is not in its Binding snapshot".into(),
		))?;
	Ok(aidash_domain::model::ModelConfig::from_stored(
		model.definition.config.clone(),
	)?)
}
#[async_trait]
impl ToolOperations for Operations {
	fn is_remote_receiver(&self) -> bool {
		!self.0.home.local()
	}
	fn deployment(&self) -> aidash_domain::nodes::DeploymentId {
		self.0.store.deployment.clone()
	}

	async fn journal_query(
		&self,
		outside: &mut aidash_application::OutsideTx,
		code: &str,
		target_run: Option<Uuid>,
		range: Option<(u64, u64)>,
		key: &str,
	) -> Result<Value> {
		self.without_lease(outside, async |outside| {
			super::journal_query::execute(
				&self.0.store,
				outside,
				&self.0.run,
				&self.0.scope,
				code,
				target_run,
				range,
				key,
			)
			.await
		})
		.await
	}
	async fn journal(
		&self,
		outside: &mut aidash_application::OutsideTx,
		target_run: Option<Uuid>,
		range: Option<(u64, u64)>,
	) -> Result<Vec<aidash_domain::context::journal_export::JournalLine>> {
		self.beside(outside, move |ctx, outside| {
			Box::pin(async move {
				use aidash_application::ports::journal_export::JournalSource;
				let run = ctx.run.id;
				ctx.store
					.export(outside, &ctx.scope, run, target_run.unwrap_or(run), range)
					.await
			})
		})
		.await?
	}
	async fn subnode_command(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		command: &aidash_application::subnodes::Command,
	) -> Result<Value> {
		self.0
			.home
			.subnode_command(outside, key, command)
			.await
			.map_err(Into::into)
	}
	async fn subnode_create(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		input: &aidash_application::subnodes::Create,
	) -> Result<aidash_domain::subnodes::Subnode> {
		self.0
			.home
			.subnode_create(outside, key, input)
			.await
			.map_err(Into::into)
	}
	async fn connection_call(
		&self,
		outside: &mut aidash_application::OutsideTx,
		call: &aidash_domain::identity::commands::connections::ConnectionCall,
	) -> Result<Option<Value>> {
		if self.0.home.local() {
			return Ok(None);
		}
		let call = serde_json::to_value(call)?;
		let value: Value = self
			.beside(outside, move |ctx, outside| {
				Box::pin(async move {
					ctx.home
						.command(
							outside,
							aidash_domain::identity::commands::connections::CALL,
							call,
						)
						.await
				})
			})
			.await??;
		aidash_application::tools::connection_outcome(value, false)
	}
	fn allows_anonymous_preinstalled_calls(&self) -> bool {
		crate::bootstrap::build::offering() != aidash_domain::offering::Offering::Cloud
	}

	async fn book_trigger(
		&self,
		outside: &mut aidash_application::OutsideTx,
		trigger: Uuid,
	) -> Result<Value> {
		self.without_lease(outside, async |outside| {
			crate::apps::workspaces::services::duty_events::book(
				outside,
				&self.0.store,
				&self.0.run,
				trigger,
			)
			.await
		})
		.await
		.map_err(Into::into)
	}

	async fn duty(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		operation: &str,
		input: Value,
	) -> Result<Value> {
		use crate::apps::workspaces::services::{duties, duty_events};
		let (f, run) = (&self.0.home.federation, &self.0.run);
		self.without_lease(outside, async |outside| {
			match operation {
				// An event leaves for another Node's Duty (#1013); it needs the
				// Federation transport, not a Duty of this Node.
				"duty_notify" => duty_events::notify(outside, f, run, input).await,
				"event_emit" => duty_events::emit(outside, f, run, key, input).await,
				"event_cancel" => duty_events::cancel(outside, f, run, input).await,
				_ => duties::agent_tool(outside, f, run, key, operation, input).await,
			}
		})
		.await
		.map_err(Into::into)
	}

	async fn conduct(
		&self,
		outside: &mut aidash_application::OutsideTx,
		op: &str,
		input: Value,
		key: &str,
	) -> Result<Value> {
		let home = &self.0.home;
		if !home.local() {
			match op {
				"queue_delivery_read" => {
					let delivery = serde_json::from_value(input["delivery_ref"].clone())?;
					return self
						.beside(outside, move |ctx, outside| {
							Box::pin(async move {
								ctx.home
									.forward_queue_delivery_read(outside, delivery)
									.await
							})
						})
						.await?
						.map_err(operation_error);
				}
				"queue_delivery_decide" => {
					let key = key.to_owned();
					return self
						.beside(outside, move |ctx, outside| {
							Box::pin(async move {
								ctx.home
									.forward_queue_delivery_decide(outside, &key, &input)
									.await
							})
						})
						.await?
						.map_err(operation_error);
				}
				"queue_delivery_ask" => {
					return Err(operation_error(crate::Error::ToolRefused(
						aidash_domain::coordination::call::CallRefusal::CrossNodeUnsupported
							.refused(),
					)));
				}
				_ => {}
			}
		}
		home.authority
			.as_ref()
			.or(home.receiver.as_ref())
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?
			.conduct_from_tool(outside, &home.federation, &self.0.run, op, input, key)
			.await
			.map_err(operation_error)
	}
	async fn conducted(
		&self,
		outside: &mut aidash_application::OutsideTx,
		op: &str,
		input: Value,
		key: &str,
	) -> Result<CallRecord> {
		let home = &self.0.home;
		let Some(authority) = home.authority.as_ref().or(home.receiver.as_ref()) else {
			return Ok(CallRecord::Unknown);
		};
		authority
			.call_record(outside, &self.0.run, op, &input, key)
			.await
			.map_err(operation_error)
	}
	async fn configure(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		operation: &str,
		input: Value,
	) -> Result<Value> {
		configurator::execute(&self.0.home.federation, &self.0.run, operation, input)
			.await
			.map_err(operation_error)
	}
	async fn node(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		operation: &str,
		input: Value,
	) -> Result<Value> {
		crate::apps::identity::services::nodes::agent_tool(
			outside,
			&self.0.home.federation,
			&self.0.run,
			key,
			operation,
			input,
		)
		.await
		.map_err(operation_error)
	}
	async fn collection(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		name: &str,
		input: Value,
	) -> Result<Value> {
		let (key, name) = (key.to_owned(), name.to_owned());
		self.beside(outside, move |ctx, outside| {
			Box::pin(async move {
				crate::apps::collections::tools::execute(
					outside,
					&ctx.home.federation,
					&ctx.run,
					&key,
					&name,
					input,
				)
				.await
			})
		})
		.await?
	}
	async fn script_tool(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		tool: &EntityRef,
		input: Value,
	) -> Result<Value> {
		use crate::authorization::execution::script_command::ScriptCall;
		use aidash_domain::tool::{
			outside::{Ended, OutsideRefusal},
			script::ScriptReplay,
		};
		use script::command::{ScriptEnd, execute};
		let authority = self.0.home.authority.as_ref().ok_or_else(|| {
			aidash_application::Error::Invalid(
				"a Script tool runs only on the Deployment that owns its Run".into(),
			)
		})?;
		let call = ScriptCall::Bound {
			key,
			tool,
			input: &input,
		};
		match execute(outside, &self.0.store, authority, &self.0.run, call).await? {
			// The program's own words never read as a failure of the call.
			ScriptEnd::Succeeded(output) => Ok(aidash_domain::agent_result::outside_body(output)),
			// The Agent reads why and may call again with another input.
			ScriptEnd::Failed(reason) => Ok(json!({"is_error": true, "error": reason})),
			ScriptEnd::Refused(words) => {
				Ok(OutsideRefusal::ScriptNotStarted { words }.receipt(Ended::Refused))
			}
			// The harness then asks a person, as for any lost answer.
			ScriptEnd::Uncertain {
				reason,
				replay: ScriptReplay::Unsafe,
			} => Err(aidash_application::Error::upstream(
				aidash_application::upstream::Service::Runner,
				"run Script tool",
				reason,
			)),
			// The invocation keeps this answer, so a repeated step reads the same.
			ScriptEnd::Uncertain {
				reason: words,
				replay: replay @ (ScriptReplay::ReadOnly | ScriptReplay::Idempotent),
			} => Ok(OutsideRefusal::ScriptEndUnknown {
				words,
				read_only: replay.is_read_only(),
			}
			.receipt(Ended::Uncertain)),
		}
	}

	async fn connection_person(&self, outside: &mut aidash_application::OutsideTx) -> Result<bool> {
		// A Run executing for another Home has no authority here to look the chain root up;
		// the Home holds it and refuses a root that is not a person (ADR 0139).
		if !self.0.run.is_local(self.0.store.deployment.as_str()) {
			return Ok(true);
		}
		Ok(self.owner(outside).await?.is_some())
	}
	async fn connection(
		&self,
		outside: &mut aidash_application::OutsideTx,
		resource: &str,
		call: aidash_application::tenant_secrets::SecretCall,
		key: &str,
	) -> Result<aidash_application::tenant_secrets::CallSecret> {
		super::mcp_connections::connection(
			outside,
			&self.0.store,
			&self.0.run,
			&self.0.scope,
			resource,
			call,
			key,
		)
		.await
	}
	async fn registered_skills(&self) -> Result<Vec<EntityRef>> {
		let snapshot = self
			.0
			.run
			.context
			.binding_snapshot
			.as_ref()
			.ok_or_else(|| {
				aidash_application::Error::Invalid("Run has no Binding snapshot".into())
			})?;
		Ok(aidash_domain::registry::AgentConfig::from_snapshot(snapshot)?.skills)
	}
	async fn skill_files(&self, reference: &EntityRef) -> Result<Vec<SkillFile>> {
		let snapshot = self
			.0
			.run
			.context
			.binding_snapshot
			.as_ref()
			.ok_or_else(|| {
				aidash_application::Error::Invalid("Run has no Binding snapshot".into())
			})?;
		let entry = snapshot
			.bindings
			.iter()
			.find(|b| b.definition.kind == "skill" && b.identity.local() == *reference)
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
		crate::registry::skill_files(&entry.definition).map_err(Into::into)
	}
	async fn discover(
		&self,
		outside: &mut aidash_application::OutsideTx,
		input: &Search,
		target: Option<&aidash_domain::nodes::NodeAddress>,
	) -> Result<Value> {
		// A model chooses an Agent by its card; the whole definition stays with people.
		let (input, target) = (input.clone(), target.cloned());
		let cards = self
			.beside(outside, move |ctx, outside| {
				Box::pin(async move {
					ctx.home
						.discover_cards_on(outside, &input, target.as_ref())
						.await
				})
			})
			.await??;
		Ok(json!(cards))
	}
	async fn create_task(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		input: &NewTask,
	) -> Result<Task> {
		let (key, input) = (key.to_owned(), input.clone());
		self.beside(outside, move |ctx, outside| {
			Box::pin(async move { ctx.home.create_task(outside, &key, &input).await })
		})
		.await?
		.map_err(Into::into)
	}
	async fn assign(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		policy: &str,
		reason: &str,
		draft: Option<&aidash_domain::generation::policy::Draft>,
	) -> Result<Value> {
		if !self.0.run.is_local(self.0.store.deployment.as_str()) {
			// The Home assigns under its own Generation policy, to its own Agents only.
			// Its scoped `task_assign` carries no free-form draft (#1012), so a Run
			// executing for another Home cannot write one.
			if draft.is_some() {
				return Err(aidash_application::Error::Invalid(
					"a Run executing for another Home cannot draft a generated agent".into(),
				));
			}
			let (policy, reason) = (policy.to_owned(), reason.to_owned());
			return self
				.beside(outside, move |ctx, outside| {
					Box::pin(
						async move { ctx.home.forward_assign(outside, id, &policy, &reason).await },
					)
				})
				.await?
				.map_err(Into::into);
		}
		Ok(json!(
			self.0
				.home
				.assign(outside, id, policy, reason, draft)
				.await?
		))
	}
	async fn set_child_goal(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		task: Uuid,
		goal: &str,
	) -> Result<()> {
		let (key, goal) = (key.to_owned(), goal.to_owned());
		self.beside(outside, move |ctx, outside| {
			Box::pin(async move { ctx.home.set_child_goal(outside, &key, task, &goal).await })
		})
		.await?
		.map_err(Into::into)
	}
	async fn authorize_delegation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		call: &aidash_domain::provider::ToolCall,
		contract: &aidash_domain::tool::ToolContract,
	) -> Result<()> {
		self.0
			.home
			.tool_authority()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?
			.authorize_delegation(outside, &self.0.run, call, contract)
			.await
	}
	async fn delegate_with_key(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		id: Uuid,
		node: &str,
		agent: &EntityRef,
		selection: Option<&aidash_domain::TaskModel>,
	) -> Result<Value> {
		if self.0.home.local() {
			// A local delegation gives the step's lease up itself.
			return Ok(json!(
				self.0
					.home
					.delegate_selected(outside, key, id, node, agent, selection)
					.await?
			));
		}
		let (key, node) = (key.to_owned(), node.to_owned());
		let (agent, selection) = (agent.clone(), selection.cloned());
		let delegated = self
			.beside(outside, move |ctx, outside| {
				Box::pin(async move {
					ctx.home
						.delegate_selected(outside, &key, id, &node, &agent, selection.as_ref())
						.await
				})
			})
			.await??;
		Ok(json!(delegated))
	}
	async fn deliverable_note(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		input: &aidash_domain::deliverable::OutsideVersion,
	) -> Result<()> {
		let (store, run) = (&self.0.store, &self.0.run);
		if !self.0.home.local() {
			let receiver = self.0.home.receiver.as_ref().ok_or(
				aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				),
			)?;
			return receiver
				.note_receiver_version(outside, store, run, key, input)
				.await
				.map_err(Into::into);
		}
		if self.0.home.authority.is_none() {
			let scope = self.0.home.tenancy(outside).await?;
			return store
				.record_outside_version(outside, &scope, run, key, input)
				.await
				.map_err(Into::into);
		}
		self.without_lease(outside, async |outside| {
			crate::authorization::execution::note_outside_version(outside, store, run, key, input)
				.await
		})
		.await
		.map_err(Into::into)
	}
	async fn message(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		content: &str,
	) -> Result<()> {
		let (key, content) = (key.to_owned(), content.to_owned());
		self.beside(outside, move |ctx, outside| {
			Box::pin(async move { ctx.home.message(outside, &key, &content).await })
		})
		.await?
		.map_err(Into::into)
	}
	async fn message_with_files(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		content: &str,
		files: &[String],
		descriptions: &std::collections::BTreeMap<String, String>,
	) -> Result<Option<u64>> {
		if files.is_empty() {
			return self.message(outside, key, content).await.map(|()| None);
		}
		if !self.0.run.is_local(self.0.store.deployment.as_str()) {
			// The Home takes the bytes as Thread Attachments of the message it posts for the
			// Agent (ADR 0139, decision 20).
			let authority =
				self.0
					.home
					.tool_authority()
					.ok_or(aidash_application::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					))?;
			return authority
				.message_files_to_home(
					outside,
					&self.0.store,
					&self.0.run,
					&self.0.home,
					key,
					content,
					files,
					descriptions,
				)
				.await
				.map_err(operation_error);
		}
		let authority =
			self.0
				.home
				.authority
				.as_ref()
				.ok_or(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::LocalRunOnly,
				))?;
		// A local message stays in this Tenant's storage, which the write refuses
		// itself when full; nothing is advertised.
		authority
			.message_with_files(
				outside,
				&self.0.store,
				&self.0.run,
				key,
				content,
				files,
				descriptions,
			)
			.await
			.map(|()| None)
			.map_err(operation_error)
	}
	async fn attachment(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: &str,
		model_input: bool,
	) -> Result<Value> {
		use aidash_application::execution::media::{describes_instead, thread_attachment_wav};
		let model = if model_input {
			let model = run_model(&self.0.run)?;
			let observed = observed_media_type(&self.0.run, id);
			if let Some(media_type) = observed
				&& !describes_instead(&model, &media_type)
			{
				thread_attachment_wav(&model, &media_type)?;
			}
			Some(model)
		} else {
			None
		};
		let attachment = id.to_owned();
		let (record, delivered) = self
			.beside(outside, move |ctx, outside| {
				Box::pin(async move { ctx.home.read_tool_attachment(outside, &attachment).await })
			})
			.await??;
		let mut metadata = record["attachment"].clone();
		if !model_input {
			// A confirmed Task result can refer to the original message,
			// which carries no recipient-specific file notice (ADR 0191).
			if delivered {
				metadata["sha256"] = record["sha256"].clone();
			}
			return Ok(json!({"status":"completed", "metadata":metadata}));
		}
		let media_type =
			metadata["media_type"]
				.as_str()
				.ok_or(aidash_application::Error::Internal(
					"the stored attachment has no media type".into(),
				))?;
		let model = model.ok_or(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		if describes_instead(&model, media_type) {
			// A model that cannot read images gets the words instead: the
			// Image Description, file name and message text, and no selection,
			// so the next inference carries no image (#622 decision 6).
			let message_id =
				record["message_id"]
					.as_str()
					.ok_or(aidash_application::Error::Internal(
						"the attachment record has no message id".into(),
					))?;
			let message_id = message_id.to_owned();
			let message = self
				.beside(outside, move |ctx, outside| {
					Box::pin(
						async move { ctx.home.read_record(outside, "message", &message_id).await },
					)
				})
				.await??;
			let message_text: String = message["content"]
				.as_str()
				.unwrap_or_default()
				.chars()
				.take(aidash_application::semantic::retrieval::ATTACHMENT_MESSAGE_TEXT_CHARS)
				.collect();
			return Ok(json!({"status":"completed", "metadata":metadata,
				"described_instead":{"reason":"this model cannot read images",
					"description":metadata["description"], "message_text":message_text}}));
		}
		let wav = thread_attachment_wav(&model, media_type)?;
		Ok(
			json!({"status":"completed", "metadata":metadata, "selection":{
				"attachment_id":id, "message_id":record["message_id"], "expected_digest":record["sha256"], "wav":wav
			}}),
		)
	}
	async fn attachment_copy(
		&self,
		outside: &mut aidash_application::OutsideTx,
		input: Value,
	) -> Result<Value> {
		if !self.0.run.is_local(self.0.store.deployment.as_str()) {
			// The receiving Node's readers cannot inherit the Home's authority.
			return Ok(aidash_application::scratch::copy_would_disclose());
		}
		let authority =
			self.0
				.home
				.authority
				.as_ref()
				.ok_or(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::LocalRunOnly,
				))?;
		authority
			.copy_thread_attachment(outside, &self.0.store, &self.0.run, &self.0.home, input)
			.await
			.map_err(operation_error)
	}
	async fn observation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		offset: usize,
		limit: usize,
	) -> Result<Value> {
		self.beside(outside, move |ctx, outside| {
			Box::pin(async move { ctx.home.observation(outside, offset, limit).await })
		})
		.await?
		.map_err(Into::into)
	}
	async fn read_record_chunk(
		&self,
		outside: &mut aidash_application::OutsideTx,
		kind: &str,
		id: &str,
		offset: usize,
		maximum: usize,
	) -> Result<Value> {
		let (kind, id) = (kind.to_owned(), id.to_owned());
		self.beside(outside, move |ctx, outside| {
			Box::pin(async move {
				ctx.home
					.read_record_chunk(outside, &kind, &id, offset, maximum)
					.await
			})
		})
		.await?
		.map_err(Into::into)
	}
	async fn thread_search(
		&self,
		outside: &mut aidash_application::OutsideTx,
		input: Value,
	) -> Result<Value> {
		let ctx = &self.0;
		let local;
		let (authority, run) = if ctx.run.is_local(ctx.store.deployment.as_str()) {
			(
				ctx.home
					.authority
					.as_ref()
					.ok_or(aidash_application::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::LocalRunOnly,
					))?,
				&ctx.run,
			)
		} else if ctx.run.agent_id == aidash_domain::tool::conductor::ID {
			let authority =
				ctx.home
					.receiver
					.as_ref()
					.ok_or(aidash_application::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					))?;
			let root = authority.receiving_card(outside, ctx.run.id).await?;
			local = {
				let mut copy = ctx.run.clone();
				copy.task_id = root.id;
				copy.thread_id = root.thread_id;
				copy
			};
			(authority, &local)
		} else {
			return self
				.beside(outside, move |ctx, outside| {
					Box::pin(async move { ctx.home.forward_thread_search(outside, input).await })
				})
				.await?
				.map_err(Into::into);
		};
		authority
			.thread_search(outside, &ctx.store, run, input)
			.await
			.map_err(Into::into)
	}

	async fn read_subnode_record_chunk(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
		kind: &str,
		id: &str,
		offset: usize,
		maximum: usize,
	) -> Result<Value> {
		self.0
			.home
			.read_subnode_record_chunk(outside, thread, kind, id, offset, maximum)
			.await
			.map_err(Into::into)
	}
	async fn memory_amend(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		edit: &aidash_domain::memory::edit::Amend,
	) -> Result<Value> {
		let (key, edit) = (key.to_owned(), edit.clone());
		self.beside(outside, move |ctx, outside| {
			Box::pin(async move {
				if !ctx.run.is_local(ctx.store.deployment.as_str()) {
					return ctx
						.home
						.forward_memory_amend(outside, &key, &edit)
						.await
						.map_err(operation_error);
				}
				ctx.home
					.authority
					.as_ref()
					.ok_or(aidash_application::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::LocalRunOnly,
					))?
					.memory_amend(outside, &ctx.store, &ctx.run, &edit)
					.await
					.map_err(operation_error)
			})
		})
		.await?
	}
	async fn memory_lookup(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: aidash_domain::memory::lookup::Lookup,
		ere: Option<aidash_domain::memory::ere::Ere>,
	) -> Result<aidash_domain::memory::lookup::Data> {
		use aidash_domain::memory::lookup::Lookup;
		self.beside(outside, move |ctx, outside| {
			Box::pin(async move {
				if !ctx.home.local() {
					let (op, input) = match request {
						Lookup::List(p) => ("memory_list", json!(p)),
						Lookup::Grep(p) => ("memory_grep", json!(p)),
						Lookup::Read(p) => ("memory_read", json!(p)),
					};
					return ctx
						.home
						.command(outside, op, json!({"run_id":ctx.run.id,"input":input}))
						.await;
				}
				crate::apps::knowledge::services::memory_lookup::local(
					outside, &ctx.store, &ctx.run, request, ere,
				)
				.await
			})
		})
		.await?
		.map_err(Into::into)
	}
	async fn ask_participant(
		&self,
		outside: &mut aidash_application::OutsideTx,
		participant: &str,
		kind: &str,
		prompt: &str,
		key: &str,
	) -> Result<HumanRequest> {
		let home = &self.0.home;
		home.authority
			.as_ref()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::LocalRunOnly,
			))?
			.ask_participant(
				outside,
				&home.federation,
				&self.0.run,
				participant,
				kind,
				prompt,
				key,
			)
			.await
			.map_err(operation_error)
	}
	async fn ask_lost_call(
		&self,
		outside: &mut aidash_application::OutsideTx,
		call: &str,
		prompt: &str,
		key: &str,
	) -> Result<HumanRequest> {
		let home = &self.0.home;
		home.authority
			.as_ref()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::CapabilityUnapproved,
			))?
			.ask_lost_call(outside, &home.federation, &self.0.run, call, prompt, key)
			.await
			.map_err(operation_error)
	}
	async fn human_request(
		&self,
		outside: &mut aidash_application::OutsideTx,
		kind: &str,
		prompt: &str,
		key: &str,
	) -> Result<HumanRequest> {
		// A connection request of a Run executing for another Home asks the Home's person
		// under the `connection_request` tool, not under `human_request`.
		if kind == aidash_domain::oauth_connections::CONNECTION_REQUEST_KIND
			&& !self.0.run.is_local(self.0.store.deployment.as_str())
		{
			let (prompt, key) = (prompt.to_owned(), key.to_owned());
			return self
				.beside(outside, move |ctx, outside| {
					Box::pin(async move {
						ctx.home
							.forward_connection_request(outside, &prompt, &key)
							.await
					})
				})
				.await?
				.map_err(Into::into);
		}
		let (kind, prompt, key) = (kind.to_owned(), prompt.to_owned(), key.to_owned());
		self.beside(outside, move |ctx, outside| {
			Box::pin(async move { ctx.home.human_request(outside, &kind, &prompt, &key).await })
		})
		.await?
		.map_err(Into::into)
	}
	async fn binding_specifications(&self) -> Result<BTreeMap<String, ToolSpec>> {
		super::bindings::Providers {
			federation: self.0.home.federation.clone(),
			home: self.0.home.clone(),
			scope: self.0.scope.clone(),
		}
		.specifications(&self.0.run)
	}
	async fn filter_exposure_specifications(
		&self,
		outside: &mut aidash_application::OutsideTx,
		specs: &mut BTreeMap<String, ToolSpec>,
	) -> Result<()> {
		let authority =
			self.0
				.home
				.tool_authority()
				.ok_or(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?;
		authority
			.filter_exposure_specifications(outside, &self.0.run, specs)
			.await
			.map_err(Into::into)
	}
	async fn intrinsic_subnode_specifications(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<BTreeMap<String, ToolSpec>> {
		let providers = super::bindings::Providers {
			federation: self.0.home.federation.clone(),
			home: self.0.home.clone(),
			scope: self.0.scope.clone(),
		};
		let mut specifications = BTreeMap::new();
		if self.0.run.agent_id != aidash_domain::tool::conductor::ID {
			// Journal retrieval, as the Run's tool map receives it (#850 decision 6).
			let handed = self
				.beside(outside, move |ctx, outside| {
					Box::pin(async move {
						super::context_journal::handed_to_run(
							outside, &ctx.store, &ctx.scope, &ctx.run,
						)
						.await
					})
				})
				.await??;
			if handed.is_some()
				|| aidash_domain::context::journal_query::offloaded_any(&self.0.run.context)
			{
				for name in aidash_application::registry::system::journal_tools(
					self.0.store.capabilities.0.runner.is_some(),
				) {
					let note = handed.map(|(creator, range)| format!(" The creating Run handed this Task journal range {} through {}. Set run_id to {} and request only this range to inspect it. Omit run_id to inspect your own Journal.", range.from_seq, range.through_seq, creator));
					specifications.insert(
						(*name).to_owned(),
						providers.intrinsic_tool(name, note)?.specification(),
					);
				}
			}
			if let Some(authority) = &self.0.home.authority
				&& let Some(coordination) =
					authority.subnode_coordination(outside, &self.0.run).await?
			{
				for name in &coordination.tools {
					specifications.insert(
						(*name).to_owned(),
						providers
							.coordination_tool(&self.0.run, name, coordination.tool_shape)?
							.specification(),
					);
				}
			}
		}
		// Remote delivery tools apply to every eligible receiving Run, including
		// remote Conductors, matching live dispatch injection in `agent.rs` (ADR 0272).
		let remote_delivery = if self.0.run.is_local(self.0.store.deployment.as_str()) {
			&[][..]
		} else {
			let providers = providers.clone();
			self.beside(outside, move |ctx, outside| {
				Box::pin(async move { providers.remote_delivery_tools(outside, &ctx.run).await })
			})
			.await??
		};
		for name in remote_delivery {
			if self
				.0
				.run
				.context
				.binding_snapshot
				.as_deref()
				.is_some_and(|snapshot| {
					snapshot.bindings.iter().any(|binding| {
						binding.excluded_reason.is_none() && binding.alias.as_deref() == Some(*name)
					})
				}) {
				return Err(aidash_application::Error::Conflict(format!(
					"Delivery tool alias is already bound: {name}"
				)));
			}
			specifications.insert(
				(*name).to_owned(),
				providers
					.coordination_tool(&self.0.run, name, None)?
					.specification(),
			);
		}
		Ok(specifications)
	}
	async fn direct_skills(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Vec<DirectSkill>> {
		match self.0.home.tool_authority() {
			Some(authority) => authority
				.direct_skills(outside, &self.0.store, &self.0.run)
				.await
				.map_err(Into::into),
			None => Ok(vec![]),
		}
	}
	async fn direct_skill_file(
		&self,
		outside: &mut aidash_application::OutsideTx,
		skill_id: Uuid,
		digest: &str,
		path: &str,
	) -> Result<Option<Vec<u8>>> {
		self.0
			.home
			.tool_authority()
			.ok_or_else(|| aidash_application::Error::NotFound("skill unavailable".into()))?
			.direct_skill_file(outside, &self.0.store, &self.0.run, skill_id, digest, path)
			.await
			.map_err(Into::into)
	}
	fn skill_read_bytes(&self) -> Result<usize> {
		Ok(crate::apps::execution::repositories::files::run_read_bytes(
			Some(&self.0.run),
		))
	}
	async fn tenant_secret(
		&self,
		outside: &mut aidash_application::OutsideTx,
		name: &str,
		endpoint: &str,
		call: aidash_application::tenant_secrets::SecretCall,
		key: &str,
	) -> Result<aidash_application::tenant_secrets::CallSecret> {
		self.tenant_secret_for(
			outside,
			name,
			endpoint,
			aidash_domain::tool::SecretOwner::Any,
			call,
			key,
		)
		.await
	}
	async fn tenant_secret_for(
		&self,
		outside: &mut aidash_application::OutsideTx,
		name: &str,
		endpoint: &str,
		owner: aidash_domain::tool::SecretOwner,
		call: aidash_application::tenant_secrets::SecretCall,
		key: &str,
	) -> Result<aidash_application::tenant_secrets::CallSecret> {
		let secret = run_secret(
			outside,
			&self.0.store,
			&self.0.run,
			&self.0.scope,
			name,
			endpoint,
			owner,
			call,
		)
		.await?;
		// A call that carried a Tenant Secret records which one, its pinned
		// version and its host. The value is never recorded.
		self.0
			.store
			.invocation_secret(
				&self.0.scope,
				key,
				secret.record().expect("Tenant Secret record"),
			)
			.await?;
		Ok(secret)
	}
	async fn preinstalled_secret(
		&self,
		outside: &mut aidash_application::OutsideTx,
		name: &str,
		endpoint: &str,
		owner: aidash_domain::tool::SecretOwner,
		call: aidash_application::tenant_secrets::SecretCall,
		key: &str,
	) -> Result<Option<aidash_application::tenant_secrets::CallSecret>> {
		let Some(tenant) = self.0.scope.tenant_name() else {
			return Err(aidash_application::Error::Internal(
				"a Run store has no Tenant scope".into(),
			));
		};
		let Some(service) = &self.0.store.tenant_secrets else {
			return Ok(None);
		};
		let person = self.owner(outside).await?;
		if person
			.as_ref()
			.is_some_and(|person| person.tenant != tenant.as_str())
		{
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let secret = service
			.call_secret_if_registered(
				tenant.as_str(),
				person.as_ref().map(|person| person.subject.as_str()),
				name,
				owner,
				endpoint,
				call,
			)
			.await?;
		if let Some(secret) = &secret {
			self.0
				.store
				.invocation_secret(
					&self.0.scope,
					key,
					secret.record().expect("Tenant Secret record"),
				)
				.await?;
		}
		Ok(secret)
	}
}

/// The named secret of one call a Run makes: the Run's chain-root person's personal secret wins
/// over the shared Tenant Secret, and `SecretOwner::Personal` refuses the shared one. Registry tools
/// and the remote servers of Agent Plugins resolve through this one path.
#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins existing parameters.
pub(crate) async fn run_secret(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	run: &aidash_domain::Run,
	scope: &aidash_application::tenancy::TenancyScope,
	name: &str,
	endpoint: &str,
	owner: aidash_domain::tool::SecretOwner,
	call: aidash_application::tenant_secrets::SecretCall,
) -> Result<aidash_application::tenant_secrets::CallSecret> {
	// The Tenant Secret is resolved in the Run's own Tenant: under Federation
	// it never leaves the owning Tenant's Node. A self-hosted Store reads the
	// value; a Cloud or Dedicated Store mints a broker route instead.
	let unavailable = || {
		if owner == aidash_domain::tool::SecretOwner::Personal {
			aidash_application::tenant_secrets::personal_required(name)
		} else {
			aidash_application::Error::Invalid(aidash_domain::tenant_secrets::UNAVAILABLE.into())
		}
	};
	let (Some(service), Some(tenant)) = (&store.tenant_secrets, scope.tenant_name()) else {
		return Err(unavailable());
	};
	let person =
		crate::apps::identity::repositories::oauth_connections::owner_of_run(outside, store, run)
			.await?;
	if person
		.as_ref()
		.is_some_and(|person| person.tenant != tenant.as_str())
	{
		return Err(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	service
		.call_secret_for(
			tenant.as_str(),
			person.as_ref().map(|person| person.subject.as_str()),
			name,
			owner,
			endpoint,
			call,
		)
		.await
}

#[cfg(test)]
mod tests {
	use super::operation_error;
	use aidash_application::{Error, tools::after_kept_step};
	use aidash_domain::{ForbiddenReason, agent_result::PART_COMMITTED, coordination::Refusal};
	use reinhardt::StatusCode;

	fn assert_http_refusal(error: Error, status: StatusCode, message: &str) {
		let response = crate::Error::from(error).http_response();
		assert_eq!(response.status, status);
		let body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
		assert_eq!(body, serde_json::json!({"error": message}));
	}

	#[rstest::rstest]
	fn a_native_conflict_is_still_an_input_refusal() {
		let conflict = crate::Error::Conflict("stale revision".into());
		let message = conflict.to_string();
		let error = operation_error(conflict);

		assert!(matches!(&error, Error::Invalid(words) if words == &message));
		assert_http_refusal(error, StatusCode::BAD_REQUEST, &message);
	}

	#[rstest::rstest]
	fn a_native_denial_keeps_its_reason_for_the_receipt_but_not_the_http_body() {
		use aidash_domain::agent_result::Explain;
		let reason = ForbiddenReason::PolicyDenied;
		let denied = || operation_error(crate::Error::ForbiddenBecause(reason));
		let error = denied();

		assert!(matches!(
			error,
			Error::ForbiddenBecause(ForbiddenReason::PolicyDenied)
		));
		assert_http_refusal(error, StatusCode::FORBIDDEN, "forbidden");

		let receipt = after_kept_step(Err(denied()), |words| Refusal::FollowUpRefused { words })
			.expect("the earlier step was committed");

		assert_eq!(receipt[PART_COMMITTED], true);
		assert!(
			receipt
				.to_string()
				.contains(reason.explain().message().as_str())
		);
	}

	#[rstest::rstest]
	#[case(ForbiddenReason::NotVisible)]
	#[case(ForbiddenReason::WrongScope)]
	#[case(ForbiddenReason::ThreadVisibilityDenied)]
	fn a_kept_step_reports_hidden_and_missing_follow_ups_identically(
		#[case] reason: ForbiddenReason,
	) {
		let absent = || operation_error(crate::Error::NotFound("missing resource".into()));
		let denied = || operation_error(crate::Error::ForbiddenBecause(reason));
		let error = absent();
		assert!(matches!(error, Error::NotFound(_)));
		assert_http_refusal(error, StatusCode::NOT_FOUND, "missing resource");
		assert_http_refusal(denied(), StatusCode::FORBIDDEN, "forbidden");

		// The agent receipt conceals the distinction even though HTTP keeps it.
		let receipt = |error| {
			after_kept_step(Err(error), |words| Refusal::FollowUpRefused { words })
				.expect("the earlier step was committed")
		};

		let hidden = receipt(denied());
		let missing = receipt(absent());

		assert_eq!(hidden[PART_COMMITTED], true);
		assert_eq!(hidden, missing);
		assert!(
			hidden
				.to_string()
				.contains(aidash_domain::forbidden::not_found().message().as_str())
		);
	}
}
