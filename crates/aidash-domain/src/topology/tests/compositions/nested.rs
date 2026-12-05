//! Generate the expression independently of the expander. Materialize its
//! Threads to compare admission with execution; the fixed examples check the
//! expander against hand-written expectations.
use super::*;
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
use std::cell::RefCell;

#[derive(Clone, Debug)]
enum Plan {
	Leaf(u8),
	Series(Box<Plan>, Box<Plan>),
	Parallel(Box<Plan>, Box<Plan>),
	Substitute(Box<Plan>, Box<Plan>, bool),
	Loop(Box<Plan>),
	Overlay(Box<Plan>, u8),
}

fn plans() -> impl Strategy<Value = Plan> {
	(0u8..7)
		.prop_map(Plan::Leaf)
		.prop_recursive(4, 32, 2, |inner| {
			let pair = (inner.clone(), inner.clone()).prop_map(|(a, b)| (Box::new(a), Box::new(b)));
			prop_oneof![
				pair.clone().prop_map(|(a, b)| Plan::Series(a, b)),
				pair.clone().prop_map(|(a, b)| Plan::Parallel(a, b)),
				(pair, any::<bool>()).prop_map(|((a, b), keep)| Plan::Substitute(a, b, keep)),
				inner.clone().prop_map(|p| Plan::Loop(Box::new(p))),
				(inner, 0u8..4).prop_map(|(p, layer)| Plan::Overlay(Box::new(p), layer))
			]
		})
}
struct Part {
	shape: Value,
	ids: BTreeSet<String>,
}
#[derive(Default, Debug)]
struct Audit {
	depth: usize,
	kinds: BTreeSet<String>,
	accepted: usize,
	refused: usize,
	accepted_stalled: usize,
	refused_completed: usize,
	refused_legal: usize,
	structural_completed: usize,
	disagreements: BTreeSet<String>,
}
impl Audit {
	fn build(
		&mut self,
		p: &Plan,
		id: String,
		next: &mut usize,
		depth: usize,
	) -> Result<Part, TestCaseError> {
		self.depth = self.depth.max(depth);
		fn fresh(next: &mut usize) -> String {
			*next += 1;
			format!("p{next}")
		}
		let (shape, ids): (Value, BTreeSet<String>) = match p {
			Plan::Leaf(k) => {
				let b = fresh(next);
				let c = fresh(next);
				let (shape, ids) = match k {
					0 => (one_at(&id), vec![&id]),
					1 => (chain(&[&id, &b]), vec![&id, &b]),
					2 => (star(&id, &b), vec![&id, &b]),
					3 => (
						s("tree", json!({"root":id,"children":{&id:[b],&b:[c]}})),
						vec![&id, &b, &c],
					),
					4 => (ring(&[&id, &b], 2), vec![&id, &b]),
					5 => (
						s(
							"mesh",
							json!({"members":[id,b],"entry_points":[id],"exit_points":[id]}),
						),
						vec![&id, &b],
					),
					_ => (
						s(
							"board",
							json!({"members":[id,b,c],"entry_points":[id],"exit_points":[id],"wake":"named"}),
						),
						vec![&id, &b, &c],
					),
				};
				(shape, ids.into_iter().cloned().collect())
			}
			Plan::Series(left, right)
			| Plan::Parallel(left, right)
			| Plan::Substitute(left, right, _) => {
				let mut l = self.build(left, id.clone(), next, depth + 1)?;
				let slot = l.ids.iter().nth(*next % l.ids.len()).unwrap().clone();
				let r_id = if matches!(p, Plan::Substitute(_, _, true)) {
					slot.clone()
				} else {
					fresh(next)
				};
				let r = self.build(right, r_id, next, depth + 1)?;
				let shape = match p {
					Plan::Series(..) => s("series", json!([l.shape, r.shape])),
					Plan::Parallel(..) => s("parallel", json!([l.shape, r.shape])),
					_ => s(
						"substitute",
						json!({"in":l.shape,"replace":slot,"with":r.shape}),
					),
				};
				if matches!(p, Plan::Substitute(..)) {
					l.ids.remove(&slot);
				}
				l.ids.extend(r.ids);
				(shape, l.ids)
			}
			Plan::Loop(body) => {
				let b = self.build(body, id, next, depth + 1)?;
				(lp(b.shape, 2), b.ids)
			}
			Plan::Overlay(body, layer_kind) => {
				let b = self.build(body, id.clone(), next, depth + 1)?;
				let a = b.ids.first().unwrap();
				let z = b.ids.last().unwrap();
				let layer = match layer_kind {
					_ if a == z => one_at(a),
					0 => star(a, z),
					1 => star(z, a),
					3 if b.ids.len() >= 3 => {
						let middle = b.ids.iter().nth(1).unwrap();
						s(
							"board",
							json!({"members":[a,middle,z],"entry_points":[a],"exit_points":[a],"wake":"named"}),
						)
					}
					_ => s(
						"mesh",
						json!({"members":[a,z],"entry_points":[a],"exit_points":[a]}),
					),
				};
				(s("overlay", json!([b.shape, layer])), b.ids)
			}
		};
		let key = shape
			.as_object()
			.unwrap()
			.keys()
			.find(|k| *k != "why")
			.unwrap()
			.clone();
		self.kinds.insert(key.clone());
		let ids_ref: Vec<_> = ids.iter().map(String::as_str).collect();
		let mut d = doc(shape.clone(), &ids_ref, &[], &[]);
		let e = expand(&d, &mut Check::default());
		let entries = e.entries.iter().map(|id| id.to_string()).collect();
		let exits = e.exits.iter().map(|id| id.to_string()).collect();
		d.threads = e.threads();
		d.entry_points = entries;
		d.exit_points = exits;
		let errors = validate(&d, &STAGE_THREE);
		let valid = errors.is_empty();
		let mut completes = true;
		let mut legal = true;
		let mut schedules = Vec::new();
		for rounds in [0, 2] {
			let r = run(&d, rounds, 1);
			let finished = r.all_returned && r.waiting.is_empty();
			completes &= finished;
			legal &= finished && r.passed_to_asker.is_empty() && r.invalid_rounds.is_empty();
			schedules.push(
				json!({"rounds":rounds, "complete":finished, "passed_to_asker":r.passed_to_asker,"invalid_rounds":r.invalid_rounds}),
			);
		}
		let codes: BTreeSet<_> = errors.iter().map(|e| e.code).collect();
		if valid {
			self.accepted += 1;
			if !legal {
				self.accepted_stalled += 1;
			}
		} else {
			self.refused += 1;
			if completes {
				self.refused_completed += 1;
				if legal {
					self.refused_legal += 1;
				}
				if errors
					.iter()
					.any(|e| !matches!(e.rule, Rule::Carriers | Rule::Cycles))
				{
					self.structural_completed += 1;
				}
			}
		}
		if valid != completes || (valid && !legal) {
			self.disagreements
				.insert(json!({"shape":shape,"codes":codes,"schedules":schedules}).to_string());
		}
		prop_assert_eq!(
			valid,
			legal,
			"wiring {}, validator {:?}, simulations {:?}",
			shape,
			codes,
			schedules
		);
		Ok(Part { shape, ids })
	}
}

#[test]
fn compare_every_generated_composition_against_work_and_copy_returns() {
	let report = RefCell::new(Audit::default());
	let mut runner = TestRunner::new_with_rng(
		Config {
			cases: 512,
			failure_persistence: None,
			..Config::default()
		},
		TestRng::deterministic_rng(RngAlgorithm::ChaCha),
	);
	runner
		.run(&plans(), |plan| {
			report
				.borrow_mut()
				.build(&plan, "root".to_owned(), &mut 0, 1)?;
			Ok(())
		})
		.unwrap();
	let mut audit = report.into_inner();
	for wiring in std::mem::take(&mut audit.disagreements) {
		eprintln!("COMPOSITION_COMPARISON {wiring}");
	}
	eprintln!("Nested comparison {audit:?}");
	assert!(audit.depth >= 4 && audit.kinds.len() == 12 && audit.accepted > 512);
	assert_eq!(audit.accepted_stalled, 0);
}
