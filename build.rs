use std::{
	env,
	fmt::Write as _,
	fs::{self, File},
	io::{BufReader, Read},
	path::{Path, PathBuf}
};

use sha2::{Digest, Sha256};

const DIR: &str = "pointer-model/out";
const MIN_PRECISION: f64 = 0.98;

fn sha256(path: &Path) -> Result<String, String> {
	let file =
		File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
	let mut reader = BufReader::new(file);
	let mut hasher = Sha256::new();
	let mut buffer = vec![0_u8; 1 << 20];
	loop {
		let read = reader
			.read(&mut buffer)
			.map_err(|error| format!("{}: {error}", path.display()))?;
		if read == 0 {
			break;
		}
		hasher.update(&buffer[..read]);
	}
	Ok(hasher
		.finalize()
		.iter()
		.fold(String::new(), |mut out, byte| {
			let _ = write!(out, "{byte:02x}");
			out
		}))
}

fn field<'a>(json: &'a str, key: &str) -> Option<&'a str> {
	let start = json.find(&format!("\"{key}\""))?;
	let rest = &json[start + key.len() + 2..];
	let rest = rest.trim_start().strip_prefix(':')?.trim_start();
	let end = rest.find([',', '\n', '}'])?;
	Some(rest[..end].trim().trim_matches('"'))
}

fn check() -> Result<(), String> {
	println!("cargo::rerun-if-env-changed=POINTER_MODEL_OUT");
	let dir = env::var("POINTER_MODEL_OUT")
		.ok()
		.filter(|dir| !dir.is_empty())
		.map_or_else(|| PathBuf::from(DIR), PathBuf::from);
	let metrics_path = dir.join("metrics.json");
	let model_path = dir.join("model.onnx");
	let tokenizer_path = dir.join("tokenizer.json");
	for path in [
		&metrics_path,
		&model_path,
		&tokenizer_path,
		&PathBuf::from("pointer-model/template.json")
	] {
		println!("cargo::rerun-if-changed={}", path.display());
	}
	let metrics = fs::read_to_string(&metrics_path).map_err(|error| {
		format!(
			"{} is missing ({error}). Run pointer-model/train.py; the bot can't ship \
			 without a model that passed the launch check.",
			metrics_path.display()
		)
	})?;
	let checked_at = field(&metrics, "min_precision")
		.and_then(|value| value.parse::<f64>().ok())
		.unwrap_or(0.0);
	if field(&metrics, "passed") != Some("true") || checked_at < MIN_PRECISION {
		let precision = field(&metrics, "precision").unwrap_or("unknown");
		return Err(format!(
			"{} records a failed launch check (precision {precision}, checked against \
			 {checked_at}, needs {MIN_PRECISION}). A model under 98% precision can't \
			 ship.",
			metrics_path.display()
		));
	}
	let expected = field(&metrics, "model_sha256")
		.ok_or_else(|| format!("{} has no model_sha256", metrics_path.display()))?;
	let actual = sha256(&model_path)?;
	if !actual.eq_ignore_ascii_case(expected) {
		return Err(format!(
			"{} has SHA-256 {actual}, but metrics.json names {expected}. Rerun the \
			 training script so the model and its check match.",
			model_path.display()
		));
	}
	if !tokenizer_path.is_file() {
		return Err(format!("{} is missing", tokenizer_path.display()));
	}
	Ok(())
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

fn main() -> Result<(), String> {
	help_url()?;
	check()
}
