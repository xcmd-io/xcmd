//! Requests to a cloud service with its access token, refreshed when it
//! expires (or a request says it is no longer good).

use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use xcmd_plugin_kit::credentials::Secret;
use xcmd_plugin_kit::server::ConnectError;
use xcmd_plugin_kit::{Failure, Result};
use xcmd_protocol::code;

use crate::oauth::{self, Client, Endpoints};

/// The most of an answer read into memory.
const MAX_ANSWER: u64 = 64 * 1024 * 1024;

pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or_default()
    }

    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

pub struct Api {
    pub endpoints: Endpoints,
    client: Client,
    secret: Option<Secret>,
    refresh: Mutex<String>,
    access: tokio::sync::Mutex<(String, Instant)>,
    agent: ureq::Agent,
}

/// What sends requests; an answer of 400 or above is an answer like others.
pub fn agent() -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder().unversioned_rustls_crypto_provider(xcmd_plugin_kit::tls::provider()).build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_per_read(Some(Duration::from_secs(120)))
        .timeout_per_write(Some(Duration::from_secs(120)))
        .user_agent("xcmd")
        .http_status_as_error(false)
        .build()
        .into()
}

impl Api {
    /// Connects with a saved refresh token; one that no longer works asks
    /// for a sign-in.
    pub async fn connect(endpoints: Endpoints, client: Client, secret: Option<Secret>, refresh: &str) -> std::result::Result<Api, ConnectError> {
        let tokens = match oauth::refresh(&endpoints, &client, refresh).await {
            Ok(t) => t,
            Err(e) if e.code == code::ACCESS_DENIED => return Err(ConnectError::Password(Some(e.message))),
            Err(e) => return Err(ConnectError::Failed(e)),
        };
        let api = Api {
            endpoints,
            client,
            secret,
            refresh: Mutex::new(refresh.to_owned()),
            access: tokio::sync::Mutex::new((tokens.access.clone(), Instant::now() + Duration::from_secs(tokens.expires_in.saturating_sub(60)))),
            agent: agent(),
        };
        api.rotated(tokens.refresh).await;
        Ok(api)
    }

    /// A refresh token the service replaced: kept, and saved where that
    /// needs no question.
    async fn rotated(&self, new: Option<String>) {
        let Some(new) = new else { return };
        let changed = {
            let mut refresh = self.refresh.lock().unwrap();
            let changed = *refresh != new;
            *refresh = new.clone();
            changed
        };
        if let (true, Some(secret)) = (changed, &self.secret) {
            let _ = secret.set_quietly(&new).await;
        }
    }

    async fn token(&self, force: bool) -> Result<String> {
        let mut access = self.access.lock().await;
        if force || Instant::now() >= access.1 {
            let refresh = self.refresh.lock().unwrap().clone();
            let tokens = oauth::refresh(&self.endpoints, &self.client, &refresh).await.map_err(|e| Failure::new(e.code, format!("{} (sign in again: remove the connection's saved sign-in, or reconnect)", e.message)))?;
            *access = (tokens.access.clone(), Instant::now() + Duration::from_secs(tokens.expires_in.saturating_sub(60)));
            drop(access);
            self.rotated(tokens.refresh).await;
            return Ok(tokens.access);
        }
        Ok(access.0.clone())
    }

