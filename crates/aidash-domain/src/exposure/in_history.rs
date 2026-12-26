//! In-history exposure delivery (ADR 0188). A Run that uses it keeps its
//! Request Head, the instructions and top-level tools, fixed. Each Load and
//! Unload reaches the model as an Exposure Entry appended to the conversation
//! right after the step that made it. The head changes only at a head rewrite:
//! compaction or a Head Rebase.
use super::*;
use crate::agent_result::{CapabilityNotice, Notify};
use crate::provider::ToolCall;

/// The fixed dispatcher of an in-history route that cannot add a tool
/// definition mid-conversation. The model calls a loaded tool through it and
/// the Harness unwraps the call before anything else reads it.
pub const CAPABILITY_CALL: &str = "capability_call";

/// Reason prefix of a provider refusal of Exposure Entries. A transport
/// reports it as a rejected request with this reason, and the Run then falls
/// back to head rebuild (ADR 0188).
pub const EXPOSURE_ENTRIES_REJECTED: &str = "exposure_entries_rejected";

/// How a Run delivers Load/Unload to the model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExposureDelivery {
	/// Today's behaviour: every change rebuilds the Request Head.
	#[default]
	HeadRebuild,
	/// Changes are appended to the conversation as Exposure Entries.
	InHistory,
}

/// What the Request Head of an in-history Run carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HeadSnapshot {
	/// Tool names sent in the top-level tool list, including companions.
	pub tools: BTreeSet<String>,
	/// Skills whose bodies the instructions carry, eager first.
	pub skills: Vec<String>,
	/// `(alias, digest)` of every capability the head shows.
	pub exposed: Vec<(String, String)>,
	/// The capability index, frozen until the next rewrite.
	pub index: String,
	pub index_omitted: usize,
}
impl HeadSnapshot {
	fn of(selection: &Selection) -> Self {
		Self {
			tools: selection.tools.clone(),
			skills: selection.skills.clone(),
			exposed: selection.usage.exposed.clone(),
			index: selection.index.clone(),
			index_omitted: selection.index_omitted,
		}
	}
}

/// A capability whose definition an Exposure Entry made visible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Appended {
	pub alias: String,
	pub kind: CapabilityKind,
	pub digest: String,
}

/// What a step's activation puts into an Exposure Entry, before the Harness
/// resolves definitions and bodies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EntryPlan {
	/// Tool names whose definitions the Entry carries.
	pub tools: Vec<String>,
	/// Skill aliases whose bodies the Entry carries.
	pub skills: Vec<String>,
	pub unavailable: Vec<String>,
	pub available_again: Vec<String>,
}
impl EntryPlan {
	pub fn is_empty(&self) -> bool {
		self.tools.is_empty()
			&& self.skills.is_empty()
			&& self.unavailable.is_empty()
			&& self.available_again.is_empty()
	}
}

/// The outcome of applying a step's staged updates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Advance {
	/// The Entry to append, absent when nothing changed what the model sees.
	pub entry: Option<EntryPlan>,
	/// The updates did not fit the visible budget, so the head was rewritten
	/// and no Entry is needed (a Head Rebase).
	pub rebased: bool,
}

/// One resident Skill body inside an Exposure Entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EntrySkill {
	pub alias: String,
	/// The resident block, exactly as the head would carry it.
	pub text: String,
}

/// The history item appended where a Load or Unload takes effect. Recorded
/// once in the Context Journal and rendered from these bytes ever after.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExposureEntry {
	/// The head generation the Entry belongs to. It leaves the Context
	/// Projection once the head is rewritten.
	pub generation: u32,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub tools: Vec<ToolSpec>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub skills: Vec<EntrySkill>,
	/// Capabilities the model may no longer call.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub withdrawn: Vec<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub available_again: Vec<String>,
}
impl ExposureEntry {
	/// Skill bodies and notices, without tool definitions.
	pub fn notice_text(&self) -> String {
		let mut text = String::new();
		for skill in &self.skills {
			text.push_str(&skill.text);
		}
		let withdrawn = (!self.withdrawn.is_empty()).then_some(CapabilityNotice::Withdrawn {
			names: &self.withdrawn,
		});
		let again =
			(!self.available_again.is_empty()).then_some(CapabilityNotice::AvailableAgain {
				names: &self.available_again,
			});
		for notice in [withdrawn, again].into_iter().flatten() {
			text.push_str(&format!("\n{}\n", notice.notice().render()));
		}
		text
	}

