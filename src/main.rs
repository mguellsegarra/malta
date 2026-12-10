#![recursion_limit = "512"]

mod bridge;
mod delta;
mod matrix;
mod matrix_session;
mod matrix_verification;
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
        "Usage: malta [--daemon | --matrix-login | --matrix-recover] [CONFIG.toml]\n\nRun --matrix-login once to create a Matrix device, then start Malta normally.\nUse --matrix-recover with MALTA_MATRIX_RECOVERY_KEY to recover that device’s Matrix keys."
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
    let mut mode = None;
    for arg in env::args_os().skip(1) {
        match arg.to_str() {
            Some("--help" | "-h") => {
                usage();
                return Ok(());
            }
            Some(flag @ ("--daemon" | "--matrix-login" | "--matrix-recover")) => {
                ensure!(
                    mode.replace(flag.to_owned()).is_none(),
                    "choose one operating mode"
                );
            }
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

    let dir = base.join(config.data_dir);
    private_dir(&dir)?;
    let dir = dir.canonicalize()?;
    let lock = Store::lock(&dir)?;
    matrix::init_tls();
    let server = homeserver.as_str().trim_end_matches('/');
    if mode.as_deref() == Some("--matrix-login") {
        let user = env::var("MALTA_MATRIX_USER").ok();
        let password = env::var("MALTA_MATRIX_PASSWORD").ok();
        ensure!(
            user.is_some() == password.is_some(),
            "set both MALTA_MATRIX_USER and MALTA_MATRIX_PASSWORD for password login"
        );
        let login = matrix_session::Login::start(
            homeserver,
            &dir,
            user.as_deref().zip(password.as_deref()),
        )
        .await?;
        let _store = Store::open(&dir, server, login.user(), relay, lock)?;
        return login.save(&dir);
    }
    let device = matrix_session::restore(homeserver, &dir).await?;
    if mode.as_deref() == Some("--matrix-recover") {
        let client = device.context("run --matrix-login to create a Matrix device first")?;
        let key = env::var("MALTA_MATRIX_RECOVERY_KEY").context("set MALTA_MATRIX_RECOVERY_KEY")?;
        client
            .encryption()
            .wait_for_e2ee_initialization_tasks()
            .await;
        client
            .encryption()
            .recovery()
            .recover(key.trim())
            .await
            .context("recover the Matrix device using your recovery key")?;
        println!("Recovered Matrix encryption keys for Malta.");
        return Ok(());
    }
    let token = match &device {
        Some(client) => client.access_token().context("the saved Matrix session has no access token")?,
        None => env::var("MALTA_MATRIX_TOKEN").context("run --matrix-login to create a Matrix device or set MALTA_MATRIX_TOKEN for unencrypted rooms")?,
    };
    ensure!(!token.trim().is_empty(), "the Matrix access token is empty");
    let matrix = Matrix::connect(homeserver.clone(), token, device)
        .await
        .context("authenticate to Matrix")?;
    let store = Store::open(&dir, server, &matrix.user, relay, lock)?;
    let program = if config.delta_rpc.components().count() > 1 {
        base.join(config.delta_rpc)
    } else {
        config.delta_rpc
    };
    let delta = Delta::spawn(&program, &dir.join("delta"))?;
    Bridge::new(matrix, delta, store, dir)
        .run(mode.as_deref() != Some("--daemon"))
        .await
}
