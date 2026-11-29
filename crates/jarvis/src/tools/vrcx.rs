//! VRCX's database as a read-only tool: friends, bios, where and when friends were,
//! statuses, notes, worlds visited and players met, as VRCX recorded them. Answering
//! from it saves VRChat API requests.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rig_core::completion::ToolDefinition;
use rig_core::completion::message::ToolName;
use rusqlite::hooks::{AuthAction, Authorization};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};

pub(crate) const QUERY_TOOL: &str = "vrcx_query";

/// Most rows and characters of a result sent to the model.
const MOST_ROWS: usize = 50;
const MOST_CHARS: usize = 8000;

/// Tables never read: VRCX's VRChat login and its settings.
const SECRET_TABLES: [&str; 2] = ["cookies", "configs"];

/// The views a query sees, over VRCX's tables (`{p}` is the account's table
/// prefix, `usr…_`), with the columns the tool's description lists.
const VIEWS: [(&str, &str); 12] = [
	(
		"friends",
		"SELECT user_id, display_name, trust_level FROM {p}friend_log_current",
	),
	(
		"profiles",
		"SELECT p.user_id, f.display_name, p.bio, p.bio_links, p.updated_at \
		 FROM {p}user_profile p LEFT JOIN {p}friend_log_current f USING (user_id)",
	),
	(
		"bio_changes",
		"SELECT created_at, user_id, display_name, bio, previous_bio FROM {p}feed_bio",
	),
	(
		"locations",
		"SELECT created_at, user_id, display_name, location, world_name, group_name, \
		 time AS ms_in_previous FROM {p}feed_gps",
	),
	(
		"online",
		"SELECT created_at, user_id, display_name, type, location, world_name \
		 FROM {p}feed_online_offline",
	),
	(
		"statuses",
		"SELECT created_at, user_id, display_name, status, status_description FROM {p}feed_status",
	),
	(
		"friend_history",
		"SELECT created_at, type, user_id, display_name, previous_display_name \
		 FROM {p}friend_log_history",
	),
	(
		"notes",
		"SELECT user_id, display_name, note, created_at FROM {p}notes",
	),
	// `main.`: the view has the table's name, which would otherwise mean itself.
	("memos", "SELECT user_id, memo, edited_at FROM main.memos"),
	(
		"visits",
		"SELECT created_at, location, world_id, world_name, group_name, time AS ms_stayed \
		 FROM gamelog_location",
	),
	(
		"players_met",
		"SELECT created_at, type, display_name, user_id, location FROM gamelog_join_leave",
	),
	(
		"avatars",
		"SELECT id, name, author_name, description, release_status FROM cache_avatar",
	),
];

/// VRCX's database, where VRCX keeps it on Linux and Windows, if it is there.
pub fn database() -> Option<PathBuf> {
	Some(dirs::config_dir()?.join("VRCX").join("VRCX.sqlite3")).filter(|path| path.exists())
}

pub(crate) fn tool() -> ToolDefinition {
	ToolDefinition::new(
		ToolName::new(QUERY_TOOL).expect("non-empty tool name"),
		"Query VRCX's local record of the user's VRChat friends and sessions with one \
		 read-only SQLite SELECT. Use it before the VRChat API: it costs VRChat no \
		 requests. It holds only what VRCX saw while running; times are UTC ISO text, \
		 newest last unless ordered. Views: friends(user_id, display_name, trust_level); \
		 profiles(user_id, display_name, bio, bio_links, updated_at); \
		 bio_changes(created_at, user_id, display_name, bio, previous_bio); \
		 locations(created_at, user_id, display_name, location, world_name, group_name, \
		 ms_in_previous) for friends' moves; online(created_at, user_id, display_name, \
		 type 'Online'/'Offline', location, world_name); statuses(created_at, user_id, \
		 display_name, status, status_description); friend_history(created_at, type, \
		 user_id, display_name, previous_display_name); notes(user_id, display_name, note, \
		 created_at); memos(user_id, memo, edited_at); visits(created_at, location, \
		 world_id, world_name, group_name, ms_stayed) for the user's own worlds; \
		 players_met(created_at, type 'OnPlayerJoined'/'OnPlayerLeft', display_name, \
		 user_id, location); avatars(id, name, author_name, description, release_status). \
		 Match names loosely, e.g. display_name LIKE '%felony%'.",
		serde_json::json!({
			"type": "object",
			"properties": {"sql": {"type": "string", "description": "One SELECT statement"}},
			"required": ["sql"],
			"additionalProperties": false
		}),
	)
}

