//! Keep the bearer key out of SDK options, session state and the runtime.
//! The official SDK routes model-layer traffic to this connection handler.

use crate::wire::{Failure, MAX_TEXT};
use async_trait::async_trait;
use copilot_sdk::copilot_request_handler::{
    CopilotHttpRequest, CopilotHttpResponse, CopilotRequestContext, CopilotRequestError,
    CopilotRequestHandler, CopilotWebSocketHandler, CopilotWebSocketResponse,
};
use copilot_sdk::{NamedProviderConfig, ProviderModelConfig, SessionInferenceOptions};
use futures_util::StreamExt;
use reqwest::{Client, Url};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const PROVIDER: &str = "e-endpoint";

pub struct Endpoint {
    base: String,
    url: Url,
    key: String,
    wire: String,
    model: String,
    session: String,
    tools: HashSet<String>,
    client: Client,
    failed: AtomicBool,
}

impl Endpoint {
    pub fn new(
        base: &str,
        key: &str,
        wire: &str,
        model: &str,
        session: &str,
        tools: HashSet<String>,
    ) -> Result<Self, Failure> {
        let suffix = match wire {
            "completions" => "chat/completions",
            "responses" => "responses",
            _ => return Err(Failure::Provider),
        };
        let base = base.trim_end_matches('/');
        let parsed = Url::parse(base).map_err(|_| Failure::Provider)?;
        let local = matches!(parsed.host_str(), Some("127.0.0.1" | "[::1]"));
        if !(parsed.scheme() == "https" || (local && key.is_empty() && parsed.scheme() == "http"))
            || parsed.host().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || base.contains('\\')
            || key.chars().any(|c| c.is_whitespace() || c.is_control())
            || (!local && key.is_empty())
            || matches!(model, "auto" | "fusion")
        {
            return Err(Failure::Provider);
        }
        let url = Url::parse(&format!("{base}/{suffix}")).map_err(|_| Failure::Provider)?;
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(300))
            .build()
            .map_err(|_| Failure::Provider)?;
        Ok(Self {
            base: base.into(),
            url,
            key: key.into(),
            wire: wire.into(),
            model: model.into(),
            session: session.into(),
            tools,
            client,
            failed: AtomicBool::new(false),
        })
    }

    pub fn binding(&self) -> String {
        format!("{}:{}", self.wire, self.url)
    }

    pub fn configure(&self, options: SessionInferenceOptions) -> SessionInferenceOptions {
        options
            .with_default_provider(PROVIDER)
            .with_providers(vec![
                NamedProviderConfig::new(PROVIDER, &self.base)
                    .with_provider_type("openai")
                    .with_wire_api(&self.wire)
                    .with_transport("http")
                    .with_allow_request_rewrites(false),
            ])
            .with_models(vec![
                ProviderModelConfig::new(&self.model, PROVIDER).with_wire_model(&self.model),
            ])
    }

    fn request(
        &self,
        session: Option<&str>,
        url: &str,
        bytes: &[u8],
    ) -> Result<reqwest::RequestBuilder, Failure> {
        if self.failed.load(Ordering::Acquire)
            || session != Some(self.session.as_str())
            || Url::parse(url).ok().as_ref() != Some(&self.url)
            || bytes.len() > 8 * MAX_TEXT
        {
            return Err(Failure::Policy);
        }
        let mut json: Value = serde_json::from_slice(bytes).map_err(|_| Failure::Protocol)?;
        if json["model"] != self.model
            || json["background"] == true
            || !json["previous_response_id"].is_null()
            || !json["conversation"].is_null()
        {
            return Err(Failure::Policy);
        }
        if let Some(tools) = json.get("tools").filter(|v| !v.is_null()) {
            for tool in tools.as_array().ok_or(Failure::Policy)? {
                let name = if self.wire == "responses" {
                    &tool["name"]
                } else {
                    &tool["function"]["name"]
                };
                if tool["type"] != "function"
                    || !name.as_str().is_some_and(|n| self.tools.contains(n))
                {
                    return Err(Failure::Policy);
                }
            }
        }
        if self.wire == "responses" || json.get("store").is_some() {
            json["store"] = Value::Bool(false);
        }
        let body = serde_json::to_vec(&json).map_err(|_| Failure::Protocol)?;
        let mut post = self
            .client
            .post(self.url.clone())
            .header("Content-Type", "application/json")
            .body(body);
        if !self.key.is_empty() {
            post = post.bearer_auth(&self.key);
        }
        Ok(post)
    }

    async fn send(
        &self,
        post: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, CopilotRequestError> {
        match post.send().await {
            Ok(response) if response.status().is_success() => Ok(response),
            _ => {
                self.failed.store(true, Ordering::Release);
                Err(refused())
            }
        }
    }
}

