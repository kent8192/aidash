//! Typed effects run inside the same source authority transaction as command admission.
use super::RemoteCommandScope;
use crate::Result;
use aidash_domain::{
	Message, NewTask, Task, TaskStatus,
	deliverable::Completion,
	policy::Resource,
	registry::{EntityRef, Entry},
	settlement::SettlementRecord,
};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;
pub struct WriteContext<'a> {
	pub task: &'a Task,
	pub owner: &'a str,
	pub key: &'a str,
	pub admission: Uuid,
}

/// Whether a delegated or assigned Task Model is an explicit override or an
/// inherited fallback that applies only when the locked Task has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskModelSelection {
	/// Explicitly chosen by the caller; replaces any existing selection on an OPEN Task.
	Explicit(aidash_domain::TaskModel),
	/// Inherited fallback; fills the Task only when its locked `task_model` is still `None`.
	Inherited(aidash_domain::TaskModel),
}

impl TaskModelSelection {
	pub fn model(&self) -> &aidash_domain::TaskModel {
		match self {
			Self::Explicit(model) | Self::Inherited(model) => model,
		}
	}

	pub fn is_inherited(&self) -> bool {
		matches!(self, Self::Inherited(_))
	}

	pub fn resolve<'a>(
		&'a self,
		current: Option<&'a aidash_domain::TaskModel>,
	) -> &'a aidash_domain::TaskModel {
		match self {
			Self::Explicit(model) => model,
			Self::Inherited(model) => current.unwrap_or(model),
		}
	}
}
pub enum Effect<'a> {
	Connection {
		owner: &'a crate::oauth_connections::Owner,
		call: &'a aidash_domain::identity::commands::connections::ConnectionCall,
		list: bool,
	},
	HumanRequest {
		kind: &'a str,
		prompt: &'a str,
	},
	Claim {
		revision: i64,
		agent: &'a Entry,
	},
	Transition {
		revision: i64,
		next: TaskStatus,
		through: Option<i64>,
		reason: Option<&'static str>,
		/// What the executing Node froze about the end (ADR 0253 Section 1).
		settlement: Option<&'a SettlementRecord>,
	},
	ChildGoal {
		child: Uuid,
		goal: &'a str,
	},
	GoalVerdict {
		verdict: &'a aidash_domain::goal::VerdictRecord,
		revision: aidash_domain::goal::scope::GoalRevision,
	},
	Complete {
		completion: &'a Completion,
		through: i64,
		/// Unassigned children abandoned in the transaction that completes
		/// the Task (#772).
		abandon: &'a [Uuid],
		/// What the executing Node froze about the end (ADR 0253 Section 1).
		settlement: Option<&'a SettlementRecord>,
	},
	/// Abandon Unassigned children now, without completing the Task.
	AbandonUnassigned {
		ids: &'a [Uuid],
	},
	CreateTask {
		task: &'a NewTask,
	},
	Delegate {
		task_model: Option<TaskModelSelection>,
		child: Uuid,
		agent: &'a EntityRef,
	},
	/// A `task_assign` forwarded to the Home: the Home's Generation policy decides, and the
	/// assignee is only an Agent of the Home's own Node.
	Assign {
		child: Uuid,
		policy: &'a str,
		reason: &'a str,
	},
	Message {
		content: &'a str,
		through: Option<i64>,
	},
	ReserveInput {
		node: &'a str,
		key: &'a str,
		content: &'a str,
	},
	CommitInput {
		key: &'a str,
		content: &'a str,
		seq: i64,
	},
	DeliverInput {
		node: &'a str,
		key: &'a str,
		content: &'a str,
	},
	ReleaseInputs {
		node: &'a str,
		keys: &'a [String],
	},
	Event {
		kind: &'a str,
		data: Value,
	},
}
pub struct Applied {
	pub value: Value,
	/// Identifier of the output whose future reads are scoped to this grant.
	pub output_id: Option<Uuid>,
}
#[async_trait]
pub trait RemoteCommandEffects: RemoteCommandScope {
	fn local_node(&self) -> &str;
	/// Check the admitted tool/resource and current tool authority, including before replay.
	async fn connection_target(
		&mut self,
		call: &aidash_domain::identity::commands::connections::ConnectionCall,
		list: bool,
	) -> Result<()>;
	/// Authoritative source-chain root, only when it is an enabled person.
	fn connection_owner(&self) -> Option<crate::oauth_connections::Owner> {
		None
	}
	/// Validate the admitted target without any personal lookup or replay access.
	async fn connection_unowned(
		&mut self,
		_call: &aidash_domain::identity::commands::connections::ConnectionCall,
		_list: bool,
	) -> Result<Value> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}

	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource;
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()>;
	async fn thread(&mut self, id: Uuid) -> Result<Resource>;
	async fn judgment_target(
		&mut self,
		task: Uuid,
	) -> Result<(Option<String>, aidash_domain::goal::scope::GoalRevision)>;

	async fn snapshot(&mut self, thread: Uuid) -> Result<Value>;
	/// `exclude_run` leaves that Run's own events out of the view (#942).
	async fn observation(
		&mut self,
		thread: Uuid,
		offset: usize,
		limit: usize,
		exclude_run: Option<Uuid>,
	) -> Result<Value>;
	async fn record(&mut self, thread: Uuid, kind: &str, id: Uuid) -> Result<Value>;
	async fn children(&mut self, thread: Uuid, parent: Uuid) -> Result<Value>;
	/// The Agents the Node of `thread` finds for the grant's chain, as the
	/// cards a model sees (#654): a Remote Grant Run discovers through its
	/// Home, which is where every Task it hands on is granted from.
	async fn discover(
		&mut self,
		thread: Uuid,
		search: &aidash_domain::registry::Search,
	) -> Result<aidash_domain::federation::DiscoveryCards>;
	async fn created_by_grant(&mut self, grant: Uuid, child: Uuid) -> Result<bool>;
	async fn apply(&mut self, context: WriteContext<'_>, effect: Effect<'_>) -> Result<Applied>;
	async fn record_output(
		&mut self,
		grant: Uuid,
		thread: Uuid,
		kind: &str,
		id: Uuid,
	) -> Result<()>;
	async fn human_read(
		&mut self,
		grant: Uuid,
		admission: Uuid,
		id: Uuid,
	) -> Result<aidash_domain::HumanRequest>;
	async fn history(
		&mut self,
		thread: Uuid,
		task: Uuid,
		node: &str,
		offset: usize,
	) -> Result<Vec<Message>>;
	async fn persist_replay(
		&mut self,
		grant: Uuid,
		task: Uuid,
		key: &str,
		digest: &str,
		result: &Value,
	) -> Result<()>;
	async fn live(&mut self, grant: Uuid) -> Result<bool>;
	/// A Thread search on the Home, text only. The Home authorizes `semantic.search` and
	/// `semantic.disclose` for the delegation chain. (ADR 0139)
	async fn thread_search(&mut self, _thread: Uuid, _input: &Value) -> Result<Value> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Run-start L0 index fetch for a Remote Grant Run, limited to what the
	/// grant authorizes on the Home (ADR 0126, 0241, 0242).
	async fn memory_start_l0(&mut self, _grant: Uuid, _share_intended: bool) -> Result<Value> {
		Ok(serde_json::Value::Null)
	}
	/// Re-check and hydrate only the delivered L0 index entries for a Remote
	/// Grant Run under live Home authority and disablement.
	async fn memory_hydrate_l0(
		&mut self,
		_grant: Uuid,
		_documents: &[aidash_domain::memory::l0::DeliveredDocument],
	) -> Result<Value> {
		Ok(serde_json::json!({"status": "empty"}))
	}
	/// A memory recall or reflection served from the grant's saved Home bindings: the
	/// published Thread bank and the Agent's participant bank. The banks come from the
	/// grant, never from the request. (ADR 0126, 0139)
	async fn memory_lookup(
		&mut self,
		_grant: Uuid,
		_operation: &str,
		_input: Value,
	) -> Result<Value> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// A memory write via Internal Preinstalled `Memory Edit`. It goes to the
	/// Agent's participant scope only. (ADR 0126, 0139, 0241, 0242)
	async fn memory_amend(
		&mut self,
		_grant: Uuid,
		_admission: Uuid,
		_key: &str,
		_edit: &aidash_domain::memory::edit::Amend,
	) -> Result<Value> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
}