/// Runs the tool on VRCX's database: the rows, or why there are none.
pub(crate) fn run(sql: &str) -> String {
	match database() {
		Some(path) => query(&path, sql),
		None => "VRCX's database wasn't found.".to_owned(),
	}
}

fn query(path: &Path, sql: &str) -> String {
	let connection = match open(path) {
		Ok(connection) => connection,
		Err(error) => return format!("Could not open VRCX's database: {error}"),
	};
	match rows(&connection, sql) {
		Ok(text) => text,
		Err(error) => format!("The query failed: {error}"),
	}
}

/// Opens `path` read-only, with the views over the newest account's tables; after
/// that, statements may only read, and never VRCX's secrets.
fn open(path: &Path) -> rusqlite::Result<Connection> {
	let mut connection = Connection::open_with_flags(
		path,
		OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
	)?;
	// VRCX writes while it runs; a query waits for it rather than failing.
	connection.busy_timeout(Duration::from_secs(2))?;
	let prefix = newest_prefix(&connection)?;
	for (name, select) in VIEWS {
		let sql = format!(
			"CREATE TEMP VIEW {name} AS {}",
			select.replace("{p}", &prefix)
		);
		// A view whose tables this VRCX version lacks is left out.
		if let Err(error) = connection.execute_batch(&sql) {
			tracing::debug!("VRCX view {name} left out: {error}");
		}
	}
	connection.authorizer(Some(
		|context: rusqlite::hooks::AuthContext<'_>| match context.action {
			AuthAction::Select | AuthAction::Recursive => Authorization::Allow,
			AuthAction::Read { table_name, .. } if SECRET_TABLES.contains(&table_name) => {
				Authorization::Deny
			}
			AuthAction::Read { .. } => Authorization::Allow,
			AuthAction::Function { function_name }
				if !function_name.eq_ignore_ascii_case("load_extension") =>
			{
				Authorization::Allow
			}
			_ => Authorization::Deny,
		},
	))?;
	// No value over a megabyte: a query could otherwise build gigabyte strings or
	// blobs (zeroblob, printf) and exhaust the host's memory, faster than the
	// progress handler below notices.
	connection.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH, 1_000_000)?;
	// A runaway query stops after a few seconds.
	let started = Instant::now();
	connection.progress_handler(
		10_000,
		Some(move || started.elapsed() > Duration::from_secs(5)),
	)?;
	Ok(connection)
}

/// The table prefix (`usr…_`) of the account VRCX recorded most recently, as VRCX
/// keeps one set of tables per account.
fn newest_prefix(connection: &Connection) -> rusqlite::Result<String> {
	let mut statement = connection.prepare(
		"SELECT substr(name, 1, length(name) - length('friend_log_current')) \
		 FROM sqlite_master WHERE type = 'table' AND name LIKE 'usr%\\_friend_log_current' ESCAPE '\\'",
	)?;
	let prefixes: Vec<String> = statement
		.query_map([], |row| row.get(0))?
		.collect::<rusqlite::Result<_>>()?;
	let newest = |prefix: &String| -> String {
		connection
			.query_row(
				&format!("SELECT max(created_at) FROM {prefix}feed_gps"),
				[],
				|row| row.get::<_, Option<String>>(0),
			)
			.ok()
			.flatten()
			.unwrap_or_default()
	};
	prefixes
		.into_iter()
		.max_by_key(newest)
		.ok_or(rusqlite::Error::QueryReturnedNoRows)
}

/// A friend's user id from VRCX's friend list, by display name (case-insensitive).
pub(crate) fn friend_id(path: &Path, name: &str) -> Option<String> {
	read_one(
		path,
		"SELECT user_id FROM friends WHERE display_name = ?1 COLLATE NOCASE LIMIT 1",
		[name],
	)
}

