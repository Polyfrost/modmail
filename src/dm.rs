use std::{future::Future, sync::Arc, time::Duration};

use serde_json::{Map, Value, json};
use twilight_model::{
	application::interaction::{Interaction, InteractionData},
	channel::{
		Message,
		message::{MessageFlags, MessageType}
	},
	gateway::payload::incoming::MessageDelete,
	http::interaction::{InteractionResponse, InteractionResponseType},
	id::{
		Id,
		marker::{ChannelMarker, InteractionMarker, MessageMarker}
	}
};

use crate::{
	backend::{
		BackendError,
		BotReply,
		DiscordDelete,
		DiscordEdit,
		Inbound,
		InboundAttachment,
		Interaction as InteractionBody
	},
	discord::{NEW_COMMAND, SendError, V2, avatar_url, is_v2, parse_id, send_json},
	serial::Lane,
	service::Service
};

pub const FALLBACK: &str = "Support is having trouble right now. Wait a few minutes, \
                            then try again.";
const ATTEMPTS: u32 = 3;
/// The backend's id for its New ticket button.
const NEW_TICKET_ID: &str = "newticket";

pub async fn retry<T, F, Fut>(mut call: F) -> Result<T, BackendError>
where
	F: FnMut() -> Fut,
	Fut: Future<Output = Result<T, BackendError>>
{
	let mut delay = Duration::from_millis(500);
	let mut attempt = 1;
	loop {
		match call().await {
			Ok(value) => return Ok(value),
			Err(error) => {
				let retryable = match &error {
					BackendError::Transport(_) => true,
					BackendError::Status(status, _) => status.is_server_error(),
					BackendError::Decode(_) => false
				};
				if !retryable || attempt >= ATTEMPTS {
					return Err(error);
				}
			}
		}
		tokio::time::sleep(delay).await;
		delay *= 2;
		attempt += 1;
	}
}

pub fn fallback_reply() -> BotReply {
	BotReply {
		content: Some(FALLBACK.to_owned()),
		..BotReply::default()
	}
}

pub fn reply_body(reply: &BotReply, ephemeral: bool) -> Option<Value> {
	let mut body = Map::new();
	if !is_v2(reply.flags)
		&& let Some(content) = reply
			.content
			.as_deref()
			.filter(|content| !content.is_empty())
	{
		body.insert("content".to_owned(), Value::from(content));
	}
	if let Some(components) = reply.components.as_ref().filter(|value| value.is_array()) {
		body.insert("components".to_owned(), components.clone());
	}
	if body.is_empty() {
		return None;
	}
	body.insert("allowed_mentions".to_owned(), json!({ "parse": [] }));
	if reply.flags.is_some() || ephemeral {
		let mut flags = reply.flags.unwrap_or(0);
		if ephemeral {
			flags |= MessageFlags::EPHEMERAL.bits();
		}
		body.insert("flags".to_owned(), Value::from(flags));
	}
	Some(Value::Object(body))
}

pub fn on_message(service: &Arc<Service>, message: Message) {
	if message.author.bot || service.bot.is_own(message.author.id) {
		return;
	}
	service
		.bot
		.remember_dm(message.author.id, message.channel_id);
	let lane = Lane::Inbound(message.channel_id);
	service.serial.push(lane, relay(service.clone(), message));
}

/// A forward has a reference too, but it isn't a reply.
fn replied_to(message: &Message) -> Option<String> {
	message
		.reference
		.as_ref()
		.filter(|_| message.kind == MessageType::Reply)
		.and_then(|reference| reference.message_id)
		.map(|id| id.to_string())
}

async fn relay(service: Arc<Service>, message: Message) {
	let bot = &service.bot;
	let body = Inbound {
		discord_user_id: message.author.id.to_string(),
		name: message.author.name.clone(),
		global_name: message.author.global_name.clone(),
		avatar: avatar_url(&message.author),
		dm_channel_id: message.channel_id.to_string(),
		discord_message_id: message.id.to_string(),
		reply_to_discord_message_id: replied_to(&message),
		content: message.content.clone(),
		attachments: message
			.attachments
			.iter()
			.map(|attachment| InboundAttachment {
				id: attachment.id.to_string(),
				url: attachment.url.clone(),
				file_name: attachment.filename.clone(),
				size: attachment.size,
				content_type: attachment.content_type.clone()
			})
			.collect(),
		guild_joined_at: service.joined_at(message.author.id).await
	};
	match retry(|| service.backend.inbound(&body)).await {
		Ok(result) => {
			service.backend_ok();
			if let Some(body) = result
				.reply
				.as_ref()
				.and_then(|reply| reply_body(reply, false))
				&& let Err(error) = send_json(bot, message.channel_id, &body).await
			{
				tracing::warn!(message_id = %message.id, %error, "couldn't send the backend's reply");
			}
		}
		Err(error) => {
			tracing::warn!(message_id = %message.id, %error, "couldn't relay a DM");
			send_fallback(&service, message.channel_id).await;
		}
	}
}

