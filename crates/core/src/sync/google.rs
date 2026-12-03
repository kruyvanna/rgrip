//! Google Drive as the sync store.
//!
//! Sign-in is the installed-app flow: the browser opens Google's consent
//! page, Google redirects to a loopback port we listen on (PKCE protects the
//! code), and we keep the refresh token. The only scope asked for is
//! `drive.appdata`: a hidden folder that belongs to this app, so rgrip can't
//! see or touch anything else in the user's Drive.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use super::{Remote, RemoteFile};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const USERINFO_URL: &str = "https://openidconnect.googleapis.com/v1/userinfo";
const FILES_URL: &str = "https://www.googleapis.com/drive/v3/files";
const UPLOAD_URL: &str = "https://www.googleapis.com/upload/drive/v3/files";
const SCOPE: &str = "https://www.googleapis.com/auth/drive.appdata openid email";
/// The one file we keep in the app-data folder.
pub const FILE_NAME: &str = "rgrip-sync.bin";
/// How long to wait for the user to finish in the browser.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);

/// OAuth client of the build. Register a "Desktop app" client in Google
/// Cloud (Drive API on, `drive.appdata` scope) and pass its id and secret
/// at build time, or set the same variables at run time. Google doesn't
/// treat a desktop client's secret as confidential.
fn client_credentials() -> Result<(String, String), String> {
    let get = |runtime: &str, built: Option<&str>| std::env::var(runtime).ok().or(built.map(str::to_string)).filter(|s| !s.is_empty());
    match (
        get("RGRIP_GOOGLE_CLIENT_ID", option_env!("RGRIP_GOOGLE_CLIENT_ID")),
        get("RGRIP_GOOGLE_CLIENT_SECRET", option_env!("RGRIP_GOOGLE_CLIENT_SECRET")),
    ) {
        (Some(id), Some(secret)) => Ok((id, secret)),
        _ => Err("Google Drive sync isn't set up in this build: it needs RGRIP_GOOGLE_CLIENT_ID and RGRIP_GOOGLE_CLIENT_SECRET (a Google Cloud \"Desktop app\" OAuth client).".into()),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GoogleAuth {
    pub email: String,
    /// Kept in the Keychain, not in the file (see [`super::secrets`]).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub refresh_token: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub access_token: String,
    /// Unix seconds.
    #[serde(default)]
    pub expires_at: u64,
}

/// Google Drive as a [`Remote`].
pub struct Drive(pub GoogleAuth);

impl Remote for Drive {
    async fn find(&mut self) -> Result<Option<RemoteFile>, String> {
        find(&mut self.0).await
    }
    async fn download(&mut self, file: &RemoteFile) -> Result<Vec<u8>, String> {
        download(&mut self.0, file).await
    }
    async fn upload(&mut self, existing: Option<&RemoteFile>, hash: &str, data: &[u8]) -> Result<RemoteFile, String> {
        upload(&mut self.0, existing, hash, data).await
    }
}

fn http() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(concat!("rgrip/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| e.to_string())
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
}

fn random_token(bytes: usize) -> Result<String, String> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(|e| format!("No randomness available: {e}"))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// What Google appended to the redirect: the code, or why not.
#[derive(Debug, PartialEq)]
enum Redirect {
    Code { code: String, state: String },
    Denied(String),
    /// Some other request (favicon, probes): keep listening.
    Other,
}

fn parse_redirect(request_line: &str) -> Redirect {
    let target = request_line.split_whitespace().nth(1).unwrap_or_default();
    let Ok(url) = reqwest::Url::parse(&format!("http://localhost{target}")) else { return Redirect::Other };
    let param = |name: &str| url.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.to_string());
    if let Some(e) = param("error") {
        return Redirect::Denied(e);
    }
    match (param("code"), param("state")) {
        (Some(code), Some(state)) => Redirect::Code { code, state },
        _ => Redirect::Other,
    }
}

const PAGE: &str = "<!doctype html><meta charset=utf-8><title>rgrip</title><body style=\"font:16px system-ui;margin:4em auto;max-width:28em;text-align:center\"><h2>MSG</h2><p>You can close this tab and go back to rgrip.</p>";

/// Run the sign-in. `open` is handed the URL to show the user.
pub async fn authorize(open: impl FnOnce(&str)) -> Result<GoogleAuth, String> {
    let (client_id, client_secret) = client_credentials()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.map_err(|e| format!("Cannot listen for Google's reply: {e}"))?;
    let redirect_uri = format!("http://127.0.0.1:{}", listener.local_addr().map_err(|e| e.to_string())?.port());
    let (verifier, state) = (random_token(48)?, random_token(24)?);
    let url = reqwest::Url::parse_with_params(
        AUTH_URL,
        &[
            ("client_id", client_id.as_str()),
            ("redirect_uri", &redirect_uri),
            ("response_type", "code"),
            ("scope", SCOPE),
            ("code_challenge", &pkce_challenge(&verifier)),
            ("code_challenge_method", "S256"),
            ("state", &state),
            // A refresh token every time, even when this app was authorized before.
            ("access_type", "offline"),
            ("prompt", "consent"),
        ],
    )
    .map_err(|e| e.to_string())?;
    open(url.as_str());

    let code = tokio::time::timeout(SIGN_IN_TIMEOUT, async {
        loop {
            let (mut stream, _) = listener.accept().await.map_err(|e| e.to_string())?;
            let mut buf = vec![0u8; 8192];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).to_string();
            let reply = |msg: &str| format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n{}", PAGE.replace("MSG", msg));
            match parse_redirect(head.lines().next().unwrap_or_default()) {
                Redirect::Code { code, state: got } if got == state => {
                    let _ = stream.write_all(reply("rgrip is connected to Google Drive").as_bytes()).await;
                    return Ok(code);
                }
                Redirect::Code { .. } => {
                    let _ = stream.write_all(reply("Sign-in didn't match: try again from rgrip").as_bytes()).await;
                    return Err("Sign-in was rejected (the reply didn't match the request)".to_string());
                }
                Redirect::Denied(e) => {
                    let _ = stream.write_all(reply("Sign-in was cancelled").as_bytes()).await;
                    return Err(if e == "access_denied" { "Sign-in was cancelled".to_string() } else { format!("Google refused the sign-in: {e}") });
                }
                Redirect::Other => {
                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                }
            }
        }
    })
    .await
    .map_err(|_| "Timed out waiting for the Google sign-in".to_string())??;

    let tokens = token_request(&[
        ("grant_type", "authorization_code"),
        ("code", &code),
        ("code_verifier", &verifier),
        ("redirect_uri", &redirect_uri),
        ("client_id", &client_id),
        ("client_secret", &client_secret),
    ])
    .await?;
    if !grants_drive(tokens.scope.as_deref()) {
        return Err("rgrip wasn't given access to its Drive folder. On Google's consent page, tick \"See, create, and delete its own configuration data in your Google Drive\" and try again.".into());
    }
    let refresh_token = tokens.refresh_token.filter(|t| !t.is_empty()).ok_or("Google didn't return a refresh token")?;
    let mut auth = GoogleAuth { email: String::new(), refresh_token, access_token: tokens.access_token, expires_at: now() + tokens.expires_in.saturating_sub(60) };
    auth.email = userinfo(&auth.access_token).await.unwrap_or_default();
    Ok(auth)
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    expires_in: u64,
    #[serde(default)]
    refresh_token: Option<String>,
    /// Space-separated scopes actually granted: Google's consent page lets
    /// the user untick individual permissions.
    #[serde(default)]
    scope: Option<String>,
}

async fn token_request(form: &[(&str, &str)]) -> Result<TokenResponse, String> {
    let resp = http()?.post(TOKEN_URL).form(form).send().await.map_err(|e| format!("Cannot reach Google: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        return Err(match v["error"].as_str() {
            Some("invalid_grant") => "Google no longer accepts this sign-in. Disconnect and connect again.".to_string(),
            Some(e) => format!("Google sign-in failed: {e} {}", v["error_description"].as_str().unwrap_or_default()).trim().to_string(),
            None => format!("Google sign-in failed: HTTP {status}"),
        });
    }
    serde_json::from_str(&body).map_err(|e| format!("Unexpected answer from Google: {e}"))
}