	/// Tool definitions as text, for a route that cannot carry them as
	/// definitions. Such a route calls them through [`CAPABILITY_CALL`].
	pub fn tools_text(&self) -> String {
		if self.tools.is_empty() {
			return String::new();
		}
		let mut text = format!(
			"\nTools now available. Call one through {CAPABILITY_CALL} with its name as alias and its parameters as arguments:\n"
		);
		for tool in &self.tools {
			text.push_str(
				&json!({
					"name": tool.name,
					"description": tool.description,
					"parameters": tool.parameters,
				})
				.to_string(),
			);
			text.push('\n');
		}
		text
	}

	/// The whole Entry as one text: definitions, Skill bodies and notices.
	pub fn chat_text(&self) -> String {
		format!(
			"Capability update:{}{}",
			self.tools_text(),
			self.notice_text()
		)
	}
}

/// The dispatcher an in-history Chat route sends beside the Run's tools.
pub fn capability_call_spec() -> ToolSpec {
	ToolSpec {
		name: CAPABILITY_CALL.into(),
		description: "Call a tool that was announced after the conversation began. Pass the tool's name as alias and its parameters as arguments.".into(),
		parameters: json!({
			"type": "object",
			"properties": {
				"alias": {"type": "string", "description": "Name of the tool to call."},
				"arguments": {"type": "object", "description": "Parameters of that tool."},
			},
			"required": ["alias", "arguments"],
			"additionalProperties": false,
		}),
	}
}

/// Replace a [`CAPABILITY_CALL`] by the call it wraps. A wrapper that names
/// no alias or carries arguments that are no object stays as it is, so it
/// meets the same pre-dispatch refusal as any call to an unknown tool.
pub fn unwrap_capability_call(call: &mut ToolCall) -> bool {
	if call.name != CAPABILITY_CALL {
		return false;
	}
	let Some(alias) = call.arguments.get("alias").and_then(Value::as_str) else {
		return false;
	};
	let arguments = match call.arguments.get("arguments") {
		None | Some(Value::Null) => json!({}),
		Some(arguments @ Value::Object(_)) => arguments.clone(),
		Some(Value::String(text)) => match serde_json::from_str::<Value>(text) {
			Ok(arguments @ Value::Object(_)) => arguments,
			_ => return false,
		},
		Some(_) => return false,
	};
	call.name = alias.to_owned();
	call.arguments = arguments;
	true
}

impl ExposureState {
	pub fn in_history(&self) -> bool {
		self.delivery == Some(ExposureDelivery::InHistory)
	}

	/// Fix the Run's delivery the first time a request is built on a route
	/// that supports Exposure Entries. Only a Run that has not yet had a model
	/// turn (`fresh`) starts in-history; one that began before the route was
	/// switched on records head rebuild, so a switch flip never changes a
	/// Run's mode midway (ADR 0188). A route that does not support them
	/// records nothing, which leaves such Runs' state bytes as they were.
	pub fn decide_delivery(&mut self, supported: bool, fresh: bool) {
		if self.delivery.is_none() && supported && !self.fallback {
			self.delivery = Some(if fresh {
				ExposureDelivery::InHistory
			} else {
				ExposureDelivery::HeadRebuild
			});
		}
	}

	/// The head generation whose Exposure Entries the Context Projection
	/// renders; `None` renders none.
	pub fn visible_generation(&self) -> Option<u32> {
		self.in_history().then_some(self.head_generation)
	}

	/// The head an in-history request sends; `None` before the first one.
	pub fn head_view(&self) -> Option<&HeadSnapshot> {
		self.head.as_ref().filter(|_| self.in_history())
	}