/// Whether `id` is on VRCX's friend list.
pub(crate) fn is_friend(path: &Path, id: &str) -> bool {
	read_one(
		path,
		"SELECT user_id FROM friends WHERE user_id = ?1 LIMIT 1",
		[id],
	)
	.is_some()
}

/// The id of a world the user visited, by name (case-insensitive).
pub(crate) fn world_id(path: &Path, name: &str) -> Option<String> {
	read_one(
		path,
		"SELECT world_id FROM visits WHERE world_name = ?1 COLLATE NOCASE \
		 ORDER BY created_at DESC LIMIT 1",
		[name],
	)
}

/// An avatar's id from VRCX's avatar cache, by name (case-insensitive).
pub(crate) fn avatar_id(path: &Path, name: &str) -> Option<String> {
	read_one(
		path,
		"SELECT id FROM avatars WHERE name = ?1 COLLATE NOCASE LIMIT 1",
		[name],
	)
}

/// Where VRCX last saw the user (`wrld_…:…`).
// shortcut: stale when VRCX ran without VRChat since; ask VRChat if invites go astray.
pub(crate) fn last_location(path: &Path) -> Option<String> {
	read_one(
		path,
		"SELECT location FROM visits WHERE location LIKE 'wrld\\_%' ESCAPE '\\' \
		 ORDER BY created_at DESC LIMIT 1",
		[],
	)
}

fn read_one(path: &Path, sql: &str, params: impl rusqlite::Params) -> Option<String> {
	let connection = open(path).ok()?;
	connection.query_row(sql, params, |row| row.get(0)).ok()
}

/// `sql`'s rows as `|`-separated lines under a header, at most [`MOST_ROWS`] and
/// [`MOST_CHARS`], saying how many there were when cut.
fn rows(connection: &Connection, sql: &str) -> rusqlite::Result<String> {
	let mut statement = connection.prepare(sql)?;
	let columns: Vec<String> = statement.column_names().map(str::to_owned).collect();
	let mut out = columns.join(" | ");
	let mut shown = 0;
	let mut total = 0;
	let mut rows = statement.query([])?;
	while let Some(row) = rows.next()? {
		total += 1;
		if shown == MOST_ROWS || out.len() > MOST_CHARS {
			continue;
		}
		let values: Vec<String> = (0..columns.len())
			.map(|at| match row.get_ref(at) {
				Ok(ValueRef::Text(text)) => String::from_utf8_lossy(text).replace('\n', " "),
				Ok(ValueRef::Integer(n)) => n.to_string(),
				Ok(ValueRef::Real(x)) => x.to_string(),
				Ok(ValueRef::Blob(_)) => "(binary)".to_owned(),
				Ok(ValueRef::Null) | Err(_) => String::new(),
			})
			.collect();
		out.push('\n');
		out.push_str(&values.join(" | "));
		shown += 1;
	}
	Ok(match (total, shown < total) {
		(0, _) => format!("{out}\n(no rows)"),
		(_, true) => {
			format!("{out}\n(showing {shown} of {total} rows; narrow the query or add LIMIT)")
		}
		_ => out,
	})
}