async fn send_fallback(service: &Service, channel_id: Id<ChannelMarker>) {
	if !service.fallback_once(channel_id) {
		return;
	}
	let Some(body) = reply_body(&fallback_reply(), false) else {
		return;
	};
	if let Err(error) = send_json(&service.bot, channel_id, &body).await {
		tracing::warn!(%error, "couldn't send the fallback reply");
	}
}

pub fn on_update(service: &Arc<Service>, message: Message) {
	if message.author.bot || service.bot.is_own(message.author.id) {
		return;
	}
	let Some(edited_at) = message.edited_timestamp else {
		return;
	};
	if !service.first_edit(message.id, edited_at.as_micros()) {
		return;
	}
	let lane = Lane::Inbound(message.channel_id);
	let service_ref = service.clone();
	service.serial.push(lane, async move {
		let body = DiscordEdit {
			discord_message_id: message.id.to_string(),
			content: message.content.clone()
		};
		match retry(|| service_ref.backend.edit(&body)).await {
			Ok(()) => service_ref.backend_ok(),
			Err(error) if error.is_not_found() => {}
			Err(error) => {
				tracing::warn!(message_id = %message.id, %error, "couldn't relay an edit");
			}
		}
	});
}

pub fn on_delete(service: &Arc<Service>, deleted: &MessageDelete) {
	if service.was_deleted(deleted.id) {
		return;
	}
	let lane = Lane::Inbound(deleted.channel_id);
	let message_id = deleted.id;
	let service_ref = service.clone();
	service.serial.push(lane, async move {
		let body = DiscordDelete {
			discord_message_id: message_id.to_string()
		};
		match retry(|| service_ref.backend.delete(&body)).await {
			Ok(()) => service_ref.backend_ok(),
			Err(error) if error.is_not_found() => {}
			Err(error) => {
				tracing::warn!(%message_id, %error, "couldn't relay a delete");
			}
		}
	});
}

pub async fn recover(service: Arc<Service>) {
	let bot = &service.bot;
	let mut delay = Duration::from_secs(2);
	let channels = loop {
		match retry(|| service.backend.open_channels()).await {
			Ok(channels) => break channels,
			Err(error) => {
				tracing::warn!(%error, "couldn't load DM channels for recovery");
				if delay > Duration::from_secs(120) {
					return;
				}
				tokio::time::sleep(delay).await;
				delay *= 2;
			}
		}
	};
	let mut recovered = 0_usize;
	for channel in channels {
		let Some(channel_id) = parse_id::<ChannelMarker>(&channel.dm_channel_id) else {
			continue;
		};
		let Some(mut after) = channel
			.last_discord_message_id
			.as_deref()
			.and_then(parse_id::<MessageMarker>)
		else {
			continue;
		};
		loop {
			let page = match bot
				.http
				.channel_messages(channel_id)
				.after(after)
				.limit(100)
				.await
			{
				Ok(response) => match response.models().await {
					Ok(page) => page,
					Err(_) => break
				},
				Err(error) => {
					tracing::warn!(channel_id = %channel_id, error = %SendError::Http(error), "couldn't fetch missed DMs");
					break;
				}
			};
			let full = page.len() >= 100;
			let mut page = page;
			page.sort_by_key(|message| message.id);
			if let Some(last) = page.last() {
				after = last.id;
			}
			for message in page {
				if message.author.bot || message.guild_id.is_some() {
					continue;
				}
				recovered += 1;
				on_message(&service, message);
			}
			if !full {
				break;
			}
		}
	}
	tracing::info!(recovered, "downtime recovery done");
}

