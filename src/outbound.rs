use std::{sync::Arc, time::Duration};

use serde_json::{Map, Value, json};
use twilight_http::request::channel::reaction::RequestReactionType;
use twilight_model::{
	http::attachment::Attachment,
	id::{
		Id,
		marker::{ChannelMarker, MessageMarker, UserMarker}
	}
};

use crate::{
	discord::{
		AckError,
		Bot,
		SendError,
		classify,
		classify_reaction,
		edit_json,
		is_unknown_emoji,
		is_unknown_message,
		is_v2,
		nonce_for,
		parse_id,
		send_files,
		send_json
	},
	serial::Lane,
	service::{Begin, Service}
};

const TYPING_EVERY: Duration = Duration::from_secs(8);
const TYPING_CAP: Duration = Duration::from_mins(5);
const MAX_FILES: usize = 10;
const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;

fn text<'a>(item: &'a Value, key: &str) -> Option<&'a str> {
	item.get(key).and_then(Value::as_str)
}

fn ack_sent(delivery_id: &str, message_id: Id<MessageMarker>) -> Value {
	json!({ "delivery_id": delivery_id, "discord_message_id": message_id.to_string() })
}

fn ack_error(delivery_id: &str, error: AckError) -> Value {
	json!({ "delivery_id": delivery_id, "error": error.as_str() })
}

pub fn accept(service: &Arc<Service>, kind: &str, item: Value) {
	let Some(delivery_id) = text(&item, "delivery_id").map(str::to_owned) else {
		tracing::warn!(kind, "stream item without a delivery_id");
		return;
	};
	match service.begin_delivery(&delivery_id) {
		Begin::Done(ack) => {
			service.stream.send(ack);
			return;
		}
		Begin::Running => return,
		Begin::Fresh => {}
	}
	let lane = match kind {
		"PostPanel" => Some(Lane::Panel),
		"RefreshAttachment" | "ReactMessage" => None,
		_ => text(&item, "discord_user_id").map(|user| Lane::Outbound(user.to_owned()))
	};
	let typing = match (kind, &lane) {
		("DeliverMessage", Some(Lane::Outbound(user))) => service
			.typing_ticket(user)
			.map(|seq| (user.clone(), seq)),
		_ => None
	};
	let kind = kind.to_owned();
	let job = {
		let service = service.clone();
		async move {
			if let Some((key, seq)) = &typing {
				service.stop_typing(key, *seq);
			}
			let ack = handle(&service, &kind, &delivery_id, &item).await;
			let posted =
				text(&ack, "discord_message_id").and_then(parse_id::<MessageMarker>);
			service.finish_delivery(&delivery_id, ack);
			if kind == "DeliverMessage"
				&& let Some(user) = text(&item, "discord_user_id").and_then(parse_id)
			{
				let service = service.clone();
				tokio::spawn(async move { service.check_member(user).await });
			}
			if kind == "PostPanel"
				&& let Some(posted) = posted
			{
				remove_old_panel(&service, &item, posted).await;
			}
		}
	};
	match lane {
		Some(lane) => service.serial.push(lane, job),
		None => {
			tokio::spawn(job);
		}
	}
}

async fn handle(service: &Service, kind: &str, delivery_id: &str, item: &Value) -> Value {
	let bot = &service.bot;
	let result = match kind {
		"DeliverMessage" => deliver(service, delivery_id, item).await,
		"EditMessage" => edit(bot, item).await,
		"DeleteMessage" => delete(service, bot, item).await,
		"ReactMessage" => react(bot, item).await,
		"RefreshAttachment" => return refresh(bot, delivery_id, item).await,
		"PostPanel" => panel(bot, delivery_id, item).await,
		_ => Err(AckError::Transient)
	};
	match result {
		Ok(message_id) => ack_sent(delivery_id, message_id),
		Err(error) => {
			tracing::warn!(kind, delivery_id, error = error.as_str(), "delivery failed");
			ack_error(delivery_id, error)
		}
	}
}

async fn user_channel(bot: &Bot, item: &Value) -> Result<Id<ChannelMarker>, AckError> {
	let user: Id<UserMarker> = text(item, "discord_user_id")
		.and_then(parse_id)
		.ok_or(AckError::CannotDm)?;
	bot.dm_channel(user).await.map_err(|error| error.ack())
}

fn flags_of(item: &Value) -> Option<u64> { item.get("flags").and_then(Value::as_u64) }