/// A small database shaped like VRCX's: two accounts, the second more recent.
#[cfg(test)]
pub(crate) fn fixture(name: &str) -> PathBuf {
	let path =
		std::env::temp_dir().join(format!("jarvis-vrcx-{name}-{}.sqlite3", std::process::id()));
	let _ = std::fs::remove_file(&path);
	let connection = Connection::open(&path).unwrap();
	let mut sql = String::new();
	for (prefix, when) in [("usrold_", "2020-01-01"), ("usrnew_", "2026-11-27")] {
		sql += &format!(
			"CREATE TABLE {prefix}friend_log_current (user_id TEXT, display_name TEXT, trust_level TEXT, friend_number INTEGER);
			 CREATE TABLE {prefix}user_profile (user_id TEXT, bio TEXT, bio_links TEXT, updated_at TEXT);
			 CREATE TABLE {prefix}feed_gps (id INTEGER, created_at TEXT, user_id TEXT, display_name TEXT, location TEXT, world_name TEXT, previous_location TEXT, time INTEGER, group_name TEXT);
			 INSERT INTO {prefix}feed_gps (created_at, user_id, display_name, world_name) VALUES ('{when}', 'usr_f', 'felonyarsonist', 'The Black Cat');"
		);
	}
	sql += "INSERT INTO usrnew_friend_log_current VALUES ('usr_f', 'felonyarsonist', 'Trusted', 1);
		INSERT INTO usrnew_user_profile VALUES ('usr_f', 'Line one\nline two', '[]', '2026-11-27');
		INSERT INTO usrold_friend_log_current VALUES ('usr_x', 'someone old', 'New', 1);
		CREATE TABLE cookies (key TEXT, value TEXT);
		INSERT INTO cookies VALUES ('auth', 'secret');
		CREATE TABLE configs (key TEXT, value TEXT);";
	for n in 0..120 {
		sql += &format!(
			"INSERT INTO usrnew_feed_gps (created_at, display_name) VALUES ('2026-11-{n:03}', 'mover');"
		);
	}
	connection.execute_batch(&sql).unwrap();
	path
}

#[test]
fn answers_from_the_newest_account_through_views() {
	let path = fixture("views");
	let bio = query(
		&path,
		"SELECT display_name, bio FROM profiles WHERE display_name LIKE '%felony%'",
	);
	assert_eq!(
		bio,
		"display_name | bio\nfelonyarsonist | Line one line two"
	);
	// The older account's friends aren't the ones shown.
	assert_eq!(query(&path, "SELECT count(*) AS n FROM friends"), "n\n1");
	let many = query(&path, "SELECT created_at FROM locations");
	assert!(
		many.ends_with("(showing 50 of 121 rows; narrow the query or add LIMIT)"),
		"{many}"
	);
	assert!(query(&path, "SELECT * FROM visits").starts_with("The query failed"));
	let _ = std::fs::remove_file(path);
}

#[test]
fn only_reads_and_never_secrets() {
	let path = fixture("guard");
	for sql in [
		"SELECT * FROM cookies",
		"SELECT value FROM configs",
		"INSERT INTO usrnew_friend_log_current VALUES ('a', 'b', 'c', 2)",
		"DELETE FROM usrnew_friend_log_current",
		"ATTACH DATABASE '/tmp/x' AS x",
		"PRAGMA writable_schema = 1",
		"SELECT 1; DELETE FROM cookies",
		"SELECT load_extension('x')",
		"SELECT length(zeroblob(100000000))",
		"SELECT length(printf('%.*c', 100000000, 'x'))",
	] {
		let answer = query(&path, sql);
		assert!(answer.starts_with("The query failed"), "{sql}: {answer}");
	}
	let still = Connection::open(&path).unwrap();
	let count: i64 = still
		.query_row(
			"SELECT count(*) FROM usrnew_friend_log_current",
			[],
			|row| row.get(0),
		)
		.unwrap();
	assert_eq!(count, 1);
	let _ = std::fs::remove_file(path);
}

#[test]
fn looks_up_friends_worlds_and_the_last_location() {
	let path = fixture("lookups");
	Connection::open(&path)
		.unwrap()
		.execute_batch(
			"CREATE TABLE gamelog_location (id INTEGER, created_at TEXT, location TEXT, world_id TEXT, world_name TEXT, time INTEGER, group_name TEXT);
			 INSERT INTO gamelog_location (created_at, location, world_id, world_name) VALUES
			 ('2026-11-01', 'wrld_cat:1~hidden(usr_me)', 'wrld_cat', 'The Black Cat'),
			 ('2026-11-02', 'wrld_home:2', 'wrld_home', 'Home'),
			 ('2026-11-03', 'traveling', '', '');",
		)
		.unwrap();
	assert_eq!(friend_id(&path, "FelonyArsonist").as_deref(), Some("usr_f"));
	assert_eq!(friend_id(&path, "someone old"), None, "older account");
	assert_eq!(
		world_id(&path, "the black cat").as_deref(),
		Some("wrld_cat")
	);
	assert_eq!(last_location(&path).as_deref(), Some("wrld_home:2"));
	let _ = std::fs::remove_file(path);
}
