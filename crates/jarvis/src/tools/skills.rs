//! Skills: instructions for a request, loaded on demand with `use_skill`, so they
//! cost the prompt only a line until used.

use rig_core::completion::ToolDefinition;
use rig_core::completion::message::ToolName;

pub(crate) const USE_SKILL_TOOL: &str = "use_skill";

struct Skill {
	name: &'static str,
	/// When to use it, shown to the model in `use_skill`'s description.
	description: &'static str,
	/// The tools its instructions call; it is offered only with all of them.
	tools: &'static [&'static str],
	instructions: &'static str,
}

const SKILLS: [Skill; 8] = [
	Skill {
		name: "resize_avatar",
		description: "the user says \"inflate\" or \"deflate\" (or a mishearing such as \
		              \"in flight\"), optionally \"to\" a height: make their avatar bigger \
		              or smaller",
		tools: &["get_height", "set_height"],
		instructions: include_str!("../../assets/skills/resize_avatar.md"),
	},
	Skill {
		name: "game_actions",
		description: "the user asks to jump, mute or unmute, walk, turn, fly or open \
		              the quick menu in the game",
		tools: &["press", "osc_query"],
		instructions: include_str!("../../assets/skills/game_actions.md"),
	},
	Skill {
		name: "host_hangout",
		description: "the user wants a new instance of a world, maybe with friends invited",
		tools: &["create_instance", "invite"],
		instructions: include_str!("../../assets/skills/host_hangout.md"),
	},
	Skill {
		name: "join_friend",
		description: "the user wants to go to or join a friend",
		tools: &["join", "request_invite"],
		instructions: include_str!("../../assets/skills/join_friend.md"),
	},
	Skill {
		name: "whats_happening",
		description: "the user asks who is online or where their friends are",
		tools: &["vrchat_api_call"],
		instructions: include_str!("../../assets/skills/whats_happening.md"),
	},
	Skill {
		name: "check_notifications",
		description: "the user asks about invites, friend requests or notifications, or to \
		              accept or decline one",
		tools: &["notifications", "respond"],
		instructions: include_str!("../../assets/skills/check_notifications.md"),
	},
	Skill {
		name: "browse_instances",
		description: "the user asks about other instances of the current world or of any \
		              world, or to move to one",
		tools: &["world_instances", "join"],
		instructions: include_str!("../../assets/skills/browse_instances.md"),
	},
	Skill {
		name: "pick_world",
		description: "the user wants somewhere to go without naming a world",
		tools: &["vrchat_api_call", "create_instance"],
		instructions: include_str!("../../assets/skills/pick_world.md"),
	},
];

/// `use_skill`, listing the skills whose tools are all in `offered`, or `None`
/// when there are none.
pub(super) fn tool(offered: &[ToolDefinition]) -> Option<ToolDefinition> {
	let skills: Vec<&Skill> = available(offered).collect();
	if skills.is_empty() {
		return None;
	}
	let listed: Vec<String> = skills
		.iter()
		.map(|skill| format!("{}: when {}.", skill.name, skill.description))
		.collect();
	let names: Vec<&str> = skills.iter().map(|skill| skill.name).collect();
	Some(ToolDefinition::new(
		ToolName::new(USE_SKILL_TOOL).expect("non-empty tool name"),
		format!(
			"Load a skill's instructions. When a request matches a skill, load it before \
			 doing anything else, then follow it. Skills: {}",
			listed.join(" ")
		),
		serde_json::json!({
			"type": "object",
			"properties": {"name": {"type": "string", "enum": names}},
			"required": ["name"],
			"additionalProperties": false
		}),
	))
}

fn available(offered: &[ToolDefinition]) -> impl Iterator<Item = &'static Skill> {
	SKILLS.iter().filter(|skill| {
		skill
			.tools
			.iter()
			.all(|tool| offered.iter().any(|def| def.name.as_str() == *tool))
	})
}

/// The skill's instructions, for the model to follow.
pub(super) fn run(name: Option<&str>) -> String {
	match SKILLS.iter().find(|skill| Some(skill.name) == name) {
		Some(skill) => skill.instructions.to_owned(),
		None => "Could not load: no such skill.".to_owned(),
	}
}

#[test]
fn offers_skills_only_with_their_tools() {
	let tool_named = |name: &str| {
		ToolDefinition::new(
			ToolName::new(name).unwrap(),
			"",
			serde_json::json!({"type": "object"}),
		)
	};
	assert!(tool(&[tool_named("get_height")]).is_none());
	let offered = tool(&[tool_named("get_height"), tool_named("set_height")]).unwrap();
	assert!(offered.description.contains("resize_avatar: when"));
	assert!(run(Some("resize_avatar")).contains("set_height"));
	assert!(run(Some("nope")).starts_with("Could not"));
	// The VRChat tools bring the social skills; each skill's tools must exist.
	let vrchat = crate::vrchat::tools();
	let social = tool(&vrchat).unwrap();
	for name in [
		"host_hangout",
		"join_friend",
		"whats_happening",
		"check_notifications",
		"pick_world",
		"browse_instances",
	] {
		assert!(
			social.description.contains(&format!("{name}: when")),
			"{name}"
		);
	}
	assert!(!social.description.contains("resize_avatar"));
	for skill in &SKILLS {
		for needed in skill.tools {
			let known = vrchat.iter().any(|def| def.name.as_str() == *needed)
				|| ["get_height", "set_height", "press", "osc_query"].contains(needed);
			assert!(known, "{} needs unknown tool {needed}", skill.name);
		}
	}
}
