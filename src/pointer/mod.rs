pub mod model;
pub mod template;

use std::{
	collections::{HashMap, VecDeque},
	sync::{Arc, Mutex, PoisonError, RwLock},
	time::{Duration, Instant}
};

use serde_json::json;
use twilight_model::{
	channel::{Message, message::MessageType},
	guild::Member,
	id::{
		Id,
		marker::{ChannelMarker, MessageMarker, UserMarker}
	},
	user::User
};

use crate::{
	backend::{Backend, PointerConfig, PointerHit, PointerSent},
	discord::{api_code, parse_id, send_json},
	dm::retry,
	pointer::{model::Model, template::normalize},
	server::is_thread,
	service::Service
};

const CACHE_SIZE: usize = 10_000;
const HISTORY_SIZE: usize = 50;
const LOG_KINDS: [&str; 3] = ["Client Log", "Server Log", "Crash Report"];

struct Seen {
	author_id: Id<UserMarker>,
	names: Vec<String>
}

struct Said {
	author_id: Id<UserMarker>,
	at_micros: i64,
	text: String
}

#[derive(Default)]
struct Recent {
	order: VecDeque<Id<MessageMarker>>,
	entries: HashMap<Id<MessageMarker>, Seen>
}

pub struct Pointer {
	model: Arc<Model>,
	config: RwLock<Option<PointerConfig>>,
	recent: Mutex<Recent>,
	history: Mutex<HashMap<Id<ChannelMarker>, VecDeque<Said>>>
}

struct Author {
	id: Id<UserMarker>,
	name: String,
	names: Vec<String>,
	roles: Vec<String>
}

struct Found {
	category: Option<Id<ChannelMarker>>,
	author: Author,
	content: String,
	replied: Option<Replied>,
	repost_bot: Option<Id<UserMarker>>,
	score: f32
}

struct Replied {
	content: String,
	input: String,
	author_id: Id<UserMarker>,
	author_name: String,
	names: Vec<String>,
	chain: bool
}

fn names(user: &User, nick: Option<&str>) -> Vec<String> {
	let mut names: Vec<String> = Vec::with_capacity(3);
	for name in [Some(user.name.as_str()), user.global_name.as_deref(), nick]
		.into_iter()
		.flatten()
	{
		if !name.is_empty() && !names.iter().any(|known| known == name) {
			names.push(name.to_owned());
		}
	}
	names
}

fn display_name(user: &User, nick: Option<&str>) -> String {
	nick.or(user.global_name.as_deref())
		.unwrap_or(&user.name)
		.to_owned()
}

fn said(message: &Message) -> Option<(Id<UserMarker>, String, bool)> {
	if !matches!(message.kind, MessageType::Regular | MessageType::Reply)
		|| message.webhook_id.is_some()
	{
		return None;
	}
	if message.author.bot {
		let uploader = parse_repost(&message.content)?;
		let text = normalize(&message.content, &[]);
		return (!text.is_empty()).then_some((uploader, text, true));
	}
	if message.content.trim().is_empty() {
		return None;
	}
	let text = normalize(&message.content, &message.attachments);
	(!text.is_empty()).then_some((message.author.id, text, false))
}

fn parse_repost(content: &str) -> Option<Id<UserMarker>> {
	let rest = content.strip_prefix("<@")?;
	let rest = rest.strip_prefix('!').unwrap_or(rest);
	let end = rest.find('>')?;
	let uploader = parse_id(&rest[..end])?;
	let rest = rest[end + 1..].strip_prefix(" uploaded a ")?;
	let kind = LOG_KINDS.iter().find(|kind| rest.starts_with(**kind))?;
	let rest = &rest[kind.len()..];
	if rest.trim().is_empty() {
		return Some(uploader);
	}
	let line = rest
		.strip_prefix("\r\n")
		.or_else(|| rest.strip_prefix('\n'))?;
	line.starts_with(">>>").then_some(uploader)
}

