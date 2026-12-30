use std::{fmt, time::Duration};

use reqwest::{Client, Method, StatusCode, Url, header::HeaderValue};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::config::{Config, Secret};

const TOKEN_HEADER: &str = "X-Api-Token";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
pub const PRESS_TIMEOUT: Duration = Duration::from_secs(20);
const FILE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub enum BackendError {
	Transport(reqwest::Error),
	Status(StatusCode, Option<String>),
	Decode(String)
}

impl BackendError {
	pub fn is_not_found(&self) -> bool {
		matches!(self, Self::Status(status, _) if *status == StatusCode::NOT_FOUND)
	}
}

impl fmt::Display for BackendError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Transport(error) => write!(f, "request failed: {error}"),
			Self::Status(status, Some(code)) => write!(f, "{status} {code}"),
			Self::Status(status, None) => write!(f, "{status}"),
			Self::Decode(error) => write!(f, "unexpected response: {error}")
		}
	}
}

#[derive(Debug, Deserialize)]
struct ErrorBody {
	error: Option<String>
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct BotReply {
	#[serde(default)]
	pub content: Option<String>,
	#[serde(default)]
	pub components: Option<Value>,
	#[serde(default)]
	pub update: bool,
	#[serde(default)]
	pub ephemeral: bool,
	#[serde(default)]
	pub followup: Option<String>,
	#[serde(default)]
	pub flags: Option<u64>,
	#[serde(default)]
	pub followup_components: Option<Value>
}

#[derive(Debug, Serialize)]
pub struct InboundAttachment {
	pub id: String,
	pub url: String,
	pub file_name: String,
	pub size: u64,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub content_type: Option<String>
}

#[derive(Debug, Serialize)]
pub struct Inbound {
	pub discord_user_id: String,
	pub name: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub global_name: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub avatar: Option<String>,
	pub dm_channel_id: String,
	pub discord_message_id: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub reply_to_discord_message_id: Option<String>,
	pub content: String,
	pub attachments: Vec<InboundAttachment>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub guild_joined_at: Option<String>
}

#[derive(Debug, Default, Deserialize)]
pub struct InboundResult {
	#[serde(default)]
	pub reply: Option<BotReply>
}

#[derive(Debug, Serialize)]
pub struct Interaction {
	pub discord_user_id: String,
	pub dm_channel_id: String,
	pub discord_message_id: String,
	pub custom_id: String,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub values: Vec<String>,
	pub locale: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub guild_joined_at: Option<String>
}

#[derive(Debug, Default, Deserialize)]
pub struct InteractionResult {
	#[serde(default)]
	pub reply: Option<BotReply>
}

#[derive(Debug, Serialize)]
pub struct ServerInteraction {
	pub discord_user_id: String,
	pub name: String,
	pub avatar: Option<String>,
	pub roles: Vec<String>,
	pub guild_joined_at: Option<String>,
	pub channel_id: String,
	pub message_id: String,
	pub custom_id: String,
	pub locale: Option<String>
}

#[derive(Debug, Default, Deserialize)]
pub struct ServerInteractionResult {
	#[serde(default)]
	pub ephemeral: Option<BotReply>,
	#[serde(default)]
	pub delete_message_id: Option<String>
}

#[derive(Debug, Serialize)]
pub struct DiscordEdit {
	pub discord_message_id: String,
	pub content: String
}

#[derive(Debug, Serialize)]
pub struct DiscordDelete {
	pub discord_message_id: String
}

#[derive(Debug, Deserialize)]
pub struct OpenChannel {
	pub dm_channel_id: String,
	#[serde(default)]
	pub last_discord_message_id: Option<String>
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PointerConfig {
	pub mode: String,
	#[serde(default)]
	pub channel_ids: Vec<String>,
	#[serde(default)]
	pub category_ids: Vec<String>,
	#[serde(default)]
	pub skip_role_ids: Vec<String>,
	#[serde(default)]
	pub log_bot_ids: Vec<String>,
	#[serde(default)]
	pub panel_channel_id: Option<String>
}

#[derive(Debug, Serialize)]
pub struct PointerHit {
	pub channel_id: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub category_id: Option<String>,
	pub message_id: String,
	pub author_id: String,
	pub author_name: String,
	pub author_names: Vec<String>,
	pub author_roles: Vec<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub repost_bot_id: Option<String>,
	pub content: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub replied_to_content: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub replied_to_author_id: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub replied_to_author_name: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub replied_to_author_names: Option<Vec<String>>,
	pub reply_to_author: bool,
	pub score: f32,
	pub model_version: String
}

#[derive(Debug, Default, Deserialize)]
pub struct PointerHitResult {
	#[serde(default)]
	pub reply: Option<PointerReply>,
	#[serde(default)]
	pub refused: Option<String>
}

#[derive(Debug, Deserialize)]
pub struct PointerReply {
	pub pointer_id: String,
	pub content: String,
	#[serde(default)]
	pub components: Value,
	pub mention_user_id: String
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum PointerSent {
	Posted { reply_message_id: String },
	Failed { error: String }
}

#[derive(Debug, Deserialize)]
struct Empty {}

pub struct Backend {
	http: Client,
	base: Url,
	token: Secret
}

impl Backend {
	pub fn new(config: &Config) -> Result<Self, String> {
		if HeaderValue::from_str(config.api_token.expose()).is_err() {
			return Err("PLUS_API_TOKEN has characters a header can't carry.".to_owned());
		}
		let http = Client::builder()
			.user_agent(concat!("polyfrost-modmail/", env!("CARGO_PKG_VERSION")))
			.connect_timeout(Duration::from_secs(5))
			.build()
			.map_err(|error| format!("couldn't build the HTTP client: {error}"))?;
		Ok(Self {
			http,
			base: config.api_url.clone(),
			token: config.api_token.clone()
		})
	}

