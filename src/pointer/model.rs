use std::{
	fmt::Write as _,
	fs::File,
	io::{BufReader, Read},
	path::Path,
	sync::{Mutex, PoisonError}
};

use ort::{
	environment::Environment,
	session::Session,
	value::{Outlet, Tensor}
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokenizers::{Tokenizer, TruncationParams};

use crate::pointer::template::Template;

#[derive(Debug, Deserialize)]
struct Metrics {
	model_sha256: String,
	threshold: f32,
	passed: bool,
	#[serde(default)]
	min_precision: f64,
	#[serde(default)]
	template: Option<serde_json::Value>
}

const MIN_PRECISION: f64 = 0.98;

pub struct Model {
	session: Mutex<Session>,
	tokenizer: Tokenizer,
	template: Template,
	threshold: f32,
	version: String,
	_environment: Environment
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
	let file = File::open(path)
		.map_err(|error| format!("couldn't open {}: {error}", path.display()))?;
	let mut reader = BufReader::new(file);
	let mut hasher = Sha256::new();
	let mut buffer = vec![0_u8; 1 << 20];
	loop {
		let read = reader
			.read(&mut buffer)
			.map_err(|error| format!("couldn't read {}: {error}", path.display()))?;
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

impl Model {
	pub fn load(dir: &Path) -> Result<Self, String> {
		let template = Template::load()?;
		let metrics_path = dir.join("metrics.json");
		let metrics: Metrics =
			serde_json::from_slice(&std::fs::read(&metrics_path).map_err(|error| {
				format!("couldn't read {}: {error}", metrics_path.display())
			})?)
			.map_err(|error| format!("{} is invalid: {error}", metrics_path.display()))?;
		if !metrics.passed || metrics.min_precision < MIN_PRECISION {
			return Err(format!(
				"{} records a failed launch check. Retrain the model before starting.",
				metrics_path.display()
			));
		}
		if !metrics.template.as_ref().is_some_and(Template::matches) {
			return Err(format!(
				"{} was trained with a different input template than \
				 pointer-model/template.json. Retrain the model before starting.",
				metrics_path.display()
			));
		}
		let model_path = dir.join("model.onnx");
		let version = sha256_file(&model_path)?;
		if !version.eq_ignore_ascii_case(metrics.model_sha256.trim()) {
			return Err(format!(
				"{} doesn't match the SHA-256 in metrics.json. Ship the model and \
				 metrics from the same training run.",
				model_path.display()
			));
		}
		let mut tokenizer = Tokenizer::from_file(dir.join("tokenizer.json"))
			.map_err(|error| format!("couldn't load tokenizer.json: {error}"))?;
		tokenizer
			.with_truncation(Some(TruncationParams {
				max_length: template.max_length,
				..TruncationParams::default()
			}))
			.map_err(|error| format!("couldn't set up the tokenizer: {error}"))?;
		tokenizer.with_padding(None);
		let environment = ort::init()
			.with_name("pointer")
			.build()
			.map_err(|error| format!("couldn't start ONNX Runtime: {error}"))?;
		let session = Session::builder(&environment)
			.and_then(|builder| builder.with_intra_threads(1).map_err(Into::into))
			.and_then(|mut builder| builder.commit_from_file(&model_path))
			.map_err(|error| format!("couldn't load model.onnx: {error}"))?;
		let names: Vec<&str> = session.inputs().iter().map(Outlet::name).collect();
		if !names.contains(&"input_ids") || !names.contains(&"attention_mask") {
			return Err("model.onnx needs input_ids and attention_mask inputs".to_owned());
		}
		Ok(Self {
			session: Mutex::new(session),
			tokenizer,
			template,
			threshold: metrics.threshold,
			version,
			_environment: environment
		})
	}

	pub fn version(&self) -> &str { &self.version }

	pub fn threshold(&self) -> f32 { self.threshold }

	pub fn template(&self) -> &Template { &self.template }

	pub fn score(&self, input: &str) -> Result<f32, String> {
		let encoding = self
			.tokenizer
			.encode(input, true)
			.map_err(|error| format!("couldn't tokenize: {error}"))?;
		let ids: Vec<i64> = encoding.get_ids().iter().map(|&id| i64::from(id)).collect();
		let mask: Vec<i64> = encoding
			.get_attention_mask()
			.iter()
			.map(|&bit| i64::from(bit))
			.collect();
		let length = ids.len();
		let ids = Tensor::from_array(([1_usize, length], ids))
			.map_err(|error| error.to_string())?;
		let mask = Tensor::from_array(([1_usize, length], mask))
			.map_err(|error| error.to_string())?;
		let mut session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
		let outputs = session
			.run(ort::inputs!["input_ids" => ids, "attention_mask" => mask])
			.map_err(|error| error.to_string())?;
		let (_, scores) = outputs["score"]
			.try_extract_tensor::<f32>()
			.map_err(|error| error.to_string())?;
		scores
			.first()
			.copied()
			.ok_or_else(|| "the model returned no score".to_owned())
	}
}
