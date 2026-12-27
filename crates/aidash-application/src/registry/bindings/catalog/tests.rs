use super::*;
use serde_json::json;

use aidash_domain::registry::knowledge::extraction::Unsettled;

/// A lookup that only counts a private Source's unsettled documents.
struct Extracting(Unsettled);

#[async_trait]
impl DefinitionLookup for Extracting {
	async fn definition(&mut self, _: &str, _: &str) -> Result<Entry> {
		unreachable!("the Source is given")
	}
	async fn unsettled_documents(&mut self, _: &Entry) -> Result<Unsettled> {
		Ok(self.0)
	}
}

fn private_source() -> Entry {
	let mut agent: Entry = serde_json::from_value(json!({
		"id": "personal", "version": "1.0.0", "kind": "agent",
		"name": {"en": "Personal"}, "description": {"en": "Personal"},
		"config": {"instructions":"Use the documents.", "exposure":{"version":"deferred@1"}, "model": {"id": "model", "version": "1.0.0"}, "bindings": [], "remove_default": []}
	}))
	.unwrap();
	crate::registry::bindings::private::attach(&mut agent, "aidash://local", &json!([])).unwrap()
}

#[tokio::test]
async fn a_run_waits_while_its_reference_documents_are_extracted() {
	// Arrange: one uploaded document of the Agent version is not extracted yet.
	let source = private_source();
	let mut waiting = Extracting(Unsettled {
		extracting: 1,
		cancelled: 0,
	});
	let mut catalog = LookupCatalog {
		definitions: &mut waiting,
		node: "aidash://local",
	};
	// Act
	let refused = catalog.source(&source).await;
	// Assert: a named reason to try again, not a step failure (#1168).
	assert!(
		matches!(&refused, Err(Error::Conflict(message))
			if message.starts_with("REFERENCE_DOCUMENTS_EXTRACTING: 1 ")),
		"{refused:?}"
	);
	// A cancelled document keeps the version from running, with its reason.
	let mut cancelled = Extracting(Unsettled {
		extracting: 0,
		cancelled: 1,
	});
	let mut catalog = LookupCatalog {
		definitions: &mut cancelled,
		node: "aidash://local",
	};
	let refused = catalog.source(&source).await;
	assert!(
		matches!(&refused, Err(Error::Conflict(message))
			if message.starts_with("REFERENCE_DOCUMENTS_CANCELLED: ")),
		"{refused:?}"
	);
	let mut done = Extracting(Unsettled::default());
	let mut catalog = LookupCatalog {
		definitions: &mut done,
		node: "aidash://local",
	};
	catalog.source(&source).await.unwrap();
}
