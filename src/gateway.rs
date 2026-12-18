use std::{error::Error as _, sync::Arc};

use serde_json::Value;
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

use crate::{config::Secret, dm, pointer, server, service::Service};

const INTENTS: Intents = Intents::DIRECT_MESSAGES
	.union(Intents::GUILDS)
	.union(Intents::GUILD_MESSAGES)
	.union(Intents::MESSAGE_CONTENT);

const WANTED: EventTypeFlags = EventTypeFlags::READY
	.union(EventTypeFlags::RESUMED)
	.union(EventTypeFlags::MESSAGE_CREATE)
	.union(EventTypeFlags::MESSAGE_UPDATE)
	.union(EventTypeFlags::MESSAGE_DELETE)
	.union(EventTypeFlags::INTERACTION_CREATE)
	.union(EventTypeFlags::GUILD_CREATE)
	.union(EventTypeFlags::GUILD_UPDATE)
	.union(EventTypeFlags::CHANNEL_CREATE)
	.union(EventTypeFlags::CHANNEL_UPDATE)
	.union(EventTypeFlags::CHANNEL_DELETE)
	.union(EventTypeFlags::ROLE_CREATE)
	.union(EventTypeFlags::ROLE_UPDATE)
	.union(EventTypeFlags::ROLE_DELETE);

pub async fn run(service: Arc<Service>, token: &Secret) {
	let mut shard = Shard::new(ShardId::ONE, token.expose().to_owned(), INTENTS);
	while let Some(item) = shard.next_event(WANTED).await {
		match item {
			Ok(event) => handle(&service, event),
			Err(error) => log_error(&error)
		}
	}
	service.set_presence(false);
	tracing::error!(
		"Polyfrost Support's gateway closed for good. Check its token and the intents \
		 enabled in the Developer Portal."
	);
}

fn log_error(error: &ReceiveMessageError) {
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
			tracing::warn!(event = %name, ?parse, "couldn't read a gateway event");
		}
		_ => tracing::warn!(error = %error, "gateway error")
	}
}

fn handle(service: &Arc<Service>, event: Event) {
	match event {
		Event::Ready(_) => {
			service.set_presence(true);
			tokio::spawn(dm::recover(service.clone()));
			let service = service.clone();
			tokio::spawn(async move { service.pointer.refresh(&service.backend).await });
		}
		Event::Resumed => service.set_presence(true),
		Event::GatewayClose(frame) => {
			tracing::warn!(code = frame.as_ref().map(|frame| frame.code), "gateway closed");
			service.set_presence(false);
		}
		Event::MessageCreate(message) =>
			if message.guild_id.is_none() {
				dm::on_message(service, message.message);
			} else {
				pointer::on_message(service, message.message);
			},
		Event::MessageUpdate(message) if message.guild_id.is_none() =>
			dm::on_update(service, (*message).0),
		Event::MessageDelete(deleted) if deleted.guild_id.is_none() =>
			dm::on_delete(service, &deleted),
		Event::InteractionCreate(interaction)
			if interaction.kind == InteractionType::MessageComponent =>
		{
			if interaction.guild_id.is_none() {
				tokio::spawn(dm::on_component(service.clone(), (*interaction).0));
			} else {
				tokio::spawn(server::on_component(service.clone(), (*interaction).0));
			}
		}
		Event::InteractionCreate(interaction)
			if interaction.kind == InteractionType::ApplicationCommand
				&& interaction.guild_id.is_none() =>
		{
			tokio::spawn(dm::on_command(service.clone(), (*interaction).0));
		}
		_ => guild_event(service, event)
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
