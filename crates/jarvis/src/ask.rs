//! One question: model rounds, streamed, with tool calls until an answer.

use std::time::Duration;

use anyhow::Context as _;
use futures_util::StreamExt as _;
use rig_core::completion::message::ToolName;
use rig_core::completion::message::{AssistantContent, ToolResultContent};
use rig_core::completion::{CompletionRequest, Message, ToolDefinition};
use rig_core::streaming::{Item, StreamEvent};

use crate::activity::{call_detail, describe_call, screenshot_detail, web_searches};
#[cfg(test)]
use crate::tools::{fetch::FETCH_TOOL, time::TIME_TOOL};
use crate::{Action, Osc, Progress, Settings, is_openrouter, speech, tools};
#[cfg(test)]
use crate::{DEFAULT_BASE_URL, DEFAULT_MODEL, runtime};
#[cfg(test)]
use std::sync::mpsc;

/// Replies are spoken aloud and shown in a 144-character chatbox, so they must be tiny.
const PREAMBLE: &str = "You are Jarvis, a voice assistant inside a VRChat speech app. \
	Search the web only when the answer depends on current or recent information you \
	cannot know reliably, such as news, weather, prices, scores or live events; answer \
	everything else from your own knowledge without searching. \
	Earlier answers in this conversation were checked with searches and tools that are \
	no longer shown, so trust them and never comment on them; only answer the latest \
	question. \
	Never mention sources, websites, searches or when information was published, and \
	never quote search results, unless the user explicitly asks where it came from. \
	Be extremely brief: answer in one short sentence, ideally under 15 words, never more \
	than two. Give only the answer, with no greeting, preamble, caveats, follow-up offers \
	or questions back. Use plain spoken words: no lists, markdown, emoji or URLs. \
	Deliver the final answer through final_answer, one short sentence per array item. \
	Only when you can't go on without something only the user knows, such as a \
	confirmation a tool asks for, call ask_user instead; their reply is the next question.";

pub(crate) const ASK_USER_TOOL: &str = "ask_user";

fn ask_user_tool() -> ToolDefinition {
	ToolDefinition::new(
		ToolName::new(ASK_USER_TOOL).expect("non-empty tool name"),
		"Ask the user one short spoken question and end this turn, when you need their \
		 answer to go on (a confirmation or a detail only they know). Their spoken reply \
		 comes back as the next question, without the wake word.",
		serde_json::json!({
			"type": "object",
			"properties": {"question": {"type": "string"}},
			"required": ["question"],
			"additionalProperties": false
		}),
	)
}

/// What a question ended with: the answer, and whether it is a question back to
/// the user ([`ASK_USER_TOOL`]) whose reply is awaited.
pub(crate) struct Turn {
	pub text: String,
	pub asks: bool,
}

/// The same tool call (name and arguments) this many times in one question ends it.
const REPEATS: usize = 3;

/// Replies are spoken and shown in a chatbox: plain sentences only, whatever the
/// model or a search tool adds. Drops markdown, links, citations and emoji.
pub(crate) fn plain(text: &str) -> String {
	let mut out = String::new();
	let mut rest = text;
	while let Some(c) = rest.chars().next() {
		// Markdown link: keep the label, drop the target. Citation: drop it.
		if c == '['
			&& let Some(close) = rest.find(']')
		{
			let (label, after) = (&rest[1..close], &rest[close + 1..]);
			if after.starts_with('(')
				&& !label.contains('\n')
				&& let Some(end) = after.find(')')
			{
				out.push_str(label);
				rest = &after[end + 1..];
				continue;
			}
			// Citation markers such as [1] or [1, 2].
			if !label.is_empty()
				&& label
					.chars()
					.all(|c| c.is_ascii_digit() || c == ',' || c == ' ')
			{
				rest = after;
				continue;
			}
		}
		// Bare links.
		if rest.starts_with("http://") || rest.starts_with("https://") || rest.starts_with("www.") {
			let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
			rest = &rest[end..];
			continue;
		}
		let is_emoji = matches!(c as u32, 0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0xFE0F | 0x200D);
		if !is_emoji && !matches!(c, '*' | '_' | '`' | '#' | '>' | '~' | '|' | '【' | '】') {
			out.push(c);
		}
		rest = &rest[c.len_utf8()..];
	}
	// Lines become one paragraph; list bullets and numbering go.
	let lines = out.lines().map(|line| {
		let line = line.trim().trim_start_matches(['-', '•', '+']).trim_start();
		let digits = line.chars().take_while(char::is_ascii_digit).count();
		match line[digits..].strip_prefix(['.', ')']) {
			Some(rest) if digits > 0 => rest.trim_start(),
			_ => line,
		}
	});
	let joined = lines
		.filter(|line| !line.is_empty())
		.collect::<Vec<_>>()
		.join(" ");
	joined
		.split_whitespace()
		.collect::<Vec<_>>()
		.join(" ")
		.replace(" .", ".")
		.replace(" ,", ",")
		.replace("()", "")
		.trim()
		.to_owned()
}

