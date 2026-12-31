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
	application::{command::CommandType, interaction::InteractionContextType},
	channel::{Message, message::MessageFlags},
	http::attachment::Attachment,
	id::{
		Id,
		marker::{ApplicationMarker, ChannelMarker, MessageMarker, UserMarker}
	},
	user::User
};
use twilight_util::builder::command::CommandBuilder;

use crate::config::Secret;

const ABOUT: &str = concat!(
	"No reply within a day? Message again.\nHelp articles: ",
	env!("HELP_URL")
);

const UNKNOWN_EMOJI: u64 = 10014;

pub const NEW_COMMAND: &str = "new";

pub const V2: u64 = MessageFlags::IS_COMPONENTS_V2.bits();

pub fn is_v2(flags: Option<u64>) -> bool { flags.is_some_and(|flags| flags & V2 != 0) }

pub struct Bot {
	pub http: Arc<Client>,
	pub application_id: Id<ApplicationMarker>,
	pub user_id: Id<UserMarker>,
	dm_channels: Mutex<HashMap<Id<UserMarker>, Id<ChannelMarker>>>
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

/// A reaction Discord turns down stays turned down, whatever the code, such as
/// a player who blocked the bot. Trying again only holds up their replies.
pub fn classify_reaction(error: &HttpError) -> AckError {
	let status = match error.kind() {
		ErrorType::Response { status, .. } => Some(status.get()),
		_ => None
	};
	reaction_error(classify(error), status)
}

fn reaction_error(error: AckError, status: Option<u16>) -> AckError {
	match (error, status) {
		(AckError::Transient, Some(400..=499)) => AckError::Forbidden,
		_ => error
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

pub fn is_unknown_emoji(error: &HttpError) -> bool {
	api_code(error) == Some(UNKNOWN_EMOJI)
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

impl Bot {
	pub async fn connect(token: &Secret) -> Result<Self, String> {
		let http = Arc::new(Client::new(token.expose().to_owned()));
		let user = http
			.current_user()
			.await
			.map_err(|error| login_error(&error))?
			.model()
			.await
			.map_err(|error| format!("Polyfrost Support: {error}"))?;
		let application = http
			.current_user_application()
			.await
			.map_err(|error| login_error(&error))?
			.model()
			.await
			.map_err(|error| format!("Polyfrost Support: {error}"))?;
		tracing::info!(bot = %user.id, "bot signed in");
		if application.description != ABOUT {
			match http
				.update_current_user_application()
				.description(ABOUT)
				.await
			{
				Ok(_) => tracing::info!("updated the bot's About text"),
				Err(error) => {
					tracing::warn!(%error, "couldn't update the bot's About text");
				}
			}
		}
		let new = CommandBuilder::new(
			NEW_COMMAND,
			"Open a new ticket for a different problem",
			CommandType::ChatInput
		)
		.contexts([InteractionContextType::BotDm])
		.build();
		if let Err(error) = http
			.interaction(application.id)
			.set_global_commands(&[new])
			.await
		{
			tracing::warn!(%error, "couldn't register the bot's commands");
		}
		Ok(Self {
			http,
			application_id: application.id,
			user_id: user.id,
			dm_channels: Mutex::new(HashMap::new())
		})
	}

	pub fn is_own(&self, user_id: Id<UserMarker>) -> bool { self.user_id == user_id }

	pub fn remember_dm(&self, user_id: Id<UserMarker>, channel_id: Id<ChannelMarker>) {
		self.dm_channels
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.insert(user_id, channel_id);
	}

	pub async fn dm_channel(
		&self,
		user_id: Id<UserMarker>
	) -> Result<Id<ChannelMarker>, SendError> {
		let known = self
			.dm_channels
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.get(&user_id)
			.copied();
		if let Some(channel_id) = known {
			return Ok(channel_id);
		}
		let channel = self
			.http
			.create_private_channel(user_id)
			.await
			.map_err(SendError::Http)?
			.model()
			.await
			.map_err(|_| SendError::Decode)?;
		self.remember_dm(user_id, channel.id);
		Ok(channel.id)
	}
}

fn login_error(error: &HttpError) -> String {
	match error.kind() {
		ErrorType::Unauthorized => {
			"DISCORD_TOKEN was refused by Discord. Check the bot token.".to_owned()
		}
		_ => format!("couldn't sign in Polyfrost Support: {error}")
	}
}

pub async fn send_json(
	bot: &Bot,
	channel_id: Id<ChannelMarker>,
	body: &Value
) -> Result<Message, SendError> {
	send_files(bot, channel_id, body, &[]).await
}

pub async fn send_files(
	bot: &Bot,
	channel_id: Id<ChannelMarker>,
	body: &Value,
	files: &[Attachment]
) -> Result<Message, SendError> {
	let bytes = serde_json::to_vec(body).map_err(|_| SendError::Encode)?;
	let message = bot
		.http
		.create_message(channel_id)
		.payload_json(&bytes)
		.attachments(files)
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

#[cfg(test)]
mod tests {
	use super::{AckError, reaction_error};

	#[test]
	fn a_refused_reaction_is_final() {
		let error = |status| reaction_error(AckError::Transient, status);
		assert_eq!(error(Some(403)), AckError::Forbidden);
		assert_eq!(error(Some(502)), AckError::Transient);
		assert_eq!(error(None), AckError::Transient);
		assert_eq!(
			reaction_error(AckError::RateLimited, Some(429)),
			AckError::RateLimited
		);
	}
}