	/// Rewrite the head when a staged update loads or unloads a provider-owned
	/// tool, so the next [`Self::advance`] installs it from the resulting
	/// Exposure set (a Head Rebase). The provider enables such a tool only
	/// from the request's own tool list: an Exposure Entry could neither
	/// enable nor withdraw it. Returns whether the head was rewritten.
	pub fn rebase_for_provider_tools(&mut self, provider_owned: impl Fn(&str) -> bool) -> bool {
		if self.head.is_none() || !self.in_history() {
			return false;
		}
		let touches = self.pending.iter().any(|update| {
			provider_owned(match update {
				ExposureUpdate::Load(loaded) => loaded.alias.as_str(),
				ExposureUpdate::Unload { alias } => alias.as_str(),
			})
		});
		if touches {
			self.rewrite_head();
		}
		touches
	}

	/// Rebuild the head at the next request, from the Exposure set it will
	/// see. Earlier Exposure Entries leave the projection with it.
	pub fn rewrite_head(&mut self) {
		if self.in_history() {
			self.head = None;
			self.appended.clear();
			self.head_generation += 1;
		}
	}

	/// The provider refused Exposure Entries: rebuild the head for the rest
	/// of the Run, the way a route without them always does.
	///
	/// Earlier Exposure Entries stay in history; they render no more because
	/// [`Self::visible_generation`] is `None` once delivery is head rebuild.
	pub fn fall_back(&mut self) {
		self.delivery = Some(ExposureDelivery::HeadRebuild);
		self.fallback = true;
		self.head = None;
		self.appended.clear();
	}

	pub(super) fn is_visible(&self, alias: &str, digest: &str) -> bool {
		self.head
			.as_ref()
			.is_some_and(|head| head.exposed.iter().any(|(a, d)| a == alias && d == digest))
			|| self
				.appended
				.iter()
				.any(|a| a.alias == alias && a.digest == digest)
	}

	/// Everything the model still sees: the head and every Entry since it.
	/// Budgets count this set, so an Unload frees nothing until a rewrite.
	pub fn visible_set(&self, catalog: &[Capability]) -> ExposureSet {
		let mut set = ExposureSet::default();
		let head = self
			.head
			.iter()
			.flat_map(|head| head.exposed.iter().map(|(a, _)| a));
		let entries = self.appended.iter().map(|appended| &appended.alias);
		for alias in head.chain(entries) {
			if let Some(capability) = find(catalog, alias) {
				set.add(capability);
			}
		}
		set
	}

	/// Whether the visible set exceeds a budget.
	pub fn visible_over_budget(&self, budgets: &DeferredBudgets, catalog: &[Capability]) -> bool {
		let set = self.visible_set(catalog);
		set.schema_bytes > budgets.schema_bytes || set.skill_bytes > budgets.skill_bytes
	}

	fn install_head(&mut self, budgets: &DeferredBudgets, catalog: &[Capability]) -> Result<()> {
		let selection = select(budgets, catalog, self)?;
		self.head = Some(HeadSnapshot::of(&selection));
		Ok(())
	}

	/// V5 also delivers newly available Journal intrinsics. Their authority
	/// comes from the current catalog after the Run's tool filter. A Run
	/// with a handed range can already have these definitions in its head.
	pub fn advance_with_journal(
		&mut self,
		budgets: &DeferredBudgets,
		catalog: &[Capability],
	) -> Result<Advance> {
		let mut advance = self.advance(budgets, catalog)?;
		if !self.in_history() {
			return Ok(advance);
		}
		let mut added = false;
		for tool in catalog.iter().filter(|c| {
			c.mandatory
				&& c.kind == CapabilityKind::Tool
				&& crate::context::journal_query::TOOLS.contains(&c.alias.as_str())
		}) {
			if self.is_visible(&tool.alias, &tool.digest) {
				continue;
			}
			if self
				.head
				.as_ref()
				.is_some_and(|head| head.tools.contains(&tool.alias))
				|| self.appended.iter().any(|entry| entry.alias == tool.alias)
			{
				return Err(Error::Conflict(
					"Journal tool changed during the Run".into(),
				));
			}
			self.appended.push(Appended {
				alias: tool.alias.clone(),
				kind: tool.kind,
				digest: tool.digest.clone(),
			});
			advance
				.entry
				.get_or_insert_default()
				.tools
				.push(tool.alias.clone());
			added = true;
		}
		if added && self.visible_over_budget(budgets, catalog) {
			self.rewrite_head();
			self.install_head(budgets, catalog)?;
			if self.visible_over_budget(budgets, catalog) {
				return Err(Error::Invalid(
					"Journal tools exceed the deferred budget".into(),
				));
			}
			return Ok(Advance {
				entry: None,
				rebased: true,
			});
		}
		Ok(advance)
	}

