//! Finding friends, users, worlds and the user's own instance, and the social
//! actions built on them, as the user's VRChat account.

use rig_core::completion::ToolDefinition;
use rig_core::completion::message::ToolName;
use serde_json::{Map, Value};

use super::Account;
#[cfg(test)]
use super::{fake_vrchat, settings, test_account};
use crate::Settings;

pub(super) const INVITE_TOOL: &str = "invite";
pub(super) const REQUEST_INVITE_TOOL: &str = "request_invite";
pub(super) const JOIN_TOOL: &str = "join";
pub(super) const CREATE_INSTANCE_TOOL: &str = "create_instance";
pub(super) const NOTIFICATIONS_TOOL: &str = "notifications";
pub(super) const RESPOND_TOOL: &str = "respond";
pub(super) const CHANGE_AVATAR_TOOL: &str = "change_avatar";
pub(super) const BOOP_TOOL: &str = "boop";
pub(super) const WORLD_INSTANCES_TOOL: &str = "world_instances";

/// Most instances listed, busiest first.
const MOST_INSTANCES: usize = 10;

pub(super) fn tools() -> Vec<ToolDefinition> {
	let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
		ToolDefinition::new(
			ToolName::new(name).expect("non-empty tool name"),
			description,
			serde_json::json!({
				"type": "object",
				"properties": properties,
				"required": required,
				"additionalProperties": false
			}),
		)
	};
	let friend = || serde_json::json!({"user": {"type": "string", "description": "A friend's display name or user id (usr_…)"}});
	vec![
		tool(
			INVITE_TOOL,
			"Invite a friend to the user's current VRChat instance.",
			friend(),
			&["user"],
		),
		tool(
			REQUEST_INVITE_TOOL,
			"Ask a friend to invite the user to their instance.",
			friend(),
			&["user"],
		),
		tool(
			JOIN_TOOL,
			"Send the user an invite to a friend's instance, or to an instance location \
			 from world_instances, so they can go there. Says so when the friend is \
			 offline or in an instance the user can't join.",
			serde_json::json!({"user": {
				"type": "string",
				"description": "A friend's display name or user id (usr_…), or an instance location (wrld_…:…)"
			}}),
			&["user"],
		),
		tool(
			WORLD_INSTANCES_TOOL,
			"List a world's public instances, busiest first, with player counts and \
			 regions, and how many players are in non-public ones. Without a world, the \
			 world the user is in. Pass a listed location to join to go there; never \
			 read locations out.",
			serde_json::json!({"world": {"type": "string", "description": "World name or id (wrld_…); empty for the current world"}}),
			&[],
		),
		tool(
			CREATE_INSTANCE_TOOL,
			"Create a new instance of a world and invite the user to it.",
			serde_json::json!({
				"world": {"type": "string", "description": "World name or id (wrld_…)"},
				"type": {
					"type": "string",
					"enum": ["friends+", "friends", "invite+", "invite", "public"],
					"description": "Who can join; friends+ when the user doesn't say"
				},
				"region": {"type": "string", "enum": ["us", "use", "eu", "jp"]}
			}),
			&["world"],
		),
		tool(
			NOTIFICATIONS_TOOL,
			"The user's pending VRChat notifications: invites, invite requests and friend \
			 requests, with ids for respond.",
			serde_json::json!({}),
			&[],
		),
		tool(
			RESPOND_TOOL,
			"Accept or decline a notification from the notifications tool: accepting an \
			 invite sends the user there, an invite request invites the sender, a friend \
			 request adds them.",
			serde_json::json!({
				"notification_id": {"type": "string"},
				"accept": {"type": "boolean"}
			}),
			&["notification_id", "accept"],
		),
		tool(
			CHANGE_AVATAR_TOOL,
			"Switch the user's avatar to one of their favourites (or one VRCX saw), by \
			 name or id (avtr_…).",
			serde_json::json!({"avatar": {"type": "string"}}),
			&["avatar"],
		),
		tool(BOOP_TOOL, "Boop a friend.", friend(), &["user"]),
	]
}

