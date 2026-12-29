//! Receiver scopes retain one authority transaction across every protected effect.
use crate::Result;
use aidash_domain::{
	Run,
	federation::execution::{
		Description,
		admission::{InspectInput, Record, RemoteExecutionControl, ToolAskTarget},
	},
	federation::tool_lists::ToolList,
	generation::remote::Ancestor,
	identity::execution::ExecutionPrincipal,
	nodes::NodeName,
	policy::{PolicyBundle, Resource},
	registry::{EntityRef, Entry},
	run_state::RunInspection,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;
/// Content-free wait evidence read alongside the receiver's Run.
#[derive(Default)]
pub struct PeerWait {
	pub wait_resolver: Option<aidash_domain::run_state::WaitResolverSummary>,
	pub intervention: Option<aidash_domain::intervention::Summary>,
}

#[async_trait]
pub trait PeerInspectionScope: Send {
	/// The Deployment identity used by Registry references.
	fn node_id(&self) -> &str;
	/// The address of the receiving Node, which an inspection reports.
	fn receiver_address(&self) -> String;
	async fn conductor_model(&mut self) -> Result<Option<aidash_domain::TaskModel>> {
		Ok(None)
	}
	/// The receiving Node's name and current label/default policy attributes.
	async fn receiver_resource(&mut self) -> Result<Resource>;
	fn identity(&self) -> ExecutionPrincipal;
	fn bundle(&self) -> &PolicyBundle;
	fn subjects(&self) -> &[String];
	fn push_subject(&mut self, subject: String);
	async fn invalid_executor(&mut self, resource: &Resource) -> Result<()>;
	async fn record_binding_refusal(&mut self, resource: &Resource, code: &str) -> Result<()>;
	/// The receiver's Allowance and Block for a registered Home. Same-Tenant Nodes have no lists.
	async fn federation_tool_lists(&mut self, home: &str) -> Result<Option<(ToolList, ToolList)>>;
	fn context(&mut self) -> &mut Value;
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource;
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()>;
	async fn generation(&mut self, source: &str, input: &InspectInput) -> Result<Option<Value>>;
	async fn entry(&mut self, reference: &EntityRef, action: &str) -> Result<Entry>;
	async fn latest_agent(&mut self, _reference: &EntityRef) -> Result<EntityRef> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}

	/// [`Self::entry`] for a closure definition that only the closure agents
	/// `users` use directly, so its Catalog Approval restriction applies to them.
	async fn closure_entry(
		&mut self,
		reference: &EntityRef,
		action: &str,
		users: &[EntityRef],
	) -> Result<Entry>;
	fn entry_resource(&self, entry: &Entry) -> Resource;
	async fn active_installation(&mut self, entry: &Entry) -> Result<bool>;
	async fn pinned_installation(&mut self, entry: &Entry) -> Result<()>;
	async fn bindings(
		&mut self,
		entry: &Entry,
		_selection: Option<&aidash_domain::TaskModel>,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
		let _ = entry;
		Err(crate::Error::Invalid(
			"Receiver Binding admission is required".into(),
		))
	}
	async fn lineage(&mut self) -> Result<Vec<Ancestor>>;
}
/// Current receiver authority. A worker checking an admitting Run borrows
/// this scope and cannot commit or roll back the caller's transaction.
#[async_trait]
pub trait PeerReceiverScope: PeerInspectionScope {
	async fn existing(&mut self, source: &str, grant: Uuid) -> Result<Option<Uuid>>;
	async fn receiver_live(&mut self, expires: DateTime<Utc>) -> Result<bool>;
	async fn required_record(&mut self, id: Uuid) -> Result<Record>;
	async fn require_active(&mut self, description: &Description, id: Uuid) -> Result<()>;
	fn worker(&mut self, durable: bool);
	/// Keep the Home's Thread corpus digest from the describe reply that
	/// refreshed this worker authority, for the Run's Retrieval Key (#191).
	fn corpus_digest(&mut self, digest: Option<String>);
	/// Keep the tools the Home's Description requests for this Run, so the Run's tool calls
	/// read them without describing the grant again (ADR 0139). `None` when it carries none.
	fn tool_request(
		&mut self,
		request: Option<aidash_domain::federation::tool_lists::FederationToolRequest>,
	);
	async fn activation_wait(&mut self, run: &RunInspection) -> Result<PeerWait>;
	async fn activation_run(&mut self, id: Uuid) -> Result<Option<Run>>;
}
#[async_trait]
pub trait PeerAdmissionScope: PeerReceiverScope + Sized {
	async fn lock_admission(&mut self, source: &str, description: &Description) -> Result<()>;
	async fn legacy_conflict(
		&mut self,
		source: &str,
		description: &Description,
		grant: Uuid,
	) -> Result<bool>;
	async fn insert(
		&mut self,
		source: &str,
		grant: Uuid,
		description: &Description,
		proposed: Uuid,
	) -> Result<()>;
	async fn admitted(&mut self, source: &str, grant: Uuid) -> Result<Option<Record>>;
	async fn admission_live(&mut self, expires: DateTime<Utc>) -> Result<bool>;
	async fn bind_foreign(
		&mut self,
		description: &Description,
		id: Uuid,
		activate: bool,
	) -> Result<()>;
	/// Save the Request of `description`, which the Home has just described, on the admission
	/// `id`, for the checks that read it without a Home connection: Read Recheck withdrawals,
	/// Live previews, Subnode members and egress (ADR 0139, decision 12). Only when the
	/// admission still binds this scope's authority to `description`
	/// ([`Record::matches`]) and stores another Request.
	///
	/// It writes in a short transaction of its own that never waits for the admission row: a
	/// lease of the same Run, this scope's included once it reads the record, holds a share of
	/// that row while its transaction stays open, and waiting for it could wait forever. A
	/// row another transaction holds is left for the Run's next worker boundary.
	async fn save_tool_request(&mut self, id: Uuid, description: &Description) -> Result<()>;
	async fn activation_record(&mut self, id: Uuid) -> Result<Option<Record>>;
	async fn lock_activation(&mut self, source: &str, description: &Description) -> Result<()>;
	async fn insert_run(&mut self, source: &str, id: Uuid, description: &Description)
	-> Result<()>;
	async fn accept_message(
		self,
		id: Uuid,
		sender: &str,
		content: &str,
		key: &str,
		limit: usize,
	) -> Result<()>;
	async fn finish(self, result: Result<()>) -> Result<()>;
}
#[async_trait]
pub trait PeerAdmissionRecords: Send + Sync {
	async fn record(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<Option<Record>>;
	async fn description(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<Value>;
}
#[async_trait]
pub trait AdmissionMessages: Send + Sync {
	async fn reserve(
		&self,
		outside: &mut crate::OutsideTx,
		key: &str,
		content: &str,
	) -> Result<bool>;
	async fn release(&self, outside: &mut crate::OutsideTx, key: &str) -> Result<()>;
	async fn commit(&self, outside: &mut crate::OutsideTx, key: &str, content: &str) -> Result<()>;
}
#[async_trait]
pub trait PeerAdmissionRepository: PeerAdmissionRecords {
	type Scope: PeerAdmissionScope;
	fn node_id(&self) -> &str;
	/// A callback to `source`, sent from the receiving Node `receiver`.
	async fn request(
		&self,
		outside: &mut crate::OutsideTx,
		receiver: &NodeName,
		source: &str,
		path: &str,
		input: &Value,
	) -> Result<Value>;
	async fn mapped(
		&self,
		outside: &mut crate::OutsideTx,
		receiver: &NodeName,
		source: &str,
		subject: &str,
	) -> Result<Self::Scope>;
	async fn verify_record(
		&self,
		outside: &mut crate::OutsideTx,
		id: Uuid,
		source: &str,
	) -> Result<Option<Record>>;
	async fn status_record(
		&self,
		outside: &mut crate::OutsideTx,
		source: &str,
		grant: Uuid,
	) -> Result<Option<Record>>;
	async fn status_run(
		&self,
		outside: &mut crate::OutsideTx,
		id: Uuid,
		source: &str,
	) -> Result<Option<(RunInspection, PeerWait)>>;
	async fn leaf_record(
		&self,
		outside: &mut crate::OutsideTx,
		source: &str,
		grant: Uuid,
		id: Uuid,
	) -> Result<Option<Record>>;
	async fn run(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<Run>;
	async fn inspect_run(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<RunInspection>;
	/// Cancel and project the exact response atomically from its receiver binding.
	async fn cancel_admission(
		&self,
		outside: &mut crate::OutsideTx,
		admitted: &crate::federation::inbound::Admitted,
		request: &crate::federation::inbound::RequestDigest<'_>,
		id: Uuid,
		grant: Uuid,
	) -> Result<aidash_domain::federation::execution::admission::Activation>;
	async fn control(
		&self,
		outside: &mut crate::OutsideTx,
		id: Uuid,
		action: &RemoteExecutionControl,
		tool_ask: Option<&ToolAskTarget>,
	) -> Result<(RunInspection, PeerWait)>;
	/// Decline the call the Run is paused on and let it go on, as the Run's Home. `Conflict`
	/// when the Run is no longer paused on that call.
	async fn decline_call(
		&self,
		outside: &mut crate::OutsideTx,
		id: Uuid,
		call: &str,
		rest_of_run: bool,
		tool_ask_key: Option<&str>,
	) -> Result<(
		RunInspection,
		PeerWait,
		aidash_domain::run_state::PausedCall,
	)>;
	fn messages(&self, run: &Run) -> Box<dyn AdmissionMessages + '_>;
	async fn message_limit(&self, outside: &mut crate::OutsideTx, run: &Run) -> Result<usize>;
	async fn message_recorded(
		&self,
		outside: &mut crate::OutsideTx,
		id: Uuid,
		key: &str,
		content: &str,
	) -> bool;
	async fn deliver(&self, outside: &mut crate::OutsideTx, run: &Run) -> Result<()>;
	fn notify(&self);
}

pub mod mappings;
