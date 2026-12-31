use std::{
	collections::{HashMap, HashSet, VecDeque},
	sync::{
		Arc,
		Mutex,
		PoisonError,
		atomic::{AtomicBool, AtomicU64, Ordering}
	},
	time::{Duration, Instant}
};

use serde_json::{Value, json};
use tokio::{sync::Semaphore, task::AbortHandle};
use twilight_model::id::{
	Id,
	marker::{ChannelMarker, GuildMarker, MessageMarker, UserMarker}
};

use crate::{
	backend::Backend,
	discord::Bot,
	pointer::Pointer,
	serial::{Lane, Serial},
	server::GuildState,
	stream::Stream
};

const MEMBER_TTL: Duration = Duration::from_mins(10);
const DELIVERY_TTL: Duration = Duration::from_mins(15);
const RECENT_IDS: usize = 2000;
const UNKNOWN_MEMBER: u64 = 10007;

pub enum Begin {
	Fresh,
	Running,
	Done(Value)
}

enum Delivery {
	Running,
	Done(Value, Instant)
}

#[derive(Default)]
struct Deliveries(HashMap<String, Delivery>);

impl Deliveries {
	fn begin(&mut self, delivery_id: &str) -> Begin {
		match self.0.get(delivery_id) {
			Some(Delivery::Running) => return Begin::Running,
			Some(Delivery::Done(ack, at)) if at.elapsed() < DELIVERY_TTL => {
				return Begin::Done(ack.clone());
			}
			_ => {}
		}
		if self.0.len() > 2000 {
			self.0.retain(|_, state| match state {
				Delivery::Running => true,
				Delivery::Done(_, at) => at.elapsed() < DELIVERY_TTL
			});
		}
		self.0.insert(delivery_id.to_owned(), Delivery::Running);
		Begin::Fresh
	}

	/// The backend retries a failed delivery under the same ID, so only a
	/// success is kept to answer a repeat with.
	fn finish(&mut self, delivery_id: &str, ack: &Value) {
		if ack.get("error").is_some() {
			self.0.remove(delivery_id);
		} else {
			self.0.insert(
				delivery_id.to_owned(),
				Delivery::Done(ack.clone(), Instant::now())
			);
		}
	}
}

type Members = HashMap<Id<UserMarker>, (Option<String>, Instant)>;

pub struct Service {
	pub guild_id: Id<GuildMarker>,
	pub backend: Backend,
	pub bot: Bot,
	pub stream: Stream,
	pub serial: Arc<Serial<Lane>>,
	pub guild: GuildState,
	pub pointer: Pointer,
	presence: AtomicBool,
	fallback: Mutex<HashSet<Id<ChannelMarker>>>,
	members: Mutex<Members>,
	member_checks: Semaphore,
	deleted: Mutex<RecentIds<Id<MessageMarker>>>,
	deliveries: Mutex<Deliveries>,
	edits: Mutex<RecentIds<(Id<MessageMarker>, i64)>>,
	typing: Mutex<HashMap<String, (u64, AbortHandle)>>,
	typing_seq: AtomicU64
}

struct RecentIds<T> {
	order: VecDeque<T>,
	set: HashSet<T>
}

impl<T: Copy + Eq + std::hash::Hash> RecentIds<T> {
	fn new() -> Self {
		Self {
			order: VecDeque::new(),
			set: HashSet::new()
		}
	}

	fn insert(&mut self, value: T) -> bool {
		if !self.set.insert(value) {
			return false;
		}
		self.order.push_back(value);
		while self.order.len() > RECENT_IDS {
			if let Some(old) = self.order.pop_front() {
				self.set.remove(&old);
			}
		}
		true
	}

	fn contains(&self, value: &T) -> bool { self.set.contains(value) }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
	mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The join date, or `None` inside when Discord says the user isn't in the
/// server. A lookup that failed says nothing about them.
fn membership(looked_up: Result<Option<String>, Option<u64>>) -> Option<Option<String>> {
	match looked_up {
		Ok(joined) => joined.map(Some),
		Err(Some(UNKNOWN_MEMBER)) => Some(None),
		Err(_) => None
	}
}

fn member_frame(user_id: Id<UserMarker>, joined_at: Option<&str>) -> Value {
	json!({
		"type": "Member",
		"discord_user_id": user_id.to_string(),
		"guild_joined_at": joined_at,
	})
}

impl Service {
	pub fn new(
		guild_id: Id<GuildMarker>,
		backend: Backend,
		bot: Bot,
		stream: Stream,
		pointer: Pointer
	) -> Self {
		Self {
			guild_id,
			backend,
			bot,
			stream,
			serial: Serial::new(),
			guild: GuildState::default(),
			pointer,
			presence: AtomicBool::new(false),
			fallback: Mutex::new(HashSet::new()),
			members: Mutex::new(HashMap::new()),
			member_checks: Semaphore::new(1),
			deleted: Mutex::new(RecentIds::new()),
			deliveries: Mutex::new(Deliveries::default()),
			edits: Mutex::new(RecentIds::new()),
			typing: Mutex::new(HashMap::new()),
			typing_seq: AtomicU64::new(0)
		}
	}