impl Account {
	/// Runs one of the social tools; every outcome is text for the model.
	pub(super) async fn social(
		&self,
		name: &str,
		arguments: &Map<String, Value>,
		settings: &Settings,
	) -> String {
		let text = |key: &str| arguments.get(key).and_then(Value::as_str).unwrap_or("");
		let done = match name {
			INVITE_TOOL => self.invite(settings, text("user")).await,
			REQUEST_INVITE_TOOL => self.request_invite(settings, text("user")).await,
			JOIN_TOOL => self.join(settings, text("user")).await,
			CREATE_INSTANCE_TOOL => {
				let kind = Some(text("type")).filter(|kind| !kind.is_empty());
				let region = Some(text("region")).filter(|region| !region.is_empty());
				self.create_instance(settings, text("world"), kind, region)
					.await
			}
			NOTIFICATIONS_TOOL => self.notifications(settings).await,
			RESPOND_TOOL => {
				let accept = arguments.get("accept").and_then(Value::as_bool);
				match accept {
					Some(accept) => {
						self.respond(settings, text("notification_id"), accept)
							.await
					}
					None => Err("Missing accept.".to_owned()),
				}
			}
			CHANGE_AVATAR_TOOL => self.change_avatar(settings, text("avatar")).await,
			BOOP_TOOL => self.boop(settings, text("user")).await,
			WORLD_INSTANCES_TOOL => self.world_instances(settings, text("world")).await,
			_ => Err("Unknown tool.".to_owned()),
		};
		done.unwrap_or_else(|why| why)
	}

	async fn invite(&self, settings: &Settings, user: &str) -> Result<String, String> {
		let id = self.resolve_friend(settings, user).await?;
		let location = self.current_location(settings).await?;
		self.json(
			settings,
			serde_json::json!({
				"operation_id": "inviteUser",
				"path": {"userId": id},
				"body": {"instanceId": location}
			}),
		)
		.await?;
		Ok(format!("Invited {user} to your instance."))
	}

	async fn request_invite(&self, settings: &Settings, user: &str) -> Result<String, String> {
		let id = self.resolve_friend(settings, user).await?;
		self.json(
			settings,
			serde_json::json!({"operation_id": "requestInvite", "path": {"userId": id}, "body": {}}),
		)
		.await?;
		Ok(format!("Asked {user} for an invite."))
	}

	async fn join(&self, settings: &Settings, user: &str) -> Result<String, String> {
		let user = user.trim();
		if user.starts_with("wrld_") && user.contains(':') {
			self.invite_myself(settings, user).await?;
			return Ok("Sent you an invite to that instance.".to_owned());
		}
		let id = self.resolve_friend(settings, user).await?;
		let friend = self
			.json(
				settings,
				serde_json::json!({"operation_id": "getUser", "path": {"userId": id}, "fields": ["location"]}),
			)
			.await?;
		match friend["location"].as_str().unwrap_or("") {
			location if location.starts_with("wrld_") => {
				self.invite_myself(settings, location).await?;
				Ok(format!("Sent you an invite to {user}'s instance."))
			}
			"offline" | "" => Err(format!("{user} is offline.")),
			"traveling" => Err(format!("{user} is between worlds; try again in a moment.")),
			_ => Err(format!(
				"{user} is in a private instance; ask them for an invite with request_invite."
			)),
		}
	}

	/// Invites the user to `location` (`wrld_…:…`).
	async fn invite_myself(&self, settings: &Settings, location: &str) -> Result<(), String> {
		let (world, instance) = location
			.split_once(':')
			.ok_or_else(|| format!("{location} isn't an instance."))?;
		self.json(
			settings,
			serde_json::json!({
				"operation_id": "inviteMyselfTo",
				"path": {"worldId": world, "instanceId": instance}
			}),
		)
		.await
		.map(|_| ())
	}