impl Pointer {
	pub fn new(model: Arc<Model>) -> Self {
		Self {
			model,
			config: RwLock::new(None),
			recent: Mutex::new(Recent::default()),
			history: Mutex::new(HashMap::new())
		}
	}

	pub async fn refresh(&self, backend: &Backend) {
		match retry(|| backend.pointer_config()).await {
			Ok(config) => {
				tracing::info!(
					mode = %config.mode,
					channels = config.channel_ids.len(),
					categories = config.category_ids.len(),
					"pointer config loaded"
				);
				*self.config.write().unwrap_or_else(PoisonError::into_inner) =
					Some(config);
			}
			Err(error) => tracing::warn!(%error, "couldn't load the pointer config")
		}
	}

	fn config(&self) -> Option<PointerConfig> {
		self.config
			.read()
			.unwrap_or_else(PoisonError::into_inner)
			.clone()
	}

	fn remember(&self, message: &Message) {
		let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
		let nick = message
			.member
			.as_ref()
			.and_then(|member| member.nick.as_deref());
		let seen = Seen {
			author_id: message.author.id,
			names: names(&message.author, nick)
		};
		if recent.entries.insert(message.id, seen).is_none() {
			recent.order.push_back(message.id);
		}
		while recent.order.len() > CACHE_SIZE {
			if let Some(old) = recent.order.pop_front() {
				recent.entries.remove(&old);
			}
		}
	}

	fn earlier(&self, message: &Message) -> Vec<String> {
		let template = self.model.template();
		let at_micros = message.timestamp.as_micros();
		let window = template.earlier_window_secs.saturating_mul(1_000_000);
		let said = said(message);
		let mut history = self.history.lock().unwrap_or_else(PoisonError::into_inner);
		let past = history.entry(message.channel_id).or_default();
		let mut earlier = Vec::new();
		if said.as_ref().is_some_and(|(_, _, repost)| !repost) {
			for entry in past.iter().rev() {
				if at_micros - entry.at_micros > window
					|| earlier.len() >= template.earlier_count
				{
					break;
				}
				if entry.author_id == message.author.id {
					earlier.push(entry.text.clone());
				}
			}
		}
		if let Some((author_id, text, _)) = said {
			past.push_back(Said {
				author_id,
				at_micros,
				text
			});
			while past.len() > HISTORY_SIZE {
				past.pop_front();
			}
		}
		earlier
	}

	fn cached(
		&self,
		message_id: Id<MessageMarker>
	) -> Option<(Id<UserMarker>, Vec<String>)> {
		self.recent
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.entries
			.get(&message_id)
			.map(|seen| (seen.author_id, seen.names.clone()))
	}

	async fn score(&self, input: String) -> Option<(f32, Duration)> {
		let model = self.model.clone();
		let started = Instant::now();
		match tokio::task::spawn_blocking(move || model.score(&input)).await {
			Ok(Ok(score)) => Some((score, started.elapsed())),
			Ok(Err(error)) => {
				tracing::warn!(%error, "pointer scoring failed");
				None
			}
			Err(error) => {
				tracing::warn!(%error, "pointer scoring task failed");
				None
			}
		}
	}
}

pub fn on_message(service: &Arc<Service>, message: Message) {
	let pointer = &service.pointer;
	let Some(config) = pointer.config() else {
		return;
	};
	if config.mode == "off" || message.guild_id != Some(service.guild_id) {
		return;
	}
	let Some(view) = service.guild.channel(service.guild_id, message.channel_id) else {
		return;
	};
	if is_thread(view.kind) {
		return;
	}
	let channel = message.channel_id.to_string();
	let listed = config.channel_ids.contains(&channel)
		|| view
			.parent_id
			.is_some_and(|parent| config.category_ids.contains(&parent.to_string()));
	if !listed {
		return;
	}
	pointer.remember(&message);
	let earlier = pointer.earlier(&message);
	if !view.everyone_can_view
		|| config.panel_channel_id.as_deref() == Some(channel.as_str())
	{
		return;
	}
	if message.webhook_id.is_some() || service.bots.is_own(message.author.id) {
		return;
	}
	let category = view.parent_id;
	if message.author.bot {
		if config.log_bot_ids.contains(&message.author.id.to_string()) {
			tokio::spawn(score_repost(service.clone(), config, message, category));
		}
		return;
	}
	let roles: Vec<String> = message
		.member
		.as_ref()
		.map(|member| member.roles.iter().map(ToString::to_string).collect())
		.unwrap_or_default();
	if roles.iter().any(|role| config.skip_role_ids.contains(role)) {
		return;
	}
	if message.content.trim().is_empty() {
		return;
	}
	tokio::spawn(score_message(
		service.clone(),
		message,
		roles,
		category,
		earlier
	));
}

