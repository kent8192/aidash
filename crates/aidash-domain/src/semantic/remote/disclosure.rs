//! A disclosed receipt budgets the complete wire representation and exact source provenance.
use super::{ContractError, Receipt, Result, SourceRead};
use crate::semantic::Failure;
impl Receipt {
	/// Trim trailing results, but keep at least one of the matches that were found.
	pub fn fit_budget(&mut self, budget: usize) -> Result<()> {
		let receipt = self;
		let had_matches = !receipt.result.matches.is_empty() || receipt.result.truncated;
		loop {
			receipt.result.estimated_tokens =
				crate::semantic::retrieval::result_tokens(&receipt.result)?;
			receipt.sources = receipt
				.result
				.matches
				.iter()
				.map(|m| SourceRead {
					entry_id: m.entry_id,
					revision: m.revision,
					content_digest: crate::semantic::indexing::content_digest(&m.text),
				})
				.collect();
			let encoded = serde_json::to_string(receipt)?;
			receipt.estimated_tokens = crate::context::estimated_tokens(&encoded) + 16;
			if receipt.estimated_tokens <= budget {
				break;
			}
			if receipt.result.matches.len() <= 1 {
				return Err(ContractError::Semantic(Failure::ContextBudget));
			} else {
				receipt.result.matches.pop();
				receipt.result.truncated = true;
			}
		}
		if had_matches && receipt.result.matches.is_empty() {
			return Err(ContractError::Semantic(Failure::ContextBudget));
		}
		Ok(())
	}
}
#[cfg(test)]
mod tests;