	async fn create_instance(
		&self,
		settings: &Settings,
		world: &str,
		kind: Option<&str>,
		region: Option<&str>,
	) -> Result<String, String> {
		let kind = kind.unwrap_or("friends+");
		let (vrchat_type, can_request_invite) = match kind {
			"friends+" => ("hidden", false),
			"friends" => ("friends", false),
			"invite+" => ("private", true),
			"invite" => ("private", false),
			"public" => ("public", false),
			other => return Err(format!("Unknown instance type {other}.")),
		};
		let (world_id, world_name) = self.resolve_world(settings, world).await?;
		let mut body = serde_json::json!({
			"worldId": world_id,
			"type": vrchat_type,
			"region": region.unwrap_or("us"),
		});
		if vrchat_type != "public" {
			body["ownerId"] = self.current_user(settings).await?["id"].clone();
			body["canRequestInvite"] = can_request_invite.into();
		}
		let instance = self
			.json(
				settings,
				serde_json::json!({"operation_id": "createInstance", "body": body}),
			)
			.await?;
		let location = instance["location"]
			.as_str()
			.ok_or("VRChat didn't say where the instance is.")?;
		self.invite_myself(settings, location).await?;
		// An id given as the world isn't a name to say.
		let world_name = if world_name.starts_with("wrld_") {
			"that world"
		} else {
			&world_name
		};
		Ok(format!(
			"Created a {kind} instance of {world_name} and sent you an invite to it."
		))
	}

	async fn notifications(&self, settings: &Settings) -> Result<String, String> {
		let list = self
			.json(
				settings,
				serde_json::json!({
					"operation_id": "getNotifications",
					"query": {"n": 20},
					"fields": ["id", "type", "senderUsername", "message", "details"]
				}),
			)
			.await?;
		let lines: Vec<String> = list
			.as_array()
			.into_iter()
			.flatten()
			.map(|note| {
				let field = |key: &str| note[key].as_str().unwrap_or("").to_owned();
				let world = note["details"]["worldName"].as_str().unwrap_or("");
				let mut line = format!(
					"{} {} from {}",
					field("id"),
					field("type"),
					field("senderUsername")
				);
				if !world.is_empty() {
					line += &format!(" to {world}");
				}
				line
			})
			.collect();
		Ok(if lines.is_empty() {
			"No notifications.".to_owned()
		} else {
			lines.join("\n")
		})
	}

	async fn respond(
		&self,
		settings: &Settings,
		notification: &str,
		accept: bool,
	) -> Result<String, String> {
		let path = serde_json::json!({"notificationId": notification});
		let note = self
			.json(
				settings,
				serde_json::json!({"operation_id": "getNotification", "path": path}),
			)
			.await?;
		let from = note["senderUsername"].as_str().unwrap_or("them").to_owned();
		if !accept {
			self.json(
				settings,
				serde_json::json!({"operation_id": "deleteNotification", "path": path}),
			)
			.await?;
			return Ok(format!(
				"Declined {from}'s {}.",
				note["type"].as_str().unwrap_or("notification")
			));
		}
		match note["type"].as_str().unwrap_or("") {
			"friendRequest" => {
				self.json(
					settings,
					serde_json::json!({"operation_id": "acceptFriendRequest", "path": path}),
				)
				.await?;
				Ok(format!("You're now friends with {from}."))
			}
			"invite" => {
				let location = note["details"]["worldId"]
					.as_str()
					.ok_or("The invite doesn't say where.")?;
				self.invite_myself(settings, location).await?;
				Ok(format!(
					"Accepted {from}'s invite; it's in your notifications in game."
				))
			}
			"requestInvite" => {
				let sender = note["senderUserId"].as_str().ok_or("No sender.")?;
				let location = self.current_location(settings).await?;
				self.json(
					settings,
					serde_json::json!({
						"operation_id": "inviteUser",
						"path": {"userId": sender},
						"body": {"instanceId": location}
					}),
				)
				.await?;
				Ok(format!("Invited {from} to your instance."))
			}
			other => Err(format!("Jarvis can't accept a {other} notification.")),
		}
	}

	async fn change_avatar(&self, settings: &Settings, avatar: &str) -> Result<String, String> {
		let avatar = avatar.trim();
		let (id, name) = if avatar.starts_with("avtr_") {
			(avatar.to_owned(), avatar.to_owned())
		} else if let Some(id) = self
			.vrcx_db(settings)
			.and_then(|db| crate::vrcx::avatar_id(db, avatar))
		{
			(id, avatar.to_owned())
		} else {
			let favourites = self
				.json(
					settings,
					serde_json::json!({
						"operation_id": "getFavoritedAvatars",
						"query": {"n": 100},
						"fields": ["id", "name"]
					}),
				)
				.await?;
			named(&favourites, "name", avatar)
				.ok_or_else(|| format!("No favourite avatar is called {avatar}."))?
		};
		self.json(
			settings,
			serde_json::json!({"operation_id": "selectAvatar", "path": {"avatarId": id}}),
		)
		.await?;
		Ok(format!("Switched to {name}."))
	}

