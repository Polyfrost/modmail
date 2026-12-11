#![forbid(clippy::unwrap_used, unsafe_code)]

use std::{process::ExitCode, sync::Arc};

use tracing_subscriber::{
	EnvFilter,
	fmt,
	layer::SubscriberExt,
	util::SubscriberInitExt as _
};

use crate::{
	backend::Backend,
	config::{Config, args},
	discord::Bots,
	pointer::{Pointer, model::Model},
	service::Service,
	stream::Stream
};

mod backend;
mod config;
mod discord;
mod dm;
mod gateway;
mod outbound;
mod pointer;
mod serial;
mod server;
mod service;
mod stream;

#[tokio::main]
async fn main() -> ExitCode {
	tracing_subscriber::registry()
		.with(fmt::layer())
		.with(
			EnvFilter::try_from_default_env()
				.unwrap_or_else(|_| EnvFilter::new("info,twilight_gateway=warn"))
		)
		.init();

	let config = match Config::from_args(args().run()) {
		Ok(config) => config,
		Err(error) => {
			tracing::error!("{error}");
			return ExitCode::FAILURE;
		}
	};
	match start(config).await {
		Ok(()) => ExitCode::SUCCESS,
		Err(error) => {
			tracing::error!("{error}");
			ExitCode::FAILURE
		}
	}
}

async fn start(config: Config) -> Result<(), String> {
	let model = tokio::task::spawn_blocking({
		let dir = config.pointer_model_dir.clone();
		move || Model::load(&dir)
	})
	.await
	.map_err(|error| format!("couldn't load the pointer model: {error}"))??;
	tracing::info!(
		model_version = %model.version(),
		threshold = model.threshold(),
		"pointer model loaded"
	);
	let backend = Backend::new(&config)?;
	let bots = Bots::connect(&config.tokens).await?;
	let stream = Stream::new();
	let service = Arc::new(Service::new(
		config.guild_id,
		backend,
		bots,
		stream.clone(),
		Pointer::new(Arc::new(model))
	));
	stream.spawn(service.clone());
	gateway::run(service.clone(), &config.tokens).await;
	service.stop_all_typing();
	Ok(())
}
