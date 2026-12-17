use std::{sync::Arc, time::Duration};

use serde_json::{Map, Value, json};
use twilight_model::id::{
	Id,
	marker::{ChannelMarker, MessageMarker, UserMarker}
};

use crate::{
	discord::{
		AckError,
		Bot,
		SendError,
		classify,
		edit_json,
		is_unknown_message,
		nonce_for,
		parse_id,
		send_json
	},
	serial::Lane,
	service::{Begin, Service}
};

const TYPING_EVERY: Duration = Duration::from_secs(8);
const TYPING_CAP: Duration = Duration::from_mins(2);

fn text<'a>(item: &'a Value, key: &str) -> Option<&'a str> {
	item.get(key).and_then(Value::as_str)
}

fn slot_of(item: &Value) -> Option<u8> {
	item.get("slot")
		.and_then(Value::as_u64)
		.and_then(|slot| u8::try_from(slot).ok())
		.filter(|slot| (1..=3).contains(slot))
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
		"RefreshAttachment" => None,
		_ => match (slot_of(&item), text(&item, "discord_user_id")) {
			(Some(slot), Some(user)) => Some(Lane::Outbound(slot, user.to_owned())),
			_ => None
		}
	};
	let typing = match (kind, &lane) {
		("DeliverMessage", Some(Lane::Outbound(slot, user))) => {
			let key = (*slot, user.clone());
			service.typing_ticket(&key).map(|seq| (key, seq))
		}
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
	let Some(bot) = slot_of(item).and_then(|slot| service.bot(slot)) else {
		tracing::warn!(kind, delivery_id, "stream item names no known slot");
		return ack_error(delivery_id, AckError::BotUnavailable);
	};
	let result = match kind {
		"DeliverMessage" => deliver(service, bot, delivery_id, item).await,
		"EditMessage" => edit(service, bot, item).await,
		"DeleteMessage" => delete(service, bot, item).await,
		"RefreshAttachment" => return refresh(bot, delivery_id, item).await,
		"PostPanel" => panel(bot, delivery_id, item).await,
		_ => Err(AckError::Transient)
	};
	match result {
		Ok(message_id) => ack_sent(delivery_id, message_id),
		Err(error) => {
			tracing::warn!(
				kind,
				delivery_id,
				slot = bot.slot,
				error = error.as_str(),
				"delivery failed"
			);
			ack_error(delivery_id, error)
		}
	}
}

async fn user_channel(
	service: &Service,
	bot: &Bot,
	item: &Value
) -> Result<Id<ChannelMarker>, AckError> {
	let user: Id<UserMarker> = text(item, "discord_user_id")
		.and_then(parse_id)
		.ok_or(AckError::CannotDm)?;
	service
		.bots
		.dm_channel(bot, user)
		.await
		.map_err(|error| error.ack())
}

fn message_body(item: &Value, delivery_id: &str) -> Value {
	let mut body = Map::new();
	if let Some(content) = text(item, "content").filter(|content| !content.is_empty()) {
		body.insert("content".to_owned(), Value::from(content));
	}
	for key in ["components", "embeds"] {
		if let Some(value) = item
			.get(key)
			.filter(|value| value.as_array().is_some_and(|list| !list.is_empty()))
		{
			body.insert(key.to_owned(), value.clone());
		}
	}
	body.insert("nonce".to_owned(), Value::from(nonce_for(delivery_id)));
	body.insert("enforce_nonce".to_owned(), Value::from(true));
	body.insert("allowed_mentions".to_owned(), json!({ "parse": [] }));
	Value::Object(body)
}

async fn deliver(
	service: &Service,
	bot: &Bot,
	delivery_id: &str,
	item: &Value
) -> Result<Id<MessageMarker>, AckError> {
	let channel_id = user_channel(service, bot, item).await?;
	let mut body = message_body(item, delivery_id);
	if let Some(reply_to) = text(item, "reply_to").and_then(parse_id::<MessageMarker>)
		&& let Some(object) = body.as_object_mut()
	{
		object.insert(
			"message_reference".to_owned(),
			json!({ "message_id": reply_to.to_string(), "fail_if_not_exists": false })
		);
	}
	send_json(bot, channel_id, &body)
		.await
		.map(|message| message.id)
		.map_err(|error| error.ack())
}

async fn edit(
	service: &Service,
	bot: &Bot,
	item: &Value
) -> Result<Id<MessageMarker>, AckError> {
	let message_id = text(item, "discord_message_id")
		.and_then(parse_id::<MessageMarker>)
		.ok_or(AckError::UnknownMessage)?;
	let channel_id = user_channel(service, bot, item).await?;
	let mut body = json!({
		"content": text(item, "content").unwrap_or_default(),
		"allowed_mentions": { "parse": [] },
	});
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
	let channel_id = user_channel(service, bot, item).await?;
	service.mark_deleted(message_id);
	match bot.http.delete_message(channel_id, message_id).await {
		Ok(_) => Ok(message_id),
		Err(error) if is_unknown_message(&error) => Ok(message_id),
		Err(error) => Err(classify(&error))
	}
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
	let Some(bot) = service.bot(1) else {
		return;
	};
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
	match bot.http.delete_message(old_channel, old_message).await {
		Ok(_) => {}
		Err(error) if is_unknown_message(&error) => {}
		Err(error) => {
			tracing::warn!(error = %SendError::Http(error), "couldn't remove the old panel message");
		}
	}
}

pub fn typing(service: &Arc<Service>, item: Value) {
	let (Some(slot), Some(user)) = (slot_of(&item), text(&item, "discord_user_id"))
	else {
		return;
	};
	let key = (slot, user.to_owned());
	let task = tokio::spawn(keep_typing(service.clone(), item));
	service.start_typing(key, task.abort_handle());
}

async fn keep_typing(service: Arc<Service>, item: Value) {
	let Some(bot) = slot_of(&item).and_then(|slot| service.bot(slot)) else {
		return;
	};
	let _ = tokio::time::timeout(TYPING_CAP, async {
		let Ok(channel_id) = user_channel(&service, bot, &item).await else {
			return;
		};
		let mut every = tokio::time::interval(TYPING_EVERY);
		loop {
			every.tick().await;
			if let Err(error) = bot.http.create_typing_trigger(channel_id).await {
				tracing::debug!(slot = bot.slot, error = %SendError::Http(error), "typing indicator failed");
				return;
			}
		}
	})
	.await;
}