	async fn world_instances(&self, settings: &Settings, world: &str) -> Result<String, String> {
		let here = if world.trim().is_empty() {
			Some(self.current_location(settings).await?)
		} else {
			None
		};
		let world_id = match &here {
			Some(location) => location.split(':').next().unwrap_or("").to_owned(),
			None => self.resolve_world(settings, world).await?.0,
		};
		let found = self
			.json(
				settings,
				serde_json::json!({
					"operation_id": "getWorld",
					"path": {"worldId": world_id},
					"fields": ["name", "capacity", "instances", "privateOccupants"]
				}),
			)
			.await?;
		Ok(instances_report(&found, &world_id, here.as_deref()))
	}

	async fn boop(&self, settings: &Settings, user: &str) -> Result<String, String> {
		let id = self.resolve_friend(settings, user).await?;
		self.json(
			settings,
			serde_json::json!({"operation_id": "boop", "path": {"userId": id}, "body": {}}),
		)
		.await?;
		Ok(format!("Booped {user}."))
	}

	/// The user's own account (id and presence). Always the same call, so a second
	/// one within the minute is answered from the first.
	async fn current_user(&self, settings: &Settings) -> Result<Value, String> {
		self.json(
			settings,
			serde_json::json!({"operation_id": "getCurrentUser", "fields": ["id", "presence"]}),
		)
		.await
	}

	/// VRCX's database, when the user turned VRCX on and it is there.
	fn vrcx_db(&self, settings: &Settings) -> Option<&std::path::Path> {
		self.vrcx.as_deref().filter(|_| settings.vrcx)
	}

	/// A friend's user id, from a `usr_…` id or a display name, checked against
	/// VRCX's friend list or the online friends: never a stranger's.
	pub(super) async fn resolve_friend(
		&self,
		settings: &Settings,
		user: &str,
	) -> Result<String, String> {
		let user = user.trim();
		let by_id = user.starts_with("usr_");
		if let Some(db) = self.vrcx_db(settings) {
			if by_id && crate::vrcx::is_friend(db, user) {
				return Ok(user.to_owned());
			}
			if let Some(id) = crate::vrcx::friend_id(db, user) {
				return Ok(id);
			}
		}
		// Online friends only: invites and joins need them online, and it is one request.
		let friends = self
			.json(
				settings,
				serde_json::json!({
					"operation_id": "getFriends",
					"query": {"n": 100},
					"fields": ["id", "displayName"]
				}),
			)
			.await?;
		let found = if by_id {
			friends
				.as_array()
				.into_iter()
				.flatten()
				.any(|friend| friend["id"] == user)
				.then(|| user.to_owned())
		} else {
			named(&friends, "displayName", user).map(|found| found.0)
		};
		found.ok_or_else(|| format!("{user} isn't one of your online friends."))
	}

	/// Anyone's user id: a `usr_…` id as given, else an exact display name.
	pub(super) async fn resolve_user(
		&self,
		settings: &Settings,
		user: &str,
	) -> Result<String, String> {
		let user = user.trim();
		if user.starts_with("usr_") {
			return Ok(user.to_owned());
		}
		let users = self
			.json(
				settings,
				serde_json::json!({
					"operation_id": "searchUsers",
					"query": {"search": user, "n": 10},
					"fields": ["id", "displayName"]
				}),
			)
			.await?;
		named(&users, "displayName", user)
			.map(|found| found.0)
			.ok_or_else(|| format!("No VRChat user is called {user}."))
	}