/// Waits behind the messages sent before it, or the last of them would land in
/// the new ticket.
pub fn on_command(service: &Arc<Service>, interaction: Interaction) {
	let Some(InteractionData::ApplicationCommand(data)) = interaction.data.as_ref()
	else {
		return;
	};
	if data.name != NEW_COMMAND {
		return;
	}
	let Some(channel_id) = interaction.channel.as_ref().map(|channel| channel.id) else {
		return;
	};
	let deferred = tokio::spawn(defer_command(
		service.clone(),
		interaction.id,
		interaction.token.clone()
	));
	let job = {
		let service = service.clone();
		async move {
			if deferred.await.unwrap_or(false) {
				new_ticket(service, interaction).await;
			}
		}
	};
	service.serial.push(Lane::Inbound(channel_id), job);
}

async fn new_ticket(service: Arc<Service>, interaction: Interaction) {
	let bot = &service.bot;
	let (Some(user), Some(channel)) =
		(interaction.user.as_ref(), interaction.channel.as_ref())
	else {
		return;
	};
	bot.remember_dm(user.id, channel.id);
	let body = InteractionBody {
		discord_user_id: user.id.to_string(),
		dm_channel_id: channel.id.to_string(),
		discord_message_id: interaction.id.to_string(),
		custom_id: NEW_TICKET_ID.to_owned(),
		values: Vec::new(),
		locale: interaction.locale.clone(),
		guild_joined_at: service.joined_at(user.id).await
	};
	let reply = match retry(|| service.backend.interaction(&body)).await {
		Ok(result) => {
			service.backend_ok();
			result.reply
		}
		Err(error) => {
			tracing::warn!(%error, "couldn't relay a command");
			None
		}
	};
	let Some(bytes) = reply_body(&reply.unwrap_or_else(fallback_reply), false)
		.and_then(|body| serde_json::to_vec(&body).ok())
	else {
		return;
	};
	if let Err(error) = bot
		.http
		.interaction(bot.application_id)
		.update_response(&interaction.token)
		.payload_json(&bytes)
		.await
	{
		tracing::warn!(error = %SendError::Http(error), "couldn't answer a command");
	}
}

async fn defer_command(
	service: Arc<Service>,
	id: Id<InteractionMarker>,
	token: String
) -> bool {
	let bot = &service.bot;
	let client = bot.http.interaction(bot.application_id);
	let defer = InteractionResponse {
		kind: InteractionResponseType::DeferredChannelMessageWithSource,
		data: None
	};
	if let Err(error) = client.create_response(id, &token, &defer).await {
		tracing::warn!(error = %SendError::Http(error), "couldn't defer a command");
		return false;
	}
	true
}

pub async fn on_component(service: Arc<Service>, interaction: Interaction) {
	let bot = &service.bot;
	let Some(InteractionData::MessageComponent(data)) = interaction.data.as_ref() else {
		return;
	};
	let Some(user) = interaction.user.as_ref() else {
		return;
	};
	let client = bot.http.interaction(bot.application_id);
	let defer = InteractionResponse {
		kind: InteractionResponseType::DeferredUpdateMessage,
		data: None
	};
	if let Err(error) = client
		.create_response(interaction.id, &interaction.token, &defer)
		.await
	{
		tracing::warn!(error = %SendError::Http(error), "couldn't defer a button press");
		return;
	}
	let channel_id = interaction.channel.as_ref().map(|channel| channel.id);
	let message_id = interaction.message.as_ref().map(|message| message.id);
	let (Some(channel_id), Some(message_id)) = (channel_id, message_id) else {
		return;
	};
	bot.remember_dm(user.id, channel_id);
	let body = InteractionBody {
		discord_user_id: user.id.to_string(),
		dm_channel_id: channel_id.to_string(),
		discord_message_id: message_id.to_string(),
		custom_id: data.custom_id.clone(),
		values: data.values.clone(),
		locale: interaction.locale.clone(),
		guild_joined_at: service.joined_at(user.id).await
	};
	let reply = match retry(|| service.backend.interaction(&body)).await {
		Ok(result) => {
			service.backend_ok();
			result.reply
		}
		Err(error) => {
			tracing::warn!(%error, "couldn't relay a button press");
			Some(BotReply {
				ephemeral: true,
				..fallback_reply()
			})
		}
	};
	let Some(reply) = reply else {
		return;
	};
	let reply = into_card(reply, interaction.message.as_ref());
	let Some(payload) = reply_body(&reply, reply.ephemeral && !reply.update) else {
		return;
	};
	let Ok(bytes) = serde_json::to_vec(&payload) else {
		return;
	};
	let result = if reply.update {
		client
			.update_response(&interaction.token)
			.payload_json(&bytes)
			.await
			.map(|_| ())
	} else {
		client
			.create_followup(&interaction.token)
			.payload_json(&bytes)
			.await
			.map(|_| ())
	};
	if let Err(error) = result {
		tracing::warn!(error = %SendError::Http(error), "couldn't answer a button press");
		return;
	}
	let note = if let Some(components) = reply.followup_components {
		BotReply {
			components: Some(components),
			flags: Some(V2),
			..BotReply::default()
		}
	} else {
		let Some(followup) = reply.followup.filter(|text| !text.is_empty()) else {
			return;
		};
		BotReply {
			content: Some(followup),
			..BotReply::default()
		}
	};
	let Some(bytes) = reply_body(&note, true).and_then(|body| serde_json::to_vec(&body).ok())
	else {
		return;
	};
	if let Err(error) = client
		.create_followup(&interaction.token)
		.payload_json(&bytes)
		.await
	{
		tracing::warn!(error = %SendError::Http(error), "couldn't confirm a button press");
	}
}

