//! Logging in, as `ssh` does: the SSH agent's keys and key files first,
//! then a password and keyboard-interactive. Servers that want two methods
//! (`AuthenticationMethods publickey,password`) go through partial success.
//! The server's host key has been checked before anything here is sent.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use russh::client::{self, AuthResult, KeyboardInteractiveAuthResponse};
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey};
use russh::{MethodKind, MethodSet};
use zeroize::Zeroizing;

use xcmd_protocol::{code, Choice, FormField};

use super::{agent, network, Server, TIMEOUT};
use crate::credentials::Secret;
use crate::{Failure, Job, Result};

/// At most this many of the agent's keys are offered, so a full agent
/// doesn't use up the server's `MaxAuthTries`.
const MAX_AGENT_KEYS: usize = 5;
/// The keys tried, in this order, when the connection names none.
const DEFAULT_KEYS: [&str; 3] = ["id_ed25519", "id_ecdsa", "id_rsa"];

enum Step {
    Success,
    /// Accepted, but the server wants another method too.
    Partial(MethodSet),
    /// Not accepted; the next method may be tried.
    Failed,
}

fn step(result: AuthResult) -> Step {
    match result {
        AuthResult::Success => Step::Success,
        AuthResult::Failure {
            partial_success: true,
            remaining_methods,
        } => Step::Partial(remaining_methods),
        AuthResult::Failure { .. } => Step::Failed,
    }
}

pub async fn authenticate<H: client::Handler>(
    ssh: &mut client::Handle<H>,
    server: &Server,
    job: &mut Job,
) -> Result<()> {
    let mut methods = match network(ssh.authenticate_none(&server.username)).await? {
        AuthResult::Success => return Ok(()),
        AuthResult::Failure {
            remaining_methods, ..
        } => remaining_methods,
    };
    // What was tried, for the message when nothing works.
    let mut tried = Vec::new();
    let mut used = Vec::new();
    let mut pending_password = None;
    loop {
        job.check()?;
        let next = [
            MethodKind::PublicKey,
            MethodKind::Password,
            MethodKind::KeyboardInteractive,
        ]
        .into_iter()
        .find(|m| methods.contains(m) && !used.contains(m));
        let Some(method) = next else {
            return Err(failed(server, &tried, &methods));
        };
        used.push(method);
        let outcome = match method {
            MethodKind::PublicKey => publickey(ssh, server, job, &mut tried).await?,
            MethodKind::Password => {
                password(ssh, server, job, &mut pending_password, &mut tried).await?
            }
            _ => {
                keyboard_interactive(ssh, server, job, &mut pending_password, &mut tried)
                    .await?
            }
        };
        match outcome {
            Step::Success => {
                if let Some(password) = pending_password {
                    server.secret().set_or_confirm(&password, job).await?;
                }
                return Ok(());
            }
            Step::Partial(remaining) => methods = remaining,
            // A password or answers the server refused end it (as before):
            // asking again for another method would only repeat them.
            Step::Failed if method != MethodKind::PublicKey => {
                return Err(failed(server, &tried, &methods));
            }
            Step::Failed => {}
        }
    }
}

/// "Authentication failed", saying what was tried and what the server
/// would take.
fn failed(server: &Server, tried: &[String], methods: &MethodSet) -> Failure {
    let accepts = methods
        .iter()
        .map(<&str>::from)
        .collect::<Vec<_>>()
        .join(", ");
    if tried.is_empty() {
        return Failure::new(
            code::UNSUPPORTED,
            format!(
                "This server requires an authentication method xcmd doesn't support (it accepts: {}).",
                if accepts.is_empty() { "nothing" } else { &accepts }
            ),
        );
    }
    let mut message = format!(
        "{} authentication failed for {}.\nTried: {}.",
        server.service,
        server.account(),
        tried.join(", ")
    );
    if !accepts.is_empty() {
        message.push_str(&format!("\nThe server accepts: {accepts}."));
    }
    Failure::new(code::ACCESS_DENIED, message)
}

// ---------------------------------------------------------------- keys

/// Keys unlocked with a passphrase, for the life of the plugin, so that
/// reconnecting doesn't ask again. Keyed like their saved passphrase.
fn unlocked() -> &'static Mutex<HashMap<String, Arc<PrivateKey>>> {
    static KEYS: OnceLock<Mutex<HashMap<String, Arc<PrivateKey>>>> = OnceLock::new();
    KEYS.get_or_init(Default::default)
}

/// Tests: as after a restart.
pub fn forget_unlocked_keys() {
    unlocked().lock().unwrap().clear();
}

