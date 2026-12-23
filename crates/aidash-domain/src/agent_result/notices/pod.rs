//! What Aidash says about Task Pods, Task Layers and Scratch Space.

use super::super::{AgentNotice, Notify, Quote, QuoteAuthor, named};
use crate::{agent_code, statement};
use chrono::{DateTime, SecondsFormat, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

/// Whether a saved tree of the Layer can be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SavedTree {
	Readable,
	Absent,
	Unconfirmed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "pod", rename_all = "snake_case")]
pub enum PodNotice {
	/// Why an earlier Layer cannot be continued as it is.
	Restart {
		reason: String,
		saved: SavedTree,
	},
	Discarded {
		task: Uuid,
		by: String,
		at: DateTime<Utc>,
	},
	FreshStart,
	/// A Stint Rebase could not confirm the Layer is idle.
	RunnerPin,
	/// The saved checkpoint a Stint Rebase reads is being prepared.
	TreePin,
	/// What the Layer's storage reading says.
	Storage {
		words: String,
	},
	/// A command in the background ended. Its report follows.
	BackgroundExit {
		operation: Uuid,
	},
	SessionReset,
	/// Paths a completion did not Fold.
	NotFolded {
		paths: Vec<String>,
		more: usize,
	},
	/// Paths of a child's files that the Fold refused, each with its reason.
	FoldConflicts {
		child: Uuid,
		conflicts: Vec<String>,
	},
	ChildPreparing {
		child: Uuid,
	},
	/// A completed child did not hand over all its files.
	ChildWithheld {
		child: Uuid,
		reason: String,
	},
	/// A Stint Rebase met conflicting paths, each with its reason.
	RebaseConflicts {
		paths: Vec<String>,
	},
	/// The saved checkpoint a Stint Rebase reads cannot be read.
	CheckpointUnreadable {
		error: String,
	},
	/// The Task continues in the Layer of the Task a restart replaced.
	TakenOver {
		from: Uuid,
	},
	/// Where the tree of a retried Task came from.
	RetryBase {
		base: RetryBase,
	},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RetryBase {
	ReleasedTree,
	/// The previous attempt's Task has no Layer left.
	NoLayer {
		predecessor: Uuid,
	},
	PreviousLayer,
	LastCheckpoint,
	/// The previous Layer could not be read and has no verified checkpoint.
	Unreadable,
	/// The Task this one starts from has no Layer.
	SourceWithoutLayer {
		from: Uuid,
	},
	/// A Work Queue item copies the Layer of the Task it came from.
	SourceSnapshot {
		from: Uuid,
	},
	/// The Task this one starts from released its volume and kept the tree.
	SourceReleasedTree {
		from: Uuid,
	},
}

impl Notify for PodNotice {
	fn notice(&self) -> AgentNotice {
		match self {
			Self::Restart { reason, saved } => AgentNotice::new(
				agent_code!("task_layer_not_continued"),
				match saved {
					SavedTree::Readable => statement!(
						"The earlier Task Layer cannot be continued, for the reason quoted here. An earlier saved tree is readable; it may lack final changes."
					),
					SavedTree::Absent => statement!(
						"The earlier Task Layer cannot be continued, for the reason quoted here. No saved tree is readable."
					),
					SavedTree::Unconfirmed => statement!(
						"The earlier Task Layer cannot be continued, for the reason quoted here. Whether a saved tree is readable could not be confirmed."
					),
				},
			)
			.quoting(Quote::new(QuoteAuthor::Node, reason)),
			Self::Discarded { task, by, at } => AgentNotice::new(
				agent_code!("task_layer_discarded"),
				statement!(
					"The Task Layer of Task {task} was discarded; no copy exists. Who discarded it and when are named here.",
					task = *task
				),
			)
			.quoting(named(
				json!({"discarded_by": by, "discarded_at": at.to_rfc3339_opts(SecondsFormat::Secs, true)}),
			)),
			Self::FreshStart => AgentNotice::new(
				agent_code!("task_layer_fresh_start"),
				statement!(
					"The earlier work of this Task Layer was lost or discarded and no copy of it exists; this Stint starts from the Space Base."
				),
			),
			Self::RunnerPin => AgentNotice::new(
				agent_code!("space_base_pinned_runner"),
				statement!(
					"The Task is pinned to its previous Space Base because the Runner could not confirm the layer is idle."
				),
			),
			Self::TreePin => AgentNotice::new(
				agent_code!("space_base_pinned_checkpoint"),
				statement!(
					"The Task is pinned to its previous Space Base while its saved checkpoint is prepared for the Rebase."
				),
			),
			Self::Storage { words } => AgentNotice::new(
				agent_code!("task_layer_storage"),
				statement!("The storage of this Task Layer has a finding, quoted here."),
			)
			.quoting(Quote::new(QuoteAuthor::Node, words)),
			Self::BackgroundExit { operation } => AgentNotice::new(
				agent_code!("background_exit"),
				statement!(
					"Background operation {operation} ended. Its report follows this notice.",
					operation = *operation
				),
			),
			Self::SessionReset => AgentNotice::new(
				agent_code!("python_session_restarted"),
				statement!(
					"The Python session restarted because the Execution Pod was replaced; earlier variables and imports are gone."
				),
			),
			Self::NotFolded { paths, more } => AgentNotice::new(
				agent_code!("not_folded"),
				statement!(
					"Paths outside the Fold Scope were not Folded. They are named here; {more} more are not named.",
					more = *more
				),
			)
			.quoting(named(json!({"paths": paths}))),
			Self::FoldConflicts { child, conflicts } => AgentNotice::new(
				agent_code!("fold_conflicts"),
				statement!(
					"The files of child Task {child} were Folded except for the conflicting paths named here.",
					child = *child
				),
			)
			.quoting(named(json!({"conflicts": conflicts}))),
			Self::ChildPreparing { child } => AgentNotice::new(
				agent_code!("child_files_preparing"),
				statement!(
					"The files of the completed child Task {child} are still being prepared; a later Stint takes them in.",
					child = *child
				),
			),
			Self::ChildWithheld { child, reason } => AgentNotice::new(
				agent_code!("child_files_withheld"),
				statement!(
					"Child Task {child} did not hand over all its files, for the reason quoted here.",
					child = *child
				),
			)
			.quoting(Quote::new(QuoteAuthor::Node, reason)),
			Self::RebaseConflicts { paths } => AgentNotice::new(
				agent_code!("space_base_pinned_conflicts"),
				statement!(
					"The Task Layer remains pinned to its previous Space Base because of the conflicting paths named here."
				),
			)
			.quoting(named(json!({"conflicts": paths}))),
			Self::CheckpointUnreadable { error } => AgentNotice::new(
				agent_code!("space_base_pinned_unreadable"),
				statement!(
					"The Task is pinned to its previous Space Base because its saved checkpoint cannot be read; the failure is quoted here. A newer checkpoint can still be rebased."
				),
			)
			.quoting(Quote::new(QuoteAuthor::Node, error)),
			Self::TakenOver { from } => AgentNotice::new(
				agent_code!("task_layer_taken_over"),
				statement!(
					"This Task continues in the Task Layer of Task {from}, which a Topology restart replaced.",
					from = *from
				),
			),
			Self::RetryBase { base } => AgentNotice::new(
				agent_code!("task_layer_retry_base"),
				match base {
					RetryBase::ReleasedTree => statement!(
						"This retry continues from the previous attempt's saved tree; its Task Layer volume was released."
					),
					RetryBase::NoLayer { predecessor } => statement!(
						"The previous attempt's Task {predecessor} has no Task Layer left; this retry starts from an empty base.",
						predecessor = *predecessor
					),
					RetryBase::PreviousLayer => statement!(
						"This Task continues from the previous attempt's Task Layer."
					),
					RetryBase::LastCheckpoint => statement!(
						"The previous attempt's Task Layer could not be read, so this retry continues from its last verified checkpoint."
					),
					RetryBase::Unreadable => statement!(
						"The previous attempt's Task Layer could not be read and has no verified checkpoint; this retry starts from an empty base."
					),
					RetryBase::SourceSnapshot { from } => statement!(
						"This item starts from a snapshot of Task {from}'s Task Layer.",
						from = *from
					),
					RetryBase::SourceReleasedTree { from } => statement!(
						"This Task starts from the saved tree of Task {from}, whose Task Layer volume was released.",
						from = *from
					),
					RetryBase::SourceWithoutLayer { from } => statement!(
						"The Task {from} this Task starts from has no Task Layer, so it starts from the Space Base.",
						from = *from
					),
				},
			),
		}
	}
}