	pub fn token(&self) -> &Secret { &self.token }

	pub async fn fetch_file(
		&self,
		url: &str,
		cap: usize
	) -> Result<Vec<u8>, BackendError> {
		let mut response = self
			.http
			.get(url)
			.timeout(FILE_TIMEOUT)
			.send()
			.await
			.map_err(|error| BackendError::Transport(error.without_url()))?;
		let status = response.status();
		if !status.is_success() {
			return Err(BackendError::Status(status, None));
		}
		let mut bytes = Vec::new();
		while let Some(chunk) = response
			.chunk()
			.await
			.map_err(|error| BackendError::Transport(error.without_url()))?
		{
			if bytes.len() + chunk.len() > cap {
				return Err(BackendError::Decode("the file is too big".to_owned()));
			}
			bytes.extend_from_slice(&chunk);
		}
		Ok(bytes)
	}

	pub fn url(&self, path: &str) -> Result<Url, BackendError> {
		let base = self.base.as_str().trim_end_matches('/');
		Url::parse(&format!("{base}{path}"))
			.map_err(|error| BackendError::Decode(error.to_string()))
	}

	async fn call<B: Serialize, R: DeserializeOwned>(
		&self,
		method: Method,
		path: &str,
		query: &[(&str, String)],
		body: Option<&B>,
		timeout: Duration
	) -> Result<R, BackendError> {
		let mut request = self
			.http
			.request(method, self.url(path)?)
			.header(TOKEN_HEADER, self.token.expose())
			.timeout(timeout);
		if !query.is_empty() {
			request = request.query(query);
		}
		if let Some(body) = body {
			request = request.json(body);
		}
		let response = request
			.send()
			.await
			.map_err(|error| BackendError::Transport(error.without_url()))?;
		let status = response.status();
		if !status.is_success() {
			let code = response
				.json::<ErrorBody>()
				.await
				.ok()
				.and_then(|body| body.error);
			return Err(BackendError::Status(status, code));
		}
		let bytes = response
			.bytes()
			.await
			.map_err(|error| BackendError::Transport(error.without_url()))?;
		let bytes = if bytes.iter().all(u8::is_ascii_whitespace) {
			&b"{}"[..]
		} else {
			&bytes[..]
		};
		serde_json::from_slice(bytes).map_err(|error| {
			BackendError::Decode(format!(
				"{:?} at line {} column {}",
				error.classify(),
				error.line(),
				error.column()
			))
		})
	}

	async fn post<B: Serialize, R: DeserializeOwned>(
		&self,
		path: &str,
		body: &B,
		timeout: Duration
	) -> Result<R, BackendError> {
		self.call(Method::POST, path, &[], Some(body), timeout)
			.await
	}

	pub async fn inbound(&self, body: &Inbound) -> Result<InboundResult, BackendError> {
		self.post("/v1/support/bridge/discord/inbound", body, DEFAULT_TIMEOUT)
			.await
	}

	pub async fn interaction(
		&self,
		body: &Interaction
	) -> Result<InteractionResult, BackendError> {
		self.post(
			"/v1/support/bridge/discord/interaction",
			body,
			DEFAULT_TIMEOUT
		)
		.await
	}

	pub async fn server_interaction(
		&self,
		body: &ServerInteraction,
		timeout: Duration
	) -> Result<ServerInteractionResult, BackendError> {
		self.post(
			"/v1/support/bridge/discord/server-interaction",
			body,
			timeout
		)
		.await
	}

	pub async fn edit(&self, body: &DiscordEdit) -> Result<(), BackendError> {
		self.post::<_, Empty>("/v1/support/bridge/discord/edit", body, DEFAULT_TIMEOUT)
			.await
			.map(|_| ())
	}

	pub async fn delete(&self, body: &DiscordDelete) -> Result<(), BackendError> {
		self.post::<_, Empty>("/v1/support/bridge/discord/delete", body, DEFAULT_TIMEOUT)
			.await
			.map(|_| ())
	}

	pub async fn open_channels(&self) -> Result<Vec<OpenChannel>, BackendError> {
		self.call::<(), _>(
			Method::GET,
			"/v1/support/bridge/discord/open-channels",
			&[],
			None,
			DEFAULT_TIMEOUT
		)
		.await
	}

	pub async fn pointer_config(&self) -> Result<PointerConfig, BackendError> {
		self.call::<(), _>(
			Method::GET,
			"/v1/support/bridge/discord/pointer/config",
			&[],
			None,
			DEFAULT_TIMEOUT
		)
		.await
	}

	pub async fn pointer_hit(
		&self,
		body: &PointerHit
	) -> Result<PointerHitResult, BackendError> {
		self.post(
			"/v1/support/bridge/discord/pointer/hit",
			body,
			DEFAULT_TIMEOUT
		)
		.await
	}

	pub async fn pointer_sent(
		&self,
		pointer_id: &str,
		body: &PointerSent
	) -> Result<(), BackendError> {
		let path = format!("/v1/support/bridge/discord/pointer/{pointer_id}/sent");
		self.post::<_, Empty>(&path, body, DEFAULT_TIMEOUT)
			.await
			.map(|_| ())
	}
}
