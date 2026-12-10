use anyhow::{Context, Result, ensure};
use matrix_sdk::Client;
use matrix_sdk::encryption::verification::{
    SasState, SasVerification, Verification, VerificationRequest, VerificationRequestState,
};
use matrix_sdk::ruma::events::key::verification::{
    VerificationMethod, request::ToDeviceKeyVerificationRequestEvent,
};
use tokio::sync::watch;

pub struct VerificationConsole {
    client: Client,
    requests: watch::Receiver<Option<ToDeviceKeyVerificationRequestEvent>>,
    active: Option<VerificationRequest>,
    shown: Option<String>,
}

impl VerificationConsole {
    pub fn watch(client: &Client) -> Self {
        let (sender, requests) = watch::channel(None);
        client.add_event_handler(
            move |event: ToDeviceKeyVerificationRequestEvent, client: Client| {
                if client.user_id() == Some(event.sender.as_ref())
                    && client.device_id() != Some(event.content.from_device.as_ref())
                    && event.content.methods.contains(&VerificationMethod::SasV1)
                {
                    let _ = sender.send(Some(event));
                }
                std::future::ready(())
            },
        );
        Self {
            client: client.clone(),
            requests,
            active: None,
            shown: None,
        }
    }

    pub async fn update(&mut self) -> Result<Option<String>> {
        let Some(request) = &self.active else {
            if self.requests.has_changed().unwrap_or(false)
                && let Some(request) = self.pending().await
                && let VerificationRequestState::Requested {
                    other_device_data, ..
                } = request.state()
            {
                let id: String = other_device_data
                    .device_id()
                    .as_str()
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect();
                return Ok(Some(format!(
                    "Matrix device {id} requested verification. Type /verify to accept."
                )));
            }
            return Ok(None);
        };
        match request.state() {
            VerificationRequestState::Ready { .. } => {
                request.start_sas().await?;
            }
            VerificationRequestState::Transitioned {
                verification: Verification::SasV1(sas),
            } => match sas.state() {
                SasState::Started { .. } if !sas.we_started() => sas.accept().await?,
                SasState::KeysExchanged { .. } => {
                    let symbols = comparison(&sas)
                        .context("the Matrix device did not provide verification symbols")?;
                    if self.shown.as_ref() != Some(&symbols) {
                        let prompt = format!(
                            "Compare with Element\n{symbols}\nIf they match, confirm in Element and type /verify yes here. Otherwise type /verify no."
                        );
                        self.shown = Some(symbols);
                        return Ok(Some(prompt));
                    }
                }
                _ => {}
            },
            VerificationRequestState::Done => {
                self.active = None;
                return Ok(Some("Matrix device verification complete.".to_owned()));
            }
            VerificationRequestState::Cancelled(_) => {
                self.active = None;
                return Ok(Some(
                    "Matrix verification cancelled. Start a new request in Element to try again."
                        .to_owned(),
                ));
            }
            _ => {}
        }
        Ok(None)
    }

    pub async fn command(&mut self, command: &str) -> Result<&'static str> {
        match command {
            "verify" => {
                ensure!(
                    self.active.is_none(),
                    "Matrix verification is already in progress"
                );
                let request = self
                    .pending()
                    .await
                    .filter(|request| {
                        matches!(request.state(), VerificationRequestState::Requested { .. })
                    })
                    .context(
                        "start verification of Malta in Element and wait for the request here",
                    )?;
                self.shown = None;
                self.active = Some(request.clone());
                request
                    .accept_with_methods(vec![VerificationMethod::SasV1])
                    .await?;
                Ok("Matrix verification accepted. Wait for the comparison symbols.")
            }
            "verify yes" => {
                let sas = self
                    .sas()
                    .context("wait for the Matrix verification symbols")?;
                ensure!(
                    matches!(sas.state(), SasState::KeysExchanged { .. })
                        && comparison(&sas)
                            .is_some_and(|symbols| self.shown.as_ref() == Some(&symbols)),
                    "wait for the verification symbols before confirming"
                );
                sas.confirm().await?;
                Ok("Confirmed. Complete the comparison in Element.")
            }
            "verify no" | "verify cancel" => {
                let request = self
                    .active
                    .as_ref()
                    .context("no Matrix verification in progress")?;
                if command == "verify no"
                    && let Some(sas) = self.sas()
                {
                    sas.mismatch().await?;
                } else {
                    request.cancel().await?;
                }
                self.active = None;
                Ok("Matrix verification cancelled.")
            }
            _ => Ok("Use /verify, /verify yes, /verify no, or /verify cancel."),
        }
    }

    async fn pending(&mut self) -> Option<VerificationRequest> {
        let event = self.requests.borrow_and_update().clone()?;
        self.client
            .encryption()
            .get_verification_request(&event.sender, &event.content.transaction_id)
            .await
    }

    fn sas(&self) -> Option<SasVerification> {
        match self.active.as_ref()?.state() {
            VerificationRequestState::Transitioned {
                verification: Verification::SasV1(sas),
            } => Some(sas),
            _ => None,
        }
    }
}

