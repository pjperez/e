use crate::auth::{self, Account};
use crate::byok::{Endpoint, PROVIDER};
use crate::package::State;
use crate::turn::{self, Bridge};
use crate::wire::{self, Auth, Command, Event, Failure, Inbox, Start};
use copilot_sdk::rpc::RemoteSessionMode;
use copilot_sdk::session::Session;
use copilot_sdk::{
    CapiSessionOptions, Client, ClientMode, ClientOptions, CreateSessionOptions, DeferMode,
    ImageGenerationConfig, InfiniteSessionConfig, LargeToolOutputConfig, LogLevel,
    MemoryConfiguration, ProgrammaticToolCallingConfig, ResumeSessionOptions, RuntimeConnection,
    SDK_PROTOCOL_VERSION, SessionGitHubOptions, SessionInferenceOptions, SessionToolOptions,
    SpawnedProcessOptions, Tool, ToolSearchConfig, ToolSet,
};
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::timeout;

#[cfg(test)]
mod tests;

const NAME: &str = "e-copilot";

fn options(program: &Path, home: &Path) -> ClientOptions {
    let mut env: Vec<(&str, OsString)> = [
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
    ]
    .into_iter()
    .map(|name| (name, home.as_os_str().to_owned()))
    .collect();
    if let Some(root) = std::env::var_os("SystemRoot") {
        env.push(("SystemRoot", root));
    }
    env.push(("COPILOT_GITHUB_TELEMETRY_DISABLED", "true".into()));
    env.push(("OTEL_SDK_DISABLED", "true".into()));
    let process = SpawnedProcessOptions::new()
        .with_program(program.to_owned())
        .with_env(env)
        .with_working_directory(home)
        .with_owned(|owned| {
            owned
                .with_base_directory(home)
                .with_session_idle_timeout_seconds(120)
        });
    ClientOptions::new(ClientMode::Empty)
        .with_runtime(RuntimeConnection::SpawnedStdio(process))
        .with_github(|g| g.with_use_logged_in_user(false))
        .with_observability(|g| {
            g.with_disable_client_telemetry(true)
                .with_log_level(LogLevel::None)
        })
}

pub async fn open(
    program: &Path,
    home: &Path,
    endpoint: Option<Arc<Endpoint>>,
) -> Result<Client, Failure> {
    let mut opts = options(program, home);
    if let Some(endpoint) = endpoint {
        opts = opts.with_models(|m| m.with_request_handler(endpoint));
    }
    timeout(Duration::from_secs(20), async {
        let client = Client::start(opts).await.map_err(|_| Failure::Version)?;
        verify_status(&client).await?;
        Ok(client)
    })
    .await
    .map_err(|_| Failure::Timeout)?
}

async fn verify_status(client: &Client) -> Result<(), Failure> {
    let status = client.get_status().await.map_err(|_| Failure::Version)?;
    if status.protocol_version != SDK_PROTOCOL_VERSION || status.version != wire::RUNTIME {
        client.force_stop();
        return Err(Failure::Version);
    }
    Ok(())
}

pub async fn close(client: &Client) -> Result<(), Failure> {
    if matches!(
        timeout(Duration::from_secs(8), client.stop()).await,
        Ok(Ok(()))
    ) {
        Ok(())
    } else {
        client.force_stop();
        Err(Failure::Interrupted)
    }
}

enum Route {
    Account(Arc<Account>),
    Byok(Arc<Endpoint>),
}

impl Route {
    fn resolve(start: &Start, allowed: &HashSet<String>) -> Result<Self, Failure> {
        match &start.auth {
            Auth::Account => {
                let user = Account::load()?;
                check_login(start, &user.login)?;
                Ok(Self::Account(Arc::new(user)))
            }
            Auth::Byok { base, key, wire } => Ok(Self::Byok(Arc::new(Endpoint::new(
                base,
                key,
                wire,
                &start.model,
                &start.session,
                allowed.clone(),
            )?))),
        }
    }

    fn binding(&self) -> String {
        match self {
            Self::Account(user) => format!("github.com:{}", user.id),
            Self::Byok(endpoint) => endpoint.binding(),
        }
    }

    fn settings(&self, start: &Start) -> (String, SessionGitHubOptions, SessionInferenceOptions) {
        let inference = SessionInferenceOptions::new().with_allow_multiple_tool_calls(false);
        let github = SessionGitHubOptions::new()
            .with_telemetry_enabled(false)
            .with_interactive_user(true)
            .with_capi(
                CapiSessionOptions::new()
                    .with_enabled(matches!(self, Self::Account(_)))
                    .with_enable_web_socket_responses(false),
            );
        match self {
            Self::Account(account) => (
                start.model.clone(),
                github.with_token_provider(account.clone().provider(start.session.clone())),
                inference,
            ),
            Self::Byok(endpoint) => (
                format!("{PROVIDER}/{}", start.model),
                github,
                endpoint.configure(inference),
            ),
        }
    }
}

