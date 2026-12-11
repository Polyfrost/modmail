use std::{
	collections::HashMap,
	sync::{Arc, Mutex, PoisonError}
};

use serde_json::Value;
use twilight_http::{
	Client,
	api_error::ApiError,
	error::{Error as HttpError, ErrorType}
};
use twilight_model::{
	channel::Message,
	id::{
		Id,
		marker::{ApplicationMarker, ChannelMarker, MessageMarker, UserMarker}
	},
	user::User
};

use crate::config::Secret;

pub const SLOTS: [u8; 3] = [1, 2, 3];
const HELP_URL: &str = env!("HELP_URL");

fn about(slot: u8) -> String {
	let others: Vec<String> = SLOTS
		.iter()
		.filter(|other| **other != slot)
		.map(ToString::to_string)
		.collect();
	format!(
		"No reply within a day? Message again.\nAnother problem? Message Polyfrost \
		 Support {}.\nHelp articles: {HELP_URL}",
		others.join(" or ")
	)
}

pub struct Bot {
	pub slot: u8,
	pub http: Arc<Client>,
	pub application_id: Id<ApplicationMarker>,
	pub user_id: Id<UserMarker>
}

type DmChannels = HashMap<(u8, Id<UserMarker>), Id<ChannelMarker>>;

pub struct Bots {
	bots: Vec<Bot>,
	dm_channels: Mutex<DmChannels>
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckError {
	CannotDm,
	RateLimited,
	Transient,
	BotUnavailable,
	UnknownMessage,
	Forbidden
}

impl AckError {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::CannotDm => "cannot_dm",
			Self::RateLimited => "rate_limited",
			Self::Transient => "transient",
			Self::BotUnavailable => "bot_unavailable",
			Self::UnknownMessage => "unknown_message",
			Self::Forbidden => "forbidden"
		}
	}
}

pub fn classify(error: &HttpError) -> AckError {
	match error.kind() {
		ErrorType::Unauthorized => AckError::BotUnavailable,
		ErrorType::Response { status, error, .. } => {
			let code = match error {
				ApiError::General(general) => Some(general.code),
				_ => None
			};
			match (status.get(), code) {
				(429, _) => AckError::RateLimited,
				(401, _) => AckError::BotUnavailable,
				(_, Some(50007 | 50278 | 10013)) => AckError::CannotDm,
				(_, Some(10008)) => AckError::UnknownMessage,
				(_, Some(50001 | 50013 | 10003)) => AckError::Forbidden,
				_ => AckError::Transient
			}
		}
		_ => AckError::Transient
	}
}

pub fn api_code(error: &HttpError) -> Option<u64> {
	match error.kind() {
		ErrorType::Response {
			error: ApiError::General(general),
			..
		} => Some(general.code),
		_ => None
	}
}

pub fn is_unknown_message(error: &HttpError) -> bool {
	matches!(api_code(error), Some(10008 | 10003))
}

pub fn avatar_url(user: &User) -> Option<String> {
	user.avatar
		.map(|hash| format!("https://cdn.discordapp.com/avatars/{}/{hash}.png", user.id))
}

pub fn nonce_for(delivery_id: &str) -> String {
	let hex: String = delivery_id
		.chars()
		.filter(char::is_ascii_hexdigit)
		.collect();
	let tail = &hex[hex.len().saturating_sub(16)..];
	u64::from_str_radix(tail, 16).unwrap_or(0).to_string()
}

pub fn parse_id<T>(value: &str) -> Option<Id<T>> {
	value.trim().parse::<u64>().ok().and_then(Id::new_checked)
}