	pub fn start_typing(&self, key: String, task: AbortHandle) {
		let seq = self.typing_seq.fetch_add(1, Ordering::Relaxed);
		let mut typing = lock(&self.typing);
		typing.retain(|_, (_, running)| !running.is_finished());
		if let Some((_, old)) = typing.insert(key, (seq, task)) {
			old.abort();
		}
	}

	pub fn typing_ticket(&self, key: &str) -> Option<u64> {
		lock(&self.typing).get(key).map(|(seq, _)| *seq)
	}

	pub fn stop_typing(&self, key: &str, seq: u64) {
		let mut typing = lock(&self.typing);
		if typing.get(key).is_some_and(|(current, _)| *current == seq)
			&& let Some((_, task)) = typing.remove(key)
		{
			task.abort();
		}
	}

	pub fn stop_all_typing(&self) {
		for (_, (_, task)) in lock(&self.typing).drain() {
			task.abort();
		}
	}

	pub fn set_presence(&self, connected: bool) {
		if self.presence.swap(connected, Ordering::SeqCst) != connected {
			tracing::info!(connected, "bot gateway status changed");
			self.stream.status_changed();
		}
	}

	pub fn presence_frame(&self) -> Value {
		json!({
			"type": "BotStatus",
			"connected": self.presence.load(Ordering::SeqCst),
		})
	}

	pub fn backend_ok(&self) { lock(&self.fallback).clear(); }

	pub fn fallback_once(&self, channel_id: Id<ChannelMarker>) -> bool {
		lock(&self.fallback).insert(channel_id)
	}

	pub async fn joined_at(&self, user_id: Id<UserMarker>) -> Option<String> {
		if let Some((joined, at)) = lock(&self.members).get(&user_id)
			&& at.elapsed() < MEMBER_TTL
		{
			return joined.clone();
		}
		let member = match self.bot.http.guild_member(self.guild_id, user_id).await {
			Ok(response) => response
				.model()
				.await
				.map(|member| member.joined_at.map(|at| at.iso_8601().to_string()))
				.map_err(|_| None),
			Err(error) => Err(crate::discord::api_code(&error))
		};
		let joined = membership(member)?;
		self.stream.send(member_frame(user_id, joined.as_deref()));
		let mut members = lock(&self.members);
		if members.len() > 5000 {
			members.retain(|_, (_, at)| at.elapsed() < MEMBER_TTL);
		}
		members.insert(user_id, (joined.clone(), Instant::now()));
		joined
	}

	/// Looks a player up in the background, one at a time. Discord's rate
	/// limiter runs member lookups in order, so a bulk send would otherwise
	/// hold up the lookup an incoming message waits for.
	pub async fn check_member(&self, user_id: Id<UserMarker>) {
		if let Ok(_permit) = self.member_checks.acquire().await {
			self.joined_at(user_id).await;
		}
	}

	pub fn mark_deleted(&self, message_id: Id<MessageMarker>) {
		lock(&self.deleted).insert(message_id);
	}

	pub fn was_deleted(&self, message_id: Id<MessageMarker>) -> bool {
		lock(&self.deleted).contains(&message_id)
	}

	pub fn first_edit(&self, message_id: Id<MessageMarker>, edited_at: i64) -> bool {
		lock(&self.edits).insert((message_id, edited_at))
	}

	pub fn begin_delivery(&self, delivery_id: &str) -> Begin {
		lock(&self.deliveries).begin(delivery_id)
	}

	pub fn finish_delivery(&self, delivery_id: &str, ack: Value) {
		lock(&self.deliveries).finish(delivery_id, &ack);
		self.stream.send(ack);
	}
}

#[cfg(test)]
mod tests {
	use serde_json::json;
	use twilight_model::id::Id;

	use super::{Begin, Deliveries, member_frame, membership};

	#[test]
	fn a_failed_delivery_runs_again_and_a_sent_one_does_not() {
		let mut deliveries = Deliveries::default();
		assert!(matches!(deliveries.begin("a"), Begin::Fresh));
		assert!(matches!(deliveries.begin("a"), Begin::Running));
		deliveries.finish("a", &json!({ "delivery_id": "a", "error": "transient" }));
		assert!(matches!(deliveries.begin("a"), Begin::Fresh));
		let sent = json!({ "delivery_id": "a", "discord_message_id": "1" });
		deliveries.finish("a", &sent);
		assert!(matches!(deliveries.begin("a"), Begin::Done(ack) if ack == sent));
	}

	#[test]
	fn only_an_unknown_member_counts_as_having_left() {
		let joined = Some("2026-01-01T00:00:00Z".to_owned());
		assert_eq!(membership(Ok(joined.clone())), Some(joined));
		assert_eq!(membership(Err(Some(10007))), Some(None));
		assert_eq!(membership(Err(Some(10004))), None);
		assert_eq!(membership(Err(None)), None);
	}

	#[test]
	fn a_player_who_left_is_reported_without_a_join_date() {
		assert_eq!(
			member_frame(Id::new(5), None),
			json!({ "type": "Member", "discord_user_id": "5", "guild_joined_at": null })
		);
	}
}
