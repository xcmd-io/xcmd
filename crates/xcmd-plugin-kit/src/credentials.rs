//! Passwords in the OS credential store (Windows Credential Manager, the
//! macOS keychain, Secret Service); with portable xcmd
//! (`XCMD_SECRETS=file`), in its folder, encrypted under its master
//! password (see `xcmd_core::secrets`), whose key xcmd gives on `unlock`.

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

/// Opens the OS credential store, unless one is (or a test set its own).
fn open() -> keyring_core::Result<()> {
    if keyring_core::get_default_store().is_none() {
        #[cfg(windows)]
        keyring_core::set_default_store(windows_native_keyring_store::Store::new()?);
        #[cfg(target_vendor = "apple")]
        keyring_core::set_default_store(apple_native_keyring_store::keychain::Store::new()?);
        #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
        keyring_core::set_default_store(zbus_secret_service_keyring_store::Store::new()?);
    }
    Ok(())
}

impl Secret {
    pub fn new(service: impl Into<String>, account: impl Into<String>) -> Self {
        Self { service: service.into(), account: account.into() }
    }

    fn entry(&self) -> Result<keyring_core::Entry> {
        open().and_then(|()| keyring_core::Entry::new(&self.service, &self.account)).map_err(|error| credential_error("Cannot access the OS credential store", error))
    }

    /// The saved password, if any. In files, the key is asked for only if
    /// there is one; without it (cancelled), there is none.
    pub async fn get(&self, job: &mut Job) -> Result<Option<Zeroizing<String>>> {
        if let Some(dir) = xcmd_core::secrets::store_dir() {
            let (package, name) = xcmd_core::secrets::entry_name(&self.service, &self.account);
            if !xcmd_core::secrets::has(&dir, &package, &name) {
                return Ok(None);
            }
            let Some(key) = job.unlock().await? else { return Ok(None) };
            return xcmd_core::secrets::get(&dir, &key, &package, &name)
                .map_err(|e| Failure::new("credentials", format!("Cannot read the saved password: {e}")));
        }
        let me = self.clone();
        blocking(move || match me.entry()?.get_password() {
            Ok(password) => Ok(Some(Zeroizing::new(password))),
            Err(keyring_core::Error::NoEntry) => Ok(None),
            Err(error) => Err(credential_error("Cannot read the password from the OS credential store", error)),
        })
        .await
    }

    /// Saves `password`. In files: not when passwords aren't saved there,
    /// or the key isn't given (then it simply isn't saved).
    pub async fn set(&self, password: &str, job: &mut Job) -> Result<()> {
        self.set_or(password, "Signed in, but the OS credential store could not save the password", job).await
    }

    /// [`Secret::set`]; `refused` says what the OS credential store failed
    /// to do, for secrets other than an account's password.
    pub async fn set_or(&self, password: &str, refused: &'static str, job: &mut Job) -> Result<()> {
        if let Some(dir) = xcmd_core::secrets::store_dir() {
            if xcmd_core::secrets::state(&dir) == xcmd_core::secrets::State::Off {
                return Ok(());
            }
            let Some(key) = job.unlock().await? else { return Ok(()) };
            let (package, name) = xcmd_core::secrets::entry_name(&self.service, &self.account);
            return xcmd_core::secrets::set(&dir, &key, &package, &name, password)
                .map_err(|e| Failure::new("credentials", format!("Signed in, but the password could not be saved: {e}")));
        }
        let me = self.clone();
        let password = Zeroizing::new(password.to_owned());
        blocking(move || {
            me.entry()?.set_password(&password).map_err(|error| credential_error(refused, error))
        })
        .await
    }

    /// Saves `password` where that needs no question: in the OS credential
    /// store, not in portable xcmd's files (which need the master password).
    /// For a secret the service replaced by itself (a rotated token).
    pub async fn set_quietly(&self, password: &str) -> Result<()> {
        if xcmd_core::secrets::store_dir().is_some() {
            return Ok(());
        }
        let me = self.clone();
        let password = Zeroizing::new(password.to_owned());
        blocking(move || me.entry()?.set_password(&password).map_err(|error| credential_error("The OS credential store could not save the token", error))).await
    }

    /// Saves a password that just worked; if the store refuses, asks
    /// whether to go on without saving it.
    pub async fn set_or_confirm(&self, password: &str, job: &mut Job) -> Result<()> {
        if let Err(error) = self.set(password, job).await {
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
        if let Some(dir) = xcmd_core::secrets::store_dir() {
            let (package, name) = xcmd_core::secrets::entry_name(&self.service, &self.account);
            return xcmd_core::secrets::delete(&dir, &package, &name)
                .map_err(|e| Failure::new("credentials", format!("Cannot remove the saved password: {e}")));
        }
        let me = self.clone();
        blocking(move || match me.entry()?.delete_credential() {
            Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(error) => Err(credential_error("Cannot remove the password from the OS credential store", error)),
        })
        .await
    }
}

fn credential_error(message: &str, error: keyring_core::Error) -> Failure {
    let message = message.to_owned();
    #[cfg(windows)]
    let message = match &error {
        // (It says which Windows error.)
        keyring_core::Error::NoStorageAccess(source) | keyring_core::Error::PlatformFailure(source) => format!("{message} ({source})"),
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

#[cfg(test)]
mod tests {
    use super::*;

    /// In files (portable): in a process and folder of its own.
    #[test]
    fn passwords_in_files_are_saved_read_and_forgotten_with_the_key_xcmd_gives() {
        const CHILD: &str = "XCMD_TEST_KIT_SECRETS_CHILD";
        let Some(data) = std::env::var_os(CHILD).map(std::path::PathBuf::from) else {
            let data = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "credentials::tests::passwords_in_files_are_saved_read_and_forgotten_with_the_key_xcmd_gives", "--nocapture"])
                .env(CHILD, data.path())
                .env(xcmd_core::config::CONFIG_DIR_VAR, data.path())
                .env(xcmd_core::secrets::SECRETS_VAR, "file")
                .output()
                .unwrap();
            assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            return;
        };
        let dir = data.join("secrets");
        let key = xcmd_core::secrets::create(&dir, "master").unwrap();
        let _sink = crate::capture();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let secret = Secret::new("xcmd.demo", "me@host");
            let (mut job, handle) = Job::detached(1);
            // None saved: not even asked for the key.
            assert!(secret.get(&mut job).await.unwrap().is_none());
            handle.unlock_answer(1, Some(&key));
            secret.set("s3cret", &mut job).await.unwrap();
            handle.unlock_answer(2, Some(&key));
            assert_eq!(secret.get(&mut job).await.unwrap().as_deref().map(String::as_str), Some("s3cret"));
            // Not given (cancelled): none, so the plugin asks.
            handle.unlock_answer(3, None);
            assert!(secret.get(&mut job).await.unwrap().is_none());
            secret.forget().await.unwrap();
            assert!(secret.get(&mut job).await.unwrap().is_none(), "forgotten without the key");
        });
    }
}
