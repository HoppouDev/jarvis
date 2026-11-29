//! Jarvis's page fetch tool. The model picks the URL, and fetched text can try to
//! steer it, so only public http(s) hosts are allowed and each redirect is checked.

use std::net::IpAddr;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use rig_core::completion::ToolDefinition;
use rig_core::completion::message::ToolName;

/// Text handed back to the model; a page is only context for a short spoken answer.
const MAX_TEXT: usize = 6000;
/// Bytes read from a response before giving up on the rest.
const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 3;

/// The readable text of a public web page, trimmed for the model.
pub async fn page_text(url: &str) -> anyhow::Result<String> {
	let client = reqwest::Client::builder()
		.redirect(reqwest::redirect::Policy::none())
		.timeout(Duration::from_secs(10))
		.user_agent("poibox-jarvis")
		.build()?;
	let mut url = reqwest::Url::parse(url).context("Not a valid URL")?;
	for _ in 0..=MAX_REDIRECTS {
		check_public(&url).await?;
		let mut response = client.get(url.clone()).send().await?;
		if response.status().is_redirection() {
			let location = response
				.headers()
				.get(reqwest::header::LOCATION)
				.and_then(|value| value.to_str().ok())
				.context("Redirect without a location")?;
			url = url.join(location)?;
			continue;
		}
		ensure!(
			response.status().is_success(),
			"The page returned {}",
			response.status()
		);
		let mut body = Vec::new();
		while let Some(chunk) = response.chunk().await? {
			body.extend_from_slice(&chunk);
			if body.len() >= MAX_BYTES {
				break;
			}
		}
		let text = html_to_text(&String::from_utf8_lossy(&body));
		ensure!(!text.is_empty(), "The page has no readable text");
		return Ok(truncate(&text, MAX_TEXT));
	}
	bail!("Too many redirects")
}

/// Refuses anything but http(s) to public addresses: no localhost or private network.
async fn check_public(url: &reqwest::Url) -> anyhow::Result<()> {
	ensure!(
		matches!(url.scheme(), "http" | "https"),
		"Only http and https pages can be read"
	);
	let host = url.host_str().context("The URL has no host")?;
	let port = url.port_or_known_default().unwrap_or(80);
	// shortcut: a host could re-resolve between this check and the request (DNS
	// rebinding); pin the resolved address if pages ever carry sensitive data.
	let addresses: Vec<_> = tokio::net::lookup_host((host, port))
		.await
		.context("Could not resolve the host")?
		.collect();
	ensure!(!addresses.is_empty(), "Could not resolve the host");
	for address in addresses {
		ensure!(
			is_public(address.ip()),
			"Local and private network pages can't be read"
		);
	}
	Ok(())
}

fn is_public(ip: IpAddr) -> bool {
	match ip {
		IpAddr::V4(ip) => {
			!(ip.is_loopback()
				|| ip.is_private()
				|| ip.is_link_local()
				|| ip.is_unspecified()
				|| ip.is_broadcast()
				|| ip.is_documentation()
				// Carrier-grade NAT, 100.64.0.0/10.
				|| (ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64))
		}
		IpAddr::V6(ip) => {
			if let Some(v4) = ip.to_ipv4_mapped() {
				return is_public(IpAddr::V4(v4));
			}
			let first = ip.segments()[0];
			!(ip.is_loopback()
				|| ip.is_unspecified()
				// Unique local fc00::/7 and link-local fe80::/10.
				|| first & 0xfe00 == 0xfc00
				|| first & 0xffc0 == 0xfe80)
		}
	}
}

/// Visible text of an HTML page (or plain text unchanged), whitespace collapsed.
fn html_to_text(html: &str) -> String {
	let mut text = String::new();
	let mut rest = html;
	while let Some(start) = rest.find('<') {
		text.push_str(&rest[..start]);
		rest = &rest[start..];
		let lower = rest.get(..8).unwrap_or(rest).to_ascii_lowercase();
		// Scripts and styles are not page text; skip to their closing tag.
		let skip = ["script", "style"]
			.into_iter()
			.find(|tag| lower[1..].starts_with(tag))
			.and_then(|tag| {
				let close = format!("</{tag}");
				rest.to_ascii_lowercase()
					.find(&close)
					.map(|i| i + close.len())
			});
		// The tag ends at the first '>' after it (or its closing tag); unclosed runs to the end.
		let from = skip.unwrap_or(0);
		let end = rest[from..].find('>').map_or(rest.len(), |i| from + i + 1);
		text.push(' ');
		rest = &rest[end..];
	}
	text.push_str(rest);
	let decoded = text
		.replace("&nbsp;", " ")
		.replace("&amp;", "&")
		.replace("&lt;", "<")
		.replace("&gt;", ">")
		.replace("&quot;", "\"")
		.replace("&#39;", "'");
	decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate(text: &str, max: usize) -> String {
	match text.char_indices().nth(max) {
		Some((index, _)) => format!("{}…", &text[..index]),
		None => text.to_owned(),
	}
}

#[test]
fn keeps_visible_text_only() {
	let html = "<html><head><style>p{color:red}</style><script>var a = '<b>';</script>\
		<title>T</title></head><body><p>Hello&nbsp;<b>world</b> &amp; you</p></body></html>";
	assert_eq!(html_to_text(html), "T Hello world & you");
	assert_eq!(html_to_text("plain  text\n"), "plain text");
	assert_eq!(truncate("abcdef", 3), "abc…");
	assert_eq!(truncate("ab", 3), "ab");
}

#[test]
fn only_public_addresses_are_allowed() {
	for ip in ["8.8.8.8", "2606:4700::1111", "1.1.1.1"] {
		assert!(is_public(ip.parse().unwrap()), "{ip}");
	}
	for ip in [
		"127.0.0.1",
		"10.0.0.107",
		"192.168.1.1",
		"172.17.0.1",
		"169.254.1.1",
		"0.0.0.0",
		"100.64.0.1",
		"::1",
		"fc00::1",
		"fe80::1",
		"::ffff:127.0.0.1",
	] {
		assert!(!is_public(ip.parse().unwrap()), "{ip}");
	}
}

#[test]
fn refuses_local_and_non_http_urls() {
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.unwrap();
	for url in [
		"http://127.0.0.1:1/",
		"http://localhost/",
		"file:///etc/passwd",
		"ftp://example.com/",
	] {
		let error = runtime.block_on(page_text(url)).unwrap_err().to_string();
		assert!(
			error.contains("can't be read") || error.contains("Only http"),
			"{url}: {error}"
		);
	}
}

#[test]
#[ignore = "needs network; reads example.com"]
fn reads_a_public_page() {
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.unwrap();
	let text = runtime.block_on(page_text("https://example.com/")).unwrap();
	assert!(text.contains("Example Domain"), "{text}");
}

pub(crate) const FETCH_TOOL: &str = "fetch_page";

pub(super) fn fetch_tool() -> ToolDefinition {
	ToolDefinition::new(
		ToolName::new(FETCH_TOOL).expect("non-empty tool name"),
		"Read the text of a public web page when a question needs its contents. \
		 Only http(s) pages on the public internet; text is trimmed.",
		serde_json::json!({
			"type": "object",
			"properties": {"url": {"type": "string", "description": "Full http(s) URL"}},
			"required": ["url"],
			"additionalProperties": false
		}),
	)
}