async fn chain_flag(service: &Service, message: &Message, replied: &Message) -> bool {
	let target = replied
		.reference
		.as_ref()
		.and_then(|reference| reference.message_id);
	if target.is_none() && replied.kind != MessageType::Reply {
		return false;
	}
	if let Some(target) = target
		&& let Some((author, _)) = service.pointer.cached(target)
	{
		return author == message.author.id;
	}
	let Some(bot) = service.bot(1) else {
		return false;
	};
	let Ok(response) = bot.http.message(replied.channel_id, replied.id).await else {
		return false;
	};
	let Ok(fetched) = response.model().await else {
		return false;
	};
	fetched
		.referenced_message
		.is_some_and(|target| target.author.id == message.author.id)
}

async fn replied_context(service: &Service, message: &Message) -> Option<Replied> {
	let replied = message.referenced_message.as_deref()?;
	let input = normalize(&replied.content, &replied.attachments);
	if input.is_empty() {
		return None;
	}
	let chain = chain_flag(service, message, replied).await;
	let nick = replied
		.member
		.as_ref()
		.and_then(|member| member.nick.as_deref());
	let mut known = names(&replied.author, nick);
	if let Some((_, cached)) = service.pointer.cached(replied.id) {
		for name in cached {
			if !known.contains(&name) {
				known.push(name);
			}
		}
	}
	Some(Replied {
		content: replied.content.clone(),
		input,
		author_id: replied.author.id,
		author_name: display_name(&replied.author, nick),
		names: known,
		chain
	})
}

async fn score_message(
	service: Arc<Service>,
	message: Message,
	roles: Vec<String>,
	category: Option<Id<ChannelMarker>>,
	earlier: Vec<String>
) {
	let text = normalize(&message.content, &message.attachments);
	if text.is_empty() {
		return;
	}
	let replied = replied_context(&service, &message).await;
	let template = service.pointer.model.template();
	let input = template.input(
		&text,
		replied.as_ref().map(|replied| replied.input.as_str()),
		replied.as_ref().is_some_and(|replied| replied.chain),
		&earlier
	);
	let Some((score, elapsed)) = service.pointer.score(input).await else {
		return;
	};
	let threshold = service.pointer.model.threshold();
	tracing::debug!(message_id = %message.id, score, ms = elapsed.as_millis(), "pointer scored");
	if score < threshold {
		return;
	}
	let nick = message
		.member
		.as_ref()
		.and_then(|member| member.nick.as_deref());
	let author = Author {
		id: message.author.id,
		name: display_name(&message.author, nick),
		names: names(&message.author, nick),
		roles
	};
	let found = Found {
		category,
		author,
		content: message.content.clone(),
		replied,
		repost_bot: None,
		score
	};
	send_hit(&service, &message, found).await;
}