/// A private key file, read without its passphrase.
struct KeyFile {
    /// As shown to the user (`~/.ssh/id_ed25519`, or as configured).
    shown: String,
    text: Zeroizing<String>,
    /// Known when the file (or its `.pub`) shows it without the passphrase.
    public: Option<PublicKey>,
    /// Set if the key has no passphrase.
    key: Option<Arc<PrivateKey>>,
    /// Why it can't be used, if it can't.
    problem: Option<String>,
}

impl KeyFile {
    fn problem(shown: String, problem: impl Into<String>) -> Self {
        KeyFile {
            shown,
            text: Zeroizing::new(String::new()),
            public: None,
            key: None,
            problem: Some(problem.into()),
        }
    }

    fn read(path: &Path, shown: String) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(path) {
                if meta.permissions().mode() & 0o077 != 0 {
                    return Self::problem(
                        shown,
                        "others can read it; make it private with chmod 600",
                    );
                }
            }
        }
        let text = match std::fs::read_to_string(path) {
            Ok(text) => Zeroizing::new(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Self::problem(shown, "not found")
            }
            Err(error) => return Self::problem(shown, format!("can't be read: {error}")),
        };
        let mut file = KeyFile {
            shown,
            text,
            public: None,
            key: None,
            problem: None,
        };
        match russh::keys::decode_secret_key(&file.text, None) {
            Ok(key) => {
                file.public = Some(key.public_key().clone());
                file.key = Some(Arc::new(key));
            }
            Err(_) if is_encrypted(&file.text) => {
                file.public = readable_public_key(&file.text).or_else(|| {
                    let mut pub_path = path.as_os_str().to_owned();
                    pub_path.push(".pub");
                    russh::keys::load_public_key(PathBuf::from(pub_path)).ok()
                });
            }
            Err(error) => {
                let problem = if file.text.contains("PuTTY-User-Key-File-") {
                    format!("isn't a PuTTY key xcmd can read: {error}")
                } else {
                    format!("isn't a private key xcmd can read: {error}")
                };
                file.problem = Some(problem);
                file.text = Zeroizing::new(String::new());
            }
        }
        file
    }

    /// The name its passphrase is saved and its unlocked key kept under.
    fn id(&self, path: &Path) -> String {
        match &self.public {
            Some(public) => public.fingerprint(HashAlg::Sha256).to_string(),
            None => format!("path:{}", path.display()),
        }
    }
}

fn is_encrypted(text: &str) -> bool {
    let text = text.trim_start();
    if text.starts_with("PuTTY-User-Key-File-") {
        return text
            .lines()
            .find_map(|l| l.strip_prefix("Encryption:"))
            .is_some_and(|e| e.trim() != "none");
    }
    if text.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----") {
        return russh::keys::ssh_key::PrivateKey::from_openssh(text)
            .is_ok_and(|key| key.is_encrypted());
    }
    text.contains("ENCRYPTED")
}

/// The public half of a key whose private half is encrypted: OpenSSH and
/// PuTTY files keep it in the clear. (Old PEM files don't.)
fn readable_public_key(text: &str) -> Option<PublicKey> {
    let text = text.trim_start();
    if text.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----") {
        return russh::keys::ssh_key::PrivateKey::from_openssh(text)
            .ok()
            .map(|key| key.public_key().clone());
    }
    if text.starts_with("PuTTY-User-Key-File-") {
        let mut lines = text.lines();
        let count: usize = lines
            .find_map(|l| l.strip_prefix("Public-Lines:"))?
            .trim()
            .parse()
            .ok()?;
        let blob: String = lines.take(count).map(str::trim).collect();
        return russh::keys::parse_public_key_base64(&blob).ok();
    }
    None
}

