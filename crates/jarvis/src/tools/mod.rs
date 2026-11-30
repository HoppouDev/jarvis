//! The tools offered to the model, and running a call.

use rig_core::completion::ToolDefinition;
use rig_core::completion::message::ToolCall;

use crate::{Osc, Settings};

pub(crate) mod fetch;
mod osc;
pub(crate) mod screenshot;
mod skills;
pub(crate) mod time;
pub mod vrchat;
pub mod vrcx;

/// The tools `settings` turn on, `osc` saying whether the host has a VRChat OSC
/// connection. `current_time` is always offered, and `use_skill` with any skill whose tools are.
pub(crate) fn offered(settings: &Settings, osc: bool) -> Vec<ToolDefinition> {
	let mut offered = vec![time::time_tool()];
	if settings.screenshot && cfg!(any(target_os = "linux", windows)) {
		offered.push(screenshot::screenshot_tool());
	}
	if settings.fetch_pages {
		offered.push(fetch::fetch_tool());
	}
	if settings.osc_tools && osc {
		offered.extend(osc::osc_tools());
	}
	// Without a contact every call would be refused, so the tools aren't offered.
	if settings.vrchat_api && !settings.vrchat_contact.trim().is_empty() && vrchat::has_session() {
		offered.extend(vrchat::tools());
	}
	if settings.vrcx && vrcx::database().is_some() {
		offered.push(vrcx::tool());
	}
	offered.extend(skills::tool(&offered));
	offered
}

/// Runs one tool call; every outcome, errors included, is text for the model.
pub(crate) async fn run(call: &ToolCall, osc: Option<&dyn Osc>, settings: &Settings) -> String {
	let arguments = &call.function.arguments;
	let text = |key: &str| arguments.get(key).and_then(serde_json::Value::as_str);
	match (call.function.name.as_str(), osc) {
		(time::TIME_TOOL, _) => time::time_report(chrono::Utc::now(), text("utc_offset")),
		(name, _) if vrchat::is_tool(name) => vrchat::run(name, arguments, settings).await,
		(vrcx::QUERY_TOOL, _) => {
			let sql = text("sql").unwrap_or_default().to_owned();
			// SQLite blocks; it runs off the async thread.
			tokio::task::spawn_blocking(move || vrcx::run(&sql))
				.await
				.unwrap_or_else(|_| "The query stopped.".to_owned())
		}
		(fetch::FETCH_TOOL, _) => match text("url") {
			Some(url) => {
				tracing::info!(url = %url, "Jarvis is reading a page");
				fetch::page_text(url)
					.await
					.unwrap_or_else(|error| format!("Could not read the page: {error:#}"))
			}
			None => "Missing url.".to_owned(),
		},
		(osc::OSC_QUERY_TOOL, Some(osc)) => osc::query(osc, text("path")).await,
		(osc::OSC_SEND_TOOL, Some(osc)) => osc::send(osc, arguments).await,
		(osc::SET_HEIGHT_TOOL, Some(osc)) => osc::set_height(osc, arguments).await,
		(osc::GET_HEIGHT_TOOL, Some(osc)) => osc::get_height(osc).await,
		(osc::PRESS_TOOL, Some(osc)) => osc::press(osc, arguments).await,
		(osc::FLIGHT_TOOL, Some(osc)) => osc::flight(osc, arguments).await,
		(skills::USE_SKILL_TOOL, _) => skills::run(text("name")),
		_ => "Unknown tool.".to_owned(),
	}
}