fn message_body(item: &Value, delivery_id: &str) -> Value {
	let flags = flags_of(item);
	let v2 = is_v2(flags);
	let mut body = Map::new();
	if !v2
		&& let Some(content) = text(item, "content").filter(|content| !content.is_empty())
	{
		body.insert("content".to_owned(), Value::from(content));
	}
	let keys: &[&str] = if v2 {
		&["components"]
	} else {
		&["components", "embeds"]
	};
	for key in keys {
		if let Some(value) = item
			.get(*key)
			.filter(|value| value.as_array().is_some_and(|list| !list.is_empty()))
		{
			body.insert((*key).to_owned(), value.clone());
		}
	}
	if let Some(flags) = flags {
		body.insert("flags".to_owned(), Value::from(flags));
	}
	body.insert("nonce".to_owned(), Value::from(nonce_for(delivery_id)));
	body.insert("enforce_nonce".to_owned(), Value::from(true));
	body.insert("allowed_mentions".to_owned(), json!({ "parse": [] }));
	Value::Object(body)
}

fn listed_files(item: &Value) -> impl Iterator<Item = &Value> {
	item.get("files")
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.take(MAX_FILES)
}

async fn files_of(service: &Service, item: &Value) -> Result<Vec<Attachment>, AckError> {
	let mut files = Vec::new();
	for (id, file) in (0u64..).zip(listed_files(item)) {
		let (Some(name), Some(url)) = (text(file, "filename"), text(file, "url")) else {
			return Err(AckError::Transient);
		};
		let bytes = service
			.backend
			.fetch_file(url, MAX_FILE_BYTES)
			.await
			.map_err(|error| {
				tracing::warn!(%error, "couldn't fetch a file to send");
				AckError::Transient
			})?;
		files.push(Attachment::from_bytes(name.to_owned(), bytes, id));
	}
	Ok(files)
}

async fn deliver(
	service: &Service,
	delivery_id: &str,
	item: &Value
) -> Result<Id<MessageMarker>, AckError> {
	let bot = &service.bot;
	let channel_id = user_channel(bot, item).await?;
	let files = files_of(service, item).await?;
	let mut body = message_body(item, delivery_id);
	if !files.is_empty()
		&& let Some(object) = body.as_object_mut()
	{
		let listed: Vec<Value> = files
			.iter()
			.map(|file| json!({ "id": file.id, "filename": file.filename }))
			.collect();
		object.insert("attachments".to_owned(), Value::from(listed));
	}
	if let Some(reply_to) = text(item, "reply_to").and_then(parse_id::<MessageMarker>)
		&& let Some(object) = body.as_object_mut()
	{
		object.insert(
			"message_reference".to_owned(),
			json!({ "message_id": reply_to.to_string(), "fail_if_not_exists": false })
		);
	}
	send_files(bot, channel_id, &body, &files)
		.await
		.map(|message| message.id)
		.map_err(|error| error.ack())
}

async fn edit(bot: &Bot, item: &Value) -> Result<Id<MessageMarker>, AckError> {
	let message_id = text(item, "discord_message_id")
		.and_then(parse_id::<MessageMarker>)
		.ok_or(AckError::UnknownMessage)?;
	let channel_id = user_channel(bot, item).await?;
	let flags = flags_of(item);
	let mut body = if is_v2(flags) {
		json!({ "flags": flags, "allowed_mentions": { "parse": [] } })
	} else {
		json!({
			"content": text(item, "content").unwrap_or_default(),
			"allowed_mentions": { "parse": [] },
		})
	};
	if let (Some(object), Some(components)) = (
		body.as_object_mut(),
		item.get("components").filter(|value| value.is_array())
	) {
		object.insert("components".to_owned(), components.clone());
	}
	edit_json(bot, channel_id, message_id, &body)
		.await
		.map(|()| message_id)
		.map_err(|error| error.ack())
}

async fn delete(
	service: &Service,
	bot: &Bot,
	item: &Value
) -> Result<Id<MessageMarker>, AckError> {
	let message_id = text(item, "discord_message_id")
		.and_then(parse_id::<MessageMarker>)
		.ok_or(AckError::UnknownMessage)?;
	let channel_id = user_channel(bot, item).await?;
	service.mark_deleted(message_id);
	match bot.http.delete_message(channel_id, message_id).await {
		Ok(_) => Ok(message_id),
		Err(error) if is_unknown_message(&error) => Ok(message_id),
		Err(error) => Err(classify(&error))
	}
}

