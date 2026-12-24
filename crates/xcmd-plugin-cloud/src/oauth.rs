//! OAuth 2.0 sign-in for installed apps (RFC 8252): the authorization code
//! with PKCE (RFC 7636), in the user's browser, the code coming back to a
//! loopback address, or pasted where the service has no such redirect.

use std::time::Duration;

use base64::Engine;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use xcmd_plugin_kit::{field, Failure, Job, Result};
use xcmd_protocol::{code, Choice};

/// How a service gives the code back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Redirect {
    /// To `http://127.0.0.1:<port>` (any port: Microsoft, Google).
    Loopback,
    /// Shown on the service's page, pasted by the user (Dropbox).
    Paste,
}

/// What a service's sign-in needs.
#[derive(Clone, Debug)]
pub struct Endpoints {
    pub name: &'static str,
    pub authorize: String,
    pub token: String,
    pub scope: &'static str,
    pub redirect: Redirect,
    /// Parameters the authorize URL adds (offline access).
    pub extra: &'static [(&'static str, &'static str)],
}

/// The app registration the user made (or the build carries).
#[derive(Clone)]
pub struct Client {
    pub id: String,
    /// Google's installed apps have one (not secret there).
    pub secret: Option<String>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("id", &self.id)
            .field("secret", &self.secret.as_ref().map(|_| "[redacted]"))
            .finish()
    }
}

/// Tokens from the token endpoint.
#[derive(Debug, Clone)]
pub struct Tokens {
    pub access: String,
    pub expires_in: u64,
    pub refresh: Option<String>,
}

fn random(bytes: usize) -> String {
    let mut buffer = vec![0; bytes];
    getrandom::getrandom(&mut buffer).expect("the system's random numbers");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buffer)
}

/// A PKCE verifier and its S256 challenge.
pub fn pkce() -> (String, String) {
    let verifier = random(48);
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

/// What a URL component keeps as it is: RFC 3986's unreserved characters.
const UNRESERVED: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

pub fn encode(text: &str) -> String {
    percent_encoding::utf8_percent_encode(text, UNRESERVED).to_string()
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs.iter().map(|(k, v)| format!("{k}={}", encode(v))).collect::<Vec<_>>().join("&")
}

/// The authorize URL.
pub fn authorize_url(e: &Endpoints, client: &Client, redirect: Option<&str>, challenge: &str, state: &str) -> String {
    let mut pairs = vec![("client_id", client.id.as_str()), ("response_type", "code"), ("code_challenge", challenge), ("code_challenge_method", "S256"), ("state", state)];
    if !e.scope.is_empty() {
        pairs.push(("scope", e.scope));
    }
    if let Some(r) = redirect {
        pairs.push(("redirect_uri", r));
    }
    pairs.extend(e.extra.iter().copied());
    format!("{}?{}", e.authorize, form(&pairs))
}

/// A query parameter of a request line (`GET /?code=…&state=… HTTP/1.1`).
fn query(line: &str, key: &str) -> Option<String> {
    let target = line.split_whitespace().nth(1)?;
    let query = target.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then(|| percent_encoding::percent_decode_str(&v.replace('+', " ")).decode_utf8_lossy().into_owned())
    })
}

/// Waits for the browser at the loopback address: the code (or the error).
async fn receive(listener: tokio::net::TcpListener, state: String) -> std::result::Result<String, String> {
    loop {
        let (mut socket, _) = listener.accept().await.map_err(|e| e.to_string())?;
        // Up to the end of the request line, which may come in pieces.
        let mut request = Vec::new();
        let read = async {
            let mut buffer = [0; 4096];
            while !request.windows(2).any(|w| w == b"\r\n") && request.len() < 16384 {
                let n = socket.read(&mut buffer).await?;
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..n]);
            }
            std::io::Result::Ok(())
        };
        tokio::time::timeout(Duration::from_secs(10), read).await.map_err(|_| "The browser didn't finish".to_owned())?.map_err(|e| e.to_string())?;
        let request = String::from_utf8_lossy(&request).into_owned();
        let line = request.lines().next().unwrap_or_default().to_owned();
        let (code, error) = (query(&line, "code"), query(&line, "error"));
        if code.is_none() && error.is_none() {
            // The browser asking for a favicon, or a stray request.
            let _ = socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            continue;
        }
        let (title, text) = match (&code, &error) {
            (Some(_), _) if query(&line, "state").as_deref() == Some(state.as_str()) => ("Signed in", "You're signed in. Close this tab and go back to Cross Commander."),
            (Some(_), _) => ("Not signed in", "This sign-in isn't the one Cross Commander started. Try again from Cross Commander."),
            _ => ("Not signed in", "The sign-in was refused or cancelled. You can close this tab."),
        };
        let page = format!("<!DOCTYPE html><meta charset=utf-8><title>{title}</title><body style=\"font:16px system-ui;margin:4em\"><h1>{title}</h1><p>{text}</p>");
        let _ = socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}", page.len()).as_bytes()).await;
        return match (code, error) {
            (Some(code), _) if query(&line, "state").as_deref() == Some(state.as_str()) => Ok(code),
            (Some(_), _) => Err("The sign-in answer didn't match (state)".into()),
            (_, Some(error)) => Err(format!("The service said: {error}")),
            _ => unreachable!(),
        };
    }
}