fn refused() -> CopilotRequestError {
    CopilotRequestError::message(
        "The selected e endpoint rejected or could not complete this request.",
    )
}

#[async_trait]
impl CopilotRequestHandler for Endpoint {
    async fn send_request(
        &self,
        request: CopilotHttpRequest,
        ctx: &CopilotRequestContext,
    ) -> Result<CopilotHttpResponse, CopilotRequestError> {
        if request.method != "POST" || ctx.parent_agent_id.is_some() {
            return Err(refused());
        }
        let post = self
            .request(ctx.session_id.as_deref(), &request.url, &request.body)
            .map_err(|_| refused())?;
        let response = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(refused()),
            response = self.send(post) => response?,
        };
        let status = response.status().as_u16();
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(kind) = response.headers().get("content-type") {
            headers.insert("content-type", kind.clone());
        }
        let mut remaining = 16 * MAX_TEXT;
        let stream = response
            .bytes_stream()
            .take_until(ctx.cancel.clone().cancelled_owned())
            .map(move |chunk| {
                let chunk = chunk.map_err(|_| refused())?;
                remaining = remaining.checked_sub(chunk.len()).ok_or_else(refused)?;
                Ok(chunk)
            });
        Ok(CopilotHttpResponse::new(
            status,
            None,
            headers,
            Box::pin(stream),
        ))
    }

    async fn open_websocket(
        &self,
        _: &CopilotRequestContext,
        _: CopilotWebSocketResponse,
    ) -> Result<Box<dyn CopilotWebSocketHandler>, CopilotRequestError> {
        Err(refused())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_selected_session_model_url_and_function_tools_get_a_key() {
        let endpoint = Endpoint::new(
            "https://byok.invalid/v1",
            "fixture",
            "responses",
            "same-model",
            "s1",
            HashSet::from(["read_file".into()]),
        )
        .unwrap();
        let url = "https://byok.invalid/v1/responses";
        let body = br#"{"model":"same-model","store":true,"tools":[{"type":"function","name":"read_file"}]}"#;
        let request = endpoint
            .request(Some("s1"), url, body)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(request.headers()["authorization"], "Bearer fixture");
        let json: Value =
            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(json["store"], false);
        assert!(endpoint.request(Some("s2"), url, body).is_err());
        assert!(
            endpoint
                .request(Some("s1"), "https://other.invalid/v1/responses", body)
                .is_err()
        );
        for denied in [
            json!({"model":"other-model"}),
            json!({"model":"same-model","tools":[{"type":"web_search"}]}),
            json!({"model":"same-model","tools":[{"type":"function","name":"write_file"}]}),
            json!({"model":"same-model","previous_response_id":"other-conversation"}),
        ] {
            assert!(
                endpoint
                    .request(Some("s1"), url, &serde_json::to_vec(&denied).unwrap())
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn rejected_provider_does_not_redirect_or_retry() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let endpoint = Endpoint::new(&base, "", "completions", "m", "s", HashSet::new()).unwrap();
        let make = || endpoint.request(Some("s"), endpoint.url.as_str(), br#"{"model":"m"}"#);
        let fake = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 2048];
            let n = socket.read(&mut bytes).await.unwrap();
            assert!(bytes[..n].starts_with(b"POST /v1/chat/completions "));
            socket.write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        };
        let (response, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(endpoint.send(make().unwrap()), fake)
        })
        .await
        .unwrap();
        assert!(response.is_err() && make().is_err());
    }
}
