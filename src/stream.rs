use std::{
	sync::{Arc, Mutex, PoisonError},
	time::Duration
};

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::{
	net::TcpStream,
	sync::{
		Notify,
		mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel}
	}
};
use tokio_tungstenite::{
	MaybeTlsStream,
	WebSocketStream,
	connect_async,
	tungstenite::{Message, client::IntoClientRequest, http::HeaderValue}
};

use crate::{outbound, service::Service};

const PATH: &str = "/v1/support/bridge/discord/stream";
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const PING: Duration = Duration::from_secs(30);

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Clone)]
pub struct Stream {
	inner: Arc<Inner>
}

struct Inner {
	sender: UnboundedSender<Value>,
	receiver: Mutex<Option<UnboundedReceiver<Value>>>,
	status: Notify,
	server: Notify
}

impl Stream {
	pub fn new() -> Self {
		let (sender, receiver) = unbounded_channel();
		Self {
			inner: Arc::new(Inner {
				sender,
				receiver: Mutex::new(Some(receiver)),
				status: Notify::new(),
				server: Notify::new()
			})
		}
	}

	pub fn send(&self, frame: Value) { let _ = self.inner.sender.send(frame); }

	pub fn status_changed(&self) { self.inner.status.notify_one(); }

	pub fn server_changed(&self) { self.inner.server.notify_one(); }

	pub fn spawn(&self, service: Arc<Service>) {
		let receiver = self
			.inner
			.receiver
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.take();
		if let Some(receiver) = receiver {
			tokio::spawn(run(service, self.inner.clone(), receiver));
		}
	}
}

async fn connect(service: &Service) -> Result<Socket, String> {
	let mut url = service
		.backend
		.url(PATH)
		.map_err(|error| error.to_string())?;
	let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
	url.set_scheme(scheme)
		.map_err(|()| "couldn't build the stream URL".to_owned())?;
	let mut request = url
		.as_str()
		.into_client_request()
		.map_err(|error| error.to_string())?;
	let token = HeaderValue::from_str(service.backend.token().expose())
		.map_err(|_| "PLUS_API_TOKEN can't be sent as a header".to_owned())?;
	request.headers_mut().insert("X-Api-Token", token);
	let (socket, _) = connect_async(request)
		.await
		.map_err(|error| error.to_string())?;
	Ok(socket)
}

async fn run(
	service: Arc<Service>,
	inner: Arc<Inner>,
	mut receiver: UnboundedReceiver<Value>
) {
	let mut backoff = Duration::from_secs(1);
	let mut pending = None;
	loop {
		match connect(&service).await {
			Ok(socket) => {
				tracing::info!("connected to the backend stream");
				backoff = Duration::from_secs(1);
				session(&service, &inner, socket, &mut receiver, &mut pending).await;
				tracing::warn!("backend stream disconnected");
			}
			Err(error) => {
				tracing::warn!(%error, "couldn't connect to the backend stream")
			}
		}
		tokio::time::sleep(backoff).await;
		backoff = (backoff * 2).min(MAX_BACKOFF);
	}
}

async fn session(
	service: &Arc<Service>,
	inner: &Inner,
	socket: Socket,
	receiver: &mut UnboundedReceiver<Value>,
	pending: &mut Option<Value>
) {
	let (mut sink, mut source) = socket.split();
	let mut greeting = vec![service.presence_frame()];
	if let Some(info) = service.guild.server_info(service.guild_id) {
		greeting.push(info);
	}
	if let Some(frame) = pending.take() {
		greeting.push(frame);
	}
	for frame in greeting {
		if sink.send(Message::text(frame.to_string())).await.is_err() {
			return;
		}
	}
	tokio::spawn({
		let service = service.clone();
		async move { service.pointer.refresh(&service.backend).await }
	});
	let mut ping = tokio::time::interval(PING);
	ping.reset();
	loop {
		tokio::select! {
			message = source.next() => match message {
				Some(Ok(Message::Text(text))) => dispatch(service, text.as_str()),
				Some(Ok(Message::Close(_)) | Err(_)) | None => return,
				Some(Ok(_)) => {}
			},
			frame = receiver.recv() => {
				let Some(frame) = frame else { return };
				if sink.send(Message::text(frame.to_string())).await.is_err() {
					*pending = Some(frame);
					return;
				}
			}
			() = inner.status.notified() => {
				let frame = service.presence_frame();
				if sink.send(Message::text(frame.to_string())).await.is_err() {
					inner.status.notify_one();
					return;
				}
			}
			() = inner.server.notified() => {
				if let Some(info) = service.guild.server_info(service.guild_id)
					&& sink.send(Message::text(info.to_string())).await.is_err()
				{
					inner.server.notify_one();
					return;
				}
			}
			_ = ping.tick() => {
				if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
					return;
				}
			}
		}
	}
}

fn dispatch(service: &Arc<Service>, text: &str) {
	let Ok(item) = serde_json::from_str::<Value>(text) else {
		tracing::warn!("the backend sent a stream frame that isn't JSON");
		return;
	};
	let kind = item
		.get("type")
		.and_then(Value::as_str)
		.unwrap_or_default()
		.to_owned();
	match kind.as_str() {
		"PointerConfigChanged" => {
			let service = service.clone();
			tokio::spawn(async move { service.pointer.refresh(&service.backend).await });
		}
		"Typing" => outbound::typing(service, item),
		"TypingStopped" => outbound::typing_stopped(service, &item),
		"DeliverMessage" | "EditMessage" | "DeleteMessage" | "ReactMessage"
		| "RefreshAttachment" | "PostPanel" => outbound::accept(service, &kind, item),
		other => tracing::warn!(kind = other, "unknown stream item")
	}
}
