//! A catalog default is a suggestion for a new chat, never a fallback for a bound one.
use super::agent::{Config, ProviderItem};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    #[default]
    Direct,
    Azure,
    Local,
    Copilot,
    CopilotByok,
}

impl Kind {
    pub fn copilot(self) -> bool {
        matches!(self, Self::Copilot | Self::CopilotByok)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Wire {
    #[default]
    Chat,
    Responses,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Auth {
    #[default]
    Key,
    Entra,
    Vault,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Mode {
    pub kind: Kind,
    pub wire: Wire,
    pub auth: Auth,
    pub revision: u64,
    pub account: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub source: String,
    pub files: Vec<String>,
    pub head: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Route {
    pub version: u8,
    pub provider: String,
    pub model: String,
    pub endpoint: String,
    pub mode: Mode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<String>,
    #[serde(default)]
    pub review: Option<Review>,
}

impl Mode {
    pub fn endpoint(&self, base: &str) -> Result<String, String> {
        if self.kind != Kind::Azure && self.auth != Auth::Key {
            return Err("Entra and vault bindings require an Azure deployment.".into());
        }
        if self.kind == Kind::Copilot {
            if !base.is_empty() {
                return Err("A Copilot account does not use a custom endpoint.".into());
            }
            if self.account.len() > 100
                || !self
                    .account
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            {
                return Err("Enter a GitHub login, without an @ prefix.".into());
            }
            return Ok(String::new());
        }
        let mut url = reqwest::Url::parse(base.trim()).map_err(|_| "Enter a valid provider base URL.")?;
        if !matches!(url.scheme(), "https" | "http")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("Use an HTTP(S) base URL without credentials, query or fragment.".into());
        }
        let host = url.host_str().unwrap_or_default();
        match self.kind {
            Kind::Azure => {
                let valid = [".openai.azure.com", ".services.ai.azure.com"]
                    .iter()
                    .any(|suffix| host.strip_suffix(suffix).is_some_and(valid_resource));
                if !valid
                    || url.scheme() != "https"
                    || url.port().is_some()
                    || !matches!(url.path().trim_end_matches('/'), "" | "/openai/v1")
                {
                    return Err(
                        "Use the HTTPS Azure OpenAI or Foundry resource URL, optionally ending in /openai/v1."
                            .into(),
                    );
                }
                url.set_path("/openai/v1");
            }
            Kind::Local => {
                if !matches!(host, "127.0.0.1" | "[::1]") {
                    return Err("Use the explicit loopback address of the installed local model service.".into());
                }
                if url.path() == "/" {
                    url.set_path("/v1");
                }
            }
            Kind::CopilotByok if url.scheme() != "https" && !matches!(host, "127.0.0.1" | "[::1]") => {
                return Err("Copilot BYOK requires HTTPS or an explicit loopback endpoint.".into());
            }
            _ => {}
        }
        Ok(url.as_str().trim_end_matches('/').to_owned())
    }
}

fn valid_resource(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl Route {
    pub fn new(p: &ProviderItem, model: &str) -> Result<Self, String> {
        if !p.serves(model) || model.is_empty() {
            return Err("This model is no longer enabled on its provider. Select a model explicitly.".into());
        }
        if model.len() > 256 || model.chars().any(char::is_control) {
            return Err("Invalid model ID.".into());
        }
        Ok(Self {
            version: 1,
            provider: p.id.clone(),
            model: model.to_string(),
            endpoint: p.mode.endpoint(&p.base_url)?,
            mode: p.mode.clone(),
            grant: None,
            review: None,
        })
    }

    pub fn resolve(cfg: &Config, model: &str, provider: &str) -> Result<Self, String> {
        let p = if provider.is_empty() {
            let mut matches = cfg.providers.iter().filter(|p| p.serves(model));
            let first = matches.next();
            if matches.next().is_some() {
                return Err("More than one provider offers this model. Select a provider explicitly.".into());
            }
            first
        } else {
            cfg.provider(provider)
        };
        let route = Self::new(p.ok_or("Select a model and its provider before sending.")?, model)?;
        route.check_plugins(&cfg.disabled_plugins)?;
        Ok(route)
    }

    pub(crate) fn check_plugins(&self, disabled: &[String]) -> Result<(), String> {
        for id in self.plugins() {
            if disabled.iter().any(|name| name == id) {
                return Err(format!(
                    "{id} is disabled. Enable it in Extensions or start a new chat."
                ));
            }
        }
        Ok(())
    }

    pub fn plugins(&self) -> &'static [&'static str] {
        match self.mode.kind {
            Kind::Local => &["included:local"],
            Kind::Azure => match self.mode.auth {
                Auth::Key => &["included:foundry"],
                Auth::Entra => &["included:foundry", "included:identity"],
                Auth::Vault => &["included:foundry", "included:identity", "included:vault"],
            },
            _ => &[],
        }
    }

    pub fn same_destination(&self, next: &Self) -> bool {
        self.version == next.version
            && self.provider == next.provider
            && self.endpoint == next.endpoint
            && self.mode == next.mode
    }

    pub(crate) fn check(&self, cfg: &Config) -> Result<(), String> {
        let current = Self::resolve(cfg, &self.model, &self.provider)?;
        if !self.same_destination(&current) {
            return Err("This chat's connection changed. Start a new chat on the new connection.".into());
        }
        Ok(())
    }

    pub fn apply(&self, cfg: &mut Config) -> Result<(), String> {
        self.check(cfg)?;
        cfg.use_model(&self.model, &self.provider);
        cfg.base_url = self.endpoint.clone();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_azure_origin_is_not_a_generic_bearer_destination() {
        let mode = Mode {
            kind: Kind::Azure,
            auth: Auth::Entra,
            ..Mode::default()
        };
        assert_eq!(
            mode.endpoint("https://team.openai.azure.com/openai/v1/").unwrap(),
            "https://team.openai.azure.com/openai/v1"
        );
        for bad in [
            "https://a.openai.azure.com.example.org",
            "https://api.openai.com",
            "https://a.services.ai.azure.com/custom",
            "http://team.openai.azure.com",
            "https://a.openai.azure.com:899",
            "https://a.openai.azure.com/?key=x",
        ] {
            assert!(mode.endpoint(bad).is_err());
        }
    }

    #[test]
    fn local_is_an_explicit_loopback_not_a_friendly_hostname() {
        let local = Mode {
            kind: Kind::Local,
            ..Mode::default()
        };
        assert_eq!(
            local.endpoint("http://127.0.0.1:5764").unwrap(),
            "http://127.0.0.1:5764/v1"
        );
        assert!(local.endpoint("https://local.test").is_err());
        assert!(local.endpoint("http://127.0.0.1@remote.test").is_err());
    }
}