impl Bots {
	pub async fn connect(tokens: &[Secret; 3]) -> Result<Self, String> {
		let mut bots = Vec::with_capacity(3);
		for (slot, token) in SLOTS.into_iter().zip(tokens) {
			let http = Arc::new(Client::new(token.expose().to_owned()));
			let user = http
				.current_user()
				.await
				.map_err(|error| login_error(slot, &error))?
				.model()
				.await
				.map_err(|error| format!("Polyfrost Support {slot}: {error}"))?;
			let application = http
				.current_user_application()
				.await
				.map_err(|error| login_error(slot, &error))?
				.model()
				.await
				.map_err(|error| format!("Polyfrost Support {slot}: {error}"))?;
			tracing::info!(slot, bot = %user.id, "bot signed in");
			let text = about(slot);
			if application.description != text {
				match http
					.update_current_user_application()
					.description(&text)
					.await
				{
					Ok(_) => tracing::info!(slot, "updated the bot's About text"),
					Err(error) => {
						tracing::warn!(slot, %error, "couldn't update the bot's About text");
					}
				}
			}
			bots.push(Bot {
				slot,
				http,
				application_id: application.id,
				user_id: user.id
			});
		}
		Ok(Self {
			bots,
			dm_channels: Mutex::new(HashMap::new())
		})
	}

	pub fn get(&self, slot: u8) -> Option<&Bot> {
		self.bots.iter().find(|bot| bot.slot == slot)
	}

	pub fn is_own(&self, user_id: Id<UserMarker>) -> bool {
		self.bots.iter().any(|bot| bot.user_id == user_id)
	}

	pub fn remember_dm(
		&self,
		slot: u8,
		user_id: Id<UserMarker>,
		channel_id: Id<ChannelMarker>
	) {
		self.dm_channels
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.insert((slot, user_id), channel_id);
	}

	pub async fn dm_channel(
		&self,
		bot: &Bot,
		user_id: Id<UserMarker>
	) -> Result<Id<ChannelMarker>, SendError> {
		let known = self
			.dm_channels
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.get(&(bot.slot, user_id))
			.copied();
		if let Some(channel_id) = known {
			return Ok(channel_id);
		}
		let channel = bot
			.http
			.create_private_channel(user_id)
			.await
			.map_err(SendError::Http)?
			.model()
			.await
			.map_err(|_| SendError::Decode)?;
		self.remember_dm(bot.slot, user_id, channel.id);
		Ok(channel.id)
	}
}

fn login_error(slot: u8, error: &HttpError) -> String {
	match error.kind() {
		ErrorType::Unauthorized => format!(
			"DISCORD_TOKEN_{slot} was refused by Discord. Check the token for Polyfrost \
			 Support {slot}."
		),
		_ => format!("couldn't sign in Polyfrost Support {slot}: {error}")
	}
}

pub async fn send_json(
	bot: &Bot,
	channel_id: Id<ChannelMarker>,
	body: &Value
) -> Result<Message, SendError> {
	let bytes = serde_json::to_vec(body).map_err(|_| SendError::Encode)?;
	let message = bot
		.http
		.create_message(channel_id)
		.payload_json(&bytes)
		.await
		.map_err(SendError::Http)?
		.model()
		.await
		.map_err(|_| SendError::Decode)?;
	Ok(message)
}

pub async fn edit_json(
	bot: &Bot,
	channel_id: Id<ChannelMarker>,
	message_id: Id<MessageMarker>,
	body: &Value
) -> Result<(), SendError> {
	let bytes = serde_json::to_vec(body).map_err(|_| SendError::Encode)?;
	bot.http
		.update_message(channel_id, message_id)
		.payload_json(&bytes)
		.await
		.map_err(SendError::Http)?;
	Ok(())
}

#[derive(Debug)]
pub enum SendError {
	Http(HttpError),
	Encode,
	Decode
}

impl SendError {
	pub fn ack(&self) -> AckError {
		match self {
			Self::Http(error) => classify(error),
			Self::Encode | Self::Decode => AckError::Transient
		}
	}
}

impl std::fmt::Display for SendError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Http(error) => match api_code(error) {
				Some(code) => write!(f, "Discord error {code}"),
				None => write!(f, "{}", classify(error).as_str())
			},
			Self::Encode => f.write_str("couldn't encode the message"),
			Self::Decode => f.write_str("couldn't read Discord's answer")
		}
	}
}
