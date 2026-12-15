use std::fs;

fn field<'a>(json: &'a str, key: &str) -> Option<&'a str> {
	let start = json.find(&format!("\"{key}\""))?;
	let rest = &json[start + key.len() + 2..];
	let rest = rest.trim_start().strip_prefix(':')?.trim_start();
	let end = rest.find([',', '\n', '}'])?;
	Some(rest[..end].trim().trim_matches('"'))
}

fn help_url() -> Result<(), String> {
	println!("cargo::rerun-if-changed=about.json");
	let about = fs::read_to_string("about.json")
		.map_err(|error| format!("about.json is missing ({error})."))?;
	let url = field(&about, "help_url").unwrap_or_default();
	if !url.starts_with("https://") || url.contains(char::is_whitespace) {
		return Err(
			"about.json has no help_url. Set it to the help-articles link (https://...) \
			 before building; each bot's About text ends with it."
				.to_owned()
		);
	}
	println!("cargo::rustc-env=HELP_URL={url}");
	Ok(())
}

fn main() -> Result<(), String> { help_url() }