/// Whether the granted scopes (`None`: not reported) include the app-data folder.
fn grants_drive(scope: Option<&str>) -> bool {
    scope.is_none_or(|s| s.split_whitespace().any(|p| p == "https://www.googleapis.com/auth/drive.appdata"))
}

async fn userinfo(access_token: &str) -> Result<String, String> {
    let resp = http()?.get(USERINFO_URL).bearer_auth(access_token).send().await.map_err(|e| e.to_string())?;
    let v: serde_json::Value = serde_json::from_str(&resp.text().await.map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    Ok(v["email"].as_str().unwrap_or_default().to_string())
}

/// A valid access token, refreshed when it is about to expire. `auth` is
/// updated in place: the caller saves it.
async fn access_token(auth: &mut GoogleAuth) -> Result<String, String> {
    if !auth.access_token.is_empty() && auth.expires_at > now() {
        return Ok(auth.access_token.clone());
    }
    let (client_id, client_secret) = client_credentials()?;
    let t = token_request(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", &auth.refresh_token),
        ("client_id", &client_id),
        ("client_secret", &client_secret),
    ])
    .await?;
    auth.access_token = t.access_token;
    auth.expires_at = now() + t.expires_in.saturating_sub(60);
    Ok(auth.access_token.clone())
}

/// Turn a Drive error answer into a message.
async fn check(resp: reqwest::Response, what: &str) -> Result<reqwest::Response, String> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    let message = serde_json::from_str::<serde_json::Value>(&body).ok().and_then(|v| v["error"]["message"].as_str().map(str::to_string)).unwrap_or_default();
    Err(match status.as_u16() {
        401 => "Google Drive rejected the sign-in. Disconnect and connect again.".to_string(),
        403 if message.contains("not been used") || message.contains("disabled") => format!("The Drive API is not enabled for this app's Google Cloud project ({message})"),
        _ => format!("{what} failed: HTTP {status} {message}").trim().to_string(),
    })
}