#[test]
fn replies_become_plain_sentences() {
	assert_eq!(
		plain(
			"**Paris** is the capital [1][2]. See [Wikipedia](https://en.wikipedia.org/wiki/Paris) 🇫🇷"
		),
		"Paris is the capital. See Wikipedia"
	);
	assert_eq!(
		plain("It is sunny.\n\n- High of 20°C\n- Low of 12°C"),
		"It is sunny. High of 20°C Low of 12°C"
	);
	assert_eq!(plain("1. First\n2) Second"), "First Second");
	assert_eq!(plain("Visit https://example.com today."), "Visit today.");
	assert_eq!(plain("Done ✅ — enjoy! 😊"), "Done — enjoy!");
	assert_eq!(plain("Plain answer."), "Plain answer.");
}

#[cfg(test)]
pub(crate) async fn ask(
	settings: &Settings,
	osc: Option<&dyn Osc>,
	history: &[Message],
	question: &str,
	max_output: Option<u32>,
	activity: &dyn Fn(Progress),
) -> anyhow::Result<String> {
	ask_turn(settings, osc, history, question, max_output, activity)
		.await
		.map(|turn| turn.text)
}

pub(crate) async fn ask_turn(
	settings: &Settings,
	osc: Option<&dyn Osc>,
	history: &[Message],
	question: &str,
	max_output: Option<u32>,
	activity: &dyn Fn(Progress),
) -> anyhow::Result<Turn> {
	let answered = |text: String| Turn { text, asks: false };
	anyhow::ensure!(
		!settings.key.is_empty(),
		"Add an API key on the Jarvis page"
	);
	// Room for any reasoning before the short reply, within what the model allows.
	// No sampling parameters: some models (Claude Haiku 5.5) reject non-default values.
	let max_tokens = max_output.map_or(8192, |max| max.min(8192));
	let model = settings.client().chat(settings.model_id());
	// This question's turns: the question, then any tool calls and their results.
	let mut turns = vec![Message::user(question)];
	// The latest tool failure, reported if the model ends without saying anything.
	let mut last_failure: Option<String> = None;
	// No limit on rounds: the model calls tools until it answers. Only a call it
	// keeps repeating word for word ends the question, as it would never stop.
	let mut repeats: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
	for round in 1.. {
		let (prompt, earlier) = turns.split_last().expect("the question is always there");
		let mut request = CompletionRequest::new(prompt.clone())
			.messages(history.iter().chain(earlier).cloned())
			.preamble(PREAMBLE)
			.max_tokens(u64::from(max_tokens));
		request = request.tool(speech::tool());
		request = request.tool(ask_user_tool());
		request = request.tools(tools::offered(settings, osc.is_some()));
		let mut extra = serde_json::Map::new();
		if settings.searches_web() {
			// A tool the model calls only when it needs to: the old `web` plugin searched
			// on every request, each tool round included. Native search where the model has
			// it, else Exa; one search per request and few results keep replies quick.
			extra.insert(
				"tools".into(),
				serde_json::json!([{
					"type": "openrouter:web_search",
					"parameters": {"max_results": 3, "max_uses": 1}
				}]),
			);
		}
		match settings.reasoning.as_str() {
			"" => {}
			// OpenRouter's unified `reasoning` object; other APIs take OpenAI's field.
			"off" if is_openrouter(&settings.base_url) => {
				extra.insert("reasoning".into(), serde_json::json!({"enabled": false}));
			}
			effort if is_openrouter(&settings.base_url) => {
				extra.insert("reasoning".into(), serde_json::json!({"effort": effort}));
			}
			"off" => {
				extra.insert("reasoning_effort".into(), "none".into());
			}
			effort => {
				extra.insert("reasoning_effort".into(), effort.into());
			}
		}
		if is_openrouter(&settings.base_url) {
			// OpenRouter's usage accounting: the reply's usage says what it cost.
			extra.insert("usage".into(), serde_json::json!({"include": true}));
		}
		if settings.marks_cache() {
			// The preamble, tools and history repeat each round and question; a cached
			// prefix is billed at a fraction of its input price.
			extra.insert(
				"cache_control".into(),
				serde_json::json!({"type": "ephemeral"}),
			);
		}
		if !extra.is_empty() {
			request = request.additional_params(serde_json::Value::Object(extra));
		}
		// Streamed, so the host can show the answer as it arrives; `finish` then
		// gives the same response a plain call would.
		let mut stream = model.stream(request)?;
		let mut streamed = String::new();
		let mut speech = speech::Speech::default();
		let read = async {
			while let Some(item) = stream.next().await {
				let item = item?;
				if let Item::Event(event) = &item {
					speech.event(event, activity);
				}
				if let Item::Event(StreamEvent::Text { text, .. }) = item
					&& !speech.started()
				{
					streamed.push_str(&text);
					activity(Progress::Text(plain(&streamed)));
				}
			}
			anyhow::Ok(())
		};
		tokio::time::timeout(Duration::from_secs(60), read)
			.await
			.context("Jarvis timed out")??;
		let response = stream.finish().await?;
		if let Some(cost) = response.raw["usage"]["cost"].as_f64() {
			activity(Progress::Cost(cost));
		}
		if let Some(searches) = web_searches(&response.raw) {
			activity(Progress::Action(searches));
		}
		let calls: Vec<_> = response
			.choice
			.iter()
			.filter_map(|content| match content {
				AssistantContent::ToolCall(call) => Some(call.clone()),
				_ => None,
			})
			.collect();
		if let Some(answer) = calls
			.iter()
			.find(|call| call.function.name.as_str() == speech::TOOL)
		{
			return speech
				.finish(&answer.function.arguments, activity)
				.map(answered);
		}
		if let Some(asked) = calls
			.iter()
			.find(|call| call.function.name.as_str() == ASK_USER_TOOL)
		{
			let text = asked.function.arguments.get("question");
			let text = plain(text.and_then(serde_json::Value::as_str).unwrap_or(""));
			anyhow::ensure!(!text.is_empty(), "Jarvis asked an empty question");
			return Ok(Turn { text, asks: true });
		}
		if !calls.is_empty() && !streamed.is_empty() {
			// What streamed was a preface to tool calls, not the answer.
			activity(Progress::Text(String::new()));
		}
		if calls.is_empty() {
			let text = plain(&response.text());
			anyhow::ensure!(
				!text.is_empty(),
				"{}",
				last_failure.as_deref().unwrap_or(if round > 1 {
					"Jarvis used its tools but gave no answer"
				} else {
					"Jarvis returned no answer"
				})
			);
			return Ok(answered(text));
		}
		for call in &calls {
			let signature = format!(
				"{} {}",
				call.function.name,
				serde_json::Value::Object(call.function.arguments.clone())
			);
			let count = repeats.entry(signature).or_default();
			*count += 1;
			anyhow::ensure!(
				*count < REPEATS,
				"{}",
				last_failure.as_deref().unwrap_or(&format!(
					"Jarvis kept repeating the same {} call without answering",
					call.function.name
				))
			);
		}
		let mut results = Vec::new();
		for call in &calls {
			let described = describe_call(&call.function.name, &call.function.arguments);
			if call.function.name == tools::screenshot::SCREENSHOT_TOOL {
				let (content, jpeg) = tools::screenshot::screenshot_result().await;
				let text = content.iter().find_map(|part| part.as_text()).unwrap_or("");
				let failed = text.starts_with("Could not");
				if failed {
					last_failure = Some(text.to_owned());
				}
				// The caption names what was seen ("The user's left eye in VR, now:").
				activity(Progress::Action(Action {
					summary: format!("{described}: {}", text.trim_end_matches(", now:")),
					detail: screenshot_detail(text, jpeg.as_deref()),
					image: jpeg,
				}));
				results.push(call.result(content));
				continue;
			}
			// Failures go back to the model as text, so it can answer without them.
			let text =
				tokio::time::timeout(Duration::from_secs(20), tools::run(call, osc, settings))
					.await
					.unwrap_or_else(|_| "The tool took too long and was stopped.".to_owned());
			let failed = ["Could not", "Missing", "The tool took too long"]
				.iter()
				.any(|start| text.starts_with(start));
			if failed {
				last_failure = Some(text.clone());
			}
			activity(Progress::Action(Action::new(
				format!("{described}: {}", if failed { text.as_str() } else { "ok" }),
				call_detail(&call.function.arguments, &text),
			)));
			results.push(call.result(vec![ToolResultContent::text(text)]));
		}
		turns.push(Message::from(response.choice.clone()));
		turns.push(Message::tool_results(results));
	}
	unreachable!("the rounds only end with an answer or an error")
}

