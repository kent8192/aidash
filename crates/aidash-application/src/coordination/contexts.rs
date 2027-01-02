//! What the host keeps for each Run and shows to no other.
use super::*;
use std::collections::btree_map;

/// Where a Run's context keeps what it said to its model so far. It can be megabytes, so a look at
/// a Workspace leaves it out.
pub const CONVERSATION: &str = "harness";

/// The private contexts of the Runs of a Task. A copy shares them all, and a change copies only the
/// one that it is made to.
#[derive(Clone, Debug, Default)]
pub struct Contexts {
	by_run: BTreeMap<RunId, Arc<Value>>,
	lacks_conversations: bool,
	/// The Runs whose conversation alone stayed in the repository.
	left_out: BTreeSet<RunId>,
}

impl Contexts {
	pub fn get(&self, run: &RunId) -> Option<&Value> {
		self.by_run.get(run).map(|context| &**context)
	}

	pub fn get_mut(&mut self, run: &RunId) -> Option<&mut Value> {
		self.by_run.get_mut(run).map(Arc::make_mut)
	}

	pub fn insert(&mut self, run: RunId, context: Value) {
		self.by_run.insert(run, Arc::new(context));
	}

	pub fn entry(&mut self, run: RunId) -> Entry<'_> {
		Entry(self.by_run.entry(run))
	}

	/// Whether `run` has the same context here and in `other`. Those that nobody changed since one
	/// was copied from the other are not compared.
	pub fn is_same(&self, other: &Self, run: RunId) -> bool {
		match (self.by_run.get(&run), other.by_run.get(&run)) {
			(Some(one), Some(two)) => Arc::ptr_eq(one, two) || one == two,
			(None, None) => true,
			_ => false,
		}
	}

	/// To take a conversation that is left out for one that never began would lose track of the
	/// Run's steps, so that is an error.
	pub(super) fn require(&self, key: &str) -> Result<()> {
		if self.lacks_conversations && key == CONVERSATION {
			return Err(Error::Internal(
				"A look at a Workspace leaves out the conversations of its Runs".into(),
			));
		}
		Ok(())
	}

	/// Go without the conversation of a Run that has ended: it takes no more steps, so nobody
	/// needs it to change the Workspace. Unlike after
	/// [`WorkspaceState::leave_out_conversations`], this can be saved, and a repository then keeps
	/// the conversation that it has.
	pub fn leave_out_conversation_of(&mut self, run: RunId) {
		self.left_out.insert(run);
		if let Some(context) = self.by_run.get_mut(&run) {
			forget_conversation(context);
		}
	}

	/// Whether the conversation of `run` may exist though its context here has none.
	pub fn is_conversation_left_out(&self, run: RunId) -> bool {
		self.lacks_conversations || self.left_out.contains(&run)
	}

	fn leave_out_conversations(&mut self) {
		self.lacks_conversations = true;
		self.by_run.values_mut().for_each(forget_conversation);
	}
}

fn forget_conversation(context: &mut Arc<Value>) {
	if context.get(CONVERSATION).is_some()
		&& let Some(context) = Arc::make_mut(context).as_object_mut()
	{
		context.remove(CONVERSATION);
	}
}

impl std::ops::Index<&RunId> for Contexts {
	type Output = Value;
	fn index(&self, run: &RunId) -> &Value {
		&self.by_run[run]
	}
}

impl<'a> IntoIterator for &'a Contexts {
	type Item = (&'a RunId, &'a Value);
	type IntoIter = std::iter::Map<
		btree_map::Iter<'a, RunId, Arc<Value>>,
		fn((&'a RunId, &'a Arc<Value>)) -> (&'a RunId, &'a Value),
	>;
	fn into_iter(self) -> Self::IntoIter {
		self.by_run.iter().map(|(run, context)| (run, &**context))
	}
}

/// The place of one Run in [`Contexts`].
pub struct Entry<'a>(btree_map::Entry<'a, RunId, Arc<Value>>);

impl<'a> Entry<'a> {
	pub fn or_insert_with(self, context: impl FnOnce() -> Value) -> &'a mut Value {
		Arc::make_mut(self.0.or_insert_with(|| Arc::new(context())))
	}
}

impl WorkspaceState {
	/// Make this a state to look at, as a repository gives it to
	/// [`read_workspace`](crate::ports::WorkspaceRepository::read_workspace). Never save it.
	pub fn leave_out_conversations(&mut self) {
		for state in self.tasks.values_mut() {
			state.contexts.leave_out_conversations();
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	/// Every transaction copies the state of the Workspace to see what changed, and saves by it.
	#[test]
	fn a_copy_shares_all_contexts_but_the_one_that_changes() {
		let (one, two) = (
			RunId::new(uuid::Uuid::new_v4()),
			RunId::new(uuid::Uuid::new_v4()),
		);
		let mut before = Contexts::default();
		before.insert(one, json!({CONVERSATION: ["a"]}));
		before.insert(two, json!({CONVERSATION: ["b"]}));

		let mut after = before.clone();
		after.get_mut(&one).unwrap()["engine"] = json!("aidash");
		assert!(Arc::ptr_eq(&before.by_run[&two], &after.by_run[&two]));
		assert!(after.is_same(&before, two));
		assert!(!after.is_same(&before, one));
		assert_eq!(before[&one], json!({CONVERSATION: ["a"]}));

		after.insert(one, before[&one].clone());
		assert!(after.is_same(&before, one), "equal, though not shared");
		assert!(!after.is_same(&Contexts::default(), one));
		assert!(after.is_same(&before, RunId::new(uuid::Uuid::new_v4())));
	}

	#[test]
	fn a_conversation_that_is_left_out_is_not_taken_for_none() {
		let run = RunId::new(uuid::Uuid::new_v4());
		let mut contexts = Contexts::default();
		contexts.insert(run, json!({CONVERSATION: ["a"], "engine": "aidash"}));
		let whole = contexts.clone();
		contexts.leave_out_conversations();
		assert_eq!(contexts[&run], json!({"engine": "aidash"}));
		assert!(contexts.require(CONVERSATION).is_err());
		contexts.require("engine").unwrap();
		whole.require(CONVERSATION).unwrap();
		assert_eq!(whole[&run][CONVERSATION], json!(["a"]));
		assert!(!whole.is_conversation_left_out(run));
		assert!(contexts.is_conversation_left_out(run));
	}

	#[test]
	fn the_conversation_of_one_run_is_left_out_without_the_others() {
		let (ended, active) = (
			RunId::new(uuid::Uuid::new_v4()),
			RunId::new(uuid::Uuid::new_v4()),
		);
		let mut contexts = Contexts::default();
		for run in [ended, active] {
			contexts.insert(run, json!({CONVERSATION: ["a"], "engine": "aidash"}));
		}
		contexts.leave_out_conversation_of(ended);
		assert_eq!(contexts[&ended], json!({"engine": "aidash"}));
		assert_eq!(contexts[&active][CONVERSATION], json!(["a"]));
		contexts.require(CONVERSATION).unwrap();

		// Every transaction saves by comparing with a copy, so the copy has to know it too.
		let mut copy = contexts.clone();
		copy.get_mut(&ended).unwrap()["live_preview"] = json!({"id": 1});
		assert!(copy.is_conversation_left_out(ended));
		assert!(!copy.is_conversation_left_out(active));
		assert!(!copy.is_same(&contexts, ended));
	}
}