fn parse_file(v: &serde_json::Value) -> Option<RemoteFile> {
    Some(RemoteFile {
        id: v["id"].as_str()?.to_string(),
        hash: v["appProperties"]["hash"].as_str().map(str::to_string),
        modified: v["modifiedTime"].as_str().unwrap_or_default().to_string(),
    })
}

/// The sync file in the app-data folder, if it exists.
pub async fn find(auth: &mut GoogleAuth) -> Result<Option<RemoteFile>, String> {
    let token = access_token(auth).await?;
    let url = reqwest::Url::parse_with_params(
        FILES_URL,
        &[
            ("spaces", "appDataFolder"),
            ("q", &format!("name = '{FILE_NAME}' and trashed = false")),
            ("fields", "files(id,modifiedTime,appProperties)"),
            ("orderBy", "modifiedTime desc"),
            ("pageSize", "1"),
        ],
    )
    .map_err(|e| e.to_string())?;
    let resp = check(http()?.get(url).bearer_auth(token).send().await.map_err(|e| format!("Cannot reach Google Drive: {e}"))?, "Looking for the synced data").await?;
    let v: serde_json::Value = serde_json::from_str(&resp.text().await.map_err(|e| e.to_string())?).map_err(|e| format!("Unexpected answer from Drive: {e}"))?;
    Ok(v["files"].as_array().and_then(|f| f.first()).and_then(parse_file))
}

pub async fn download(auth: &mut GoogleAuth, file: &RemoteFile) -> Result<Vec<u8>, String> {
    let token = access_token(auth).await?;
    let url = reqwest::Url::parse_with_params(&format!("{FILES_URL}/{}", file.id), &[("alt", "media")]).map_err(|e| e.to_string())?;
    let resp = check(http()?.get(url).bearer_auth(token).send().await.map_err(|e| format!("Cannot reach Google Drive: {e}"))?, "Downloading the synced data").await?;
    Ok(resp.bytes().await.map_err(|e| e.to_string())?.to_vec())
}