fn check_login(start: &Start, actual: &str) -> Result<(), Failure> {
    if start
        .expected_login
        .as_deref()
        .is_some_and(|expected| !expected.eq_ignore_ascii_case(actual))
    {
        return Err(Failure::Identity);
    }
    Ok(())
}

fn declarations(start: &Start, bridge: Arc<Bridge>) -> Result<SessionToolOptions, Failure> {
    let mut custom = ToolSet::new();
    let mut tools = Vec::new();
    for schema in &start.tools {
        let f = &schema["function"];
        let name = f["name"].as_str().ok_or(Failure::Policy)?;
        custom = custom.add_custom(name).map_err(|_| Failure::Policy)?;
        // Only these custom callbacks defer all authorization to e. SDK-owned
        // permission requests, including unknown kinds, are always denied.
        let mut tool = Tool::new(name)
            .with_description(f["description"].as_str().unwrap_or_default())
            .with_overrides_built_in_tool(true)
            .with_defer(DeferMode::Never)
            .with_skip_permission(true)
            .with_handler(bridge.clone());
        tool.parameters = copilot_sdk::tool::try_tool_parameters(f["parameters"].clone())
            .map_err(|_| Failure::Policy)?;
        tools.push(tool);
    }
    Ok(SessionToolOptions::new()
        .with_definitions(tools)
        .with_available_tools(custom.into_vec())
        .with_excluded_tools(["builtin:*", "mcp:*"])
        .with_manage_schedule_enabled(false)
        .with_large_output(LargeToolOutputConfig::default().with_enabled(false))
        .with_image_generation(ImageGenerationConfig::default().with_enabled(false))
        .with_programmatic_tool_calling(
            ProgrammaticToolCallingConfig::default().with_enabled(false),
        )
        .with_search(ToolSearchConfig::default().with_enabled(false)))
}

#[expect(
    deprecated,
    reason = "Explicitly turn off v1 remote export/steering in the pinned runtime"
)]
async fn session(
    client: &Client,
    start: &Start,
    route: &Route,
    home: &Path,
    bridge: Arc<Bridge>,
) -> Result<Session, Failure> {
    let (model, github, inference) = route.settings(start);
    let tools = declarations(start, bridge)?;
    // The SDK has distinct create/resume option types. Apply one policy to
    // both, including all non-persistent options on cold resume.
    macro_rules! restricted {
        ($options:expr) => {
            $options
                .with_client_name(NAME)
                .with_working_directory(home)
                .with_config_directory(home)
                .with_enable_config_discovery(false)
                .with_remote_session(RemoteSessionMode::Off)
                .with_model(&model)
                .with_policy(|p| p.with_allowed_models([model.as_str()]))
                .with_inference(|_| inference)
                .with_github(|_| github)
                .with_events(|e| {
                    e.with_streaming(true)
                        .with_include_sub_agent_streaming_events(false)
                })
                .with_tools(|_| tools)
                .with_permissions(|p| p.deny_all_permissions())
                .with_mcp(|m| {
                    m.with_servers(Default::default())
                        .with_enable_apps(false)
                        .with_disabled_servers(["github"])
                })
                .with_extensions(|e| e.with_enabled(false))
                .with_agents(|a| {
                    a.with_included_builtin_agents(Vec::<String>::new())
                        .with_local_discovery_only(true)
                })
                .with_skills(|s| s.with_enabled(false))
                .with_hooks(|h| {
                    h.with_enable_repository_hooks(false)
                        .with_enable_host_hooks(false)
                })
                .with_git(|g| g.with_enable_host_git_operations(false))
                .with_filesystem(|f| f.with_track_file_changes(false))
                .with_instructions(|i| {
                    i.with_skip_custom_instructions(true)
                        .with_on_demand_discovery(false)
                })
                .with_state(|s| {
                    s.with_skip_embedding_retrieval(true)
                        .with_enable_cross_session_store(false)
                        .with_memory(MemoryConfiguration::disabled())
                        .with_infinite_sessions(InfiniteSessionConfig::new().with_enabled(false))
                })
                .with_execution(|e| e.with_max_tool_turns(40))
        };
    }
    let id = start.session.as_str().into();
    let session = if start.resume {
        let meta = client
            .get_session_metadata(&id)
            .await
            .map_err(|_| Failure::State)?
            .ok_or(Failure::State)?;
        if meta.is_remote
            || meta.session_id != id
            || meta.client_name.as_deref() != Some(NAME)
            || meta
                .last_client_name
                .as_deref()
                .is_some_and(|name| name != NAME)
        {
            return Err(Failure::State);
        }
        client
            .resume_session(restricted!(
                ResumeSessionOptions::new(id)
                    .with_allow_transcript_recovery(false)
                    .with_continue_pending_work(false)
            ))
            .await
            .map_err(|_| Failure::State)?
    } else {
        client
            .create_session(restricted!(
                CreateSessionOptions::default()
                    .with_session_id(id)
                    .with_name("e")
            ))
            .await
            .map_err(|_| match route {
                Route::Account(_) => Failure::Account,
                Route::Byok(_) => Failure::Provider,
            })?
    };
    if session.id().as_str() != start.session {
        return Err(Failure::State);
    }
    let rpc = session.rpc();
    let status = rpc
        .git_hub_auth()
        .get_status()
        .await
        .map_err(|_| Failure::Account)?;
    match route {
        Route::Account(user)
            if status.is_authenticated
                && status.has_git_hub_token != Some(false)
                && status.host.as_deref().is_none_or(auth::github) =>
        {
            let actual = status.login.as_deref().ok_or(Failure::Account)?;
            check_login(start, actual)?;
            if !actual.eq_ignore_ascii_case(&user.login) {
                return Err(Failure::Identity);
            }
        }
        Route::Byok(_) if !status.is_authenticated && status.has_git_hub_token != Some(true) => {}
        _ => return Err(Failure::Account),
    }
    let current = rpc
        .model()
        .get_current()
        .await
        .map_err(|_| Failure::Provider)?;
    let selected = current.model_id.as_deref();
    let exact = match route {
        Route::Account(_) => selected == Some(model.as_str()),
        Route::Byok(_) => match current.provider_id.as_deref() {
            Some(PROVIDER) => {
                selected == Some(model.as_str()) || selected == Some(start.model.as_str())
            }
            None => selected == Some(model.as_str()),
            _ => false,
        },
    };
    if !exact {
        return Err(Failure::Provider);
    }
    if start.resume {
        let queue = rpc
            .queue()
            .pending_items()
            .await
            .map_err(|_| Failure::State)?;
        if !queue.items.is_empty()
            || !queue.steering_messages.is_empty()
            || !rpc
                .tools()
                .list_pending_requests()
                .await
                .map_err(|_| Failure::State)?
                .items
                .is_empty()
            || !rpc
                .permissions()
                .pending_requests()
                .await
                .map_err(|_| Failure::State)?
                .items
                .is_empty()
        {
            return Err(Failure::State);
        }
    }
    rpc.tools()
        .initialize_and_validate()
        .await
        .map_err(|_| Failure::Policy)?;
    let actual = rpc
        .tools()
        .get_current_metadata()
        .await
        .map_err(|_| Failure::Policy)?
        .tools
        .ok_or(Failure::Policy)?;
    let mut expected = start.validate()?;
    for tool in actual {
        if tool.mcp_server_name.is_some()
            || tool.mcp_tool_name.is_some()
            || !expected.remove(&tool.name)
        {
            return Err(Failure::Policy);
        }
    }
    if !expected.is_empty() {
        return Err(Failure::Policy);
    }
    Ok(session)
}

