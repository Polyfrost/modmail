use std::{
	collections::HashMap,
	sync::{Arc, PoisonError, RwLock}
};

use serde_json::{Value, json};
use twilight_model::{
	application::interaction::{Interaction, InteractionData},
	channel::{
		Channel,
		ChannelType,
		message::MessageFlags,
		permission_overwrite::PermissionOverwriteType
	},
	guild::{Guild, Permissions, Role},
	http::interaction::{
		InteractionResponse,
		InteractionResponseData,
		InteractionResponseType
	},
	id::{
		Id,
		marker::{ChannelMarker, GuildMarker, MessageMarker, RoleMarker}
	}
};

use crate::{
	backend::{BotReply, PRESS_TIMEOUT, ServerInteraction},
	discord::{SendError, avatar_url, is_unknown_message, parse_id},
	dm::{FALLBACK, reply_body},
	service::Service
};

struct ChannelInfo {
	name: String,
	kind: ChannelType,
	parent_id: Option<Id<ChannelMarker>>,
	everyone: Option<(Permissions, Permissions)>
}

#[derive(Default)]
struct GuildData {
	loaded: bool,
	channels: HashMap<Id<ChannelMarker>, ChannelInfo>,
	roles: HashMap<Id<RoleMarker>, (String, Permissions)>
}

#[derive(Default)]
pub struct GuildState {
	data: RwLock<GuildData>
}

#[derive(Debug, Clone, Copy)]
pub struct ChannelView {
	pub kind: ChannelType,
	pub parent_id: Option<Id<ChannelMarker>>,
	pub everyone_can_view: bool
}

fn kind_name(kind: ChannelType) -> &'static str {
	match kind {
		ChannelType::GuildText => "text",
		ChannelType::GuildAnnouncement => "announcement",
		ChannelType::GuildCategory => "category",
		ChannelType::GuildVoice => "voice",
		ChannelType::GuildStageVoice => "stage",
		ChannelType::GuildForum => "forum",
		ChannelType::GuildMedia => "media",
		_ => "other"
	}
}

pub fn is_thread(kind: ChannelType) -> bool {
	matches!(
		kind,
		ChannelType::PublicThread
			| ChannelType::PrivateThread
			| ChannelType::AnnouncementThread
	)
}

fn info(guild_id: Id<GuildMarker>, channel: &Channel) -> ChannelInfo {
	let everyone = channel
		.permission_overwrites
		.as_ref()
		.and_then(|overwrites| {
			overwrites
				.iter()
				.find(|overwrite| {
					overwrite.kind == PermissionOverwriteType::Role
						&& overwrite.id.get() == guild_id.get()
				})
				.map(|overwrite| (overwrite.allow, overwrite.deny))
		});
	ChannelInfo {
		name: channel.name.clone().unwrap_or_default(),
		kind: channel.kind,
		parent_id: channel.parent_id,
		everyone
	}
}

impl GuildData {
	fn everyone_can_view(
		&self,
		guild_id: Id<GuildMarker>,
		channel: &ChannelInfo
	) -> bool {
		let Some((_, base)) = self.roles.get(&guild_id.cast()) else {
			return false;
		};
		if base.contains(Permissions::ADMINISTRATOR) {
			return true;
		}
		let mut permissions = *base;
		if let Some((allow, deny)) = channel.everyone {
			permissions = (permissions - deny) | allow;
		}
		permissions.contains(Permissions::VIEW_CHANNEL)
	}
}

impl GuildState {
	fn write(&self) -> std::sync::RwLockWriteGuard<'_, GuildData> {
		self.data.write().unwrap_or_else(PoisonError::into_inner)
	}

	fn read(&self) -> std::sync::RwLockReadGuard<'_, GuildData> {
		self.data.read().unwrap_or_else(PoisonError::into_inner)
	}

	pub fn load(&self, guild: &Guild) {
		let mut data = self.write();
		data.channels = guild
			.channels
			.iter()
			.filter(|channel| !is_thread(channel.kind))
			.map(|channel| (channel.id, info(guild.id, channel)))
			.collect();
		data.roles = guild
			.roles
			.iter()
			.map(|role| (role.id, (role.name.clone(), role.permissions)))
			.collect();
		data.loaded = true;
	}

	pub fn upsert_channel(&self, guild_id: Id<GuildMarker>, channel: &Channel) {
		if is_thread(channel.kind) {
			return;
		}
		self.write()
			.channels
			.insert(channel.id, info(guild_id, channel));
	}

	pub fn remove_channel(&self, channel_id: Id<ChannelMarker>) {
		self.write().channels.remove(&channel_id);
	}

	pub fn upsert_role(&self, role: &Role) {
		self.write()
			.roles
			.insert(role.id, (role.name.clone(), role.permissions));
	}

	pub fn remove_role(&self, role_id: Id<RoleMarker>) {
		self.write().roles.remove(&role_id);
	}

	pub fn set_roles(&self, roles: &[Role]) {
		self.write().roles = roles
			.iter()
			.map(|role| (role.id, (role.name.clone(), role.permissions)))
			.collect();
	}

	pub fn channel(
		&self,
		guild_id: Id<GuildMarker>,
		channel_id: Id<ChannelMarker>
	) -> Option<ChannelView> {
		let data = self.read();
		let channel = data.channels.get(&channel_id)?;
		Some(ChannelView {
			kind: channel.kind,
			parent_id: channel.parent_id,
			everyone_can_view: data.everyone_can_view(guild_id, channel)
		})
	}

	pub fn server_info(&self, guild_id: Id<GuildMarker>) -> Option<Value> {
		let data = self.read();
		if !data.loaded {
			return None;
		}
		let channels: Vec<Value> = data
			.channels
			.iter()
			.map(|(id, channel)| {
				json!({
					"id": id.to_string(),
					"name": channel.name,
					"kind": kind_name(channel.kind),
					"parent_id": channel.parent_id.map(|parent| parent.to_string()),
					"everyone_can_view": data.everyone_can_view(guild_id, channel),
				})
			})
			.collect();
		let roles: Vec<Value> = data
			.roles
			.iter()
			.map(|(id, (name, _))| json!({ "id": id.to_string(), "name": name }))
			.collect();
		Some(json!({
			"type": "ServerInfo",
			"guild_id": guild_id.to_string(),
			"channels": channels,
			"roles": roles
		}))
	}
}

