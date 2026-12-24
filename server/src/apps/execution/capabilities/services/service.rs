//! Native file services adapt unchanged DTOs to shared application file workflows.
use super::contracts::*;
use crate::{
	Result,
	apps::execution::repositories::{
		operations::pods::{OutsideDone, OutsideWork},
		stored_files::StoredReader,
	},
	authorization::access::Access,
	domain::Run,
	registry::AgentConfig,
	store::Store,
};
use aidash_application::{
	OutsideTx,
	capabilities::files::{
		self as application,
		stored::{StoredAnswer, StoredQuery},
	},
};
use serde_json::Value;
pub(crate) async fn settings(access: &mut Access, run: &Run) -> Result<AgentConfig> {
	application::settings(
		&mut crate::bootstrap::file_scope(None, access, Some(run)),
		&run.metadata(),
	)
	.await
	.map_err(Into::into)
}
pub(crate) enum Invocation {
	/// Work to run with every transaction of the call released; the call is
	/// then made again with what it drew.
	Outside(Outside),
	Complete(Box<Envelope>),
	Pod(Box<application::DeferredPodFile>),
}

/// Work a file call runs outside its transactions.
pub(crate) enum Outside {
	/// Draw a staged document's page.
	Page(Box<super::extraction::DrawPage>),
	/// Place the Run's Task Pod or read a saved tree (ADR 0255 §4).
	Scratch(Box<OutsideWork>),
	/// Read stored files of the Run's Tenant.
	Stored {
		tenant: String,
		query: Box<StoredQuery>,
	},
}

/// What [`Outside`] drew, for the call made again.
pub(crate) enum Drawn {
	Page(Box<super::extraction::DrawnPage>),
	Scratch(OutsideDone),
	/// The answer, and the key of the query it is for.
	Stored(String, StoredAnswer),
}

impl Outside {
	/// Run the work. The caller holds no transaction.
	pub(crate) async fn execute(self, store: &Store, outside: &mut OutsideTx) -> Result<Drawn> {
		match self {
			Self::Page(plan) => Ok(Drawn::Page(plan.execute(store, outside).await?)),
			Self::Scratch(work) => Ok(Drawn::Scratch(work.run(outside, store).await?)),
			Self::Stored { tenant, query } => {
				let limited = query
					.time_limit()
					.map(|(limit, late)| (outside.deadline(limit), late));
				let mut files = StoredReader::new(store, outside, &tenant);
				let work = query.run(&mut files);
				let answer = match limited {
					Some((deadline, late)) => deadline.run(work).await.map_err(|_| late)??,
					None => work.await?,
				};
				Ok(Drawn::Stored(query.key(), answer))
			}
		}
	}
}

pub(crate) async fn invoke(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	access: &mut Access,
	run: &Run,
	name: &str,
	input: Value,
	key: &str,
	drawn: Option<Drawn>,
) -> Result<Invocation> {
	let tenant = access.identity.tenant.clone();
	let mut scope = crate::bootstrap::file_scope(Some(store), access, Some(run));
	match drawn {
		Some(Drawn::Page(page)) => scope.drawn = Some(page),
		Some(Drawn::Scratch(done)) => scope.outside = Some(done),
		Some(Drawn::Stored(key, answer)) => scope.stored = Some((key, answer)),
		None => {}
	}
	match application::invoke(outside, &mut scope, &run.metadata(), name, input, key).await {
		Ok(application::Invocation::DrawPage) => Ok(Invocation::Outside(Outside::Page(
			scope.draw.ok_or(crate::Error::Forbidden)?,
		))),
		Ok(application::Invocation::Read(query)) => {
			Ok(Invocation::Outside(Outside::Stored { tenant, query }))
		}
		Ok(application::Invocation::Complete(output)) => {
			Ok(Invocation::Complete(Box::new(envelope(output)?)))
		}
		Ok(application::Invocation::Pod(request)) => Ok(Invocation::Pod(request)),
		Err(error) => match crate::Error::from(error) {
			crate::Error::OutsideTransaction(work) => {
				Ok(Invocation::Outside(Outside::Scratch(work.into_work())))
			}
			error => Err(error),
		},
	}
}

pub(crate) fn envelope(output: aidash_domain::capabilities::files::Envelope) -> Result<Envelope> {
	Ok(Envelope {
		operation_id: output.operation_id,
		status: output.status,
		policy_revision: output.policy_revision,
		area_id: output.area_id,
		generation: output.generation,
		revision: output.revision,
		// An empty Scratch Space search also fits SearchResult, which drops
		// the Task Layer or Space Base that supplied the result.
		result: match output.result {
			Value::Object(fields) if fields.get("read").is_some_and(Value::is_object) => {
				CapabilityResult::Pod(fields)
			}
			value => serde_json::from_value(value)?,
		},
	})
}