fn comparison(sas: &SasVerification) -> Option<String> {
    if let Some(emojis) = sas.emoji() {
        return Some(
            emojis
                .iter()
                .map(|emoji| format!("{} {}", emoji.symbol, emoji.description))
                .collect::<Vec<_>>()
                .join(" · "),
        );
    }
    sas.decimals()
        .map(|(first, second, third)| format!("{first}  {second}  {third}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{matrix, matrix_session};
    use matrix_sdk::config::SyncSettings;
    use matrix_sdk::ruma::api::client::uiaa::{
        AuthData, MatrixUserIdentifier, Password, UserIdentifier,
    };
    use std::time::Duration;
    use url::Url;

    #[tokio::test]
    #[ignore = "requires a test homeserver with the bridge account"]
    async fn matrix_device_verification_round_trip() -> Result<()> {
        matrix::init_tls();
        let server = Url::parse(&std::env::var("MALTA_TEST_HOMESERVER")?)?;
        let element_dir = tempfile::tempdir()?;
        let malta_dir = tempfile::tempdir()?;
        for dir in [&element_dir, &malta_dir] {
            matrix_session::Login::start(&server, dir.path(), Some(("bridge", "malta-test")))
                .await?
                .save(dir.path())?;
        }
        let element = matrix_session::restore(&server, element_dir.path())
            .await?
            .context("Element session missing")?;
        let malta = matrix_session::restore(&server, malta_dir.path())
            .await?
            .context("Malta session missing")?;
        let mut console = VerificationConsole::watch(&malta);
        let sync = || SyncSettings::new().timeout(Duration::ZERO);
        element.sync_once(sync()).await?;
        malta.sync_once(sync()).await?;
        let encryption = element.encryption();
        if let Err(err) = encryption.bootstrap_cross_signing(None).await {
            let session = err
                .as_uiaa_response()
                .context("cross-signing login challenge missing")?
                .session
                .clone();
            let mut password = Password::new(
                UserIdentifier::Matrix(MatrixUserIdentifier::new("bridge".into())),
                "malta-test".into(),
            );
            password.session = session;
            encryption
                .bootstrap_cross_signing(Some(AuthData::Password(password)))
                .await?;
        }
        let user = element.user_id().context("Matrix user missing")?;
        encryption.request_user_identity(user).await?;
        let request = encryption
            .get_device(user, malta.device_id().context("Malta device missing")?)
            .await?
            .context("Element could not find the Malta device")?
            .request_verification_with_methods(vec![VerificationMethod::SasV1])
            .await?;

        malta.sync_once(sync()).await?;
        assert!(
            console
                .update()
                .await?
                .context("verification prompt missing")?
                .contains("/verify")
        );
        assert!(console.command("verify yes").await.is_err());
        console.command("verify").await?;
        console.update().await?;
        element.sync_once(sync()).await?;
        let VerificationRequestState::Transitioned {
            verification: Verification::SasV1(element_sas),
        } = request.state()
        else {
            anyhow::bail!("Element did not receive the SAS start");
        };
        element_sas.accept().await?;
        let mut prompt = None;
        for _ in 0..6 {
            malta.sync_once(sync()).await?;
            element.sync_once(sync()).await?;
            if let Some(message) = console.update().await? {
                prompt = Some(message);
                break;
            }
        }
        let symbols = comparison(&element_sas).context("Element verification symbols missing")?;
        assert!(
            prompt
                .context("Malta verification symbols missing")?
                .contains(&symbols)
        );
        console.command("verify yes").await?;
        element_sas.confirm().await?;
        let mut completed = false;
        for _ in 0..20 {
            element.sync_once(sync()).await?;
            malta.sync_once(sync()).await?;
            if console.update().await?.as_deref() == Some("Matrix device verification complete.") {
                completed = true;
            }
            if completed && request.is_done() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        ensure!(
            request.is_done(),
            "Element verification state: {:?}",
            request.state()
        );
        ensure!(
            completed,
            "Malta verification state: {:?}",
            console.active.as_ref().map(VerificationRequest::state)
        );
        malta.encryption().request_user_identity(user).await?;
        assert!(
            malta
                .encryption()
                .get_own_device()
                .await?
                .context("Malta device missing")?
                .is_verified()
        );
        Ok(())
    }
}
