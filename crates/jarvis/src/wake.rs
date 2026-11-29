//! The wake word: which sentences are questions for Jarvis.

/// The question in a finished sentence that starts with the wake word ("Jarvis"
/// or "Hey Jarvis"), without it, if any.
pub fn question(text: &str) -> Option<&str> {
	let text = text.trim_start_matches(|c: char| !c.is_alphanumeric());
	let text = after_word(text, "hey").unwrap_or(text);
	after_word(text, "jarvis").filter(|rest| !rest.is_empty())
}

/// `text` after its first word when that is `word` (ASCII case-insensitive, not
/// the start of a longer word such as "Jarvisfoo"), and the punctuation after it.
fn after_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
	let head = text
		.get(..word.len())
		.filter(|head| head.eq_ignore_ascii_case(word))?;
	let rest = &text[head.len()..];
	if rest.chars().next().is_some_and(char::is_alphanumeric) {
		return None;
	}
	Some(rest.trim_start_matches(|c: char| !c.is_alphanumeric()))
}

/// "inflate" or "deflate" when that, or a mishearing of it, is the whole question.
fn size_command(question: &str) -> Option<&'static str> {
	let word = question
		.trim()
		.trim_end_matches(|c: char| !c.is_alphanumeric())
		.split_whitespace()
		.collect::<Vec<_>>()
		.join(" ")
		.to_ascii_lowercase();
	match word.as_str() {
		// Whole-command aliases keep Parakeet mishearings out of ordinary dictation.
		"inflate" | "inflates" | "inflated" | "in flight" | "in-flight" => Some("inflate"),
		"deflate" | "deflates" | "deflated" | "deflayed" | "defleit" | "de flat" => Some("deflate"),
		_ => None,
	}
}

/// Corrects a complete Jarvis size command, preserving its prefix and punctuation.
/// Returns `None` for unchanged text and ordinary questions or dictation.
pub fn correct_command(text: &str) -> Option<String> {
	let question = question(text)?;
	let command = size_command(question)?;
	let end = question
		.trim_end_matches(|c: char| !c.is_alphanumeric())
		.len();
	if &question[..end] == command {
		return None;
	}
	Some(format!(
		"{}{command}{}",
		&text[..text.len() - question.len()],
		&question[end..]
	))
}

#[test]
fn recognizes_a_sentence_starting_with_jarvis() {
	assert_eq!(
		question("Jarvis, what time is it?"),
		Some("what time is it?")
	);
	assert_eq!(question("jarvis tell me a joke"), Some("tell me a joke"));
	assert_eq!(
		question("  \"JARVIS... are you there"),
		Some("are you there")
	);
	assert_eq!(question("Hey Jarvis, hello"), Some("hello"));
	assert_eq!(question("hey, jarvis: what's up?"), Some("what's up?"));
	for text in [
		"Jarvis.",
		"Jarvis",
		"Hey Jarvis.",
		"Hey there Jarvis, hello",
		"Heyjarvis hello",
		"Hey",
		"Jarvisfoo bar",
		"",
		"Jar",
		"héllo jarvis",
	] {
		assert_eq!(question(text), None, "{text}");
	}
}

#[test]
fn corrects_command_text_without_rewriting_other_speech() {
	for (text, expected) in [
		("Jarvis, de flat.", "Jarvis, deflate."),
		("Jarvis deflayed", "Jarvis deflate"),
		("Jarvis, defleit!", "Jarvis, deflate!"),
		("Jarvis deflates.", "Jarvis deflate."),
		("Jarvis deflated", "Jarvis deflate"),
		("Jarvis inflates.", "Jarvis inflate."),
		("Jarvis inflated", "Jarvis inflate"),
		("Jarvis, in flight.", "Jarvis, inflate."),
		("Jarvis in-flight!", "Jarvis inflate!"),
		("  “JARVIS… DE   FLAT!”  ", "  “JARVIS… deflate!”  "),
	] {
		let corrected = correct_command(text).unwrap();
		assert_eq!(corrected, expected, "{text}");
		assert_eq!(correct_command(&corrected), None, "already corrected");
		assert_eq!(
			question(text).and_then(size_command),
			question(&corrected).and_then(size_command),
		);
	}
	for text in [
		"Jarvis, inflate.",
		"Jarvis deflate!",
		"de flat",
		"We're in flight.",
		"Jarvis, in flight entertainment",
		"Jarvis, what does de flat mean?",
		"Jarvisfoo de flat",
		"Jarvis, don't deflate",
	] {
		assert_eq!(correct_command(text), None, "{text}");
	}
}

#[test]
fn size_commands_accept_recognition_variants_only_as_whole_jarvis_requests() {
	for (text, delta) in [
		("Jarvis, inflate.", "inflate"),
		("Jarvis, inflates.", "inflate"),
		("Jarvis inflated!", "inflate"),
		("JARVIS, IN FLIGHT?", "inflate"),
		("Jarvis, in-flight.", "inflate"),
		("Jarvis, in   flight.", "inflate"),
		("Jarvis, deflate.", "deflate"),
		("Jarvis, deflates.", "deflate"),
		("Jarvis, deflated!", "deflate"),
		("Jarvis deflayed", "deflate"),
		("Jarvis, defleit.", "deflate"),
		("Jarvis, de flat.", "deflate"),
	] {
		assert_eq!(question(text).and_then(size_command), Some(delta), "{text}");
	}
	for text in [
		"inflate",
		"in flight",
		"deflayed",
		"Jarvisfoo defleit",
		"I told Jarvis to deflate",
		"Jarvis, inflate my balloon",
		"Jarvis, what does defleit mean?",
		"Jarvis, in flight entertainment",
		"Jarvis, don't deflate",
		"Jarvis, inflate or deflate",
	] {
		assert_eq!(question(text).and_then(size_command), None, "{text}");
	}
}
