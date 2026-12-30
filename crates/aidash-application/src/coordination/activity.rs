//! The log of what Runs did. Both engines write it (ADR 0291).
use super::*;
use aidash_domain::{HarnessKind, run_activity::NewActivity};
use serde_json::Map;

/// Where a Run's context keeps how many steps were recorded of it.
const RECORDED: &str = "activities";

/// What a step is called whose own words name credentials.
const NEUTRAL_LABEL: &str = "tool_step";

impl WorkspaceState {
	/// Record a step of a Run, whether or not the Run has ended.
	///
	/// A step is never lost over its wording. A diff that mentions `../profile/api` reads like the
	/// path of a credential; such a step keeps its time, its cost and the bytes it read.
	pub fn record_activity(&mut self, task: TaskId, run: RunId, new: NewActivity) -> Result<()> {
		let harness = self.harness_kind(self.task(task)?.run(run)?)?;
		self.task_mut(task)?.record(run, harness, new)
	}
}

impl TaskState {
	fn record(&mut self, run: RunId, harness: HarnessKind, mut new: NewActivity) -> Result<()> {
		let sequence: u64 = self.kept(run, RECORDED)?.unwrap_or_default();
		// The clock of whoever saw the step is not the one that started it.
		new.finished_at = new.finished_at.map(|end| end.max(new.started_at));
		let row = |new| {
			RunActivity::record(
				Uuid::now_v7().into(),
				self.run(run)?,
				harness,
				sequence,
				new,
			)
			.map_err(Error::from)
		};
		let recorded = row(new.clone()).or_else(|_| {
			new.label = NEUTRAL_LABEL.into();
			new.status = new.status.filter(|status| {
				status
					.chars()
					.all(|c| c.is_ascii_alphanumeric() || c == '_')
			});
			new.payload = Map::new();
			row(new)
		})?;
		self.keep(run, RECORDED, &(sequence + 1))?;
		self.activities.push(recorded);
		Ok(())
	}
}
