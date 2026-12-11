use std::{
	collections::HashMap,
	future::Future,
	hash::Hash,
	pin::Pin,
	sync::{Arc, Mutex, PoisonError},
	time::Duration
};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use twilight_model::id::{Id, marker::ChannelMarker};

const IDLE: Duration = Duration::from_secs(60);

type Job = Pin<Box<dyn Future<Output = ()> + Send>>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Lane {
	Inbound(u8, Id<ChannelMarker>),
	Outbound(u8, String),
	Panel
}

pub struct Serial<K> {
	queues: Mutex<HashMap<K, UnboundedSender<Job>>>
}

impl<K: Eq + Hash + Clone + Send + Sync + 'static> Serial<K> {
	pub fn new() -> Arc<Self> {
		Arc::new(Self {
			queues: Mutex::new(HashMap::new())
		})
	}

	pub fn push(
		self: &Arc<Self>,
		key: K,
		job: impl Future<Output = ()> + Send + 'static
	) {
		let mut job: Job = Box::pin(job);
		let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
		if let Some(sender) = queues.get(&key) {
			match sender.send(job) {
				Ok(()) => return,
				Err(error) => job = error.0
			}
		}
		let (sender, receiver) = unbounded_channel();
		if sender.send(job).is_err() {
			return;
		}
		queues.insert(key.clone(), sender);
		drop(queues);
		tokio::spawn(self.clone().work(key, receiver));
	}

	async fn work(self: Arc<Self>, key: K, mut receiver: UnboundedReceiver<Job>) {
		loop {
			match tokio::time::timeout(IDLE, receiver.recv()).await {
				Ok(Some(job)) => job.await,
				Ok(None) => break,
				Err(_) => {
					let mut queues =
						self.queues.lock().unwrap_or_else(PoisonError::into_inner);
					if receiver.is_empty() {
						queues.remove(&key);
						break;
					}
				}
			}
		}
	}
}