fn pressed_card(pressed: Option<&Message>) -> Option<Vec<Value>> {
	let message = pressed.filter(|message| {
		message
			.flags
			.is_some_and(|flags| flags.contains(MessageFlags::IS_COMPONENTS_V2))
	})?;
	match serde_json::to_value(&message.components).ok()? {
		Value::Array(components) => Some(components),
		_ => None
	}
}

fn is_row(component: &Value) -> bool {
	component.get("type").and_then(Value::as_u64) == Some(1)
}

fn swap_rows(children: &mut Vec<Value>, rows: &[Value]) {
	let at = children
		.iter()
		.position(is_row)
		.or_else(|| {
			children
				.iter()
				.rposition(|child| child.get("type").and_then(Value::as_u64) == Some(14))
		})
		.unwrap_or(children.len());
	let before = children[..at].iter().filter(|child| !is_row(child)).count();
	children.retain(|child| !is_row(child));
	for (offset, row) in rows.iter().enumerate() {
		children.insert(before + offset, row.clone());
	}
}

fn into_card(reply: BotReply, pressed: Option<&Message>) -> BotReply {
	if !reply.update || is_v2(reply.flags) {
		return reply;
	}
	let Some(mut components) = pressed_card(pressed) else {
		return reply;
	};
	let rows: Vec<Value> = reply
		.components
		.as_ref()
		.and_then(Value::as_array)
		.map(|rows| rows.iter().filter(|row| is_row(row)).cloned().collect())
		.unwrap_or_default();
	let container = components.iter().position(|component| {
		component.get("type").and_then(Value::as_u64) == Some(17)
			&& component.get("components").is_some_and(Value::is_array)
	});
	let children = match container {
		Some(at) => components[at]["components"].as_array_mut(),
		None => Some(&mut components)
	};
	let Some(children) = children else {
		return reply;
	};
	if let Some(content) = reply.content.as_deref().filter(|text| !text.is_empty()) {
		*children = vec![json!({ "type": 10, "content": content })];
	}
	swap_rows(children, &rows);
	BotReply {
		components: Some(Value::Array(components)),
		flags: Some(V2),
		..reply
	}
}

#[cfg(test)]
mod tests {
	use serde_json::{from_value, json};

	use super::replied_to;

	#[test]
	fn only_a_reply_names_the_message_it_answers() {
		let target = |kind: u8| {
			let message = from_value(json!({
				"id": "3", "channel_id": "2", "type": kind, "content": "",
				"author": { "id": "1", "username": "a", "discriminator": "0", "avatar": null },
				"timestamp": "2026-12-31T00:00:00.000000+00:00", "edited_timestamp": null,
				"tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
				"attachments": [], "embeds": [], "pinned": false,
				"message_reference": { "message_id": "9", "channel_id": "2" }
			}))
			.expect("a message");
			replied_to(&message)
		};
		assert_eq!(target(19).as_deref(), Some("9"));
		assert_eq!(target(0), None);
	}
}