#[test]
fn asking_without_a_key_explains_what_is_missing() {
	let settings = Settings {
		base_url: DEFAULT_BASE_URL.into(),
		model: DEFAULT_MODEL.into(),
		..Settings::default()
	};
	let error = runtime()
		.unwrap()
		.block_on(ask(&settings, None, &[], "hello", None, &|_| {}))
		.unwrap_err();
	assert!(error.to_string().contains("API key"), "{error}");
}

/// Answers one HTTP request per canned assistant `message`, in order, and returns
/// the request bodies.
#[cfg(test)]
pub(crate) fn fake_chat_server(
	messages: Vec<serde_json::Value>,
) -> (String, std::thread::JoinHandle<Vec<String>>) {
	use std::io::{BufRead, BufReader, Read, Write};
	let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	let url = format!("http://{}/v1", listener.local_addr().unwrap());
	let server = std::thread::spawn(move || {
		let mut bodies = Vec::new();
		for message in messages {
			let (stream, _) = listener.accept().unwrap();
			let mut reader = BufReader::new(stream);
			let mut length = 0;
			loop {
				let mut line = String::new();
				reader.read_line(&mut line).unwrap();
				if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
					length = value.trim().parse().unwrap();
				}
				if line == "\r\n" {
					break;
				}
			}
			let mut body = vec![0; length];
			reader.read_exact(&mut body).unwrap();
			let finish = if message.get("tool_calls").is_some() {
				"tool_calls"
			} else {
				"stop"
			};
			let streaming = serde_json::from_slice::<serde_json::Value>(&body)
				.is_ok_and(|request| request["stream"] == true);
			if streaming {
				write!(
					reader.get_mut(),
					"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{}",
					sse_chunks(&message, finish)
				)
				.unwrap();
				bodies.push(String::from_utf8(body).unwrap());
				continue;
			}
			let reply = serde_json::json!({
				"id": "test", "object": "chat.completion", "created": 0, "model": "test",
				"choices": [{"index": 0, "finish_reason": finish, "message": message}],
				"usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2, "cost": 0.0015}
			})
			.to_string();
			write!(
				reader.get_mut(),
				"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
				reply.len()
			)
			.unwrap();
			bodies.push(String::from_utf8(body).unwrap());
		}
		bodies
	});
	(url, server)
}

