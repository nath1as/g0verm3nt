#![forbid(unsafe_code)]
#![warn(clippy::all)]

//! CLI entrypoint for `agd-gateway`.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use clap::Parser;

use agd_gateway::auth::TokenVerifier;
use agd_gateway::openai_proxy::UpstreamOpenAiConfig;
use agd_gateway::protocol_proxies::UpstreamAnthropicConfig;
use agd_gateway::server::{GatewayConfig, run_gateway};
use zeroize::Zeroizing;

#[derive(Debug, Parser)]
#[command(name = "agd-gateway", about = "Multi-tenant hosted gateway for agathodaemon")]
struct Cli {
    #[arg(long, default_value = "127.0.0.1:8090")]
    listen: SocketAddr,
    #[arg(long, default_value = "./data")]
    data_dir: PathBuf,
    #[arg(long, default_value = "/run/agd")]
    uds_dir: PathBuf,
    #[arg(long)]
    ed25519_pub_b64: Option<String>,
    #[arg(long, default_value = "default")]
    kid: String,
    #[arg(long)]
    api_keys_file: Option<PathBuf>,
    #[arg(long)]
    conceptd_url: Option<String>,
    #[arg(long, default_value_t = false)]
    allow_loopback_conceptd: bool,
    #[arg(long)]
    github_webhook_secret: Option<String>,
    #[arg(long)]
    shared_pool_dir: Option<PathBuf>,
    #[arg(long, default_value_t = false)]
    seed_public_scopes: bool,
    #[arg(long)]
    upstream_openai_url: Option<String>,
    #[arg(long)]
    upstream_openai_responses_url: Option<String>,
    #[arg(long)]
    upstream_api_key_env: Option<String>,
    #[arg(long, default_value = "qwen4-35b-a3b")]
    upstream_model: String,
    #[arg(long)]
    upstream_fast_model: Option<String>,
    #[arg(long)]
    upstream_anthropic_url: Option<String>,
    #[arg(long)]
    upstream_anthropic_fast_model: Option<String>,
    #[arg(long)]
    upstream_anthropic_api_key_env: Option<String>,
    #[arg(long, default_value = "2023-06-01")]
    upstream_anthropic_version: String,
    #[arg(long, default_value_t = false)]
    allow_loopback_upstream: bool,
}

fn load_api_keys(path: &Path, verifier: &mut TokenVerifier) -> Result<(), String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read api-keys-file '{}': {e}", path.display()))?;
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((tenant_id, key)) = trimmed.split_once(':') else {
            return Err(format!(
                "invalid api-keys-file line {}: expected '<tenant_id>:<key>'",
                idx + 1
            ));
        };
        verifier.add_api_key(key.trim(), tenant_id.trim());
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let mut verifier = TokenVerifier::new();

    if let Some(pub_b64) = cli.ed25519_pub_b64.as_deref() {
        let bytes = STANDARD
            .decode(pub_b64.trim())
            .expect("invalid base64 in --ed25519-pub-b64");
        verifier
            .add_pinned_key(cli.kid, bytes)
            .expect("invalid Ed25519 public key length");
    }

    if let Some(keys_path) = cli.api_keys_file.as_deref() {
        load_api_keys(keys_path, &mut verifier).expect("failed to load --api-keys-file");
    }

    let upstream_api_key = cli
        .upstream_api_key_env
        .as_deref()
        .and_then(|env_name| std::env::var(env_name).ok())
        .filter(|v| !v.is_empty())
        .map(Zeroizing::new);

    if cli.seed_public_scopes
        && let Some(pool_dir) = cli.shared_pool_dir.as_deref()
    {
        let mut curator = agd_aex::SharedPoolCurator::open_local(pool_dir)
            .expect("failed to open --shared-pool-dir for seeding");
        let n = curator
            .seed_builtin_public_scopes()
            .expect("failed to seed built-in public scopes");
        eprintln!("seeded {n} public scopes into {}", pool_dir.display());
    }

    let upstream_anthropic_api_key = cli
        .upstream_anthropic_api_key_env
        .as_deref()
        .and_then(|env_name| std::env::var(env_name).ok())
        .filter(|v| !v.is_empty())
        .map(Zeroizing::new);

    let config = GatewayConfig {
        listen_addr: cli.listen,
        data_dir: cli.data_dir,
        uds_dir: cli.uds_dir,
        conceptd_url: cli.conceptd_url,
        allow_loopback_conceptd: cli.allow_loopback_conceptd,
        github_webhook_secret: cli.github_webhook_secret.map(|s| s.into_bytes()),
        shared_pool_dir: cli.shared_pool_dir,
        upstream_openai: UpstreamOpenAiConfig {
            endpoint_url: cli.upstream_openai_url,
            responses_endpoint_url: cli.upstream_openai_responses_url,
            api_key: upstream_api_key,
            default_model: cli.upstream_model,
            fast_model: cli.upstream_fast_model,
            allow_loopback: cli.allow_loopback_upstream,
            ..UpstreamOpenAiConfig::default()
        },
        upstream_anthropic: UpstreamAnthropicConfig {
            endpoint_url: cli.upstream_anthropic_url,
            fast_model: cli.upstream_anthropic_fast_model,
            api_key: upstream_anthropic_api_key,
            anthropic_version: cli.upstream_anthropic_version,
            allow_loopback: cli.allow_loopback_upstream,
            ..UpstreamAnthropicConfig::default()
        },
        ..GatewayConfig::default()
    };

    if let Err(err) = run_gateway(config, verifier).await {
        eprintln!("agd-gateway error: {err}");
        std::process::exit(1);
    }
}