	/// Apply the updates staged by the last response and say what the model
	/// must be told. Without in-history delivery this is [`Self::activate`].
	///
	/// The first call of a Run, and the first after a head rewrite, installs
	/// the head from the resulting Exposure set and needs no Entry. A Load
	/// that no longer fits the visible budget rewrites the head instead (Head
	/// Rebase); `load` has already checked that the Exposure set itself fits.
	pub fn advance(
		&mut self,
		budgets: &DeferredBudgets,
		catalog: &[Capability],
	) -> Result<Advance> {
		if !self.in_history() {
			self.activate();
			return Ok(Advance::default());
		}
		if self.head.is_none() {
			self.activate();
			self.appended.clear();
			self.install_head(budgets, catalog)?;
			return Ok(Advance::default());
		}
		let updates = std::mem::take(&mut self.pending);
		if updates.is_empty() {
			return Ok(Advance::default());
		}
		let visible_before = self.visible_set(catalog);
		let appended_before = self.appended.clone();
		// Per alias in first-touch order: was it exposed before the batch, and
		// does the batch leave it loaded.
		let mut touched: Vec<(String, bool, bool)> = Vec::new();
		let mut rebase = false;
		for update in &updates {
			let (alias, loads) = match update {
				ExposureUpdate::Load(loaded) => (&loaded.alias, true),
				ExposureUpdate::Unload { alias } => (alias, false),
			};
			let position = match touched.iter().position(|(a, ..)| a == alias) {
				Some(position) => position,
				None => {
					let was = find(catalog, alias).is_some_and(|c| is_exposed(c, self));
					touched.push((alias.clone(), was, loads));
					touched.len() - 1
				}
			};
			touched[position].2 = loads;
			self.apply(update);
			if loads && !rebase && self.visible_over_budget(budgets, catalog) {
				rebase = true;
			}
		}
		if rebase {
			self.appended.clear();
			self.head_generation += 1;
			self.install_head(budgets, catalog)?;
			return Ok(Advance {
				entry: None,
				rebased: true,
			});
		}
		let mut plan = EntryPlan::default();
		let mut stray = Vec::new();
		for (alias, was_exposed, loaded) in &touched {
			let Some(capability) = find(catalog, alias) else {
				continue;
			};
			let newly = self
				.appended
				.iter()
				.any(|a| &a.alias == alias && !appended_before.contains(a));
			if *loaded {
				if newly {
					match capability.kind {
						CapabilityKind::Tool => {
							plan.tools.push(capability.alias.clone());
							plan.tools.extend(
								capability
									.companions
									.iter()
									.filter(|name| !visible_before.tools.contains(*name))
									.cloned(),
							);
						}
						CapabilityKind::Skill => plan.skills.push(capability.alias.clone()),
					}
				} else if !was_exposed {
					plan.available_again.push(alias.clone());
				}
			} else {
				if newly {
					stray.push(alias.clone());
				}
				if *was_exposed {
					plan.unavailable.push(alias.clone());
				}
			}
		}
		// A capability loaded and unloaded within one batch never appears.
		self.appended.retain(|a| !stray.contains(&a.alias));
		Ok(Advance {
			entry: (!plan.is_empty()).then_some(plan),
			rebased: false,
		})
	}
}
