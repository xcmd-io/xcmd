//! Passwords in the OS credential store (Windows Credential Manager, the
//! macOS keychain, Secret Service), never in files.

use xcmd_protocol::{code, Choice};
use zeroize::Zeroizing;

use crate::{Failure, Job, Result};

/// One saved secret: `service` is the plugin's (`xcmd.sftp`), `account`
/// what it is for (`user@host:22`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Secret {
    pub service: String,
    pub account: String,
}

impl Secret {
    pub fn new(service: impl Into<String>, account: impl Into<String>) -> Self {
        Self { service: service.into(), account: account.into() }
    }

    fn entry(&self) -> Result<keyring::Entry> {
        keyring::Entry::new(&self.service, &self.account).map_err(|error| credential_error("Cannot access the OS credential store", error))
    }

    /// The saved password, if any.
    pub async fn get(&self) -> Result<Option<Zeroizing<String>>> {
        let me = self.clone();
        blocking(move || match me.entry()?.get_password() {
            Ok(password) => Ok(Some(Zeroizing::new(password))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(credential_error("Cannot read the password from the OS credential store", error)),
        })
        .await
    }

    pub async fn set(&self, password: &str) -> Result<()> {
        let me = self.clone();
        let password = Zeroizing::new(password.to_owned());
        blocking(move || {
            me.entry()?
                .set_password(&password)
                .map_err(|error| credential_error("Signed in, but the OS credential store could not save the password", error))
        })
        .await
    }

    /// Saves a password that just worked; if the store refuses, asks
    /// whether to go on without saving it.
    pub async fn set_or_confirm(&self, password: &str, job: &mut Job) -> Result<()> {
        if let Err(error) = self.set(password).await {
            let answer = job
                .form(
                    "Password could not be saved",
                    format!(
                        "{}\n{}\n\nContinue without saving the password? You may be asked for it again when reconnecting. No password will be written to a file.",
                        self.account, error.message,
                    ),
                    Vec::new(),
                    vec![Choice::new("continue", "Continue without saving")],
                )
                .await?;
            if answer.choice != "continue" {
                return Err(Failure::new(code::CANCELLED, "Cancelled"));
            }
        }
        Ok(())
    }

    pub async fn forget(&self) -> Result<()> {
        let me = self.clone();
        blocking(move || match me.entry()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(credential_error("Cannot remove the password from the OS credential store", error)),
        })
        .await
    }
}

fn credential_error(message: &str, error: keyring::Error) -> Failure {
    let message = message.to_owned();
    #[cfg(windows)]
    let message = match &error {
        keyring::Error::NoStorageAccess(source) | keyring::Error::PlatformFailure(source) => {
            match source.downcast_ref::<keyring::windows::Error>() {
                Some(error) => format!("{message} (Windows error {})", error.0),
                None => message,
            }
        }
        _ => message,
    };
    #[cfg(not(windows))]
    let _ = error;
    Failure::new("credentials", message)
}

/// Secret Service's synchronous API must not run on a Tokio worker.
async fn blocking<T: Send + 'static>(operation: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(operation).await.map_err(|_| Failure::new("credentials", "OS credential store task failed"))?
}