	/// A world's id and name: a `wrld_…` id as given, else a name from the worlds
	/// VRCX saw the user visit, their favourites, then VRChat's search (an exact
	/// name, or its first result).
	pub(super) async fn resolve_world(
		&self,
		settings: &Settings,
		world: &str,
	) -> Result<(String, String), String> {
		let world = world.trim();
		if world.starts_with("wrld_") {
			return Ok((world.to_owned(), world.to_owned()));
		}
		if let Some(id) = self
			.vrcx_db(settings)
			.and_then(|db| crate::vrcx::world_id(db, world))
		{
			return Ok((id, world.to_owned()));
		}
		let fields = ["id", "name"];
		let favourites = self
			.json(
				settings,
				serde_json::json!({"operation_id": "getFavoritedWorlds", "query": {"n": 100}, "fields": fields}),
			)
			.await?;
		if let Some(found) = named(&favourites, "name", world) {
			return Ok(found);
		}
		let found = self
			.json(
				settings,
				serde_json::json!({"operation_id": "searchWorlds", "query": {"search": world, "n": 10}, "fields": fields}),
			)
			.await?;
		named(&found, "name", world)
			.or_else(|| {
				let first = found.get(0)?;
				Some((
					first["id"].as_str()?.to_owned(),
					first["name"].as_str()?.to_owned(),
				))
			})
			.ok_or_else(|| format!("No VRChat world is called {world}."))
	}

	/// The user's own instance (`wrld_…:…`): where VRCX last saw them, else where
	/// VRChat says they are.
	pub(super) async fn current_location(&self, settings: &Settings) -> Result<String, String> {
		if let Some(location) = self.vrcx_db(settings).and_then(crate::vrcx::last_location) {
			return Ok(location);
		}
		let me = self.current_user(settings).await?;
		let (world, instance) = (
			me["presence"]["world"].as_str().unwrap_or(""),
			me["presence"]["instance"].as_str().unwrap_or(""),
		);
		if !world.starts_with("wrld_") || instance.is_empty() {
			return Err("You aren't in a VRChat instance right now.".to_owned());
		}
		Ok(format!("{world}:{instance}"))
	}

	/// Sends a friend request to `user`, a user id (`usr_…`) or an exact display
	/// name, which is looked up with `searchUsers` first.
	pub(super) async fn friend_request(&self, settings: &Settings, user: &str) -> String {
		let id = match self.resolve_user(settings, user).await {
			Ok(id) => id,
			Err(why) => return why,
		};
		let send = serde_json::json!({"operation_id": "friend", "path": {"userId": id}});
		self.call(settings, send.as_object().expect("an object"))
			.await
	}
}

/// A world's public instances for the model, busiest first: location, players
/// and region, marking the user's own (`here`).
fn instances_report(world: &Value, world_id: &str, here: Option<&str>) -> String {
	let name = world["name"].as_str().unwrap_or(world_id);
	let mut instances: Vec<(&str, u64)> = world["instances"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|entry| Some((entry.get(0)?.as_str()?, entry.get(1)?.as_u64()?)))
		.collect();
	instances.sort_by_key(|(_, players)| std::cmp::Reverse(*players));
	let capacity = world["capacity"]
		.as_u64()
		.map_or(String::new(), |capacity| {
			format!(", {capacity} per instance")
		});
	let mut text = format!(
		"{name}{capacity}: {} public instance{}.",
		instances.len(),
		if instances.len() == 1 { "" } else { "s" }
	);
	for (id, players) in instances.iter().take(MOST_INSTANCES) {
		let location = format!("{world_id}:{id}");
		let region = id
			.split("~region(")
			.nth(1)
			.and_then(|rest| rest.split(')').next())
			.unwrap_or("us");
		let yours = if here == Some(location.as_str()) {
			" (the user's)"
		} else {
			""
		};
		text += &format!("\n{location}: {players} players, {region}{yours}");
	}
	if instances.len() > MOST_INSTANCES {
		text += &format!(
			"\n({} quieter ones not listed)",
			instances.len() - MOST_INSTANCES
		);
	}
	if let Some(private) = world["privateOccupants"].as_u64().filter(|n| *n > 0) {
		text += &format!("\n{private} players in non-public instances.");
	}
	text
}

/// The id and name of the item in `list` whose `key` is `name` (case-insensitive).
fn named(list: &Value, key: &str, name: &str) -> Option<(String, String)> {
	list.as_array()?.iter().find_map(|item| {
		let found = item[key].as_str()?;
		found
			.eq_ignore_ascii_case(name)
			.then(|| Some((item["id"].as_str()?.to_owned(), found.to_owned())))?
	})
}

