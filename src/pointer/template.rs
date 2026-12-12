use serde::Deserialize;
use serde_json::Value;
use twilight_model::channel::Attachment;

const TEMPLATE: &str = include_str!("../../pointer-model/template.json");

#[derive(Debug, Clone, Deserialize)]
pub struct Template {
	pub reply_separator: String,
	pub chain_marker: String,
	pub earlier_separator: String,
	pub earlier_joiner: String,
	pub earlier_count: usize,
	pub earlier_window_secs: i64,
	pub max_length: usize
}

impl Template {
	pub fn load() -> Result<Self, String> {
		serde_json::from_str(TEMPLATE)
			.map_err(|error| format!("pointer-model/template.json is invalid: {error}"))
	}

	pub fn matches(trained: &Value) -> bool {
		serde_json::from_str::<Value>(TEMPLATE).is_ok_and(|template| &template == trained)
	}

	pub fn input(
		&self,
		text: &str,
		replied: Option<&str>,
		chain: bool,
		earlier: &[String]
	) -> String {
		let mut out = match replied.filter(|replied| !replied.is_empty()) {
			None => text.to_owned(),
			Some(replied) => {
				let marker = if chain {
					self.chain_marker.as_str()
				} else {
					""
				};
				format!("{text}{marker}{}{replied}", self.reply_separator)
			}
		};
		let earlier: Vec<&str> = earlier
			.iter()
			.map(String::as_str)
			.filter(|line| !line.is_empty())
			.take(self.earlier_count)
			.collect();
		if !earlier.is_empty() {
			out.push_str(&self.earlier_separator);
			out.push_str(&earlier.join(&self.earlier_joiner));
		}
		out
	}
}

fn replace_code_blocks(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	let mut rest = text;
	while let Some(start) = rest.find("```") {
		let after = &rest[start + 3..];
		let Some(end) = after.find("```") else {
			break;
		};
		out.push_str(&rest[..start]);
		out.push_str("[code block]");
		rest = &after[end + 3..];
	}
	out.push_str(rest);
	out
}

fn all_digits(value: &str) -> bool {
	!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_emoji_name(value: &str) -> bool {
	!value.is_empty()
		&& value
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'~')
}

fn angle_token(inner: &str) -> Option<&'static str> {
	if (inner.starts_with("https://") || inner.starts_with("http://"))
		&& !inner.contains(|c: char| c.is_whitespace())
	{
		return Some("{link}");
	}
	let emoji = inner.strip_prefix("a:").or_else(|| inner.strip_prefix(':'));
	if let Some(emoji) = emoji
		&& let Some((name, id)) = emoji.split_once(':')
		&& is_emoji_name(name)
		&& all_digits(id)
	{
		return Some("{emoji}");
	}
	let mention = inner
		.strip_prefix("@!")
		.or_else(|| inner.strip_prefix("@&"))
		.or_else(|| inner.strip_prefix('@'))
		.or_else(|| inner.strip_prefix('#'));
	if mention.is_some_and(all_digits) {
		return Some("{name}");
	}
	None
}

fn replace_angles(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	let mut rest = text;
	while let Some(start) = rest.find('<') {
		out.push_str(&rest[..start]);
		let after = &rest[start + 1..];
		if let Some(end) = after.find('>')
			&& let Some(token) = angle_token(&after[..end])
		{
			out.push_str(token);
			rest = &after[end + 1..];
		} else {
			out.push('<');
			rest = after;
		}
	}
	out.push_str(rest);
	out
}

fn replace_links(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	let mut rest = text;
	loop {
		let next = [rest.find("https://"), rest.find("http://")]
			.into_iter()
			.flatten()
			.min();
		let Some(start) = next else {
			break;
		};
		out.push_str(&rest[..start]);
		let link = &rest[start..];
		let end = link.find(char::is_whitespace).unwrap_or(link.len());
		out.push_str("{link}");
		rest = &link[end..];
	}
	out.push_str(rest);
	out
}

fn attachment_marker(attachment: &Attachment) -> Option<&'static str> {
	let kind = attachment.content_type.as_deref().unwrap_or_default();
	if kind.starts_with("image/") {
		return Some("[image]");
	}
	if kind.starts_with("video/") {
		return Some("[video]");
	}
	let name = attachment.filename.to_ascii_lowercase();
	let extension = name.rsplit_once('.').map(|(_, extension)| extension)?;
	match extension {
		"png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" => Some("[image]"),
		"mp4" | "mov" | "webm" | "mkv" | "avi" => Some("[video]"),
		_ => None
	}
}

pub fn normalize(content: &str, attachments: &[Attachment]) -> String {
	let text = replace_links(&replace_angles(&replace_code_blocks(content)));
	let mut out = text
		.split("\r\n")
		.flat_map(|part| part.split(['\r', '\n']))
		.map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
		.filter(|line| !line.is_empty())
		.collect::<Vec<_>>()
		.join(" / ");
	for marker in attachments.iter().filter_map(attachment_marker) {
		if !out.is_empty() {
			out.push(' ');
		}
		out.push_str(marker);
	}
	out
}
