//! A named final-answer call commits speech; ordinary tool prefaces never do.

use crate::Progress;
use crate::ask::plain;
use anyhow::{Context, ensure};
use rig_core::completion::{ToolDefinition, message::ToolName};
use rig_core::streaming::{Part, PartKind, StreamEvent};

pub(super) const TOOL: &str = "final_answer";

pub(super) fn tool() -> ToolDefinition {
	ToolDefinition::new(
		ToolName::new(TOOL).unwrap(),
		"Finish answering the user. Put each short, plain spoken sentence in a separate array item. \
		 Call only after all needed tools have finished. Do not combine with other tool calls: \
		 this commits the answer immediately and ends the question, ignoring other calls in the response.",
		serde_json::json!({"type":"object", "properties":{"sentences":{"type":"array","items":{"type":"string"},"minItems":1}},"required":["sentences"],"additionalProperties":false}),
	)
}

/// Reads only complete JSON string elements followed by their array separator.
fn complete_sentences(prefix: &str) -> Vec<String> {
	let Some(rest) = prefix.trim_start().strip_prefix('{') else {
		return vec![];
	};
	let mut key = serde_json::Deserializer::from_str(rest.trim_start()).into_iter::<String>();
	if key.next().and_then(Result::ok).as_deref() != Some("sentences") {
		return vec![];
	}
	let Some(rest) = rest.trim_start()[key.byte_offset()..]
		.trim_start()
		.strip_prefix(':')
	else {
		return vec![];
	};
	let Some(mut rest) = rest.trim_start().strip_prefix('[') else {
		return vec![];
	};
	let mut sentences = Vec::new();
	loop {
		rest = rest.trim_start();
		let mut values = serde_json::Deserializer::from_str(rest).into_iter::<String>();
		let Some(Ok(value)) = values.next() else {
			break;
		};
		let after = rest[values.byte_offset()..].trim_start();
		if !after.starts_with([',', ']']) {
			break;
		}
		sentences.push(value);
		let Some(next) = after.strip_prefix(',') else {
			break;
		};
		rest = next;
	}
	sentences
}

#[derive(Default)]
pub(super) struct Speech {
	part: Option<Part>,
	arguments: String,
	sentences: Vec<String>,
}

impl Speech {
	pub fn started(&self) -> bool {
		self.part.is_some()
	}
	pub fn event(&mut self, event: &StreamEvent, activity: &dyn Fn(Progress)) {
		match event {
			StreamEvent::Start {
				part,
				kind: PartKind::ToolCall,
				name: Some(name),
			} if self.part.is_none() && name.as_str() == TOOL => self.part = Some(*part),
			StreamEvent::Arguments { part, json } if Some(*part) == self.part => {
				self.arguments.push_str(json);
				self.emit(complete_sentences(&self.arguments), activity);
			}
			_ => {}
		}
	}
	fn emit(&mut self, sentences: Vec<String>, activity: &dyn Fn(Progress)) {
		for sentence in sentences.iter().skip(self.sentences.len()) {
			let text = plain(sentence);
			if !text.is_empty() {
				activity(Progress::Sentence(text));
			}
		}
		if sentences.len() > self.sentences.len() {
			activity(Progress::Text(plain(&sentences.join(" "))));
			self.sentences = sentences;
		}
	}
	pub fn finish(
		&mut self,
		arguments: &serde_json::Map<String, serde_json::Value>,
		activity: &dyn Fn(Progress),
	) -> anyhow::Result<String> {
		let values = arguments
			.get("sentences")
			.and_then(serde_json::Value::as_array)
			.context("final answer has no sentences")?;
		let sentences = values
			.iter()
			.map(|v| {
				v.as_str()
					.map(str::to_owned)
					.context("answer sentence must be text")
			})
			.collect::<anyhow::Result<Vec<_>>>()?;
		ensure!(
			sentences.starts_with(&self.sentences),
			"committed answer changed"
		);
		let text = plain(&sentences.join(" "));
		ensure!(!text.is_empty(), "Jarvis returned no answer");
		self.emit(sentences, activity);
		Ok(text)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn only_closed_array_items_commit_including_escaped_strings_and_unicode() {
		let text = r#"{"sentences":["First. ","He said \"hi\". ☃"]}"#;
		for (at, _) in text.char_indices() {
			let ready = complete_sentences(&text[..at]);
			if at <= text.find(",\"").unwrap() {
				assert!(ready.is_empty());
			}
			assert!(ready.len() <= 2);
		}
		assert_eq!(complete_sentences(text), ["First. ", "He said \"hi\". ☃"]);
		assert!(complete_sentences(r#"{"sentences":["unfinished"#).is_empty());
		assert!(complete_sentences(r#"{"sentences":["closed but no separator""#).is_empty());
	}
	#[test]
	fn speech_is_incremental_and_finalization_does_not_repeat_it() {
		let mut speech = Speech::default();
		let events = std::cell::RefCell::new(Vec::new());
		let report = |event| events.borrow_mut().push(event);
		speech.event(
			&StreamEvent::Start {
				part: Part::new(0),
				kind: PartKind::ToolCall,
				name: Some(ToolName::new(TOOL).unwrap()),
			},
			&report,
		);
		speech.event(
			&StreamEvent::Arguments {
				part: Part::new(0),
				json: r#"{"sentences":["First.","Sec"#.into(),
			},
			&report,
		);
		assert_eq!(events.borrow()[0], Progress::Sentence("First.".into()));
		speech.event(
			&StreamEvent::Arguments {
				part: Part::new(0),
				json: r#"ond."]}"#.into(),
			},
			&report,
		);
		let args = serde_json::json!({"sentences":["First.","Second."]});
		assert_eq!(
			speech.finish(args.as_object().unwrap(), &report).unwrap(),
			"First. Second."
		);
		assert_eq!(
			events
				.borrow()
				.iter()
				.filter(|p| matches!(p, Progress::Sentence(_)))
				.count(),
			2
		);
	}
}
