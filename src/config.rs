use std::{fmt, num::NonZeroU64, path::PathBuf};

use bpaf::Bpaf;
use reqwest::Url;
use twilight_model::id::{Id, marker::GuildMarker};

#[derive(Clone, Default)]
pub struct Secret(String);

impl Secret {
	pub fn expose(&self) -> &str { &self.0 }
}

impl fmt::Debug for Secret {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(
			if self.0.is_empty() {
				"[empty]"
			} else {
				"[hidden]"
			}
		)
	}
}

#[derive(Clone, Debug, Bpaf)]
#[bpaf(options, version)]
pub struct Args {
	#[bpaf(
		long("discord-token-1"),
		env("DISCORD_TOKEN_1"),
		argument::<String>("TOKEN"),
		map(Secret),
		fallback(Secret::default())
	)]
	discord_token_1: Secret,
	#[bpaf(
		long("discord-token-2"),
		env("DISCORD_TOKEN_2"),
		argument::<String>("TOKEN"),
		map(Secret),
		fallback(Secret::default())
	)]
	discord_token_2: Secret,
	#[bpaf(
		long("discord-token-3"),
		env("DISCORD_TOKEN_3"),
		argument::<String>("TOKEN"),
		map(Secret),
		fallback(Secret::default())
	)]
	discord_token_3: Secret,
	#[bpaf(
		long("plus-api-url"),
		env("PLUS_API_URL"),
		argument("URL"),
		fallback(String::new())
	)]
	plus_api_url: String,
	#[bpaf(
		long("plus-api-token"),
		env("PLUS_API_TOKEN"),
		argument::<String>("TOKEN"),
		map(Secret),
		fallback(Secret::default())
	)]
	plus_api_token: Secret,
	#[bpaf(
		long("guild-id"),
		env("GUILD_ID"),
		argument("ID"),
		fallback(String::new())
	)]
	guild_id: String,
	#[bpaf(
		long("pointer-model-dir"),
		env("POINTER_MODEL_DIR"),
		argument("DIR"),
		fallback(PathBuf::new())
	)]
	pointer_model_dir: PathBuf
}

#[derive(Clone, Debug)]
pub struct Config {
	pub tokens: [Secret; 3],
	pub api_url: Url,
	pub api_token: Secret,
	pub guild_id: Id<GuildMarker>,
	pub pointer_model_dir: PathBuf
}

impl Config {
	pub fn from_args(args: Args) -> Result<Self, String> {
		let tokens = [
			args.discord_token_1,
			args.discord_token_2,
			args.discord_token_3
		];
		for (index, token) in tokens.iter().enumerate() {
			if token.expose().trim().is_empty() {
				let slot = index + 1;
				return Err(format!(
					"DISCORD_TOKEN_{slot} is empty. Set the bot token for Polyfrost \
					 Support {slot} before starting."
				));
			}
		}
		if args.plus_api_url.trim().is_empty() {
			return Err(
				"PLUS_API_URL is empty. Set the plus-backend base URL.".to_owned()
			);
		}
		let api_url = Url::parse(args.plus_api_url.trim())
			.map_err(|error| format!("PLUS_API_URL isn't a valid URL: {error}"))?;
		if !matches!(api_url.scheme(), "http" | "https") {
			return Err("PLUS_API_URL must start with http:// or https://".to_owned());
		}
		if args.plus_api_token.expose().trim().is_empty() {
			return Err("PLUS_API_TOKEN is empty. Set an API token with the \
			            support_bridge scope."
				.to_owned());
		}
		let guild_id = args
			.guild_id
			.trim()
			.parse::<NonZeroU64>()
			.map(Id::from)
			.map_err(|_| "GUILD_ID must be the Polyfrost server's ID.".to_owned())?;
		if args.pointer_model_dir.as_os_str().is_empty() {
			return Err("POINTER_MODEL_DIR is empty. Point it at the folder with \
			            model.onnx, tokenizer.json and metrics.json."
				.to_owned());
		}
		Ok(Self {
			tokens,
			api_url,
			api_token: args.plus_api_token,
			guild_id,
			pointer_model_dir: args.pointer_model_dir
		})
	}
}