async fn react(bot: &Bot, item: &Value) -> Result<Id<MessageMarker>, AckError> {
	let message_id = text(item, "discord_message_id")
		.and_then(parse_id::<MessageMarker>)
		.ok_or(AckError::UnknownMessage)?;
	let channel_id = user_channel(bot, item).await?;
	if let Some(name) = text(item, "add") {
		let emoji = RequestReactionType::Unicode { name };
		bot.http
			.create_reaction(channel_id, message_id, &emoji)
			.await
			.map_err(|error| classify_reaction(&error))?;
	}
	if let Some(name) = text(item, "remove") {
		let emoji = RequestReactionType::Unicode { name };
		match bot
			.http
			.delete_current_user_reaction(channel_id, message_id, &emoji)
			.await
		{
			Ok(_) => {}
			Err(error) if is_unknown_emoji(&error) => {}
			Err(error) => return Err(classify_reaction(&error))
		}
	}
	Ok(message_id)
}

async fn refresh(bot: &Bot, delivery_id: &str, item: &Value) -> Value {
	let ids = (
		text(item, "dm_channel_id").and_then(parse_id::<ChannelMarker>),
		text(item, "discord_message_id").and_then(parse_id::<MessageMarker>)
	);
	let (Some(channel_id), Some(message_id)) = ids else {
		return ack_error(delivery_id, AckError::UnknownMessage);
	};
	let response = match bot.http.message(channel_id, message_id).await {
		Ok(response) => response,
		Err(error) if is_unknown_message(&error) => {
			return ack_error(delivery_id, AckError::UnknownMessage);
		}
		Err(error) => return ack_error(delivery_id, classify(&error))
	};
	let Ok(message) = response.model().await else {
		return ack_error(delivery_id, AckError::Transient);
	};
	let attachments: Vec<Value> = message
		.attachments
		.iter()
		.map(|attachment| {
			json!({
				"discord_attachment_id": attachment.id.to_string(),
				"url": attachment.url,
			})
		})
		.collect();
	json!({ "delivery_id": delivery_id, "attachments": attachments })
}

async fn panel(
	bot: &Bot,
	delivery_id: &str,
	item: &Value
) -> Result<Id<MessageMarker>, AckError> {
	let channel_id = text(item, "channel_id")
		.and_then(parse_id::<ChannelMarker>)
		.ok_or(AckError::Transient)?;
	let body = message_body(item, delivery_id);
	send_json(bot, channel_id, &body)
		.await
		.map(|message| message.id)
		.map_err(|error| error.ack())
}

async fn remove_old_panel(service: &Service, item: &Value, posted: Id<MessageMarker>) {
	let Some(replaces) = item.get("replaces").filter(|value| value.is_object()) else {
		return;
	};
	let old = (
		text(replaces, "channel_id").and_then(parse_id::<ChannelMarker>),
		text(replaces, "message_id").and_then(parse_id::<MessageMarker>)
	);
	let (Some(old_channel), Some(old_message)) = old else {
		return;
	};
	if old_message == posted {
		return;
	}
	service.mark_deleted(old_message);
	match service.bot.http.delete_message(old_channel, old_message).await {
		Ok(_) => {}
		Err(error) if is_unknown_message(&error) => {}
		Err(error) => {
			tracing::warn!(error = %SendError::Http(error), "couldn't remove the old panel message");
		}
	}
}

pub fn typing(service: &Arc<Service>, item: Value) {
	let Some(key) = text(&item, "discord_user_id").map(str::to_owned) else {
		return;
	};
	let task = tokio::spawn(keep_typing(service.clone(), item));
	service.start_typing(key, task.abort_handle());
}

pub fn typing_stopped(service: &Service, item: &Value) {
	if let Some(user) = text(item, "discord_user_id")
		&& let Some(seq) = service.typing_ticket(user)
	{
		service.stop_typing(user, seq);
	}
}

async fn keep_typing(service: Arc<Service>, item: Value) {
	let bot = &service.bot;
	let _ = tokio::time::timeout(TYPING_CAP, async {
		let Ok(channel_id) = user_channel(bot, &item).await else {
			return;
		};
		let mut every = tokio::time::interval(TYPING_EVERY);
		loop {
			every.tick().await;
			if let Err(error) = bot.http.create_typing_trigger(channel_id).await {
				tracing::debug!(error = %SendError::Http(error), "typing indicator failed");
				return;
			}
		}
	})
	.await;
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::listed_files;

	#[test]
	fn a_message_carries_as_many_files_as_discord_takes() {
		let item = json!({ "files": vec![json!({}); 11] });
		assert_eq!(listed_files(&item).count(), 10);
		assert_eq!(listed_files(&json!({})).count(), 0);
	}
}
