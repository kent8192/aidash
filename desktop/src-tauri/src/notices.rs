//! Tells the person outside the window what waits for them in the Inbox.
use tauri_plugin_notification::NotificationExt;

/// Longer texts would only be cut by the operating system.
const TITLE_CHARACTERS: usize = 120;
const BODY_CHARACTERS: usize = 480;

#[derive(serde::Deserialize)]
pub struct Notice {
	title: String,
	body: String,
}

/// The text as one notification may carry it. Task titles come from other
/// people, so characters that could disguise a line do not reach the system.
fn shown(text: &str, limit: usize) -> String {
	text.chars()
		.filter(|character| *character == '\n' || !character.is_control())
		.take(limit)
		.collect()
}

/// The number on the app's icon; none is shown when nothing waits.
fn badge(count: u32) -> Option<i64> {
	(count > 0).then_some(i64::from(count))
}

/// Puts the number of waiting things on the app's icon and, for what is new,
/// shows a notification.
#[tauri::command]
pub async fn show_waiting(
	app: tauri::AppHandle,
	window: tauri::WebviewWindow,
	count: u32,
	notice: Option<Notice>,
) -> Result<(), String> {
	// Some desktops have no such number; the notification still says it.
	let _ = window.set_badge_count(badge(count));
	let Some(Notice { title, body }) = notice else {
		return Ok(());
	};
	app.notification()
		.builder()
		.title(shown(&title, TITLE_CHARACTERS))
		.body(shown(&body, BODY_CHARACTERS))
		.show()
		.map_err(|_| "Unable to display OS notification.".into())
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case(0, None)]
	#[case(1, Some(1))]
	#[case(u32::MAX, Some(4_294_967_295))]
	fn the_icon_carries_a_number_only_while_something_waits(
		#[case] count: u32,
		#[case] number: Option<i64>,
	) {
		assert_eq!(badge(count), number);
	}

	#[rstest]
	#[case("Trip plan\nReport", 40, "Trip plan\nReport")]
	#[case("Trip\u{1b}[2J\r plan", 40, "Trip[2J plan")]
	#[case("旅行の計画", 2, "旅行")]
	fn a_notice_is_plain_text_of_limited_length(
		#[case] text: &str,
		#[case] limit: usize,
		#[case] expected: &str,
	) {
		assert_eq!(shown(text, limit), expected);
	}
}