/// Signs in: the browser opens the service's page; the code is exchanged
/// for tokens. `open` opens a URL (the system's browser outside tests).
pub async fn sign_in(e: &Endpoints, client: &Client, job: &mut Job, open: impl Fn(&str) -> bool) -> Result<Tokens> {
    let (verifier, challenge) = pkce();
    let state = random(16);
    match e.redirect {
        Redirect::Loopback => {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let redirect = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
            let url = authorize_url(e, client, Some(&redirect), &challenge, &state);
            let opened = open(&url);
            let waiting = receive(listener, state);
            tokio::pin!(waiting);
            let how = if opened { "Your browser opened the sign-in page." } else { "Open this address in your browser:" };
            let title = format!("Sign in to {}", e.name);
            let mut message = format!("{how}\n{url}\n\nSign in there and allow Cross Commander. This window closes when the browser returns.");
            let code = loop {
                tokio::select! {
                    result = &mut waiting => {
                        break result.map_err(|why| Failure::new(code::ACCESS_DENIED, format!("Not signed in: {why}")))?;
                    }
                    answer = job.form(&title, message.clone(), Vec::new(), vec![Choice::new("continue", "Continue")]) => {
                        if answer?.choice != "continue" {
                            return Err(Failure::cancelled());
                        }
                        message = format!("Still waiting for the browser. Finish signing in and allow Cross Commander.\n{url}");
                    }
                }
            };
            job.check()?;
            exchange(e, client, &[("grant_type", "authorization_code"), ("code", &code), ("redirect_uri", &redirect), ("code_verifier", &verifier)]).await
        }
        Redirect::Paste => {
            let url = authorize_url(e, client, None, &challenge, &state);
            let opened = open(&url);
            let how = if opened { "Your browser opened the sign-in page." } else { "Open this address in your browser:" };
            let answer = job
                .form(
                    &format!("Sign in to {}", e.name),
                    format!("{how}\n{url}\n\nSign in there and allow Cross Commander; then paste the code it shows here."),
                    vec![field("code", "Code", "")],
                    vec![Choice::new("continue", "Sign in")],
                )
                .await?;
            if answer.choice != "continue" {
                return Err(Failure::cancelled());
            }
            let code = answer.values.get("code").cloned().unwrap_or_default();
            exchange(e, client, &[("grant_type", "authorization_code"), ("code", code.trim()), ("code_verifier", &verifier)]).await
        }
    }
}

/// New access tokens from a refresh token. `invalid_grant` (signed out,
/// revoked, expired) is `access_denied`: sign in again.
pub async fn refresh(e: &Endpoints, client: &Client, refresh: &str) -> Result<Tokens> {
    exchange(e, client, &[("grant_type", "refresh_token"), ("refresh_token", refresh)]).await
}

async fn exchange(e: &Endpoints, client: &Client, pairs: &[(&str, &str)]) -> Result<Tokens> {
    let mut pairs: Vec<(&str, &str)> = pairs.to_vec();
    pairs.push(("client_id", &client.id));
    if let Some(secret) = &client.secret {
        pairs.push(("client_secret", secret));
    }
    let body = form(&pairs);
    let url = e.token.clone();
    let result = tokio::task::spawn_blocking(move || {
        match ureq::post(&url).set("Content-Type", "application/x-www-form-urlencoded").timeout(Duration::from_secs(30)).send_string(&body) {
            Ok(r) => Ok((200, r.into_string().unwrap_or_default())),
            Err(ureq::Error::Status(status, r)) => Ok((status, r.into_string().unwrap_or_default())),
            Err(ureq::Error::Transport(t)) => Err(t.to_string()),
        }
    })
    .await
    .map_err(|_| Failure::new("io", "Signing in failed"))?
    .map_err(|e| Failure::new("io", format!("Cannot reach the sign-in service: {e}")))?;
    let (status, text) = result;
    let json: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    if status != 200 {
        let error = json["error"].as_str().unwrap_or("error");
        let why = json["error_description"].as_str().unwrap_or(error);
        let code = if matches!(error, "invalid_grant" | "invalid_client" | "unauthorized_client") { code::ACCESS_DENIED } else { "http" };
        return Err(Failure::new(code, format!("Signing in: {why}")));
    }
    let access = json["access_token"].as_str().ok_or_else(|| Failure::new("http", "Signing in: no access token in the answer"))?.to_owned();
    Ok(Tokens { access, expires_in: json["expires_in"].as_u64().unwrap_or(3600), refresh: json["refresh_token"].as_str().map(str::to_owned) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_and_urls() {
        let (verifier, challenge) = pkce();
        assert!(verifier.len() >= 43 && verifier.len() <= 128);
        assert_eq!(challenge, base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())));
        let e = Endpoints { name: "X", authorize: "https://x/auth".into(), token: "https://x/token".into(), scope: "a b", redirect: Redirect::Loopback, extra: &[("access_type", "offline")] };
        let url = authorize_url(&e, &Client { id: "my id".into(), secret: None }, Some("http://127.0.0.1:5000"), "CH", "ST");
        assert!(url.starts_with("https://x/auth?client_id=my%20id&response_type=code&code_challenge=CH&code_challenge_method=S256&state=ST&scope=a%20b&redirect_uri=http%3A%2F%2F127.0.0.1%3A5000&access_type=offline"), "{url}");
        assert_eq!(query("GET /?code=4%2F0A&state=xyz HTTP/1.1", "code").as_deref(), Some("4/0A"));
        assert_eq!(query("GET /favicon.ico HTTP/1.1", "code"), None);
    }
}
