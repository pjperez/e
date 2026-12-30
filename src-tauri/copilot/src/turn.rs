use crate::package::State;
use crate::wire::{Command, Event, Failure, Inbox, MAX_CALLS, MAX_TEXT, Start};
use async_trait::async_trait;
use copilot_sdk::session::Session;
use copilot_sdk::session_events::{
    AssistantMessageData, AssistantMessageDeltaData, AssistantUsageData, SessionEventType as Kind,
    SessionIdleData, SessionMode, ToolExecutionStartData,
};
use copilot_sdk::tool::ToolHandler;
use copilot_sdk::{SessionEvent, ToolInvocation, ToolResult, ToolResultExpanded};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{mpsc, oneshot};

pub struct Bridge {
    session: String,
    calls: mpsc::Sender<Call>,
    pub live: AtomicBool,
}

impl Bridge {
    pub fn new(session: &str, calls: mpsc::Sender<Call>) -> Self {
        Self {
            session: session.into(),
            calls,
            live: AtomicBool::new(false),
        }
    }
}

pub struct Call {
    invocation: ToolInvocation,
    reply: oneshot::Sender<ToolResult>,
}

fn answer(ok: bool, text: &str) -> ToolResult {
    ToolResult::Expanded(
        ToolResultExpanded::new(text, if ok { "success" } else { "failure" })
            .with_skip_large_output_processing(true),
    )
}

#[async_trait]
impl ToolHandler for Bridge {
    async fn call(&self, invocation: ToolInvocation) -> Result<ToolResult, copilot_sdk::Error> {
        let denied = || answer(false, "This tool is not available in the active e turn.");
        if !self.live.load(Ordering::Acquire)
            || invocation.session_id.as_str() != self.session
            || invocation.agent_id.is_some()
            || !invocation.arguments.is_object()
        {
            return Ok(denied());
        }
        let (reply, result) = oneshot::channel();
        if self.calls.try_send(Call { invocation, reply }).is_err() {
            return Ok(denied());
        }
        Ok(result.await.unwrap_or_else(|_| denied()))
    }
}

#[derive(Default)]
struct Turn {
    origin: String,
    started: bool,
    seen: HashSet<String>,
    streaming: String,
    partial: String,
    answer: String,
    next_chunk: i64,
    bytes: usize,
    input: u64,
    output: u64,
}

impl Turn {
    fn delta(
        &mut self,
        text: &str,
        publish: &mut impl FnMut(&Event) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        self.bytes += text.len();
        if self.bytes > MAX_TEXT {
            return Err(Failure::Limit);
        }
        if !text.is_empty() {
            publish(&Event::Delta {
                text: text.to_owned(),
            })?;
        }
        Ok(())
    }