    /// A request with the access token (`auth` false: a pre-signed URL).
    /// Rate limits (429, 503 with Retry-After) are waited out a few times.
    pub async fn send(&self, method: &str, url: &str, headers: &[(&str, String)], body: Option<Vec<u8>>, auth: bool) -> Result<Reply> {
        let mut force = false;
        for attempt in 0..5 {
            let token = if auth { Some(self.token(force).await?) } else { None };
            let agent = self.agent.clone();
            // (With what a query may hold but a URL can't encoded.)
            let url_ = url::Url::parse(url).map_err(|e| Failure::new("http", format!("{url}: {e}")))?.to_string();
            let method_ = method.to_owned();
            let headers_: Vec<(String, String)> = headers.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect();
            let body_ = body.clone();
            let reply = tokio::task::spawn_blocking(move || -> Result<Reply> {
                let mut request = ureq::http::Request::builder().method(method_.as_str()).uri(&url_);
                if let Some(token) = token {
                    request = request.header("Authorization", format!("Bearer {token}"));
                }
                for (k, v) in &headers_ {
                    request = request.header(k, v);
                }
                let failed = |e: &dyn std::fmt::Display| Failure::new("io", e.to_string());
                let request = request.body(body_.unwrap_or_default()).map_err(|e| failed(&e))?;
                let result = if matches!(method_.as_str(), "GET" | "DELETE") {
                    agent.run(request.map(|_| ()))
                } else {
                    // Google answers 308 for a part of an upload: that's no
                    // redirect to follow.
                    agent.run(agent.configure_request(request).max_redirects(0).build())
                };
                let response = result.map_err(|e| failed(&e))?;
                let status = response.status().as_u16();
                let headers = response.headers().iter().filter_map(|(n, v)| Some((n.to_string(), v.to_str().ok()?.to_owned()))).collect();
                let mut body = Vec::new();
                response.into_body().into_reader().take(MAX_ANSWER).read_to_end(&mut body)?;
                Ok(Reply { status, headers, body })
            })
            .await
            .map_err(|_| Failure::new("io", "The request failed"))??;
            match reply.status {
                401 if auth && !force => force = true,
                429 | 503 if attempt < 4 => {
                    let wait = reply.header("retry-after").and_then(|s| s.parse::<u64>().ok()).unwrap_or(2).min(30);
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
                _ => return Ok(reply),
            }
        }
        Err(Failure::new("busy", "The service keeps asking to wait; try again later"))
    }

    pub async fn json(&self, method: &str, url: &str, body: Option<serde_json::Value>) -> Result<Reply> {
        let headers = if body.is_some() { vec![("Content-Type", "application/json".to_owned())] } else { Vec::new() };
        self.send(method, url, &headers, body.map(|b| b.to_string().into_bytes()), true).await
    }
}

/// A failure for an answer that isn't a success.
pub fn failure(reply: &Reply, what: &str) -> Failure {
    let json = reply.json();
    let message = json["error"]["message"].as_str().or(json["error_summary"].as_str()).or(json["error"].as_str()).map(str::to_owned).unwrap_or_else(|| format!("HTTP {}", reply.status));
    let code = match reply.status {
        401 | 403 => code::ACCESS_DENIED,
        404 => code::NOT_FOUND,
        409 => code::EXISTS,
        412 => xcmd_plugin_kit::server::CHANGED,
        507 => "full",
        _ => "http",
    };
    Failure::new(code, format!("{what}: {message}"))
}

/// RFC 3339 (`2023-11-14T22:13:20Z`, fractions and offsets too) as Unix
/// seconds.
pub fn parse_time(text: &str) -> Option<i64> {
    let (date, time) = text.split_once(['T', 't', ' '])?;
    let d: Vec<i64> = date.split('-').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let [y, m, day] = d[..] else { return None };
    let (clock, offset) = match time.find(['Z', 'z', '+', '-']) {
        Some(i) => (&time[..i], &time[i..]),
        None => (time, "Z"),
    };
    let c: Vec<f64> = clock.split(':').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let [h, mi, s] = c[..] else { return None };
    let offset = match offset.as_bytes().first() {
        Some(b'+') | Some(b'-') => {
            let (oh, om) = offset[1..].split_once(':').unwrap_or((&offset[1..3.min(offset.len())], "0"));
            let minutes = oh.parse::<i64>().ok()? * 60 + om.parse::<i64>().ok()?;
            if offset.starts_with('-') { -minutes } else { minutes }
        }
        _ => 0,
    };
    let yy = if m <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    Some(days * 86_400 + h as i64 * 3600 + mi as i64 * 60 + s as i64 - offset * 60)
}

/// Unix seconds as RFC 3339 (`2023-11-14T22:13:20Z`).
pub fn format_time(unix: i64) -> String {
    let (day, second) = (unix.div_euclid(86_400), unix.rem_euclid(86_400));
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", second / 3600, second / 60 % 60, second % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(parse_time("2023-11-14T22:13:20Z"), Some(1_700_000_000));
        assert_eq!(parse_time("2023-11-14T22:13:20.123Z"), Some(1_700_000_000));
        assert_eq!(parse_time("2023-11-14T23:13:20+01:00"), Some(1_700_000_000));
        assert_eq!(format_time(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(parse_time("nonsense"), None);
    }
}
