mod bridge;
mod delta;
mod matrix;
mod state;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use reqwest::Url;
use serde::Deserialize;

use bridge::Bridge;
use delta::Delta;
use matrix::Matrix;
use state::Store;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    matrix_homeserver: Url,
    chatmail_domain: String,
    #[serde(default = "data_dir")]
    data_dir: PathBuf,
    #[serde(default = "rpc_program")]
    delta_rpc: PathBuf,
}

fn data_dir() -> PathBuf {
    PathBuf::from("malta-data")
}

fn rpc_program() -> PathBuf {
    PathBuf::from("deltachat-rpc-server")
}

fn usage() {
    println!(
        "Usage: malta [--daemon] [CONFIG.toml]\n\nDefaults to an interactive console and malta.toml. Set MALTA_MATRIX_TOKEN to a Matrix access token."
    );
}

fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .with_context(|| format!("create {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            fs::metadata(path)?.permissions().mode() & 0o077 == 0,
            "{} must be private (chmod 700)",
            path.display()
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("malta: {err:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let mut path = None;
    let mut interactive = true;
    for arg in env::args_os().skip(1) {
        match arg.to_str() {
            Some("--help" | "-h") => {
                usage();
                return Ok(());
            }
            Some("--daemon") => interactive = false,
            Some(flag) if flag.starts_with('-') => anyhow::bail!("unknown option {flag}"),
            _ => {
                ensure!(path.is_none(), "expected a single configuration file path");
                path = Some(PathBuf::from(arg));
            }
        }
    }
    let path = path.unwrap_or_else(|| PathBuf::from("malta.toml"));
    let path = path
        .canonicalize()
        .with_context(|| format!("find {}", path.display()))?;
    let base = path.parent().context("configuration path has no parent")?;
    let config: Config =
        toml::from_str(&fs::read_to_string(&path)?).context("read Malta configuration")?;

    let homeserver = &config.matrix_homeserver;
    ensure!(
        homeserver.scheme() == "https"
            || (homeserver.scheme() == "http"
                && matches!(
                    homeserver.host_str(),
                    Some("localhost" | "127.0.0.1" | "[::1]")
                )),
        "matrix_homeserver must use HTTPS or loopback HTTP"
    );
    ensure!(
        homeserver.host_str().is_some()
            && homeserver.username().is_empty()
            && homeserver.password().is_none()
            && homeserver.query().is_none()
            && homeserver.fragment().is_none(),
        "matrix_homeserver must be a URL without credentials, query, or fragment"
    );
    let relay = &config.chatmail_domain;
    ensure!(
        relay.contains('.')
            && relay.split('.').all(|label| {
                !label.is_empty()
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            }),
        "chatmail_domain must be a Chatmail relay hostname"
    );

    let token = env::var("MALTA_MATRIX_TOKEN").context("set MALTA_MATRIX_TOKEN")?;
    ensure!(!token.trim().is_empty(), "MALTA_MATRIX_TOKEN is empty");
    let dir = base.join(config.data_dir);
    private_dir(&dir)?;
    let dir = dir.canonicalize()?;
    let matrix = Matrix::connect(homeserver.clone(), token)
        .await
        .context("authenticate to Matrix")?;
    let store = Store::open(
        &dir,
        homeserver.as_str().trim_end_matches('/'),
        &matrix.user,
        relay,
    )?;
    let program = if config.delta_rpc.components().count() > 1 {
        base.join(config.delta_rpc)
    } else {
        config.delta_rpc
    };
    let delta = Delta::spawn(&program, &dir.join("delta"))?;
    Bridge::new(matrix, delta, store, dir)
        .run(interactive)
        .await
}