    fn event(
        &mut self,
        event: SessionEvent,
        allowed: &HashSet<String>,
        publish: &mut impl FnMut(&Event) -> Result<(), Failure>,
    ) -> Result<Option<Event>, Failure> {
        if event.id.is_empty() || event.id.len() > 256 || self.seen.len() >= 65536 {
            return Err(Failure::Limit);
        }
        if !self.seen.insert(event.id.clone()) {
            return Ok(None);
        }
        let kind = event.parsed_type();
        // A cold resume can bootstrap previously persisted events. Do not
        // stream, bill, dispatch or accept an idle from any previous turn.
        if !self.started {
            if kind == Kind::UserMessage && event.data["messageId"] == self.origin {
                self.started = true;
            } else if kind == Kind::SessionError
                && (event.data["originatingMessageId"].is_null()
                    || event.data["originatingMessageId"] == self.origin)
            {
                return Err(Failure::Provider);
            } else if matches!(kind, Kind::Abort | Kind::SessionShutdown) {
                return Err(Failure::Interrupted);
            }
            return Ok(None);
        }
        if event.agent_id.is_some() {
            return Err(Failure::Policy);
        }
        match kind {
            Kind::AssistantMessageDelta => {
                let d = event
                    .typed_data::<AssistantMessageDeltaData>()
                    .ok_or(Failure::Protocol)?;
                if d.message_id.is_empty()
                    || d.message_id.len() > 256
                    || (!self.streaming.is_empty() && self.streaming != d.message_id)
                {
                    return Err(Failure::Protocol);
                }
                self.streaming = d.message_id;
                self.delta(&d.delta_content, publish)?;
                self.partial.push_str(&d.delta_content);
            }
            Kind::AssistantMessage => {
                let m = event
                    .typed_data::<AssistantMessageData>()
                    .ok_or(Failure::Protocol)?;
                let index = m.chunk_index.unwrap_or(0);
                let count = m.chunk_count.unwrap_or(1);
                if m.message_id.is_empty()
                    || m.message_id.len() > 256
                    || index != self.next_chunk
                    || index >= count
                    || m.originating_message_id.is_some_and(|id| id != self.origin)
                    || (!self.streaming.is_empty() && self.streaming != m.message_id)
                {
                    return Err(Failure::Protocol);
                }
                let suffix = m
                    .content
                    .strip_prefix(&self.partial)
                    .ok_or(Failure::Protocol)?;
                self.delta(suffix, publish)?;
                self.streaming.clear();
                self.partial.clear();
                if index == 0 {
                    self.answer.clear();
                }
                self.next_chunk = if index + 1 == count { 0 } else { index + 1 };
                self.answer.push_str(&m.content);
                if m.tool_requests.is_some_and(|calls| !calls.is_empty()) {
                    self.answer.clear();
                }
            }
            Kind::AssistantUsage => {
                let usage = event
                    .typed_data::<AssistantUsageData>()
                    .ok_or(Failure::Protocol)?;
                let add = |total: u64, count: Option<i64>| {
                    let count =
                        u64::try_from(count.unwrap_or_default()).map_err(|_| Failure::Protocol)?;
                    total.checked_add(count).ok_or(Failure::Limit)
                };
                self.input = add(self.input, usage.input_tokens)?;
                self.output = add(self.output, usage.output_tokens)?;
            }
            Kind::ToolExecutionStart => {
                let execution = event
                    .typed_data::<ToolExecutionStartData>()
                    .ok_or(Failure::Protocol)?;
                if execution.mcp_server_name.is_some() || !allowed.contains(&execution.tool_name) {
                    return Err(Failure::Policy);
                }
                // Observation only: the SDK ToolHandler is the sole call path.
                self.answer.clear();
            }
            Kind::Abort | Kind::SessionShutdown => return Err(Failure::Interrupted),
            Kind::SessionError => return Err(Failure::Provider),
            Kind::SessionLimitsExhaustedRequested => return Err(Failure::Limit),
            Kind::SessionModelChange
            | Kind::SessionModelDeselected
            | Kind::UserMessage
            | Kind::SessionCompactionStart
            | Kind::SessionAutopilotStopped => return Err(Failure::Policy),
            Kind::SessionIdle => {
                let idle = event
                    .typed_data::<SessionIdleData>()
                    .ok_or(Failure::Protocol)?;
                if idle.aborted == Some(true)
                    || !matches!(idle.mode, None | Some(SessionMode::Interactive))
                    || !self.streaming.is_empty()
                    || self.next_chunk != 0
                    || self.answer.is_empty()
                {
                    return Err(Failure::Interrupted);
                }
                return Ok(Some(Event::Finished {
                    text: std::mem::take(&mut self.answer),
                    input: self.input,
                    output: self.output,
                }));
            }
            _ => {}
        }
        Ok(None)
    }
}

pub async fn drive(
    session: &Session,
    start: Start,
    state: &State,
    allowed: &HashSet<String>,
    input: &mut Inbox<Command>,
    mut calls: mpsc::Receiver<Call>,
    mut publish: impl FnMut(&Event) -> Result<(), Failure>,
) -> Result<Event, Failure> {
    let mut events = session.subscribe();
    publish(&Event::Ready {
        session: start.session,
        resume: start.resume,
    })?;
    state.begin(start.resume)?;
    let origin = tokio::select! {
        biased;
        _ = input.recv() => return Err(Failure::Cancelled),
        id = session.send(start.prompt) => id.map_err(|_| Failure::Provider)?,
    };
    if origin.is_empty() {
        return Err(Failure::Protocol);
    }
    let mut turn = Turn {
        origin,
        ..Default::default()
    };
    let mut pending: Option<(String, oneshot::Sender<ToolResult>)> = None;
    let mut count = 0;
    loop {
        tokio::select! {
            biased;
            command = input.recv() => match command {
                Some(Ok(Command::Result { id, ok, text })) => {
                    let (expected, reply) = pending.take().ok_or(Failure::Protocol)?;
                    if expected != id || text.len() > MAX_TEXT {
                        return Err(Failure::Protocol);
                    }
                    reply.send(answer(ok, &text)).map_err(|_| Failure::Interrupted)?;
                }
                Some(Ok(Command::Stop)) | None => return Err(Failure::Cancelled),
                _ => return Err(Failure::Protocol),
            },
            event = events.recv() => {
                let event = event.map_err(|_| Failure::Interrupted)?;
                if let Some(terminal) = turn.event(event, allowed, &mut publish)? {
                    if pending.is_some() || !calls.is_empty() {
                        return Err(Failure::Interrupted);
                    }
                    return Ok(terminal);
                }
            }
            Some(call) = calls.recv(), if turn.started && pending.is_none() => {
                count += 1;
                let inv = call.invocation;
                let id = inv.tool_call_id;
                if !allowed.contains(&inv.tool_name) || id.is_empty() || id.len() > 256 || count > MAX_CALLS {
                    return Err(Failure::Policy);
                }
                state.reserve(&id)?;
                publish(&Event::Tool { id: id.clone(), name: inv.tool_name, arguments: inv.arguments })?;
                pending = Some((id, call.reply));
            }
        }
    }
}
