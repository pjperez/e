//! User-initiated GitHub OAuth device flow, separate from serving a turn.
//! Empty SDK mode disables the OS keychain in the runtime, so never ask the
//! runtime to sign in, persist a token or discover an existing CLI login.

use crate::wire::Failure;
use copilot_sdk::{
    GitHubToken, GitHubTokenProvider, GitHubTokenProviderArgs, GitHubTokenProviderResult,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::IsTerminal;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Deserialize, Serialize)]
pub struct Account {
    pub id: u64,
    pub login: String,
    token: String,
    expires: Option<u64>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn entry() -> Result<keyring::Entry, Failure> {
    if !cfg!(windows) {
        return Err(Failure::Version);
    }
    keyring::Entry::new("e-copilot", "github.com").map_err(|_| Failure::Account)
}

pub fn github(host: &str) -> bool {
    matches!(
        host.trim_end_matches('/'),
        "https://github.com" | "github.com"
    )
}

impl Account {
    pub fn load() -> Result<Self, Failure> {
        let secret = entry()?.get_password().map_err(|_| Failure::Account)?;
        let account: Self = serde_json::from_str(&secret).map_err(|_| Failure::Account)?;
        account.validate()?;
        Ok(account)
    }

    fn remaining(&self) -> u64 {
        // Never lease even a non-expiring OAuth token beyond one day.
        self.expires
            .map_or(86400, |t| t.saturating_sub(now()).min(86400))
    }

    fn validate(&self) -> Result<(), Failure> {
        if self.id == 0
            || self.login.is_empty()
            || self.login.chars().any(char::is_control)
            || self.remaining() <= 3600
            || !(self.token.starts_with("gho_") || self.token.starts_with("ghu_"))
        {
            return Err(Failure::Account);
        }
        Ok(())
    }

    pub fn provider(self: Arc<Self>, session: String) -> Arc<dyn GitHubTokenProvider> {
        Arc::new(move |args: GitHubTokenProviderArgs| {
            let authorized = github(&args.host) && args.session_id.as_deref() == Some(&session);
            let account = self.clone();
            async move {
                if !authorized || account.validate().is_err() {
                    return Ok(GitHubTokenProviderResult::Cancelled);
                }
                Ok(GitHubTokenProviderResult::Token(GitHubToken::new(
                    account.token.clone(),
                    account.remaining() as i64,
                )))
            }
        })
    }
}

pub fn sign_out() -> Result<(), Failure> {
    match entry()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(_) => Err(Failure::Account),
    }
}

#[derive(Deserialize)]
struct Code {
    device_code: String,
    user_code: String,
    verification_uri: String,
    interval: u64,
    expires_in: u64,
}

#[derive(Deserialize)]
struct Grant {
    error: Option<String>,
    access_token: Option<String>,
    scope: Option<String>,
    expires_in: Option<u64>,
}

#[derive(Deserialize)]
struct User {
    id: u64,
    login: String,
}

async fn request<T: DeserializeOwned>(builder: reqwest::RequestBuilder) -> Result<T, Failure> {
    let mut response = builder
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|_| Failure::Account)?;
    if !response.status().is_success() {
        return Err(Failure::Account);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Account)? {
        if bytes.len() + chunk.len() > 32 * 1024 {
            return Err(Failure::Account);
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| Failure::Account)
}

pub async fn sign_in(client_id: &str) -> Result<(), Failure> {
    if !cfg!(windows)
        || !std::io::stdin().is_terminal()
        || !std::io::stderr().is_terminal()
        || !(8..=128).contains(&client_id.len())
        || !client_id.bytes().all(|c| c.is_ascii_alphanumeric())
    {
        return Err(Failure::Account);
    }
    let client = reqwest::Client::builder()
        .user_agent("e-copilot")
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| Failure::Account)?;
    let device: Code = request(
        client
            .post("https://github.com/login/device/code")
            .form(&[("client_id", client_id), ("scope", "read:user")]),
    )
    .await?;
    if device.verification_uri != "https://github.com/login/device"
        || device.user_code.len() != 9
        || !device
            .user_code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(Failure::Account);
    }
    eprintln!(
        "Sign in at https://github.com/login/device with code {}. Verify the app and account before approving.",
        device.user_code
    );
    let expires = Instant::now() + Duration::from_secs(device.expires_in.min(900));
    let mut interval = device.interval.max(1);
    while interval <= expires.saturating_duration_since(Instant::now()).as_secs() {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        let grant: Grant = request(
            client
                .post("https://github.com/login/oauth/access_token")
                .form(&[
                    ("client_id", client_id),
                    ("device_code", &device.device_code),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ]),
        )
        .await?;
        match grant.error.as_deref() {
            Some("authorization_pending") => continue,
            Some("slow_down") => {
                interval += 5;
                continue;
            }
            Some(_) => return Err(Failure::Account),
            None => {}
        }
        if !matches!(grant.scope.as_deref(), None | Some("" | "read:user")) {
            return Err(Failure::Account);
        }
        let token = grant.access_token.ok_or(Failure::Account)?;
        let user: User = request(
            client
                .get("https://api.github.com/user")
                .bearer_auth(&token),
        )
        .await?;
        let account = Account {
            id: user.id,
            login: user.login,
            token,
            expires: grant
                .expires_in
                .map(|seconds| now().saturating_add(seconds)),
        };
        account.validate()?;
        let secret = serde_json::to_string(&account).map_err(|_| Failure::Account)?;
        entry()?
            .set_password(&secret)
            .map_err(|_| Failure::Account)?;
        eprintln!(
            "Signed in as {} for e. Copilot entitlement is checked on use.",
            account.login
        );
        return Ok(());
    }
    Err(Failure::Account)
}

#[cfg(test)]
mod tests {
    use super::*;
    use copilot_sdk::GitHubTokenRequestReason;

    #[tokio::test]
    async fn account_provider_is_scoped_to_github_and_the_requested_session() {
        let user = Arc::new(Account {
            id: 7,
            login: "fixture".into(),
            token: "gho_fixture".into(),
            expires: None,
        });
        let provider = user.provider("one".into());
        for (host, session, allow) in [
            ("https://github.com", Some("one"), true),
            ("github.com", Some("two"), false),
            ("github.com", None, false),
            ("github.com.invalid", Some("one"), false),
        ] {
            let result = provider
                .get_token(GitHubTokenProviderArgs {
                    host: host.into(),
                    session_id: session.map(Into::into),
                    reason: GitHubTokenRequestReason::Initial,
                })
                .await
                .unwrap();
            assert_eq!(matches!(result, GitHubTokenProviderResult::Token(_)), allow);
        }
    }
}