/// `message` as a streamed reply: text in two pieces (so streaming shows), tool
/// calls whole, then the finish with usage and `[DONE]`.
#[cfg(test)]
fn sse_chunks(message: &serde_json::Value, finish: &str) -> String {
	let chunk = |delta: serde_json::Value, finish: Option<&str>| {
		let mut chunk = serde_json::json!({
			"id": "test", "object": "chat.completion.chunk", "created": 0, "model": "test",
			"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]
		});
		if finish.is_some() {
			chunk["usage"] = serde_json::json!({"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2, "cost": 0.0015});
		}
		format!("data: {chunk}\n\n")
	};
	let mut out = String::new();
	if let Some(text) = message["content"].as_str() {
		let half = text
			.char_indices()
			.nth(text.chars().count() / 2)
			.map_or(0, |(at, _)| at);
		for piece in [&text[..half], &text[half..]] {
			out += &chunk(
				serde_json::json!({"role": "assistant", "content": piece}),
				None,
			);
		}
	}
	if let Some(calls) = message["tool_calls"].as_array() {
		let calls: Vec<_> = calls
			.iter()
			.enumerate()
			.map(|(index, call)| {
				let mut call = call.clone();
				call["index"] = index.into();
				call
			})
			.collect();
		out += &chunk(
			serde_json::json!({"role": "assistant", "tool_calls": calls}),
			None,
		);
	}
	out += &chunk(serde_json::json!({}), Some(finish));
	out + "data: [DONE]\n\n"
}

#[cfg(test)]
pub(crate) fn answer(text: &str) -> serde_json::Value {
	serde_json::json!({"role": "assistant", "content": text})
}

#[test]
fn reads_pages_through_the_tool_and_refuses_local_ones() {
	let (url, server) = fake_chat_server(vec![
		serde_json::json!({"role": "assistant", "content": null, "tool_calls": [{
			"id": "call_1", "type": "function",
			"function": {"name": FETCH_TOOL, "arguments": "{\"url\":\"http://127.0.0.1/admin\"}"}
		}]}),
		answer("I can't read that page."),
	]);
	let settings = Settings {
		base_url: url,
		model: "local".into(),
		fetch_pages: true,
		key: "test-key".into(),
		..Settings::default()
	};
	let reply = runtime()
		.unwrap()
		.block_on(ask(
			&settings,
			None,
			&[],
			"What's on my router page?",
			None,
			&|_| {},
		))
		.unwrap();
	assert_eq!(reply, "I can't read that page.");
	let bodies = server.join().unwrap();
	let first: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
	let names: Vec<_> = first["tools"]
		.as_array()
		.unwrap()
		.iter()
		.map(|tool| tool["function"]["name"].clone())
		.collect();
	assert!(names.contains(&FETCH_TOOL.into()), "{first}");
	assert!(names.contains(&TIME_TOOL.into()), "{first}");
	// The refusal went back as the tool result, after the assistant's call.
	let second = &bodies[1];
	assert!(
		second.contains("call_1") && second.contains("can't be read"),
		"{second}"
	);
}

#[test]
fn offers_web_search_and_cache_marker_only_to_openrouter() {
	for openrouter in [true, false] {
		let (url, server) = fake_chat_server(vec![answer("Paris.")]);
		let settings = Settings {
			// The fake server stands in for OpenRouter when the URL names it.
			base_url: if openrouter {
				format!("{url}?openrouter.ai")
			} else {
				url
			},
			model: DEFAULT_MODEL.into(),
			nitro: true,
			web_search: true,
			fetch_pages: true,
			osc_tools: false,
			memory: false,
			screenshot: false,
			vrchat_api: false,
			vrchat_allow_unsafe: false,
			vrchat_contact: String::new(),
			vrcx: false,
			reasoning: "low".into(),
			key: "test-key".into(),
		};
		let answer = runtime()
			.unwrap()
			.block_on(ask(
				&settings,
				None,
				&[],
				"Capital of France?",
				Some(4096),
				&|_| {},
			))
			.unwrap();
		let body: serde_json::Value = serde_json::from_str(&server.join().unwrap()[0]).unwrap();
		assert_eq!(answer, "Paris.");
		assert_eq!(body["model"], "anthropic/claude-haiku-5.5:nitro");
		assert_eq!(
			body["max_tokens"]
				.as_u64()
				.or(body["max_completion_tokens"].as_u64()),
			Some(4096)
		);
		assert!(body.get("temperature").is_none(), "{body}");
		// A search tool the model may call, not the plugin that searches every request.
		assert!(body.get("plugins").is_none(), "{body}");
		let tools = body["tools"].as_array().cloned().unwrap_or_default();
		let search = tools
			.iter()
			.find(|tool| tool["type"] == "openrouter:web_search");
		assert_eq!(search.is_some(), openrouter, "{body}");
		if let Some(search) = search {
			assert_eq!(search["parameters"]["max_uses"], 1, "{body}");
			assert!(
				tools
					.iter()
					.any(|tool| tool["function"]["name"] == FETCH_TOOL),
				"{body}"
			);
		}
		if openrouter {
			assert_eq!(body["reasoning"]["effort"], "low", "{body}");
		} else {
			assert_eq!(body["reasoning_effort"], "low", "{body}");
		}
		// OpenRouter is asked to say what each request cost.
		assert_eq!(body["usage"]["include"] == true, openrouter, "{body}");
		// Anthropic through OpenRouter caches only when asked.
		assert_eq!(body.get("cache_control").is_some(), openrouter, "{body}");
	}
}

#[test]
fn speaks_first_sentence_before_the_server_sends_the_next_one() {
	use std::io::{BufRead, Read, Write};
	let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	let url = format!("http://{}/v1", listener.local_addr().unwrap());
	let (sent, received) = mpsc::channel();
	let server = std::thread::spawn(move || {
		let (socket, _) = listener.accept().unwrap();
		let mut socket = std::io::BufReader::new(socket);
		let mut length = 0;
		loop {
			let mut line = String::new();
			socket.read_line(&mut line).unwrap();
			if line == "\r\n" {
				break;
			}
			if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
				length = value.trim().parse().unwrap();
			}
		}
		let mut body = vec![0; length];
		socket.read_exact(&mut body).unwrap();
		let chunk = |delta, finish| {
			format!(
				"data: {}\n\n",
				serde_json::json!({"id":"test","object":"chat.completion.chunk","created":0,"model":"test","choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
			)
		};
		let first = chunk(
			serde_json::json!({"role":"assistant","tool_calls":[{"index":0,"id":"answer","type":"function","function":{"name":speech::TOOL,"arguments":r#"{"sentences":["First.","#}}]}),
			None::<&str>,
		);
		write!(
			socket.get_mut(),
			"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{first}"
		)
		.unwrap();
		socket.get_mut().flush().unwrap();
		assert_eq!(
			received.recv_timeout(Duration::from_secs(5)).unwrap(),
			"First."
		);
		let rest = chunk(
			serde_json::json!({"tool_calls":[{"index":0,"function":{"arguments":r#""Second."]}"#}}]}),
			None,
		);
		let done = chunk(serde_json::json!({}), Some("tool_calls"));
		write!(socket.get_mut(), "{rest}{done}data: [DONE]\n\n").unwrap();
	});
	let settings = Settings {
		base_url: url,
		model: "local".into(),
		key: "test-key".into(),
		..Settings::default()
	};
	let spoken = std::cell::RefCell::new(Vec::new());
	let answer = runtime()
		.unwrap()
		.block_on(ask(&settings, None, &[], "Question", None, &|event| {
			if let Progress::Sentence(text) = event {
				let _ = sent.send(text.clone());
				spoken.borrow_mut().push(text);
			}
		}))
		.unwrap();
	server.join().unwrap();
	assert_eq!(answer, "First. Second.");
	assert_eq!(spoken.into_inner(), ["First.", "Second."]);
}

#[test]
fn final_answer_streams_committed_sentences_and_never_speaks_tool_prefaces() {
	let preface = serde_json::json!({"role":"assistant", "content":"Let me check.", "tool_calls":[{"id":"time", "type":"function", "function":{"name":TIME_TOOL, "arguments":"{}"}}]});
	let mut final_answer = serde_json::json!({"role":"assistant", "content":"Discard this preface.", "tool_calls":[{"id":"answer", "type":"function", "function":{"name":speech::TOOL,"arguments":r#"{"sentences":["First answer.","Another sentence."]}"#}}]});
	final_answer["tool_calls"].as_array_mut().unwrap().push(serde_json::json!({"id":"ignored-after-answer","type":"function","function":{"name":TIME_TOOL,"arguments":"{}"}}));
	let (url, server) = fake_chat_server(vec![preface, final_answer]);
	let settings = Settings {
		base_url: url,
		model: "local".into(),
		key: "test-key".into(),
		..Settings::default()
	};
	let progress = std::cell::RefCell::new(Vec::new());
	let answer = runtime()
		.unwrap()
		.block_on(ask(&settings, None, &[], "Question", None, &|event| {
			progress.borrow_mut().push(event)
		}))
		.unwrap();
	assert_eq!(answer, "First answer. Another sentence.");
	server.join().unwrap();
	let spoken: Vec<_> = progress
		.into_inner()
		.into_iter()
		.filter_map(|p| {
			if let Progress::Sentence(text) = p {
				Some(text)
			} else {
				None
			}
		})
		.collect();
	assert_eq!(spoken, ["First answer.", "Another sentence."]);
}

#[test]
fn streams_the_answer_and_clears_a_preface_to_tool_calls() {
	let preface = serde_json::json!({"role": "assistant", "content": "Let me check.", "tool_calls": [{
		"id": "call", "type": "function", "function": {"name": TIME_TOOL, "arguments": "{}"}
	}]});
	let (url, server) = fake_chat_server(vec![preface, answer("It is noon.")]);
	let settings = Settings {
		base_url: url,
		model: "local".into(),
		key: "test-key".into(),
		..Settings::default()
	};
	let progress = std::cell::RefCell::new(Vec::new());
	let reply = runtime()
		.unwrap()
		.block_on(ask(&settings, None, &[], "Time?", None, &|p| {
			progress.borrow_mut().push(p)
		}))
		.unwrap();
	assert_eq!(reply, "It is noon.");
	server.join().unwrap();
	let progress = progress.into_inner();
	let text = |s: &str| Progress::Text(s.into());
	let texts: Vec<_> = progress
		.iter()
		.filter(|p| matches!(p, Progress::Text(_)))
		.cloned()
		.collect();
	// Each piece grows the text; the preface is cleared once it turns into a call.
	assert_eq!(
		texts,
		[
			text("Let me"),
			text("Let me check."),
			text(""),
			text("It is"),
			text("It is noon.")
		]
	);
	let time = progress
		.iter()
		.position(|p| matches!(p, Progress::Action(a) if a.summary.starts_with("current_time")));
	assert!(
		time.is_some_and(|at| progress[at - 1] == text("")),
		"{progress:?}"
	);
	// Each round's reported cost reaches the host.
	let costs = progress
		.iter()
		.filter(|p| **p == Progress::Cost(0.0015))
		.count();
	assert_eq!(costs, 2, "{progress:?}");
}

#[test]
fn stops_a_call_repeated_word_for_word() {
	let call = serde_json::json!({"role": "assistant", "content": null, "tool_calls": [{
		"id": "call", "type": "function",
		"function": {"name": TIME_TOOL, "arguments": "{}"}
	}]});
	let (url, server) = fake_chat_server(vec![call; REPEATS]);
	let settings = Settings {
		base_url: url,
		model: "local".into(),
		key: "test-key".into(),
		..Settings::default()
	};
	let error = runtime()
		.unwrap()
		.block_on(ask(&settings, None, &[], "Time?", None, &|_| {}))
		.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("kept repeating the same current_time call"),
		"{error}"
	);
	assert_eq!(server.join().unwrap().len(), REPEATS);
}

#[test]
fn keeps_calling_tools_until_the_model_answers() {
	// More rounds than the old limit of 10, each a different call (a call repeated
	// word for word would be stopped).
	let mut replies: Vec<_> = (0..12)
		.map(|n| {
			let arguments = format!("{{\"url\":\"http://127.0.0.1/{n}\"}}");
			serde_json::json!({"role": "assistant", "content": null, "tool_calls": [{
				"id": "call", "type": "function",
				"function": {"name": FETCH_TOOL, "arguments": arguments}
			}]})
		})
		.collect();
	replies.push(answer("Done."));
	let (url, server) = fake_chat_server(replies);
	let settings = Settings {
		base_url: url,
		model: "local".into(),
		fetch_pages: true,
		key: "test-key".into(),
		..Settings::default()
	};
	let reply = runtime()
		.unwrap()
		.block_on(ask(&settings, None, &[], "Go.", None, &|_| {}))
		.unwrap();
	assert_eq!(reply, "Done.");
	let bodies = server.join().unwrap();
	assert_eq!(bodies.len(), 13);
	// Every round may use tools.
	for body in &bodies {
		let body: serde_json::Value = serde_json::from_str(body).unwrap();
		assert!(
			body["tool_choice"].is_null() || body["tool_choice"] == "auto",
			"{body}"
		);
	}
}

#[test]
fn asking_the_user_ends_the_turn_with_the_question() {
	let (url, server) = fake_chat_server(vec![serde_json::json!({
		"role": "assistant", "content": null, "tool_calls": [{
			"id": "ask", "type": "function",
			"function": {"name": ASK_USER_TOOL, "arguments": "{\"question\":\"Is your mirror open?\"}"}
		}]
	})]);
	let settings = Settings {
		base_url: url,
		model: "test".into(),
		key: "test-key".into(),
		..Settings::default()
	};
	let turn = runtime()
		.unwrap()
		.block_on(ask_turn(&settings, None, &[], "Fly.", None, &|_| {}))
		.unwrap();
	assert_eq!(turn.text, "Is your mirror open?");
	assert!(turn.asks);
	assert!(server.join().unwrap()[0].contains(ASK_USER_TOOL));
}
