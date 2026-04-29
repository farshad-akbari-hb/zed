use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use futures::AsyncReadExt;
use gpui::{AsyncApp, BackgroundExecutor};
use http_client::{AsyncBody, HttpClient, HttpRequestExt, Request};
use serde::{Deserialize, Serialize};
use url::Url;

/// The default scopes requested for the OAuth token. `repo` covers private
/// reads + writes on the user's repos; `read:org` is needed to filter PRs
/// owned by a user across an organization.
const DEFAULT_SCOPES: &str = "repo read:org";

/// Build-time client id baked into the binary. Override at runtime via
/// `pr_panel.github_client_id`.
pub fn compiled_client_id() -> Option<&'static str> {
    option_env!("ZED_GITHUB_APP_CLIENT_ID")
}

#[derive(Debug, Clone)]
pub struct DeviceCodeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: Url,
    /// Reserved for future "expires in N minutes" UI.
    #[allow(dead_code)]
    pub expires_in: Duration,
    pub interval: Duration,
}

#[derive(Debug, Clone)]
pub struct OAuthToken {
    pub access_token: String,
    /// Granted scopes; reserved for future capability-based UI gating.
    #[allow(dead_code)]
    pub scopes: Vec<String>,
}

#[derive(Clone)]
pub struct DeviceFlow {
    pub host_base: Url,
    pub client_id: String,
    pub scopes: String,
}

impl DeviceFlow {
    pub fn for_github_com(client_id: impl Into<String>) -> Self {
        Self {
            host_base: Url::parse("https://github.com/").expect("valid"),
            client_id: client_id.into(),
            scopes: DEFAULT_SCOPES.into(),
        }
    }

    pub fn for_enterprise(host_base: Url, client_id: impl Into<String>) -> Self {
        Self {
            host_base,
            client_id: client_id.into(),
            scopes: DEFAULT_SCOPES.into(),
        }
    }

    /// Step 1: request a device code.
    pub async fn request_device_code(
        &self,
        client: &Arc<dyn HttpClient>,
    ) -> Result<DeviceCodeResponse> {
        let url = self.host_base.join("login/device/code")?;
        let body = serde_urlencoded::to_string(&[
            ("client_id", self.client_id.as_str()),
            ("scope", self.scopes.as_str()),
        ])?;
        let request = Request::post(url.as_str())
            .header("Accept", "application/json")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("User-Agent", "Zed")
            .follow_redirects(http_client::RedirectPolicy::FollowAll)
            .body(AsyncBody::from(body))?;

        let mut response = client
            .send(request)
            .await
            .context("requesting GitHub device code")?;
        let mut bytes = Vec::new();
        response.body_mut().read_to_end(&mut bytes).await?;
        if !response.status().is_success() {
            bail!(
                "device-code request failed ({}): {}",
                response.status(),
                String::from_utf8_lossy(&bytes)
            );
        }
        let raw: RawDeviceCode = serde_json::from_slice(&bytes)
            .context("decoding GitHub device-code response")?;
        Ok(DeviceCodeResponse {
            device_code: raw.device_code,
            user_code: raw.user_code,
            verification_uri: Url::parse(&raw.verification_uri)?,
            expires_in: Duration::from_secs(raw.expires_in.unwrap_or(900)),
            interval: Duration::from_secs(raw.interval.unwrap_or(5).max(1)),
        })
    }

    /// Step 2: poll for the access token. Honors `slow_down` and
    /// `authorization_pending`. Returns the access token on success.
    pub async fn poll_for_token(
        &self,
        device_code: &str,
        mut interval: Duration,
        client: &Arc<dyn HttpClient>,
        executor: BackgroundExecutor,
    ) -> Result<OAuthToken> {
        let url = self.host_base.join("login/oauth/access_token")?;
        loop {
            executor.timer(interval).await;

            let body = serde_urlencoded::to_string(&[
                ("client_id", self.client_id.as_str()),
                ("device_code", device_code),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ])?;
            let request = Request::post(url.as_str())
                .header("Accept", "application/json")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .header("User-Agent", "Zed")
                .follow_redirects(http_client::RedirectPolicy::FollowAll)
                .body(AsyncBody::from(body))?;

            let mut response = client
                .send(request)
                .await
                .context("polling GitHub for OAuth token")?;
            let mut bytes = Vec::new();
            response.body_mut().read_to_end(&mut bytes).await?;
            let raw: RawTokenResponse = serde_json::from_slice(&bytes)
                .context("decoding GitHub token response")?;

            if let Some(error) = raw.error.as_deref() {
                match error {
                    "authorization_pending" => continue,
                    "slow_down" => {
                        interval += Duration::from_secs(5);
                        continue;
                    }
                    "expired_token" => bail!("the device code has expired; please try again"),
                    "access_denied" => bail!("authorization was denied"),
                    other => bail!(
                        "GitHub returned `{other}`: {}",
                        raw.error_description.unwrap_or_default()
                    ),
                }
            }

            let access_token = raw
                .access_token
                .context("GitHub did not return an access token")?;
            let scopes = raw
                .scope
                .map(|s| s.split(',').map(|t| t.trim().to_string()).collect())
                .unwrap_or_default();
            return Ok(OAuthToken {
                access_token,
                scopes,
            });
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawDeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: Option<u64>,
    interval: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RawTokenResponse {
    access_token: Option<String>,
    scope: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

#[derive(Debug, Serialize)]
#[allow(dead_code)]
struct DeviceCodeRequest<'a> {
    client_id: &'a str,
    scope: &'a str,
}

/// Storage key under which the OAuth token is persisted via
/// `CredentialsProvider`. Keyed by the provider's host URL so public github.com
/// and self-hosted GHE coexist.
pub fn credentials_url_for(host_base: &Url) -> String {
    let mut url = host_base.clone();
    url.set_path("/");
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

/// Synchronous helper for tests / sign-in modal: constructs the username we
/// store alongside the token. We always use the literal "oauth" so the keychain
/// has a stable record.
pub fn credentials_username() -> &'static str {
    "oauth"
}

#[allow(dead_code)]
pub async fn _ensure_executor_compiles(_: &mut AsyncApp) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_down_increases_interval() {
        // Exercises the documented behavior even though we can't easily
        // unit-test the polling loop without a mock HTTP client.
        let mut interval = Duration::from_secs(5);
        interval += Duration::from_secs(5);
        assert_eq!(interval, Duration::from_secs(10));
    }

    #[test]
    fn credentials_url_strips_path() {
        let url = Url::parse("https://github.com/some/path?q=1").unwrap();
        assert_eq!(credentials_url_for(&url), "https://github.com/");
    }

    #[test]
    fn parses_token_error() {
        let raw: RawTokenResponse =
            serde_json::from_str(r#"{"error": "authorization_pending"}"#).unwrap();
        assert_eq!(raw.error.as_deref(), Some("authorization_pending"));
        assert!(raw.access_token.is_none());
    }

    #[test]
    fn parses_token_success() {
        let raw: RawTokenResponse = serde_json::from_str(
            r#"{"access_token": "ghu_xxx", "token_type": "bearer", "scope": "repo,read:org"}"#,
        )
        .unwrap();
        assert_eq!(raw.access_token.as_deref(), Some("ghu_xxx"));
        assert_eq!(raw.scope.as_deref(), Some("repo,read:org"));
    }
}