async fn score_repost(
	service: Arc<Service>,
	config: PointerConfig,
	message: Message,
	category: Option<Id<ChannelMarker>>
) {
	let Some(uploader) = parse_repost(&message.content) else {
		return;
	};
	let Some(bot) = service.bot(1) else {
		return;
	};
	let member: Member = match bot.http.guild_member(service.guild_id, uploader).await {
		Ok(response) => match response.model().await {
			Ok(member) => member,
			Err(_) => return
		},
		Err(error) => {
			if api_code(&error) != Some(10007) {
				tracing::warn!(message_id = %message.id, "couldn't look up a log uploader");
			}
			return;
		}
	};
	let roles: Vec<String> = member.roles.iter().map(ToString::to_string).collect();
	if roles.iter().any(|role| config.skip_role_ids.contains(role)) {
		return;
	}
	let input = normalize(&message.content, &[]);
	if input.is_empty() {
		return;
	}
	let Some((score, elapsed)) = service.pointer.score(input.clone()).await else {
		return;
	};
	tracing::debug!(message_id = %message.id, score, ms = elapsed.as_millis(), "pointer scored a log upload");
	if score < service.pointer.model.threshold() {
		return;
	}
	let nick = member.nick.as_deref();
	let author = Author {
		id: member.user.id,
		name: display_name(&member.user, nick),
		names: names(&member.user, nick),
		roles
	};
	let found = Found {
		category,
		author,
		content: input,
		replied: None,
		repost_bot: Some(message.author.id),
		score
	};
	send_hit(&service, &message, found).await;
}

async fn send_hit(service: &Service, message: &Message, found: Found) {
	let Found {
		category,
		author,
		content,
		replied,
		repost_bot,
		score
	} = found;
	let hit = PointerHit {
		channel_id: message.channel_id.to_string(),
		category_id: category.map(|category| category.to_string()),
		message_id: message.id.to_string(),
		author_id: author.id.to_string(),
		author_name: author.name,
		author_names: author.names,
		author_roles: author.roles,
		repost_bot_id: repost_bot.map(|bot| bot.to_string()),
		content,
		replied_to_content: replied.as_ref().map(|replied| replied.content.clone()),
		replied_to_author_id: replied
			.as_ref()
			.map(|replied| replied.author_id.to_string()),
		replied_to_author_name: replied
			.as_ref()
			.map(|replied| replied.author_name.clone()),
		replied_to_author_names: replied.as_ref().map(|replied| replied.names.clone()),
		reply_to_author: replied.as_ref().is_some_and(|replied| replied.chain),
		score,
		model_version: service.pointer.model.version().to_owned()
	};
	let result = match retry(|| service.backend.pointer_hit(&hit)).await {
		Ok(result) => result,
		Err(error) => {
			tracing::warn!(message_id = %message.id, %error, "couldn't send a pointer hit");
			return;
		}
	};
	if let Some(code) = result.refused {
		tracing::info!(message_id = %message.id, score, %code, "pointer hit refused");
		return;
	}
	let Some(reply) = result.reply else {
		tracing::info!(message_id = %message.id, score, "pointer hit logged");
		return;
	};
	if reply.pointer_id.is_empty()
		|| !reply
			.pointer_id
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
	{
		tracing::warn!(message_id = %message.id, "the backend sent an unusable pointer_id");
		return;
	}
	let Some(bot) = service.bot(1) else {
		return;
	};
	let mut body = json!({
		"content": reply.content,
		"message_reference": {
			"message_id": message.id.to_string(),
			"channel_id": message.channel_id.to_string(),
			"fail_if_not_exists": true,
		},
		"allowed_mentions": {
			"parse": [],
			"users": [reply.mention_user_id],
			"replied_user": repost_bot.is_none(),
		},
	});
	if reply.components.is_array()
		&& let Some(object) = body.as_object_mut()
	{
		object.insert("components".to_owned(), reply.components.clone());
	}
	let sent = match send_json(bot, message.channel_id, &body).await {
		Ok(posted) => {
			tracing::info!(message_id = %message.id, reply_id = %posted.id, score, "pointer replied");
			PointerSent::Posted {
				reply_message_id: posted.id.to_string()
			}
		}
		Err(error) => {
			tracing::warn!(message_id = %message.id, %error, "couldn't post a pointer reply");
			PointerSent::Failed {
				error: error.ack().as_str().to_owned()
			}
		}
	};
	if let Err(error) =
		retry(|| service.backend.pointer_sent(&reply.pointer_id, &sent)).await
	{
		tracing::warn!(pointer_id = %reply.pointer_id, %error, "couldn't report a pointer reply");
	}
}