pub(super) fn home() -> Option<PathBuf> {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// `~` is the home folder; a relative path is in `~/.ssh`.
fn resolve(file: &str) -> Option<PathBuf> {
    let file = file.trim();
    if file == "~" {
        return home();
    }
    if let Some(rest) = file.strip_prefix("~/").or_else(|| file.strip_prefix("~\\")) {
        return Some(home()?.join(rest));
    }
    let path = Path::new(file);
    if path.is_absolute() {
        Some(path.to_owned())
    } else {
        Some(home()?.join(".ssh").join(path))
    }
}

/// The key files to try: the configured one, or the usual ones that exist.
fn key_files(server: &Server) -> Vec<(PathBuf, KeyFile)> {
    if let Some(file) = &server.identity_file {
        return match resolve(file) {
            Some(path) => {
                let read = KeyFile::read(&path, file.clone());
                vec![(path, read)]
            }
            None => vec![(
                PathBuf::new(),
                KeyFile::problem(file.clone(), "the home folder isn't known"),
            )],
        };
    }
    let Some(ssh) = home().map(|h| h.join(".ssh")) else {
        return Vec::new();
    };
    DEFAULT_KEYS
        .into_iter()
        .map(|name| (ssh.join(name), name))
        .filter(|(path, _)| path.is_file())
        .map(|(path, name)| {
            let read = KeyFile::read(&path, format!("~/.ssh/{name}"));
            (path, read)
        })
        .collect()
}

fn same_key(a: &PublicKey, b: &PublicKey) -> bool {
    a.key_data() == b.key_data()
}

/// The hash RSA keys sign with: SHA-2 as the server says, SHA-256 if it
/// doesn't say. `None`: the server only takes SHA-1, which isn't used.
async fn rsa_hash<H: client::Handler>(ssh: &client::Handle<H>) -> Result<Option<HashAlg>> {
    Ok(match network(ssh.best_supported_rsa_hash()).await? {
        None => Some(HashAlg::Sha256),
        Some(hash) => hash,
    })
}

async fn publickey<H: client::Handler>(
    ssh: &mut client::Handle<H>,
    server: &Server,
    job: &mut Job,
    tried: &mut Vec<String>,
) -> Result<Step> {
    let user = server.username.as_str();
    let rsa = rsa_hash(ssh).await?;
    let files = key_files(server);
    // With a key named, only that key; the agent's copy of it if it has one.
    let only = server
        .identity_file
        .as_ref()
        .map(|_| files.first().and_then(|(_, f)| f.public.clone()));
    let mut offered: Vec<PublicKey> = Vec::new();

    let agent_wanted = server.agent && !matches!(only, Some(None));
    if agent_wanted {
        if let Some((mut agent, name)) = agent::connect(agent::path()?).await {
            let identities =
                tokio::time::timeout(agent::TIMEOUT, agent.request_identities()).await;
            if let Ok(Ok(identities)) = identities {
                let mut count = 0;
                let mut refusal = None;
                for identity in identities {
                    let key = identity.public_key().into_owned();
                    if let Some(Some(only)) = &only {
                        if !same_key(only, &key) {
                            continue;
                        }
                    }
                    let hash = if key.algorithm().is_rsa() {
                        match rsa {
                            Some(hash) => Some(hash),
                            None => continue,
                        }
                    } else {
                        None
                    };
                    if count == MAX_AGENT_KEYS {
                        break;
                    }
                    job.check()?;
                    count += 1;
                    offered.push(key.clone());
                    let result = tokio::time::timeout(
                        TIMEOUT,
                        ssh.authenticate_publickey_with(user, key, hash, &mut agent),
                    )
                    .await
                    .map_err(|_| Failure::new("connection", "SSH operation timed out"))?;
                    match result {
                        Ok(result) => match step(result) {
                            Step::Failed => {}
                            other => return Ok(other),
                        },
                        Err(russh::AgentAuthError::Send(error)) => {
                            return Err(Failure::new("connection", error.to_string()));
                        }
                        // The agent wouldn't sign (declined, locked): the
                        // next key, and the reason in the message.
                        Err(error) => refusal = Some(error.to_string()),
                    }
                }
                if count > 0 {
                    let keys = if count == 1 { "1 key".to_owned() } else { format!("{count} keys") };
                    tried.push(match refusal {
                        Some(why) => format!("{keys} from the {name} ({why})"),
                        None => format!("{keys} from the {name}"),
                    });
                }
            }
        }
    }

    // Key files: those without a passphrase first, then the others, which
    // ask for theirs. A key the agent already offered isn't offered again.
    let mut locked = Vec::new();
    for (path, file) in files {
        if file
            .public
            .as_ref()
            .is_some_and(|p| offered.iter().any(|o| same_key(o, p)))
        {
            continue;
        }
        if let Some(problem) = &file.problem {
            tried.push(format!("{} ({problem})", file.shown));
            continue;
        }
        match file.key.clone() {
            Some(key) => {
                let outcome = offer(ssh, user, key, rsa, &file.shown, job, tried).await?;
                if !matches!(outcome, Step::Failed) {
                    return Ok(outcome);
                }
            }
            None => locked.push((path, file)),
        }
    }
    for (path, file) in locked {
        let key = unlock(&path, &file, server, job).await?;
        let outcome = offer(ssh, user, key, rsa, &file.shown, job, tried).await?;
        if !matches!(outcome, Step::Failed) {
            return Ok(outcome);
        }
    }
    Ok(Step::Failed)
}

/// A key's passphrase is the key's, not an account's: one entry per key,
/// named by its public key's SHA-256 fingerprint (or, for a key whose
/// public half can't be read without the passphrase, by its path).
fn key_secret(key_id: &str) -> Secret {
    Secret::new("xcmd.sftp.key", key_id)
}

/// Saves a passphrase that just unlocked its key. If the credential store
/// refuses, asks whether to go on without saving, as for passwords.
async fn save_key_passphrase_or_confirm(
    key_id: &str,
    passphrase: &str,
    job: &mut Job,
) -> Result<()> {
    let refused = "The key is unlocked, but the OS credential store could not save its passphrase";
    if let Err(error) = key_secret(key_id).set_or(passphrase, refused, job).await {
        let answer = job
            .form(
                "Passphrase could not be saved",
                format!(
                    "{key_id}\n{}\n\nContinue with the unlocked key without saving the passphrase? You will be asked for it again after xcmd restarts. No passphrase will be written to a file.",
                    error.message,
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

/// Logs in with a key file's key.
async fn offer<H: client::Handler>(
    ssh: &mut client::Handle<H>,
    user: &str,
    key: Arc<PrivateKey>,
    rsa: Option<HashAlg>,
    shown: &str,
    job: &mut Job,
    tried: &mut Vec<String>,
) -> Result<Step> {
    job.check()?;
    let hash = if key.algorithm().is_rsa() {
        match rsa {
            Some(hash) => Some(hash),
            None => {
                tried.push(format!(
                    "{shown} (the server only takes SHA-1 RSA signatures, which are unsafe)"
                ));
                return Ok(Step::Failed);
            }
        }
    } else {
        None
    };
    tried.push(shown.to_owned());
    let key = PrivateKeyWithHashAlg::new(key, hash);
    Ok(step(network(ssh.authenticate_publickey(user, key)).await?))
}

/// The key of a file with a passphrase: unlocked already, with the saved
/// passphrase, or with one the user types.
async fn unlock(
    path: &Path,
    file: &KeyFile,
    server: &Server,
    job: &mut Job,
) -> Result<Arc<PrivateKey>> {
    let id = file.id(path);
    if let Some(key) = unlocked().lock().unwrap().get(&id) {
        return Ok(key.clone());
    }
    let decode = |passphrase: &str| russh::keys::decode_secret_key(&file.text, Some(passphrase));
    if let Some(saved) = key_secret(&id).get(job).await? {
        if let Ok(key) = decode(&saved) {
            let key = Arc::new(key);
            unlocked().lock().unwrap().insert(id, key.clone());
            return Ok(key);
        }
        // The key has a new passphrase: ask for it, and a new save
        // replaces the old one.
    }
    let fingerprint = match &file.public {
        Some(public) => format!(
            "\n{}  ({})",
            public.fingerprint(HashAlg::Sha256),
            match public.algorithm() {
                russh::keys::Algorithm::Ed25519 => "ED25519".to_owned(),
                russh::keys::Algorithm::Ecdsa { .. } => "ECDSA".to_owned(),
                russh::keys::Algorithm::Rsa { .. } => "RSA".to_owned(),
                other => other.as_str().to_owned(),
            }
        ),
        None => String::new(),
    };
    let mut note = String::new();
    loop {
        let mut answer = job
            .form(
                "Unlock SSH key",
                format!(
                    "{}\n{}{fingerprint}{note}",
                    server.account(),
                    file.shown
                ),
                vec![FormField {
                    key: "passphrase".into(),
                    label: "Passphrase".into(),
                    value: String::new(),
                    secret: true,
                    required: false,
                    ..Default::default()
                }],
                vec![
                    Choice::new("save", "Unlock and save"),
                    Choice::new("unlock", "Unlock"),
                ],
            )
            .await?;
        if answer.choice != "save" && answer.choice != "unlock" {
            return Err(Failure::new(code::CANCELLED, "Cancelled"));
        }
        let passphrase = Zeroizing::new(answer.values.remove("passphrase").unwrap_or_default());
        match decode(&passphrase) {
            Ok(key) => {
                if answer.choice == "save" {
                    save_key_passphrase_or_confirm(&id, &passphrase, job).await?;
                }
                let key = Arc::new(key);
                unlocked().lock().unwrap().insert(id, key.clone());
                return Ok(key);
            }
            Err(_) => note = "\n\nThe passphrase is wrong.".into(),
        }
    }
}

// ----------------------------------------------- password, keyboard-interactive

async fn ask_password(
    server: &Server,
    message: &str,
    job: &mut Job,
) -> Result<Zeroizing<String>> {
    let mut answer = job
        .form(
            &format!("{} authentication", server.service),
            format!("{}\n{message}", server.account()),
            vec![FormField {
                key: "password".into(),
                label: "Password".into(),
                value: String::new(),
                secret: true,
                required: false,
                ..Default::default()
            }],
            vec![Choice::new("connect", "Connect")],
        )
        .await?;
    if answer.choice != "connect" {
        return Err(Failure::new(code::CANCELLED, "Cancelled"));
    }
    let password = answer
        .values
        .remove("password")
        .ok_or_else(|| Failure::new(code::INVALID_NAME, "Password field is missing"))?;
    Ok(Zeroizing::new(password))
}

async fn password<H: client::Handler>(
    ssh: &mut client::Handle<H>,
    server: &Server,
    job: &mut Job,
    pending_password: &mut Option<Zeroizing<String>>,
    tried: &mut Vec<String>,
) -> Result<Step> {
    tried.push("a password".into());
    let cached = server.secret().get(job).await?;
    let had_cached = cached.is_some();
    let mut password = match cached {
        Some(password) => password,
        None => ask_password(server, "Enter the account password.", job).await?,
    };
    let mut result =
        network(ssh.authenticate_password(&server.username, password.as_str())).await?;
    if matches!(
        result,
        AuthResult::Failure {
            partial_success: false,
            ..
        }
    ) {
        password = ask_password(
            server,
            if had_cached {
                "The saved password was rejected. Enter a new password."
            } else {
                "Authentication failed. Enter the password again."
            },
            job,
        )
        .await?;
        result = network(ssh.authenticate_password(&server.username, password.as_str())).await?;
    }
    let outcome = step(result);
    if !matches!(outcome, Step::Failed) {
        *pending_password = Some(password);
    }
    Ok(outcome)
}

async fn keyboard_interactive<H: client::Handler>(
    ssh: &mut client::Handle<H>,
    server: &Server,
    job: &mut Job,
    pending_password: &mut Option<Zeroizing<String>>,
    tried: &mut Vec<String>,
) -> Result<Step> {
    tried.push("keyboard-interactive".into());
    let mut response =
        network(ssh.authenticate_keyboard_interactive_start(&server.username, None)).await?;
    let mut retried = false;
    loop {
        job.check()?;
        match response {
            KeyboardInteractiveAuthResponse::Success => return Ok(Step::Success),
            KeyboardInteractiveAuthResponse::Failure {
                partial_success: true,
                remaining_methods,
            } => return Ok(Step::Partial(remaining_methods)),
            KeyboardInteractiveAuthResponse::Failure { .. } if !retried => {
                retried = true;
                response = network(
                    ssh.authenticate_keyboard_interactive_start(&server.username, None),
                )
                .await?;
            }
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(Step::Failed),
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => {
                // Only an unambiguous password challenge is persisted/reused;
                // OTPs and other secret responses must never become a password.
                let password_prompt = prompts.len() == 1
                    && !prompts[0].echo
                    && prompts[0]
                        .prompt
                        .trim()
                        .to_ascii_lowercase()
                        .trim_end_matches(':')
                        == "password";
                let cached = if password_prompt && !retried {
                    server.secret().get(job).await?
                } else {
                    None
                };
                let answers = if let Some(password) = cached {
                    vec![password.to_string()]
                } else if prompts.is_empty() {
                    Vec::new()
                } else {
                    let fields = prompts
                        .iter()
                        .enumerate()
                        .map(|(i, p)| FormField {
                            key: i.to_string(),
                            label: p.prompt.clone(),
                            value: String::new(),
                            secret: !p.echo,
                            required: false,
                            ..Default::default()
                        })
                        .collect();
                    let mut answer = job
                        .form(
                            &format!("{} authentication", server.service),
                            format!("{}\n{name}\n{instructions}", server.account()),
                            fields,
                            vec![Choice::new("respond", "Continue")],
                        )
                        .await?;
                    if answer.choice != "respond" {
                        return Err(Failure::new(code::CANCELLED, "Cancelled"));
                    }
                    (0..prompts.len())
                        .map(|i| {
                            answer.values.remove(&i.to_string()).ok_or_else(|| {
                                Failure::new(
                                    code::INVALID_NAME,
                                    "Authentication response is missing",
                                )
                            })
                        })
                        .collect::<Result<Vec<_>>>()?
                };
                if password_prompt {
                    *pending_password = Some(Zeroizing::new(answers[0].clone()));
                }
                response = network(ssh.authenticate_keyboard_interactive_respond(answers)).await?;
            }
        }
    }
}