#[test]
fn friend_requests_look_up_display_names() {
	let (mut account, session) = test_account("friend");
	std::fs::create_dir_all(session.parent().unwrap()).unwrap();
	std::fs::write(&session, "auth=abc").unwrap();
	let (url, server) = fake_vrchat(vec![
		(
			200,
			"",
			serde_json::json!([
				{"id": "usr_2", "displayName": "Bobby"},
				{"id": "usr_1", "displayName": "Bob"}
			]),
		),
		(200, "", serde_json::json!({"type": "friendRequest"})),
	]);
	account.base = url;
	let settings = settings();
	let runtime = crate::runtime().unwrap();
	let reply = runtime.block_on(account.friend_request(&settings, "bob"));
	assert!(reply.starts_with("VRChat answered 200 OK"), "{reply}");
	let requests = server.join().unwrap();
	assert!(requests[0].starts_with("GET /users?"), "{}", requests[0]);
	assert!(
		requests[1].starts_with("POST /user/usr_1/friendRequest "),
		"{}",
		requests[1]
	);
}

#[test]
fn resolves_from_vrcx_without_requests() {
	let (mut account, _) = test_account("vrcx-lookups");
	let db = crate::vrcx::fixture("social");
	rusqlite::Connection::open(&db)
		.unwrap()
		.execute_batch(
			"CREATE TABLE gamelog_location (id INTEGER, created_at TEXT, location TEXT, world_id TEXT, world_name TEXT, time INTEGER, group_name TEXT);
			 INSERT INTO gamelog_location (created_at, location, world_id, world_name) VALUES
			 ('2026-11-01', 'wrld_cat:1', 'wrld_cat', 'The Black Cat');",
		)
		.unwrap();
	account.vrcx = Some(db.clone());
	// No server: any request would fail to connect.
	account.base = "http://127.0.0.1:9".into();
	let settings = Settings {
		vrcx: true,
		..settings()
	};
	let runtime = crate::runtime().unwrap();
	assert_eq!(
		runtime.block_on(account.resolve_friend(&settings, "FELONYARSONIST")),
		Ok("usr_f".to_owned())
	);
	assert_eq!(
		runtime.block_on(account.resolve_world(&settings, "the black cat")),
		Ok(("wrld_cat".to_owned(), "the black cat".to_owned()))
	);
	assert_eq!(
		runtime.block_on(account.current_location(&settings)),
		Ok("wrld_cat:1".to_owned())
	);
	let _ = std::fs::remove_file(db);
}

#[test]
fn resolves_through_vrchat_without_vrcx() {
	let (mut account, session) = test_account("api-lookups");
	std::fs::create_dir_all(session.parent().unwrap()).unwrap();
	std::fs::write(&session, "auth=abc").unwrap();
	let (url, server) = fake_vrchat(vec![
		(
			200,
			"",
			serde_json::json!([{"id": "usr_1", "displayName": "Bob"}]),
		),
		(
			200,
			"",
			serde_json::json!([{"id": "wrld_f", "name": "Fav"}]),
		),
		(
			200,
			"",
			serde_json::json!([{"id": "wrld_2", "name": "Black Cat Two"}, {"id": "wrld_1", "name": "The Black Cat"}]),
		),
		(
			200,
			"",
			serde_json::json!({"presence": {"world": "wrld_1", "instance": "123~hidden(usr_me)"}}),
		),
	]);
	account.base = url;
	let settings = settings();
	let runtime = crate::runtime().unwrap();
	assert_eq!(
		runtime.block_on(account.resolve_friend(&settings, "bob")),
		Ok("usr_1".to_owned())
	);
	assert_eq!(
		runtime.block_on(account.resolve_world(&settings, "The Black Cat")),
		Ok(("wrld_1".to_owned(), "The Black Cat".to_owned()))
	);
	assert_eq!(
		runtime.block_on(account.current_location(&settings)),
		Ok("wrld_1:123~hidden(usr_me)".to_owned())
	);
	let requests = server.join().unwrap();
	let lines: Vec<&str> = requests.iter().map(|r| r.lines().next().unwrap()).collect();
	assert!(
		lines[0].starts_with("GET /auth/user/friends?n=100 "),
		"{lines:?}"
	);
	assert!(lines[1].starts_with("GET /worlds/favorites?"), "{lines:?}");
	assert!(lines[2].starts_with("GET /worlds?"), "{lines:?}");
	assert!(lines[3].starts_with("GET /auth/user "), "{lines:?}");
	// Ids are checked against the friends already fetched: no request.
	assert_eq!(
		runtime.block_on(account.resolve_friend(&settings, "usr_1")),
		Ok("usr_1".to_owned())
	);
	assert_eq!(
		runtime.block_on(account.resolve_friend(&settings, "usr_9")),
		Err("usr_9 isn't one of your online friends.".to_owned())
	);
}

