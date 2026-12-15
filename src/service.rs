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
use tokio::task::AbortHandle;
use twilight_model::id::{
	Id,
	marker::{ChannelMarker, GuildMarker, MessageMarker, UserMarker}
};

use crate::{
	backend::Backend,
	discord::{Bot, Bots, SLOTS},
	pointer::Pointer,
	serial::{Lane, Serial},
	server::GuildState,
	stream::Stream
};

const MEMBER_TTL: Duration = Duration::from_mins(10);
const DELIVERY_TTL: Duration = Duration::from_mins(15);
const RECENT_IDS: usize = 2000;

pub enum Begin {
	Fresh,
	Running,
	Done(Value)
}

pub enum Delivery {
	Running,
	Done(Value, Instant)
}

type Members = HashMap<Id<UserMarker>, (Option<String>, Instant)>;

pub type TypingKey = (u8, String);

pub struct Service {
	pub guild_id: Id<GuildMarker>,
	pub backend: Backend,
	pub bots: Bots,
	pub stream: Stream,
	pub serial: Arc<Serial<Lane>>,
	pub guild: GuildState,
	pub pointer: Pointer,
	presence: [AtomicBool; 3],
	fallback: Mutex<HashSet<(u8, Id<ChannelMarker>)>>,
	members: Mutex<Members>,
	deleted: Mutex<RecentIds<Id<MessageMarker>>>,
	deliveries: Mutex<HashMap<String, Delivery>>,
	edits: Mutex<RecentIds<(Id<MessageMarker>, i64)>>,
	typing: Mutex<HashMap<TypingKey, (u64, AbortHandle)>>,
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

impl Service {
	pub fn new(
		guild_id: Id<GuildMarker>,
		backend: Backend,
		bots: Bots,
		stream: Stream,
		pointer: Pointer
	) -> Self {
		Self {
			guild_id,
			backend,
			bots,
			stream,
			serial: Serial::new(),
			guild: GuildState::default(),
			pointer,
			presence: [const { AtomicBool::new(false) }; 3],
			fallback: Mutex::new(HashSet::new()),
			members: Mutex::new(HashMap::new()),
			deleted: Mutex::new(RecentIds::new()),
			deliveries: Mutex::new(HashMap::new()),
			edits: Mutex::new(RecentIds::new()),
			typing: Mutex::new(HashMap::new()),
			typing_seq: AtomicU64::new(0)
		}
	}

	pub fn start_typing(&self, key: TypingKey, task: AbortHandle) {
		let seq = self.typing_seq.fetch_add(1, Ordering::Relaxed);
		let mut typing = lock(&self.typing);
		typing.retain(|_, (_, running)| !running.is_finished());
		if let Some((_, old)) = typing.insert(key, (seq, task)) {
			old.abort();
		}
	}

	pub fn typing_ticket(&self, key: &TypingKey) -> Option<u64> {
		lock(&self.typing).get(key).map(|(seq, _)| *seq)
	}

	pub fn stop_typing(&self, key: &TypingKey, seq: u64) {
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

	pub fn bot(&self, slot: u8) -> Option<&Bot> { self.bots.get(slot) }

	pub fn set_presence(&self, slot: u8, connected: bool) {
		let Some(flag) = self.presence.get(usize::from(slot).saturating_sub(1)) else {
			return;
		};
		if flag.swap(connected, Ordering::SeqCst) != connected {
			tracing::info!(slot, connected, "bot gateway status changed");
			self.stream.status_changed();
		}
	}

	pub fn presence_frames(&self) -> Vec<Value> {
		SLOTS
			.iter()
			.zip(&self.presence)
			.map(|(slot, flag)| {
				json!({
					"type": "BotStatus",
					"slot": slot,
					"connected": flag.load(Ordering::SeqCst),
				})
			})
			.collect()
	}

	pub fn backend_ok(&self) { lock(&self.fallback).clear(); }

	pub fn fallback_once(&self, slot: u8, channel_id: Id<ChannelMarker>) -> bool {
		lock(&self.fallback).insert((slot, channel_id))
	}

	pub async fn joined_at(&self, slot: u8, user_id: Id<UserMarker>) -> Option<String> {
		if let Some((joined, at)) = lock(&self.members).get(&user_id)
			&& at.elapsed() < MEMBER_TTL
		{
			return joined.clone();
		}
		let bot = self.bot(slot)?;
		let joined = match bot.http.guild_member(self.guild_id, user_id).await {
			Ok(response) => match response.model().await {
				Ok(member) => member.joined_at.map(|at| at.iso_8601().to_string()),
				Err(_) => return None
			},
			Err(error) if crate::discord::api_code(&error) == Some(10007) => None,
			Err(_) => return None
		};
		let mut members = lock(&self.members);
		if members.len() > 5000 {
			members.retain(|_, (_, at)| at.elapsed() < MEMBER_TTL);
		}
		members.insert(user_id, (joined.clone(), Instant::now()));
		joined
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
		let mut deliveries = lock(&self.deliveries);
		match deliveries.get(delivery_id) {
			Some(Delivery::Running) => return Begin::Running,
			Some(Delivery::Done(ack, at)) if at.elapsed() < DELIVERY_TTL => {
				return Begin::Done(ack.clone());
			}
			_ => {}
		}
		if deliveries.len() > 2000 {
			deliveries.retain(|_, state| match state {
				Delivery::Running => true,
				Delivery::Done(_, at) => at.elapsed() < DELIVERY_TTL
			});
		}
		deliveries.insert(delivery_id.to_owned(), Delivery::Running);
		Begin::Fresh
	}

	pub fn finish_delivery(&self, delivery_id: &str, ack: Value) {
		lock(&self.deliveries).insert(
			delivery_id.to_owned(),
			Delivery::Done(ack.clone(), Instant::now())
		);
		self.stream.send(ack);
	}
}
