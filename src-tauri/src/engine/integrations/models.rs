use super::{client, request_json, Grant, Operation};
use crate::engine::{
    approval,
    route::{Auth, Kind, Route},
};
use serde_json::{json, Value};
use std::sync::atomic::AtomicBool;

pub(super) fn operations() -> Vec<Operation> {
    let none = json!({"type":"object","properties":{},"additionalProperties":false});
    let mut list = vec![
        Operation::read(
            "foundry",
            "foundry_deployments",
            "List model deployments in the approved Foundry account.",
            none.clone(),
        ),
        Operation::read(
            "foundry",
            "foundry_model_info",
            "Check metadata for one approved deployment.",
            json!({"type":"object","properties":{"deployment":{"type":"string","maxLength":128}},"required":["deployment"],"additionalProperties":false}),
        ),
        Operation::read(
            "foundry",
            "foundry_check_connection",
            "Check management read access without running inference.",
            none.clone(),
        ),
        Operation::read(
            "vault",
            "vault_binding_status",
            "Check whether this deployment has an approved credential reference. Never returns a value.",
            none.clone(),
        ),
    ];
    for (name, description) in [
        ("local_model_status", "Check the selected loopback inference service."),
        (
            "local_models",
            "List models on the selected loopback inference service.",
        ),
        (
            "local_model_capabilities",
            "Report advertised context and reasoning capability of the selected local model.",
        ),
    ] {
        list.push(Operation::read("local", name, description, none.clone()));
    }
    list
}

fn safe_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-/:".contains(&b))
}

fn deployments(body: &Value, selected: Option<&str>) -> Result<Value, String> {
    let rows = body["value"].as_array().ok_or("Invalid deployment listing.")?;
    let mut items = Vec::new();
    for row in rows {
        let Some(name) = row["name"].as_str().filter(|s| safe_id(s)) else {
            continue;
        };
        if selected.is_some_and(|s| s != name) {
            continue;
        }
        let model = &row["properties"]["model"];
        items.push(
            json!({"deployment":name, "model":model["name"].as_str().filter(|s| safe_id(s)),
            "version":model["version"].as_str().filter(|s| safe_id(s))}),
        );
        if items.len() == 20 {
            break;
        }
    }
    Ok(json!({"partial":!body["nextLink"].is_null() || rows.len() > 20, "deployments":items}))
}

pub(super) async fn execute(
    name: &str,
    args: &Value,
    route: &Route,
    grant: Option<&Grant>,
    stop: &AtomicBool,
) -> Result<Value, String> {
    if name.starts_with("local_") {
        if route.mode.kind != Kind::Local || route.mode.endpoint(&route.endpoint)? != route.endpoint {
            return Err("Select an approved loopback endpoint first.".into());
        }
        let local = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|_| "Local service client unavailable.")?;
        let response = request_json(local.get(format!("{}/models", route.endpoint)), stop).await?;
        let models = crate::engine::provider::parse_models(&response);
        return match name {
            "local_models" => Ok(
                json!({"models": models.iter().filter(|m| safe_id(&m.id)).take(20).map(|m| &m.id).collect::<Vec<_>>(), "partial":models.len() > 20}),
            ),
            "local_model_status" => {
                Ok(json!({"reachable":true, "listed":models.iter().any(|m| m.id == route.model)}))
            }
            "local_model_capabilities" => {
                let model = models
                    .iter()
                    .find(|m| m.id == route.model)
                    .ok_or("Selected model is not listed.")?;
                Ok(json!({"context_window":model.context_window, "reasoning":model.reasoning}))
            }
            _ => Err("Unknown local operation.".into()),
        };
    }
    let grant = grant.ok_or("connection_required: bind this project in Settings.")?;
    if name == "vault_binding_status" {
        return Ok(
            json!({"configured":grant.binding.allows("vault") && route.mode.auth == Auth::Vault,
            "purpose":"Selected Azure inference connection only"}),
        );
    }
    let b = &grant.binding;
    let url = format!("https://management.azure.com/subscriptions/{}/resourceGroups/{}/providers/Microsoft.CognitiveServices/accounts/{}/deployments?api-version=2025-06-01",
        b.subscription, b.resource_group, b.foundry_resource);
    let token = grant.token("management", stop).await?;
    let response = request_json(client()?.get(url).bearer_auth(token), stop).await?;
    if name == "foundry_check_connection" {
        return Ok(json!({"listing_available":response["value"].is_array(), "inference_checked":false}));
    }
    deployments(&response, args["deployment"].as_str())
}

pub(super) async fn inference_key(grant: &Grant, route: &Route, stop: &AtomicBool) -> Result<String, String> {
    let b = &grant.binding;
    b.validate(route)?;
    match route.mode.auth {
        Auth::Entra => grant.token("inference", stop).await,
        Auth::Vault => {
            approval::confirm(&format!(
                "Use the approved reference in vault {} for this single run?\n\nDestination: {}\nDeployment: {}\nThe model cannot see the key. Azure inference can incur charges.",
                b.vault, route.endpoint, route.model), stop)?;
            let token = grant.token("vault", stop).await?;
            let url = format!(
                "https://{}.vault.azure.net/secrets/{}?api-version=7.4",
                b.vault, b.secret
            );
            let mut data = request_json(client()?.get(url).bearer_auth(token), stop).await?;
            match data.get_mut("value").map(Value::take) {
                Some(Value::String(s))
                    if !s.is_empty() && s.len() <= 4096 && s.bytes().all(|b| b.is_ascii_graphic()) =>
                {
                    Ok(s)
                }
                _ => Err("Vault did not return a usable credential.".into()),
            }
        }
        Auth::Key => Err("No delegated credential selected.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_only_known_deployment_fields_and_never_follows_a_returned_url() {
        let body = json!({"value":[{"name":"chat-east","properties":{"model":{"name":"gpt","version":"abc"},"tags":"private-marker"}},
            {"name":"chat-west","properties":{"model":{"name":"gpt"}}}], "nextLink":"https://private-marker.example"});
        let result = deployments(&body, Some("chat-east")).unwrap();
        assert_eq!(result["deployments"].as_array().unwrap().len(), 1);
        assert_eq!(result["deployments"][0]["deployment"], "chat-east");
        assert_eq!(result["partial"], true);
        assert!(!result.to_string().contains("private-marker"));
    }
}