pub async fn run(
    program: &Path,
    start: Start,
    input: &mut Inbox<Command>,
) -> Result<Event, Failure> {
    let allowed = start.validate()?;
    let route = Route::resolve(&start, &allowed)?;
    let state = State::open(&start, &route.binding())?;
    let endpoint = match &route {
        Route::Account(_) => None,
        Route::Byok(endpoint) => Some(endpoint.clone()),
    };
    let client = tokio::select! {
        biased;
        _ = input.recv() => return Err(Failure::Cancelled),
        client = open(program, &state.home, endpoint) => client?,
    };
    let result = run_session(
        &client,
        start,
        &route,
        &state,
        &allowed,
        input,
        crate::publish,
    )
    .await;
    let closed = close(&client).await;
    let terminal = result?;
    closed?;
    Ok(terminal)
}

async fn run_session(
    client: &Client,
    start: Start,
    route: &Route,
    state: &State,
    allowed: &HashSet<String>,
    input: &mut Inbox<Command>,
    publish: impl FnMut(&Event) -> Result<(), Failure>,
) -> Result<Event, Failure> {
    let (tx, calls) = mpsc::channel(4);
    let bridge = Arc::new(Bridge::new(&start.session, tx));
    let session = tokio::select! {
        biased;
        _ = input.recv() => return Err(Failure::Cancelled),
        opened = timeout(Duration::from_secs(20), session(client, &start, route, &state.home, bridge.clone())) => {
            opened.map_err(|_| Failure::Timeout)??
        }
    };
    bridge
        .live
        .store(true, std::sync::atomic::Ordering::Release);
    let result = timeout(
        Duration::from_secs(19 * 60),
        turn::drive(&session, start, state, allowed, input, calls, publish),
    )
    .await
    .unwrap_or(Err(Failure::Timeout));
    bridge
        .live
        .store(false, std::sync::atomic::Ordering::Release);
    if result.is_err() {
        let _ = timeout(Duration::from_secs(1), session.abort()).await;
    }
    let disconnected = timeout(Duration::from_secs(2), session.disconnect()).await;
    let terminal = result?;
    disconnected
        .map_err(|_| Failure::Timeout)?
        .map_err(|_| Failure::Interrupted)?;
    Ok(terminal)
}
