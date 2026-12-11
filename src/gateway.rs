use std::{error::Error as _, sync::Arc};

use serde_json::Value;
use tokio::task::JoinSet;
use twilight_gateway::{
	Event,
	EventTypeFlags,
	Intents,
	Shard,
	ShardId,
	StreamExt,
	error::{ReceiveMessageError, ReceiveMessageErrorType}
};
use twilight_model::{
	application::interaction::InteractionType,
	gateway::payload::incoming::GuildCreate
};

use crate::{config::Secret, discord::SLOTS, dm, pointer, server, service::Service};

fn intents(slot: u8) -> Intents {
	if slot == 1 {
		Intents::DIRECT_MESSAGES
			| Intents::GUILDS
			| Intents::GUILD_MESSAGES
			| Intents::MESSAGE_CONTENT
	} else {
		Intents::DIRECT_MESSAGES
	}
}

fn wanted(slot: u8) -> EventTypeFlags {
	let base = EventTypeFlags::READY
		| EventTypeFlags::RESUMED
		| EventTypeFlags::MESSAGE_CREATE
		| EventTypeFlags::MESSAGE_UPDATE
		| EventTypeFlags::MESSAGE_DELETE
		| EventTypeFlags::INTERACTION_CREATE;
	if slot == 1 {
		base | EventTypeFlags::GUILD_CREATE
			| EventTypeFlags::GUILD_UPDATE
			| EventTypeFlags::CHANNEL_CREATE
			| EventTypeFlags::CHANNEL_UPDATE
			| EventTypeFlags::CHANNEL_DELETE
			| EventTypeFlags::ROLE_CREATE
			| EventTypeFlags::ROLE_UPDATE
			| EventTypeFlags::ROLE_DELETE
	} else {
		base
	}
}

pub async fn run(service: Arc<Service>, tokens: &[Secret; 3]) {
	let mut shards = JoinSet::new();
	for (slot, token) in SLOTS.into_iter().zip(tokens) {
		shards.spawn(shard_loop(service.clone(), slot, token.expose().to_owned()));
	}
	while shards.join_next().await.is_some() {}
}

async fn shard_loop(service: Arc<Service>, slot: u8, token: String) {
	let mut shard = Shard::new(ShardId::ONE, token, intents(slot));
	while let Some(item) = shard.next_event(wanted(slot)).await {
		match item {
			Ok(event) => handle(&service, slot, event),
			Err(error) => log_error(slot, &error)
		}
	}
	service.set_presence(slot, false);
	tracing::error!(
		slot,
		"Polyfrost Support {slot}'s gateway closed for good. Check its token and the \
		 intents enabled in the Developer Portal."
	);
}

fn log_error(slot: u8, error: &ReceiveMessageError) {
	match error.kind() {
		ReceiveMessageErrorType::Deserializing { event } => {
			let name = serde_json::from_str::<Value>(event)
				.ok()
				.and_then(|value| {
					value.get("t").and_then(Value::as_str).map(str::to_owned)
				})
				.unwrap_or_default();
			let parse = error
				.source()
				.and_then(|source| source.downcast_ref::<serde_json::Error>())
				.map(|source| {
					(
						format!("{:?}", source.classify()),
						source.line(),
						source.column()
					)
				});
			tracing::warn!(slot, event = %name, ?parse, "couldn't read a gateway event");
		}
		_ => tracing::warn!(slot, error = %error, "gateway error")
	}
}

fn handle(service: &Arc<Service>, slot: u8, event: Event) {
	match event {
		Event::Ready(_) => {
			service.set_presence(slot, true);
			tokio::spawn(dm::recover(service.clone(), slot));
			if slot == 1 {
				let service = service.clone();
				tokio::spawn(
					async move { service.pointer.refresh(&service.backend).await }
				);
			}
		}
		Event::Resumed => service.set_presence(slot, true),
		Event::GatewayClose(frame) => {
			tracing::warn!(
				slot,
				code = frame.as_ref().map(|frame| frame.code),
				"gateway closed"
			);
			service.set_presence(slot, false);
		}
		Event::MessageCreate(message) =>
			if message.guild_id.is_none() {
				dm::on_message(service, slot, message.message);
			} else if slot == 1 {
				pointer::on_message(service, message.message);
			},
		Event::MessageUpdate(message) if message.guild_id.is_none() =>
			dm::on_update(service, slot, (*message).0),
		Event::MessageDelete(deleted) if deleted.guild_id.is_none() =>
			dm::on_delete(service, slot, &deleted),
		Event::InteractionCreate(interaction)
			if interaction.kind == InteractionType::MessageComponent =>
		{
			if interaction.guild_id.is_none() {
				tokio::spawn(dm::on_component(service.clone(), slot, (*interaction).0));
			} else if slot == 1 {
				tokio::spawn(server::on_component(service.clone(), (*interaction).0));
			}
		}
		_ if slot == 1 => guild_event(service, event),
		_ => {}
	}
}

fn guild_event(service: &Service, event: Event) {
	let guild_id = service.guild_id;
	let changed = match event {
		Event::GuildCreate(created) => match *created {
			GuildCreate::Available(guild) if guild.id == guild_id => {
				service.guild.load(&guild);
				true
			}
			_ => false
		},
		Event::GuildUpdate(updated) if updated.id == guild_id => {
			service.guild.set_roles(&updated.roles);
			true
		}
		Event::ChannelCreate(channel) if channel.guild_id == Some(guild_id) => {
			service.guild.upsert_channel(guild_id, &channel);
			true
		}
		Event::ChannelUpdate(channel) if channel.guild_id == Some(guild_id) => {
			service.guild.upsert_channel(guild_id, &channel);
			true
		}
		Event::ChannelDelete(channel) if channel.guild_id == Some(guild_id) => {
			service.guild.remove_channel(channel.id);
			true
		}
		Event::RoleCreate(created) if created.guild_id == guild_id => {
			service.guild.upsert_role(&created.role);
			true
		}
		Event::RoleUpdate(updated) if updated.guild_id == guild_id => {
			service.guild.upsert_role(&updated.role);
			true
		}
		Event::RoleDelete(deleted) if deleted.guild_id == guild_id => {
			service.guild.remove_role(deleted.role_id);
			true
		}
		_ => false
	};
	if changed {
		service.stream.server_changed();
	}
}