/// A logged-in test account on a fake VRChat answering `replies` in order, with
/// what it was sent.
#[cfg(test)]
fn fake_account(
	name: &str,
	replies: Vec<Value>,
) -> (Account, std::thread::JoinHandle<Vec<String>>) {
	let (mut account, session) = test_account(name);
	std::fs::create_dir_all(session.parent().unwrap()).unwrap();
	std::fs::write(&session, "auth=abc").unwrap();
	let (url, server) = fake_vrchat(replies.into_iter().map(|body| (200, "", body)).collect());
	account.base = url;
	(account, server)
}

#[cfg(test)]
fn first_lines(requests: &[String]) -> Vec<&str> {
	requests.iter().map(|r| r.lines().next().unwrap()).collect()
}

#[test]
fn invites_only_online_friends_to_the_current_instance() {
	let (account, server) = fake_account(
		"invite",
		vec![
			serde_json::json!([{"id": "usr_1", "displayName": "Bob"}]),
			serde_json::json!({"id": "usr_me", "presence": {"world": "wrld_1", "instance": "123"}}),
			serde_json::json!({}),
		],
	);
	let settings = settings();
	let runtime = crate::runtime().unwrap();
	let invite = |user: &str| {
		let arguments = serde_json::json!({"user": user});
		runtime.block_on(account.social(INVITE_TOOL, arguments.as_object().unwrap(), &settings))
	};
	assert_eq!(invite("bob"), "Invited bob to your instance.");
	// The friend list comes from the reply already fetched: no request.
	assert_eq!(invite("carol"), "carol isn't one of your online friends.");
	let requests = server.join().unwrap();
	assert_eq!(requests.len(), 3);
	assert!(first_lines(&requests)[2].starts_with("POST /invite/usr_1 "));
	assert!(
		requests[2].ends_with(r#"{"instanceId":"wrld_1:123"}"#),
		"{}",
		requests[2]
	);
}

#[test]
fn creates_a_friends_plus_instance_and_invites_the_user() {
	let (account, server) = fake_account(
		"create",
		vec![
			serde_json::json!([]),
			serde_json::json!([{"id": "wrld_1", "name": "The Black Cat"}]),
			serde_json::json!({"id": "usr_me", "presence": {}}),
			serde_json::json!({"location": "wrld_1:555~hidden(usr_me)~region(us)"}),
			serde_json::json!({}),
		],
	);
	let arguments = serde_json::json!({"world": "the black cat"});
	let reply = crate::runtime().unwrap().block_on(account.social(
		CREATE_INSTANCE_TOOL,
		arguments.as_object().unwrap(),
		&settings(),
	));
	assert_eq!(
		reply,
		"Created a friends+ instance of The Black Cat and sent you an invite to it."
	);
	let requests = server.join().unwrap();
	let lines = first_lines(&requests);
	assert!(lines[3].starts_with("POST /instances "), "{lines:?}");
	assert!(
		requests[3].ends_with(
			r#"{"canRequestInvite":false,"ownerId":"usr_me","region":"us","type":"hidden","worldId":"wrld_1"}"#
		),
		"{}",
		requests[3]
	);
	assert!(
		lines[4].starts_with("POST /invite/myself/to/wrld_1:555~hidden%28usr_me%29"),
		"{lines:?}"
	);
}

#[test]
fn joins_open_instances_and_explains_private_ones() {
	let (account, server) = fake_account(
		"join",
		vec![
			serde_json::json!([{"id": "usr_1", "displayName": "Bob"}]),
			serde_json::json!({"location": "private"}),
		],
	);
	let arguments = serde_json::json!({"user": "Bob"});
	let reply = crate::runtime().unwrap().block_on(account.social(
		JOIN_TOOL,
		arguments.as_object().unwrap(),
		&settings(),
	));
	assert!(
		reply.contains("private instance") && reply.contains("request_invite"),
		"{reply}"
	);
	assert!(first_lines(&server.join().unwrap())[1].starts_with("GET /users/usr_1 "));
}

#[test]
fn accepting_an_invite_sends_the_user_there() {
	let (account, server) = fake_account(
		"respond",
		vec![
			serde_json::json!({"type": "invite", "senderUsername": "Bob", "details": {"worldId": "wrld_1:9"}}),
			serde_json::json!({}),
		],
	);
	let arguments = serde_json::json!({"notification_id": "not_1", "accept": true});
	let reply = crate::runtime().unwrap().block_on(account.social(
		RESPOND_TOOL,
		arguments.as_object().unwrap(),
		&settings(),
	));
	assert!(reply.starts_with("Accepted Bob's invite"), "{reply}");
	let requests = server.join().unwrap();
	let lines = first_lines(&requests);
	assert!(
		lines[0].starts_with("GET /auth/user/notifications/not_1 "),
		"{lines:?}"
	);
	assert!(
		lines[1].starts_with("POST /invite/myself/to/wrld_1:9 "),
		"{lines:?}"
	);
}

#[test]
fn lists_a_worlds_instances_busiest_first() {
	let world = serde_json::json!({
		"name": "The Black Cat",
		"capacity": 32,
		"privateOccupants": 7,
		"instances": [["1~region(eu)", 3, {}], ["2", 20, {}]]
	});
	assert_eq!(
		instances_report(&world, "wrld_c", Some("wrld_c:1~region(eu)")),
		"The Black Cat, 32 per instance: 2 public instances.\n\
		 wrld_c:2: 20 players, us\n\
		 wrld_c:1~region(eu): 3 players, eu (the user's)\n\
		 7 players in non-public instances."
	);
}

#[test]
fn lists_the_current_worlds_instances_and_joins_one() {
	let (account, server) = fake_account(
		"instances",
		vec![
			serde_json::json!({"id": "usr_me", "presence": {"world": "wrld_c", "instance": "1"}}),
			serde_json::json!({"name": "Cat", "instances": [["1", 2, {}], ["9", 5, {}]]}),
			serde_json::json!({}),
		],
	);
	let settings = settings();
	let runtime = crate::runtime().unwrap();
	let run = |name: &str, arguments: Value| {
		runtime.block_on(account.social(name, arguments.as_object().unwrap(), &settings))
	};
	let listed = run(WORLD_INSTANCES_TOOL, serde_json::json!({}));
	assert!(listed.contains("wrld_c:9: 5 players"), "{listed}");
	assert_eq!(
		run(JOIN_TOOL, serde_json::json!({"user": "wrld_c:9"})),
		"Sent you an invite to that instance."
	);
	let requests = server.join().unwrap();
	let lines = first_lines(&requests);
	assert!(lines[1].starts_with("GET /worlds/wrld_c "), "{lines:?}");
	assert!(
		lines[2].starts_with("POST /invite/myself/to/wrld_c:9 "),
		"{lines:?}"
	);
}

#[test]
fn reads_long_replies_whole() {
	// selectAvatar answers with the whole account, far past what the model is sent.
	let friends: Vec<String> = (0..2000).map(|n| format!("usr_{n}")).collect();
	let (account, server) = fake_account(
		"long",
		vec![
			serde_json::json!([{"id": "avtr_1", "name": "Fox"}]),
			serde_json::json!({"id": "usr_me", "friends": friends}),
		],
	);
	let arguments = serde_json::json!({"avatar": "fox"});
	let reply = crate::runtime().unwrap().block_on(account.social(
		CHANGE_AVATAR_TOOL,
		arguments.as_object().unwrap(),
		&settings(),
	));
	assert_eq!(reply, "Switched to Fox.");
	assert!(first_lines(&server.join().unwrap())[1].starts_with("PUT /avatars/avtr_1/select "));
}
