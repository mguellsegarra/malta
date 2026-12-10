use std::fs::File;
use std::io::{BufReader, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use matrix_sdk::Client;
use matrix_sdk::authentication::matrix::MatrixSession;
use matrix_sdk::config::RequestConfig;
use matrix_sdk::encryption::{BackupDownloadStrategy, EncryptionSettings};
use serde::{Deserialize, Serialize};
use tempfile::{NamedTempFile, TempDir};
use url::Url;

const SESSION: &str = "matrix-session.json";

#[derive(Deserialize, Serialize)]
struct SavedSession {
    homeserver: Url,
    store: String,
    session: MatrixSession,
}

pub struct Login {
    saved: SavedSession,
    store: TempDir,
}

impl Login {
    pub async fn start(
        homeserver: &Url,
        dir: &Path,
        password: Option<(&str, &str)>,
    ) -> Result<Self> {
        ensure!(
            !dir.join(SESSION).try_exists()?,
            "this data directory already has a Matrix device session"
        );
        let store = tempfile::Builder::new().prefix("matrix-").tempdir_in(dir)?;
        let client = client(homeserver, store.path()).await?;
        let auth = client.matrix_auth();
        if let Some((user, password)) = password {
            auth.login_username(user, password)
                .initial_device_display_name("Malta")
                .await
                .context("sign in to Matrix with a password")?;
        } else {
            tokio::time::timeout(Duration::from_secs(300), async {
                auth.login_sso(|url| async move {
                    println!("Open this URL in a browser on this machine to sign in:\n{url}");
                    Ok(())
                })
                .initial_device_display_name("Malta")
                .await
            })
            .await
            .context("Matrix browser sign-in timed out")?
            .context("sign in to Matrix in a browser")?;
        }
        let session = auth.session().context("Matrix did not return a session")?;
        client
            .encryption()
            .wait_for_e2ee_initialization_tasks()
            .await;
        let saved = SavedSession {
            homeserver: homeserver.clone(),
            store: store
                .path()
                .file_name()
                .and_then(|name| name.to_str())
                .context("invalid Matrix store path")?
                .to_owned(),
            session,
        };
        Ok(Self { saved, store })
    }

    pub fn user(&self) -> &str {
        self.saved.session.meta.user_id.as_str()
    }

    pub fn save(self, dir: &Path) -> Result<()> {
        let mut file = NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut file, &self.saved)?;
        file.flush()?;
        file.as_file().sync_all()?;
        let _ = self.store.keep();
        file.persist_noclobber(dir.join(SESSION))
            .context("save Matrix device session")?;
        #[cfg(unix)]
        File::open(dir)?.sync_all()?;
        println!(
            "Signed in to Matrix as {} (Malta device {}).",
            self.saved.session.meta.user_id, self.saved.session.meta.device_id
        );
        Ok(())
    }
}

pub async fn restore(homeserver: &Url, dir: &Path) -> Result<Option<Client>> {
    let file = match File::open(dir.join(SESSION)) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let saved: SavedSession =
        serde_json::from_reader(BufReader::new(file)).context("read Matrix device session")?;
    ensure!(
        saved.homeserver.as_str().trim_end_matches('/')
            == homeserver.as_str().trim_end_matches('/'),
        "the Matrix device session belongs to a different homeserver"
    );
    ensure!(
        saved.store.strip_prefix("matrix-").is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
        }),
        "invalid Matrix store path in the saved device session"
    );
    let store = dir.join(&saved.store);
    ensure!(
        store.join("matrix-sdk-crypto.sqlite3").is_file(),
        "the Matrix encryption store is missing"
    );
    let client = client(homeserver, &store).await?;
    client
        .matrix_auth()
        .restore_session(saved.session, Default::default())
        .await?;
    Ok(Some(client))
}

async fn client(homeserver: &Url, store: &Path) -> Result<Client> {
    Ok(Client::builder()
        .homeserver_url(homeserver.clone())
        .sqlite_store(store, None)
        .request_config(RequestConfig::short_retry().timeout(Duration::from_secs(30)))
        .with_encryption_settings(EncryptionSettings {
            backup_download_strategy: BackupDownloadStrategy::AfterDecryptionFailure,
            ..Default::default()
        })
        .build()
        .await?)
}
