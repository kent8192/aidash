//! Which copies of a Scratch Space a Run keeps the names of.
use super::*;
use aidash_domain::ScratchCheckpoint;

fn ids(ws: &WorkspaceState, auth: RunAuthority) -> Vec<Uuid> {
	let task = ws.task(auth.task_id).unwrap();
	let committed = task.committed_scratch(auth.run_id).unwrap();
	committed.into_iter().map(|copy| copy.id).collect()
}

#[test]
fn a_run_names_its_newest_copy_and_the_last_one_with_other_files() {
	let (mut ws, runs) = participants(1, NOW);
	let auth = runs[0];
	assert!(ids(&ws, auth).is_empty());
	let digest = |of: char| of.to_string().repeat(64);
	let mut commit = |step, files| -> ScratchCheckpoint {
		ws.commit_scratch(auth, Uuid::new_v4(), step, &digest(files), NOW)
			.unwrap()
	};
	let old = commit(1, 'a');
	let changed = commit(2, 'b');
	let newest = commit(3, 'b');
	assert_eq!(ids(&ws, auth), [newest.id, old.id], "not {}", changed.id);

	// The newest one is damaged now.
	let (broken, whole) = (digest('c'), digest('a'));
	let copies = [(&newest, broken.as_str()), (&old, whole.as_str())];
	let selected = ws.restore_scratch(auth, 3, copies, NOW).unwrap();
	assert_eq!(selected, Some(old.id));
	assert_eq!(ids(&ws, auth), [old.id]);

	let task = ws.task_mut(auth.task_id).unwrap();
	assert!(task.keeps_scratch(auth.run_id));
	assert!(task.forget_scratch(auth.run_id));
	assert!(!task.forget_scratch(auth.run_id) && !task.keeps_scratch(auth.run_id));
	// A Run from before this list was kept names only its newest copy.
	assert_eq!(ids(&ws, auth), [old.id]);
}
