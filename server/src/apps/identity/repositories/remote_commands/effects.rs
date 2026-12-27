//! Native effects reuse the original SQL, locks and Store transaction methods.
use super::Scope;
use crate::Result as NativeResult;
use crate::apps::execution::repositories::settlement::terminal::Ending;
use crate::apps::identity::repositories::remote_grants::run_live_or_queued;
use aidash_application::{
	Result,
	ports::authorization::commands::effects::{
		Applied, Effect, RemoteCommandEffects, WriteContext,
	},
};
use aidash_domain::agent_result::{NoticeText, ReplyTool, TeamNotice, render_texts};
use aidash_domain::{Message, policy::Resource};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, ColumnRef::Asterisk, Expr, ExprTrait as _, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::{Value, json};
use uuid::Uuid;
impl Scope<'_> {
	async fn grant_matches(&mut self, grant: Uuid, condition: SimpleExpr) -> NativeResult<bool> {
		// orm-query-exception: the Run predicate joins the binding and Task in a subquery.
		crate::database::native::query_scalar(
			&Query::select()
				.expr(condition)
				.from(Alias::new("authorization_remote_grants"))
				.and_where(Expr::col("id").eq(Expr::value(grant)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **self.access.tx)
		.await
	}

	/// The command lease holds the grant, Task and binding through commit. Capture
	/// only the activated Run's eligibility before the effect ends its own Task.
	/// A grant relying on time alone must still meet its deadline at commit.
	async fn grant_ending_with(&mut self, task: Uuid) -> NativeResult<Option<Uuid>> {
		let grant = self
			.access
			.read_grant
			.ok_or(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
		let active = Expr::col("task_id")
			.eq(Expr::value(task))
			.and(Expr::col("revoked").not())
			.and(run_live_or_queued());
		Ok(self.grant_matches(grant, active).await?.then_some(grant))
	}

	async fn send_node_question(
		&mut self,
		task: Uuid,
		grant: Uuid,
		owner: &str,
		request: &aidash_domain::HumanRequest,
	) -> NativeResult<()> {
		if request.kind == "APPROVAL_REQUIRED" {
			return Ok(());
		}
		let Some(asking) = super::humans::asking_run(&mut **self.access.tx, task).await? else {
			return Ok(());
		};
		if !matches!(
			request.kind.as_str(),
			"QUESTION" | "INFORMATION_REQUEST" | "CONFIRMATION"
		) {
			return Err(crate::Error::Invalid(
				"this kind of human request cannot be sent to another Node".into(),
			));
		}
		let sender =
			crate::apps::execution::models::RunInput::read_run(&mut **self.access.tx, asking)
				.await?;
		let limit = self.runtime.run_message_limit(&sender).await?;
		let key = format!(
			"{}{grant}:{}",
			aidash_domain::run_input::NODE_QUESTION_PREFIX,
			request.id
		);
		let reply_tool = if sender.agent_id == aidash_domain::tool::conductor::ID {
			ReplyTool::WorkHandoff
		} else {
			ReplyTool::WorkReturn
		};
		let notice = render_texts(&[
			TeamNotice::NodeQuestion {
				task,
				grant,
				request: request.id,
				reply_tool,
			}
			.into(),
			NoticeText::agent(request.prompt.clone()),
		]);
		self.runtime
			.store
			.accept_run_message_in(self.access.tx.as_mut(), asking, owner, &notice, &key, limit)
			.await
	}

	/// Lock the Task before closing its journal, as requester and lifecycle cancels do.
	async fn close_run_questions(
		&mut self,
		task: Uuid,
		grant: Uuid,
		admission: Uuid,
	) -> NativeResult<()> {
		let id: Option<Uuid> = crate::database::lock_order::scalar_optional(
			&mut **self.access.tx,
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(task)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			None,
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("tasks"))
				.and_where(Expr::col("id").eq(Expr::value(task)))
				.to_owned(),
		)
		.await?;
		if id.is_none() {
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		super::humans::close_for_run(&mut **self.access.tx, grant, admission).await
	}
}

#[async_trait]
impl RemoteCommandEffects for Scope<'_> {
	async fn judgment_target(
		&mut self,
		task: Uuid,
	) -> Result<(Option<String>, aidash_domain::goal::scope::GoalRevision)> {
		crate::apps::workspaces::repositories::goals::judgment_target(&mut **self.access.tx, task)
			.await
			.map_err(Into::into)
	}

	async fn connection_target(
		&mut self,
		call: &aidash_domain::identity::commands::connections::ConnectionCall,
		list: bool,
	) -> Result<()> {
		let (entry, action) = super::connections::authorization(
			self.bindings
				.ok_or(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?,
			call,
			list,
		)?;
		let resource = crate::authorization::catalog::resource(self.access, entry);
		self.access
			.require(&resource, action)
			.await
			.map_err(Into::into)
	}

	fn connection_owner(&self) -> Option<aidash_application::oauth_connections::Owner> {
		let root = self.access.subjects.first()?;
		super::super::approval_preferences::is_person(&self.access.snapshot.bundle, root).then(
			|| aidash_application::oauth_connections::Owner {
				tenant: self.access.identity.tenant.clone(),
				subject: root.clone(),
			},
		)
	}

	async fn connection_unowned(
		&mut self,
		call: &aidash_domain::identity::commands::connections::ConnectionCall,
		list: bool,
	) -> Result<Value> {
		super::connections::unowned(
			self.bindings
				.ok_or(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?,
			call,
			list,
		)
	}

	fn local_node(&self) -> &str {
		self.access.node_reference()
	}
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		self.access.resource(kind, id, attributes)
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.access
			.require(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.access.thread(id).await.map_err(Into::into)
	}
	async fn snapshot(&mut self, thread: Uuid) -> Result<Value> {
		self.access
			.thread_snapshot(thread)
			.await
			.map(|value| json!(value))
			.map_err(Into::into)
	}
	async fn observation(
		&mut self,
		thread: Uuid,
		offset: usize,
		limit: usize,
		exclude_run: Option<Uuid>,
	) -> Result<Value> {
		self.access
			.workspace_observation(thread, offset, limit, exclude_run)
			.await
			.map_err(Into::into)
	}
	async fn record(&mut self, thread: Uuid, kind: &str, id: Uuid) -> Result<Value> {
		let source = self.confirmed_input.map_or(thread, |input| input.thread);
		let mut record = self.access.thread_record(source, kind, id).await?;
		if let Some(input) = self.confirmed_input {
			if kind == "attachment" {
				input.check_attachment(id, &record)?;
			} else if let Some(files) = record["attachments"].as_array_mut() {
				files.retain(|file| {
					input
						.attachments
						.iter()
						.any(|pin| file["id"] == json!(pin.id))
				});
			}
		}
		Ok(record)
	}
	async fn children(&mut self, thread: Uuid, parent: Uuid) -> Result<Value> {
		self.access
			.thread_children(thread, parent)
			.await
			.map(|value| json!(value))
			.map_err(Into::into)
	}
	async fn discover(
		&mut self,
		thread: Uuid,
		search: &aidash_domain::registry::Search,
	) -> Result<aidash_domain::federation::DiscoveryCards> {
		let result: NativeResult<aidash_domain::federation::DiscoveryCards> = async {
			// The Node of the Home Task asks, as the grant's root subject under the
			// chain the command's lease holds, exactly as a person's discovery
			// does (#654). Only the cards a model sees leave this Node.
			let node = self.access.thread_node(thread).await?;
			let discovery = crate::authorization::peer::discovery::discover_in(
				self.runtime,
				self.access,
				Some(node),
				search,
			)
			.await?;
			Ok(aidash_domain::federation::DiscoveryCards::from(&discovery))
		}
		.await;
		result.map_err(Into::into)
	}
	async fn created_by_grant(&mut self, grant: Uuid, child: Uuid) -> Result<bool> {
		let result: NativeResult<bool> = async {
let created_by_grant: bool = { let query_bind_1 = grant; let query_bind_2 = child; crate::database::native::query_scalar(&Query::select()
						.expr(SimpleExpr::CustomWithExpr("(EXISTS (SELECT 1 FROM authorization_remote_outputs WHERE grant_id=? AND resource_kind='task' AND resource_id=?))".to_owned(), vec![Expr::value(query_bind_1.to_owned()).into(), Expr::value(query_bind_2.to_owned()).into()]))
						.to_string(PostgresQueryBuilder))
				.scalar_one(&mut **self.access.tx)
				.await? };
            Ok(created_by_grant)
        }.await;
		result.map_err(Into::into)
	}
	async fn apply(&mut self, context: WriteContext<'_>, effect: Effect<'_>) -> Result<Applied> {
		let WriteContext {
			task,
			owner,
			key,
			admission,
		} = context;
		let result: NativeResult<Applied> = async {
			let ending_grant = match &effect {
				Effect::Complete { .. } => self.grant_ending_with(task.id).await?,
				Effect::Transition { next, .. } if next.is_terminal() => {
					self.grant_ending_with(task.id).await?
				}
				_ => None,
			};
			let store = &self.runtime.store;
			let (value, output_id) = match effect {
				Effect::Connection {
					owner: person,
					call,
					list,
				} => {
					let grant = self
						.access
						.read_grant
						.ok_or(crate::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotGranted,
						))?;
					let value = super::connections::execute(
						store,
						self.bindings.ok_or(crate::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotGranted,
						))?,
						grant,
						admission,
						person,
						call,
						list,
					)
					.await?;
					(value, None)
				}
				Effect::HumanRequest { kind, prompt } => {
					let grant = self
						.access
						.read_grant
						.ok_or(crate::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotGranted,
						))?;
					let request = super::humans::create(
						&mut **self.access.tx,
						grant,
						admission,
						task.thread_id,
						kind,
						prompt,
						key,
					)
					.await?;
					self.send_node_question(task.id, grant, owner, &request)
						.await?;
					store
						.event(
							&mut self.access.tx,
							Some(task.thread_id),
							"task.remote_human_requested",
							json!({"task_id":task.id,"grant_id":grant,"request_id":request.id,"execution_node":owner}),
						)
						.await?;
					(json!(request), None)
				}
				Effect::Claim { revision, agent } => {
					let (claimed, finalization) = store
						.claim_in(&mut self.access.tx, task, revision, owner, agent, None)
						.await?;
					crate::apps::knowledge::repositories::bindings::claimed(
						store,
						&mut crate::semantic::service::Lease::Inherited(self.access),
						task.id,
						agent,
					)
					.await?;
					store
						.finish_claim_in(&mut self.access.tx, &claimed, finalization)
						.await?;
					(json!(claimed), None)
				}
				Effect::Transition {
					revision,
					next,
					through,
					reason,
					settlement,
				} => {
					// Only the declared kind crosses the Node boundary (#1848). A
					// frozen settlement says it too.
					let recorded = settlement.is_some_and(|record| {
						matches!(
							record.outcome(),
							aidash_domain::settlement::SettlementOutcome::RunAttempt {
								disposition: aidash_domain::settlement::RunDisposition::CouldNot { .. },
								..
							}
						)
					});
					let declared = (recorded
						|| reason == Some(aidash_domain::goal::TaskOutcome::CouldNot.as_str()))
					.then_some(aidash_domain::goal::OutcomeDeclaration {
						outcome: aidash_domain::goal::TaskOutcome::CouldNot,
						reason: None,
					});
					let ending = Ending {
						evidence: aidash_domain::settlement::AttemptEvidence {
							declared: declared.as_ref(),
							..Default::default()
						},
						received: settlement,
						..Default::default()
					};
					let card = if next.is_terminal() {
						crate::authorization::execution::conductor::settlement::lock_card(
							self.access.tx.native_mut(),
							task.id,
						)
						.await?
					} else {
						None
					};
					if matches!(
						next,
						aidash_domain::TaskStatus::Cancelled | aidash_domain::TaskStatus::Failed
					) {
						let grant =
							self.access
								.read_grant
								.ok_or(crate::Error::ForbiddenBecause(
									aidash_domain::ForbiddenReason::NotGranted,
								))?;
						self.close_run_questions(task.id, grant, admission).await?;
					}
					let mut value = if let Some(seq) = through {
						store
							.transition_remote_terminal_in(
								&mut self.access.tx,
								task.id,
								revision,
								owner,
								next,
								admission,
								crate::store::TerminalRunMessageInputs::Through(seq),
								&ending,
							)
							.await?
					} else {
						store
							.transition_in(
								&mut self.access.tx,
								task.id,
								revision,
								owner,
								next,
								&ending,
							)
							.await?
					};
					if declared.is_some() {
						crate::authorization::execution::conductor::settlement::could_not(
							&mut **self.access.tx,
							&mut value,
							None,
						)
						.await?;
					}
					if next.is_terminal() {
						crate::authorization::execution::conductor::settlement::failed(
							store,
							self.access.tx.native_mut(),
							card,
							&mut value,
							None,
							reason,
						)
						.await?;
					}
					if let Some(reason) = reason {
						store
							.event(
								&mut self.access.tx,
								Some(task.thread_id),
								"remote_run.failed",
								json!({"task_id":task.id,"remote_run_id":admission,"reason":reason}),
							)
							.await?;
					}
					(json!(value), None)
				}
				Effect::AbandonUnassigned { ids } => {
					let abandoned = store
						.abandon_unassigned_for_in(
							&mut self.access.tx,
							task.id,
							owner,
							Some(admission),
							ids,
						)
						.await?;
					(json!({"abandoned":abandoned}), None)
				}
				Effect::ChildGoal { child, goal } => {
					use crate::apps::workspaces::repositories::goals;
					let task = goals::locked_task(&mut **self.access.tx, child).await?;
					goals::change(
						&mut **self.access.tx,
						&task,
						owner,
						goals::Change {
							goal: Some(goal.to_owned()),
							expected_revision: task.revision,
							resume: false,
							operation_id: None,
						},
					)
					.await?;
					(json!({"saved":true}), None)
				}
				Effect::GoalVerdict { verdict, revision } => {
					let recorded = crate::apps::workspaces::repositories::goals::record_at(
						&mut **self.access.tx,
						task.id,
						verdict,
						revision,
					)
					.await?;
					(json!(recorded), None)
				}
				Effect::Complete {
					completion,
					through,
					abandon,
					settlement,
				} => {
					let grant = self
						.access
						.read_grant
						.ok_or(crate::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotGranted,
						))?;
					// Enforce Completion Review policy authoritatively at Home for
					// remote Root Tasks so a remote Node cannot bypass `your_turn`
					// or publish before an authenticated human approval (ADR 0271).
					if !completion.failed()
						&& completion.outcome != Some(aidash_domain::goal::TaskOutcome::CouldNot)
						&& task.parent_id.is_none()
					{
						use reinhardt::db::orm::Model;
						let is_queue_item =
							crate::apps::execution::repositories::work_queue_signals::queue_item_root(
								self.access.tx.native_mut(),
								task.id,
							)
							.await? == Some(task.id);
						if !is_queue_item {
							let thread = crate::apps::workspaces::models::Thread::objects()
								.filter(
									crate::apps::workspaces::models::Thread::field_id()
										.eq(task.thread_id),
								)
								.all_with_executor(self.access.tx.as_mut())
								.await
								.map_err(reinhardt::core::exception::Error::from)?
								.pop();
							if let Some(thread) = thread {
								let space = crate::apps::workspaces::repositories::scratch::read(
									self.access.tx.as_mut(),
									&thread.tenant,
									thread.scratch_space_id,
								)
								.await?;
								let review_required = thread
									.completion_review
									.unwrap_or(space.is_some_and(|s| s.settings.completion_review));
								if review_required {
									let existing =
										crate::apps::execution::models::CompletionReviewRecord::objects()
											.filter(
												crate::apps::execution::models::CompletionReviewRecord::field_run_id()
													.eq(admission),
											)
											.filter(
												crate::apps::execution::models::CompletionReviewRecord::field_completion_key()
													.eq(key.to_owned()),
											)
											.all_with_executor(self.access.tx.as_mut())
											.await
											.map_err(reinhardt::core::exception::Error::from)?
											.pop();
									let approved =
										existing.as_ref().is_some_and(|r| r.status == "approved");
									if !approved {
										return Err(crate::Error::Conflict(
											"Completion Review required at Home before completing remote Root Task"
												.into(),
										));
									}
								}
							}
						}
					}
					self.close_run_questions(task.id, grant, admission).await?;
					let (_, message) = store
						.complete_remote_in(
							&mut self.access.tx,
							task.id,
							owner,
							key,
							completion,
							(admission, through),
							abandon,
							settlement,
						)
						.await?;
					for attachment in &message.attachments {
						self.record_output(grant, task.thread_id, "attachment", *attachment)
							.await?;
					}
					if !message.failed() {
						crate::authorization::execution::conductor::teams::returned(
							self.access,
							self.runtime,
							task,
							owner,
							&message.text,
							Some(message.message_id),
						)
						.await?;
					}
					(json!(message), Some(message.message_id))
				}
				Effect::CreateTask { task: new } => {
					let value = store
						.create_task_in(&mut self.access.tx, task.thread_id, new, owner, Some(key))
						.await?;
					let id = value.id;
					(json!(value), Some(id))
				}
				Effect::Delegate {
					child,
					agent,
					task_model,
				} => {
					crate::authorization::execution::set_task_model(
						self.access,
						child,
						task_model.as_ref(),
					)
					.await?;
					(
						json!(
							crate::authorization::execution::delegate_in(
								self.runtime,
								self.access,
								child,
								agent
							)
							.await?
						),
						None,
					)
				}
				Effect::Assign {
					child,
					policy,
					reason,
				} => (
					json!(
						crate::generation::assign_in_home(
							self.runtime,
							self.access,
							child,
							policy,
							reason
						)
						.await?
					),
					None,
				),
				Effect::Message { content, through } => {
					let value = if let Some(seq) = through {
						store
							.run_message_output_in(
								&mut self.access.tx,
								crate::store::FencedRunMessageOutput {
									thread: task.thread_id,
									task_id: task.id,
									run_id: admission,
									included_input_seq: seq,
									sender: owner,
									content,
									key,
								},
							)
							.await?
					} else {
						aidash_domain::nonempty(content, "message")?;
						store
							.remote_message_in(
								&mut self.access.tx,
								task.thread_id,
								owner,
								content,
								key,
								crate::store::RemotePost {
									task: task.id,
									attachments: &[],
								},
							)
							.await?
							.0
					};
					let id = value.id;
					(json!(value), Some(id))
				}
				Effect::ReserveInput { node, key, content } => {
					store
						.reserve_remote_run_message_in(
							&mut self.access.tx,
							task.id,
							admission,
							node,
							key,
							content,
						)
						.await?;
					(json!({"reserved":true}), None)
				}
				Effect::CommitInput { key, content, seq } => {
					store
						.commit_remote_run_message_in(
							&mut self.access.tx,
							task.id,
							admission,
							key,
							content,
							Some(seq),
						)
						.await?;
					(json!({"committed":true}), None)
				}
				Effect::DeliverInput { node, key, content } => {
					let full_key = format!("{node}:{}:{key}", task.id);
					let sender = format!("human@{node}");
					let value = store
						.run_message_delivery_in(
							&mut self.access.tx,
							crate::store::RunMessageDelivery {
								thread: task.thread_id,
								task_id: task.id,
								run_id: admission,
								sender: &sender,
								content,
								input_key: key,
								message_key: &full_key,
							},
						)
						.await?;
					(json!(value), None)
				}
				Effect::ReleaseInputs { node, keys } => {
					store
						.release_remote_run_message_in(
							&mut self.access.tx,
							task.id,
							admission,
							node,
							keys,
						)
						.await?;
					(json!({"acknowledged":true}), None)
				}
				Effect::Event { kind, data } => {
					store
						.event(&mut self.access.tx, Some(task.thread_id), kind, data)
						.await?;
					(json!({"recorded":true}), None)
				}
			};
			self.ending_grant = ending_grant;
			Ok(Applied { value, output_id })
		}
		.await;
		result.map_err(Into::into)
	}
	async fn record_output(
		&mut self,
		grant: Uuid,
		thread: Uuid,
		kind: &str,
		id: Uuid,
	) -> Result<()> {
		let result: NativeResult<()> = async {
			crate::database::native::query(
				&Query::insert()
					.into_table(Alias::new("authorization_remote_outputs"))
					.columns(
						[
							"grant_id",
							"thread_id",
							"resource_kind",
							"resource_id",
							"tenant",
						]
						.map(Alias::new),
					)
					.from_subquery(((1..=5).map(|i| Expr::cust(format!("${i}")))).fold(
						reinhardt::query::Query::select(),
						|mut select, expr| {
							select.expr(expr);
							select
						},
					))
					.on_conflict(
						OnConflict::columns([
							"grant_id",
							"thread_id",
							"resource_kind",
							"resource_id",
						])
						.do_nothing()
						.to_owned(),
					)
					.to_string(PostgresQueryBuilder),
			)
			.bind(grant)
			.bind(thread)
			.bind(kind)
			.bind(id)
			.bind(&self.access.identity.tenant)
			.execute(&mut **self.access.tx)
			.await?;
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn human_read(
		&mut self,
		grant: Uuid,
		admission: Uuid,
		id: Uuid,
	) -> Result<aidash_domain::HumanRequest> {
		let requests = super::humans::read(&mut **self.access.tx, grant, false).await?;
		let request = requests
			.into_iter()
			.find(|r| r.id == id && r.run_id == admission)
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
		let binding = crate::authorization::remote::execution::binding(self.access, grant)
			.await?
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
		let task = self.access.task_read(binding.task_id).await?;
		let resource = self.access.task_resource(&task).await?;
		self.access
			.require(
				&self.access.resource(
					"human_request",
					format!("{}/human_requests/{id}", self.access.node_reference()),
					resource.attributes,
				),
				"human.read",
			)
			.await?;
		Ok(request)
	}
	async fn history(
		&mut self,
		thread: Uuid,
		task: Uuid,
		node: &str,
		offset: usize,
	) -> Result<Vec<Message>> {
		let result: NativeResult<Vec<Message>> = async {
			let rows: Vec<crate::domain::Message> = {
				let query_bind_1 = thread;
				let query_bind_2 = format!("{node}:{}:%", task);
				let query_bind_3 = format!("human@{node}");
				aidash_server::database::query_as(
					&Query::select()
						.column(Asterisk)
						.from(Alias::new("messages"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(thread_id=? AND idempotency_key LIKE ? AND sender=?)".to_owned(),
							vec![
								Expr::value(query_bind_1.to_owned()).into(),
								Expr::value(query_bind_2.to_owned()).into(),
								Expr::value(query_bind_3.to_owned()).into(),
							],
						))
						.order_by(Alias::new("created_at"), reinhardt::query::Order::Asc)
						.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
						.limit(4)
						.offset(offset as u64)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **self.access.tx)
				.await?
			};
			Ok(rows)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn persist_replay(
		&mut self,
		grant: Uuid,
		task: Uuid,
		key: &str,
		digest: &str,
		result: &Value,
	) -> Result<()> {
		super::persist_replay(self.access, grant, task, key, digest, result)
			.await
			.map_err(Into::into)
	}
	async fn live(&mut self, grant: Uuid) -> Result<bool> {
		// Recheck revocation after journaling even when this command itself
		// ended the activated Run. No subsequent command inherits that fact.
		if self.ending_grant.take() == Some(grant) {
			return self
				.grant_matches(grant, Expr::col("revoked").not())
				.await
				.map_err(Into::into);
		}
		crate::authorization::remote::live(self.access, grant)
			.await
			.map_err(Into::into)
	}
	async fn thread_search(&mut self, _thread: Uuid, _input: &Value) -> Result<Value> {
		Err(aidash_application::Error::Internal(
			"remote thread_search must execute outside the command transaction (ADR 0234)".into(),
		))
	}
	async fn memory_start_l0(&mut self, grant: Uuid, _share_intended: bool) -> Result<Value> {
		// A grant never gets Personal L0, so sharing intent has nothing to omit.
		let memory = crate::apps::knowledge::services::memory_lookup::l0::remote_start_l0(
			&self.runtime.store,
			self.access,
			grant,
			self.bindings,
		)
		.await?;
		Ok(serde_json::to_value(memory)?)
	}
	async fn memory_hydrate_l0(
		&mut self,
		grant: Uuid,
		documents: &[aidash_domain::memory::l0::DeliveredDocument],
	) -> Result<Value> {
		let content = crate::apps::knowledge::services::memory_lookup::l0::remote_hydrate_l0(
			&self.runtime.store,
			self.access,
			grant,
			self.bindings,
			documents,
		)
		.await?;
		Ok(content)
	}
	async fn memory_lookup(
		&mut self,
		grant: Uuid,
		operation: &str,
		mut input: Value,
	) -> Result<Value> {
		let pin = self
			.bindings
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
		let binding = pin.operation(operation)?;
		let agent = pin
			.definitions
			.iter()
			.find(|entry| entry.identity == pin.agent)
			.ok_or_else(|| {
				aidash_application::Error::Internal(
					"the pinned bindings lack their own Agent definition".into(),
				)
			})?;
		let config: aidash_domain::registry::bindings::AgentBindings =
			aidash_domain::registry::bindings::AgentBindings::from_stored(
				agent.definition.config.clone(),
			)?;
		if config.excludes_memory_tool(&pin.agent, &binding.identity.id) {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		}
		binding.narrow.apply(&mut input)?;
		let (request, ere) = aidash_domain::memory::lookup::Lookup::parse(operation, input)?;
		let data = crate::apps::knowledge::services::memory_lookup::remote(
			&self.runtime.store,
			self.access,
			grant,
			request,
			ere,
		)
		.await?;
		Ok(serde_json::to_value(data)?)
	}
	async fn memory_amend(
		&mut self,
		grant: Uuid,
		admission: Uuid,
		_key: &str,
		edit: &aidash_domain::memory::edit::Amend,
	) -> Result<Value> {
		crate::apps::knowledge::services::memory_edit::remote(
			&self.runtime.store,
			self.access,
			grant,
			admission,
			edit,
		)
		.await
		.map_err(Into::into)
	}
}