pub async fn on_component(service: Arc<Service>, interaction: Interaction) {
	if interaction.guild_id != Some(service.guild_id) {
		return;
	}
	let Some(bot) = service.bot(1) else {
		return;
	};
	let Some(InteractionData::MessageComponent(data)) = interaction.data.as_ref() else {
		return;
	};
	let Some(member) = interaction.member.as_ref() else {
		return;
	};
	let Some(user) = member.user.as_ref() else {
		return;
	};
	let quiet =
		data.custom_id.starts_with("pointer_no:") || data.custom_id.starts_with("link:");
	let client = bot.http.interaction(bot.application_id);
	let defer = if quiet {
		InteractionResponse {
			kind: InteractionResponseType::DeferredUpdateMessage,
			data: None
		}
	} else {
		InteractionResponse {
			kind: InteractionResponseType::DeferredChannelMessageWithSource,
			data: Some(InteractionResponseData {
				flags: Some(MessageFlags::EPHEMERAL),
				..InteractionResponseData::default()
			})
		}
	};
	if let Err(error) = client
		.create_response(interaction.id, &interaction.token, &defer)
		.await
	{
		tracing::warn!(error = %SendError::Http(error), "couldn't defer a server button press");
		return;
	}
	let channel_id = interaction.channel.as_ref().map(|channel| channel.id);
	let message_id = interaction.message.as_ref().map(|message| message.id);
	let (Some(channel_id), Some(message_id)) = (channel_id, message_id) else {
		return;
	};
	let body = ServerInteraction {
		discord_user_id: user.id.to_string(),
		name: user.name.clone(),
		avatar: avatar_url(user),
		roles: member.roles.iter().map(ToString::to_string).collect(),
		guild_joined_at: member.joined_at.map(|at| at.iso_8601().to_string()),
		channel_id: channel_id.to_string(),
		message_id: message_id.to_string(),
		custom_id: data.custom_id.clone(),
		locale: interaction.locale.clone()
	};
	let (reply, delete) = match service
		.backend
		.server_interaction(&body, PRESS_TIMEOUT)
		.await
	{
		Ok(result) => {
			service.backend_ok();
			(result.ephemeral, result.delete_message_id)
		}
		Err(error) => {
			tracing::warn!(%error, "couldn't relay a server button press");
			(
				Some(BotReply {
					content: Some(FALLBACK.to_owned()),
					..BotReply::default()
				}),
				None
			)
		}
	};
	if let Some(target) = delete.as_deref().and_then(parse_id::<MessageMarker>) {
		service.mark_deleted(target);
		match bot.http.delete_message(channel_id, target).await {
			Ok(_) => {}
			Err(error) if is_unknown_message(&error) => {}
			Err(error) => {
				tracing::warn!(error = %SendError::Http(error), "couldn't delete a pointer reply")
			}
		}
	}
	let result = match reply {
		Some(reply) if !quiet || reply.update => {
			let Some(bytes) =
				reply_body(&reply, false).and_then(|body| serde_json::to_vec(&body).ok())
			else {
				return;
			};
			client
				.update_response(&interaction.token)
				.payload_json(&bytes)
				.await
				.map(|_| ())
		}
		Some(reply) => {
			let Some(bytes) =
				reply_body(&reply, true).and_then(|body| serde_json::to_vec(&body).ok())
			else {
				return;
			};
			client
				.create_followup(&interaction.token)
				.payload_json(&bytes)
				.await
				.map(|_| ())
		}
		None if !quiet => client.delete_response(&interaction.token).await.map(|_| ()),
		None => Ok(())
	};
	if let Err(error) = result {
		tracing::warn!(error = %SendError::Http(error), "couldn't answer a server button press");
	}
}
