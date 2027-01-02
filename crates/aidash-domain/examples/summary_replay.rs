//! Emit synthetic, matched Chat inputs for scripts/projection_summary_replay.py.
//! No Run, saved prompts or provider credentials are needed.
use aidash_domain::{
	context::{Context, ContextEvent},
	projection::{
		ProjectionVersion,
		native::{NativeMessage, Source, native_context, record_evidence},
	},
	provider::{ModelContext, ModelRequest, ToolCall, ToolSpec},
};
use serde_json::{Value, json};

fn read(context: &mut Context, id: &str, result: Value) {
	context.push(ContextEvent::Assistant {
		epoch: context.journal.head as i64 + 1,
		text: String::new(),
		calls: vec![id.into()],
		provider_activity: vec![],
		reasoning: None,
	});
	context.push(ContextEvent::tool(
		ToolCall {
			id: id.into(),
			name: "message_read".into(),
			arguments: json!({"message_id":id}),
		},
		result,
	));
}

fn main() {
	let mut context = Context::default();
	let pinned = json!({"task":{"id":"shipping","current_goal_revision":1,"title":"Check the shipping label"}});
	let mut updates = Vec::new();
	// The first two complete turns supply a long, reusable history. Elide the
	// first read at a fixed point in every arm, retaining the second.
	for id in ["index", "archive"] {
		read(
			&mut context,
			id,
			json!({"archive": (0..240).map(|i| format!("Record {id} {i}: archived, no changes pending.")).collect::<Vec<_>>()}),
		);
	}
	for (step, (city, code)) in [
		("Oslo", "K29"),
		("Lima", "H85"),
		("Rome", "A17"),
		("Kyoto", "G43"),
		("Kyoto", "J52"),
		("Dakar", "R79"),
		("Paris", "X14"),
		("Seoul", "Y66"),
	]
	.into_iter()
	.enumerate()
	{
		let compact = step == 4;
		if compact {
			let ContextEvent::Tool { result, .. } = &mut context.history[1].event else {
				unreachable!()
			};
			*result = ContextEvent::elided_result("index");
			context.compactions += 1;
		}
		// Replay exactly the same accepted inputs in every arm, independent of
		// provider output. A required record carries a code absent from the summary.
		let seq = step as i64 + 1;
		let id = format!("record{seq}");
		let mut page = json!({"run_messages":[{
			"seq":seq,"author_kind":"person","record":{"kind":"message","id":id},"requires_message_read":true
		}]});
		record_evidence(&mut context, &mut page, 0);
		let mut result = json!({"record":id,"verification_code":code});
		if step == 2 {
			result["customer_correction"] = json!({"seq":seq,"destination":"Rome"});
		}
		read(&mut context, &id, result);
		let update = !matches!(step, 2 | 4);
		if update {
			context.run_message_summary_seq = seq;
			context.run_message_summary = format!(
				"Shipping destination is {city}. Keep the original parcel class and units. All other requirements are unchanged."
			);
		}
		let mut current = pinned.clone();
		if !update {
			current["run_messages"] = page["run_messages"].take();
		}
		context.native_revision = ProjectionVersion::Native;
		let base = native_context(&context, &current);
		context.native_revision = ProjectionVersion::NativeV4;
		let tail = native_context(&context, &current);
		let mut append = base.clone();
		let index = append
			.attachments
			.iter()
			.position(|e| e.source == Source::RunMessageSummary)
			.unwrap();
		let summary = NativeMessage::Data {
			media: Vec::new(),
			envelope: append.attachments.remove(index),
		};
		if update {
			updates.push((append.history.len(), summary));
		}
		for (i, (at, message)) in updates.iter().enumerate() {
			append.history.insert(at + i, message.clone());
		}
		for (arm, native) in [("head", base), ("tail", tail), ("append", append)] {
			let request = ModelRequest {
				instructions: "Check the current shipping label. Original parcel class is GLS, units are kg. Use the run_message_summary with the greatest through_input_seq for the destination. A customer_correction from a message_read with seq greater than through_input_seq overrides that destination, regardless of message order. Use verification_code from the latest message_read result. All required reads are already shown. Return only a JSON object with fields city, class, units, code. Do not call tools.".into(),
				context: ModelContext::Native(native),
				tools: vec![ToolSpec {
					name:"message_read".into(),
					description:"Read one message record.".into(),
					parameters:json!({"type":"object","properties":{"message_id":{"type":"string"}},"required":["message_id"]}),
				}],
				..Default::default()
			};
			println!(
				"{}",
				json!({"arm":arm,"step":step,"update":update,"compact":compact,"body":request.input_body(),
				"expected":{"city":city,"class":"GLS","units":"kg","code":code}})
			);
		}
	}
}