/// `multipart/related` body: JSON metadata, then the content.
fn multipart(boundary: &str, metadata: &serde_json::Value, data: &[u8]) -> Vec<u8> {
    let mut body = format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata}\r\n--{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n").into_bytes();
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--").as_bytes());
    body
}

/// Create the sync file, or replace the content of `existing`.
pub async fn upload(auth: &mut GoogleAuth, existing: Option<&RemoteFile>, hash: &str, data: &[u8]) -> Result<RemoteFile, String> {
    let token = access_token(auth).await?;
    let mut metadata = serde_json::json!({ "appProperties": { "hash": hash } });
    let boundary = format!("rgrip-{}", random_token(12)?);
    let req = match existing {
        Some(f) => http()?.patch(format!("{UPLOAD_URL}/{}", f.id)),
        None => {
            metadata["name"] = FILE_NAME.into();
            metadata["parents"] = serde_json::json!(["appDataFolder"]);
            http()?.post(UPLOAD_URL)
        }
    };
    let resp = req
        .query(&[("uploadType", "multipart"), ("fields", "id,modifiedTime,appProperties")])
        .bearer_auth(token)
        .header("Content-Type", format!("multipart/related; boundary={boundary}"))
        .body(multipart(&boundary, &metadata, data))
        .send()
        .await
        .map_err(|e| format!("Cannot reach Google Drive: {e}"))?;
    let resp = check(resp, "Uploading").await?;
    let v: serde_json::Value = serde_json::from_str(&resp.text().await.map_err(|e| e.to_string())?).map_err(|e| format!("Unexpected answer from Drive: {e}"))?;
    parse_file(&v).ok_or_else(|| "Unexpected answer from Drive".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_the_rfc_example() {
        // RFC 7636 appendix B.
        assert_eq!(pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        let (a, b) = (random_token(48).unwrap(), random_token(48).unwrap());
        assert_ne!(a, b);
        assert!(a.len() >= 43);
    }

    #[test]
    fn redirect_parsing() {
        assert_eq!(parse_redirect("GET /?state=s1&code=4%2F0Abc&scope=x HTTP/1.1"), Redirect::Code { code: "4/0Abc".into(), state: "s1".into() });
        assert_eq!(parse_redirect("GET /?error=access_denied&state=s1 HTTP/1.1"), Redirect::Denied("access_denied".into()));
        assert_eq!(parse_redirect("GET /favicon.ico HTTP/1.1"), Redirect::Other);
        assert_eq!(parse_redirect(""), Redirect::Other);
    }

    #[test]
    fn unticked_drive_permission_is_caught() {
        assert!(!grants_drive(Some("email https://www.googleapis.com/auth/userinfo.email openid")));
        assert!(grants_drive(Some("openid https://www.googleapis.com/auth/drive.appdata email")));
        assert!(grants_drive(None));
    }

    #[test]
    fn multipart_body_shape() {
        let body = multipart("B", &serde_json::json!({"name": FILE_NAME}), b"\x00\x01data");
        let text = String::from_utf8_lossy(&body);
        assert!(text.starts_with("--B\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{\"name\":\"rgrip-sync.bin\"}\r\n--B\r\n"));
        assert!(text.ends_with("\x01data\r\n--B--"));
    }

    #[test]
    fn remote_file_from_drive_json() {
        let v = serde_json::json!({"id": "1", "modifiedTime": "2026-12-03T10:00:00.000Z", "appProperties": {"hash": "abc"}});
        assert_eq!(parse_file(&v), Some(RemoteFile { id: "1".into(), hash: Some("abc".into()), modified: "2026-12-03T10:00:00.000Z".into() }));
        assert_eq!(parse_file(&serde_json::json!({"id": "2"})).unwrap().hash, None);
        assert_eq!(parse_file(&serde_json::json!({})), None);
    }
}
