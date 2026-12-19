use crate::common::ResponseEvent;
use crate::common::ResponseStream;
use crate::endpoint::anthropic::AnthropicToolNameMap;
use crate::endpoint::anthropic::parse_anthropic_tool_arguments;
use crate::error::ApiError;
use crate::rate_limits::parse_all_rate_limits;
use crate::telemetry::SseTelemetry;
use codex_client::ByteStream;
use codex_client::StreamResponse;
use codex_protocol::ResponseItemId;
use codex_protocol::error::InvalidToolArgumentsError;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ReasoningItemContent;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TokenUsage;
use eventsource_stream::Eventsource;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio::time::timeout;
use tracing::debug;
use tracing::trace;

const REQUEST_ID_HEADER: &str = "request-id";

pub fn spawn_anthropic_response_stream(
    stream_response: StreamResponse,
    idle_timeout: Duration,
    telemetry: Option<Arc<dyn SseTelemetry>>,
    turn_state: Option<Arc<OnceLock<String>>>,
    tool_names: AnthropicToolNameMap,
) -> ResponseStream {
    let rate_limit_snapshots = parse_all_rate_limits(&stream_response.headers);
    let upstream_request_id = stream_response
        .headers
        .get(REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    if let Some(turn_state) = turn_state.as_ref()
        && let Some(header_value) = stream_response
            .headers
            .get("x-codex-turn-state")
            .and_then(|v| v.to_str().ok())
    {
        let _ = turn_state.set(header_value.to_string());
    }
    let (tx_event, rx_event) = mpsc::channel::<Result<ResponseEvent, ApiError>>(1600);
    tokio::spawn(async move {
        for snapshot in rate_limit_snapshots {
            let _ = tx_event.send(Ok(ResponseEvent::RateLimits(snapshot))).await;
        }
        process_anthropic_sse(
            stream_response.bytes,
            tx_event,
            idle_timeout,
            telemetry,
            tool_names,
        )
        .await;
    });

    ResponseStream {
        routing_affinity: None,
        rx_event,
        upstream_request_id,
        interrupt: None,
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicStreamEvent {
    MessageStart {
        message: AnthropicMessageStart,
    },
    ContentBlockStart {
        index: usize,
        content_block: AnthropicContentBlockStart,
    },
    ContentBlockDelta {
        index: usize,
        delta: AnthropicContentBlockDelta,
    },
    ContentBlockStop {
        index: usize,
    },
    MessageDelta {
        delta: AnthropicMessageDelta,
        usage: Option<AnthropicUsage>,
    },
    MessageStop,
    Ping,
    Error {
        error: AnthropicError,
    },
}

#[derive(Debug, Deserialize)]
struct AnthropicMessageStart {
    id: String,
    usage: Option<AnthropicUsage>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicContentBlockStart {
    Text {
        text: Option<String>,
    },
    ToolUse {
        id: String,
        name: String,
        input: Option<Value>,
    },
    Thinking {
        thinking: Option<String>,
        signature: Option<String>,
    },
    RedactedThinking {
        data: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicContentBlockDelta {
    TextDelta {
        text: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
    ThinkingDelta {
        thinking: String,
    },
    SignatureDelta {
        signature: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
struct AnthropicMessageDelta {
    stop_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AnthropicUsage {
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_creation_input_tokens: Option<i64>,
    cache_read_input_tokens: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct AnthropicError {
    message: String,
}

#[derive(Default)]
struct AnthropicStreamState {
    response_id: Option<String>,
    tool_names: AnthropicToolNameMap,
    /// Content blocks still streaming, by their index in the message. Each block becomes its
    /// own item when it stops, in the order the model produced it. A response can interleave
    /// several thinking blocks with text and tool calls. Every thinking block keeps its own
    /// signature and place, because the API checks a replayed signature against everything
    /// that preceded the block when it was created.
    blocks: BTreeMap<usize, OpenBlock>,
    completed_tool_calls: bool,
    token_usage: TokenUsage,
    raw_input_tokens: i64,
    cache_creation_input_tokens: i64,
    seen_usage: bool,
    stop_reason: Option<String>,
}

enum OpenBlock {
    Text(TextBlock),
    Thinking(ThinkingBlock),
    Tool(ToolCallState),
}

#[derive(Default)]
struct TextBlock {
    /// Set when the first text arrives and the item is announced.
    id: Option<ResponseItemId>,
    text: String,
}

#[derive(Default)]
struct ThinkingBlock {
    /// Allocated when the block first streams. Each block keeps its own item ID, even
    /// when a later turn reuses the same content-block index.
    id: Option<ResponseItemId>,
    started: bool,
    text: String,
    signature: String,
    redacted: Option<String>,
}

#[derive(Default)]
struct ToolCallState {
    id: Option<String>,
    namespace: Option<String>,
    name: Option<String>,
    custom: bool,
    arguments: String,
    emitted_argument_bytes: usize,
    started: bool,
}

impl AnthropicStreamState {
    async fn apply_event(
        &mut self,
        event: AnthropicStreamEvent,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) -> Result<bool, ApiError> {
        match event {
            AnthropicStreamEvent::MessageStart { message } => {
                self.response_id = Some(message.id);
                if let Some(usage) = message.usage {
                    self.apply_usage(usage);
                }
            }
            AnthropicStreamEvent::ContentBlockStart {
                index,
                content_block,
            } => {
                self.apply_content_block_start(index, content_block, tx_event)
                    .await?;
            }
            AnthropicStreamEvent::ContentBlockDelta { index, delta } => {
                self.apply_content_block_delta(index, delta, tx_event)
                    .await?;
            }
            AnthropicStreamEvent::ContentBlockStop { index } => {
                self.finish_block(index, tx_event).await?;
            }
            AnthropicStreamEvent::MessageDelta { delta, usage } => {
                if let Some(usage) = usage {
                    self.apply_usage(usage);
                }
                self.stop_reason = delta.stop_reason;
            }
            AnthropicStreamEvent::MessageStop => {
                self.finish_items(tx_event).await?;
                self.complete(tx_event).await;
                return Ok(true);
            }
            AnthropicStreamEvent::Ping => {}
            AnthropicStreamEvent::Error { error } => {
                return Err(ApiError::Stream(error.message));
            }
        }
        Ok(false)
    }

    fn apply_usage(&mut self, usage: AnthropicUsage) {
        if let Some(input_tokens) = usage.input_tokens {
            self.raw_input_tokens = input_tokens;
        }
        if let Some(output_tokens) = usage.output_tokens {
            self.token_usage.output_tokens = output_tokens;
        }
        if let Some(cache_creation_input_tokens) = usage.cache_creation_input_tokens {
            self.cache_creation_input_tokens = cache_creation_input_tokens;
            self.token_usage.cache_creation_input_tokens = cache_creation_input_tokens;
        }
        if let Some(cached_input_tokens) = usage.cache_read_input_tokens {
            self.token_usage.cached_input_tokens = cached_input_tokens;
        }
        self.token_usage.input_tokens = self.raw_input_tokens
            + self.cache_creation_input_tokens
            + self.token_usage.cached_input_tokens;
        self.token_usage.total_tokens =
            self.token_usage.input_tokens + self.token_usage.output_tokens;
        self.seen_usage = true;
    }

    async fn apply_content_block_start(
        &mut self,
        index: usize,
        content_block: AnthropicContentBlockStart,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) -> Result<(), ApiError> {
        match content_block {
            AnthropicContentBlockStart::Text { text } => {
                self.open_text(index, tx_event).await?;
                if let Some(text) = text
                    && !text.is_empty()
                {
                    self.emit_text_delta(index, text, tx_event).await;
                }
            }
            AnthropicContentBlockStart::ToolUse { id, name, input } => {
                self.open_tool(index, tx_event).await?;
                let (namespace, name, custom) = match self.tool_names.get(&name) {
                    Some(tool_name) => (
                        tool_name.namespace.clone(),
                        tool_name.name.clone(),
                        tool_name.custom,
                    ),
                    None => (None, name, false),
                };
                if let Some(OpenBlock::Tool(state)) = self.blocks.get_mut(&index) {
                    state.id = Some(id);
                    state.namespace = namespace;
                    state.name = Some(name);
                    state.custom = custom;
                    if let Some(input) = input
                        && input != Value::Object(Default::default())
                    {
                        state.arguments.push_str(&input.to_string());
                    }
                }
                self.start_tool_call(index, tx_event).await;
            }
            AnthropicContentBlockStart::Thinking {
                thinking,
                signature,
            } => {
                self.open_thinking(index, tx_event).await?;
                if let Some(thinking) = thinking
                    && !thinking.is_empty()
                {
                    self.emit_reasoning_delta(index, thinking, tx_event).await;
                }
                if let Some(signature) = signature
                    && !signature.is_empty()
                {
                    self.push_signature(index, signature, tx_event).await;
                }
            }
            AnthropicContentBlockStart::RedactedThinking { data } => {
                if data.is_empty() {
                    return Ok(());
                }
                self.open_thinking(index, tx_event).await?;
                self.start_reasoning(index, tx_event).await;
                if let Some(OpenBlock::Thinking(block)) = self.blocks.get_mut(&index) {
                    block.redacted = Some(data);
                }
            }
            AnthropicContentBlockStart::Unknown => {}
        }
        Ok(())
    }

    async fn apply_content_block_delta(
        &mut self,
        index: usize,
        delta: AnthropicContentBlockDelta,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) -> Result<(), ApiError> {
        match delta {
            AnthropicContentBlockDelta::TextDelta { text } => {
                if !text.is_empty() {
                    self.open_text(index, tx_event).await?;
                    self.emit_text_delta(index, text, tx_event).await;
                }
            }
            AnthropicContentBlockDelta::InputJsonDelta { partial_json } => {
                if partial_json.is_empty() {
                    return Ok(());
                }
                self.open_tool(index, tx_event).await?;
                if let Some(OpenBlock::Tool(state)) = self.blocks.get_mut(&index) {
                    state.arguments.push_str(&partial_json);
                }
                self.start_tool_call(index, tx_event).await;
                self.emit_tool_delta(index, tx_event).await;
            }
            AnthropicContentBlockDelta::ThinkingDelta { thinking } => {
                if !thinking.is_empty() {
                    self.open_thinking(index, tx_event).await?;
                    self.emit_reasoning_delta(index, thinking, tx_event).await;
                }
            }
            AnthropicContentBlockDelta::SignatureDelta { signature } => {
                self.open_thinking(index, tx_event).await?;
                self.push_signature(index, signature, tx_event).await;
            }
            AnthropicContentBlockDelta::Unknown => {}
        }
        Ok(())
    }

    /// Keeps a text block at `index`, finishing any other block a provider left there.
    async fn open_text(
        &mut self,
        index: usize,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) -> Result<(), ApiError> {
        if !matches!(self.blocks.get(&index), Some(OpenBlock::Text(_))) {
            self.finish_block(index, tx_event).await?;
            self.blocks
                .insert(index, OpenBlock::Text(TextBlock::default()));
        }
        Ok(())
    }

    async fn open_thinking(
        &mut self,
        index: usize,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) -> Result<(), ApiError> {
        if !matches!(self.blocks.get(&index), Some(OpenBlock::Thinking(_))) {
            self.finish_block(index, tx_event).await?;
            self.blocks
                .insert(index, OpenBlock::Thinking(ThinkingBlock::default()));
        }
        Ok(())
    }

    async fn open_tool(
        &mut self,
        index: usize,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) -> Result<(), ApiError> {
        if !matches!(self.blocks.get(&index), Some(OpenBlock::Tool(_))) {
            self.finish_block(index, tx_event).await?;
            self.blocks
                .insert(index, OpenBlock::Tool(ToolCallState::default()));
        }
        Ok(())
    }

    async fn start_reasoning(
        &mut self,
        index: usize,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        let Some(OpenBlock::Thinking(block)) = self.blocks.get_mut(&index) else {
            return;
        };
        if block.started {
            return;
        }
        block.started = true;
        let message_id = self.response_id.clone();
        let id = block
            .id
            .get_or_insert_with(|| reasoning_id(message_id.as_deref(), index))
            .clone();
        let _ = tx_event
            .send(Ok(ResponseEvent::OutputItemAdded(
                ResponseItem::Reasoning {
                    id: Some(id),
                    summary: Vec::new(),
                    content: Some(Vec::new()),
                    encrypted_content: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            )))
            .await;
    }

    async fn emit_reasoning_delta(
        &mut self,
        index: usize,
        thinking: String,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        self.start_reasoning(index, tx_event).await;
        if let Some(OpenBlock::Thinking(block)) = self.blocks.get_mut(&index) {
            block.text.push_str(&thinking);
        }
        let _ = tx_event
            .send(Ok(ResponseEvent::ReasoningContentDelta {
                delta: thinking,
                content_index: 0,
            }))
            .await;
    }

    async fn push_signature(
        &mut self,
        index: usize,
        signature: String,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        self.start_reasoning(index, tx_event).await;
        if let Some(OpenBlock::Thinking(block)) = self.blocks.get_mut(&index) {
            block.signature.push_str(&signature);
        }
    }

    async fn emit_text_delta(
        &mut self,
        index: usize,
        text: String,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        let Some(OpenBlock::Text(block)) = self.blocks.get_mut(&index) else {
            return;
        };
        let announce = block.id.is_none().then(|| {
            let id = ResponseItemId::with_suffix("msg", uuid::Uuid::new_v4());
            block.id = Some(id.clone());
            id
        });
        block.text.push_str(&text);
        if let Some(id) = announce {
            let _ = tx_event
                .send(Ok(ResponseEvent::OutputItemAdded(ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: Some(id),
                    role: "assistant".to_string(),
                    content: Vec::new(),
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                })))
                .await;
        }
        let _ = tx_event
            .send(Ok(ResponseEvent::OutputTextDelta(text)))
            .await;
    }

    async fn start_tool_call(
        &mut self,
        index: usize,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        let Some(OpenBlock::Tool(state)) = self.blocks.get_mut(&index) else {
            return;
        };
        if state.started {
            return;
        }
        let Some(name) = state.name.clone() else {
            return;
        };
        state.started = true;
        let call_id = state.id.clone().unwrap_or_default();
        let item = if state.custom {
            ResponseItem::CustomToolCall {
                encrypted_content: None,
                status: None,
                id: None,
                call_id,
                name,
                namespace: state.namespace.clone(),
                input: String::new(),
                internal_chat_message_metadata_passthrough: None,
            }
        } else {
            ResponseItem::FunctionCall {
                encrypted_content: None,
                status: None,
                id: None,
                name,
                namespace: state.namespace.clone(),
                arguments: String::new(),
                encrypted_function_args: None,
                call_id,
                internal_chat_message_metadata_passthrough: None,
            }
        };
        let _ = tx_event
            .send(Ok(ResponseEvent::OutputItemAdded(item)))
            .await;
    }

    async fn emit_tool_delta(
        &mut self,
        index: usize,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) {
        let Some(OpenBlock::Tool(state)) = self.blocks.get_mut(&index) else {
            return;
        };
        if !state.started || state.emitted_argument_bytes >= state.arguments.len() {
            return;
        }
        let call_id = state.id.clone();
        let item_id = call_id
            .clone()
            .unwrap_or_else(|| format!("anthropic_tool_{index}"));
        let delta = state.arguments[state.emitted_argument_bytes..].to_string();
        state.emitted_argument_bytes = state.arguments.len();
        let _ = tx_event
            .send(Ok(ResponseEvent::ToolCallInputDelta {
                item_id,
                call_id,
                delta,
            }))
            .await;
    }

    /// Emits the block at `index` as a finished item.
    async fn finish_block(
        &mut self,
        index: usize,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) -> Result<(), ApiError> {
        let Some(block) = self.blocks.remove(&index) else {
            return Ok(());
        };
        let item = match block {
            OpenBlock::Text(TextBlock { id: None, .. })
            | OpenBlock::Thinking(ThinkingBlock { started: false, .. }) => return Ok(()),
            OpenBlock::Text(TextBlock { id: Some(id), text }) => ResponseItem::Message {
                encrypted_content: None,
                status: None,
                id: Some(id),
                role: "assistant".to_string(),
                content: vec![ContentItem::OutputText {
                    text,
                    annotations: None,
                    logprobs: None,
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            },
            OpenBlock::Thinking(ThinkingBlock {
                id,
                text,
                signature,
                redacted,
                ..
            }) => {
                let content = redacted
                    .is_none()
                    .then(|| vec![ReasoningItemContent::ReasoningText { text }]);
                let encrypted_content =
                    redacted.or_else(|| (!signature.is_empty()).then_some(signature));
                ResponseItem::Reasoning {
                    id: Some(
                        id.unwrap_or_else(|| reasoning_id(self.response_id.as_deref(), index)),
                    ),
                    summary: Vec::new(),
                    content,
                    encrypted_content,
                    internal_chat_message_metadata_passthrough: None,
                }
            }
            OpenBlock::Tool(tool_call) => {
                let Some(name) = tool_call.name else {
                    return Err(ApiError::Stream(
                        "Anthropic tool call missing function name".to_string(),
                    ));
                };
                let call_id = tool_call.id.unwrap_or_default();
                let arguments = if tool_call.arguments.is_empty() {
                    "{}".to_string()
                } else {
                    tool_call.arguments
                };
                if let Err(message) = parse_anthropic_tool_arguments(&arguments) {
                    let error_call_id = if call_id.is_empty() {
                        format!("anthropic_tool_{index}")
                    } else {
                        call_id
                    };
                    return Err(ApiError::InvalidToolArguments(Box::new(
                        InvalidToolArgumentsError {
                            tool_name: name,
                            namespace: tool_call.namespace,
                            call_id: error_call_id,
                            argument_bytes: arguments.len(),
                            message,
                        },
                    )));
                }
                self.completed_tool_calls = true;
                if tool_call.custom {
                    ResponseItem::CustomToolCall {
                        encrypted_content: None,
                        status: None,
                        id: None,
                        call_id,
                        name,
                        namespace: tool_call.namespace,
                        input: custom_tool_input_from_arguments(&arguments),
                        internal_chat_message_metadata_passthrough: None,
                    }
                } else {
                    ResponseItem::FunctionCall {
                        encrypted_content: None,
                        status: None,
                        id: None,
                        name,
                        namespace: tool_call.namespace,
                        arguments,
                        encrypted_function_args: None,
                        call_id,
                        internal_chat_message_metadata_passthrough: None,
                    }
                }
            }
        };
        let _ = tx_event.send(Ok(ResponseEvent::OutputItemDone(item))).await;
        Ok(())
    }

    /// Finishes blocks a provider never stopped, in message order.
    async fn finish_items(
        &mut self,
        tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>,
    ) -> Result<(), ApiError> {
        while let Some(index) = self.blocks.keys().next().copied() {
            self.finish_block(index, tx_event).await?;
        }
        Ok(())
    }

    async fn complete(&mut self, tx_event: &mpsc::Sender<Result<ResponseEvent, ApiError>>) {
        let _ = tx_event
            .send(Ok(ResponseEvent::Completed {
                interrupted: false,
                response_id: self
                    .response_id
                    .clone()
                    .unwrap_or_else(|| "anthropic_msg".to_string()),
                cyber_access_program: None,
                engine_timing: None,
                token_usage: self.seen_usage.then(|| self.token_usage.clone()),
                usage_metadata: None,
                reasoning_removals: None,
                end_turn: Some(
                    !self.completed_tool_calls && self.stop_reason.as_deref() == Some("end_turn"),
                ),
            }))
            .await;
    }
}

/// One reasoning item per thinking block. The block index restarts on every message,
/// so the message id is part of the id to keep thinking blocks from different turns
/// distinct.
fn reasoning_id(message_id: Option<&str>, index: usize) -> ResponseItemId {
    match message_id {
        Some(message_id) => {
            ResponseItemId::with_suffix("rs", format!("anthropic_reasoning_{message_id}_{index}"))
        }
        None => ResponseItemId::with_suffix("rs", format!("anthropic_reasoning_{index}")),
    }
}

fn custom_tool_input_from_arguments(arguments: &str) -> String {
    match serde_json::from_str::<Value>(arguments) {
        Ok(Value::Object(mut object)) => match object.remove("input") {
            Some(Value::String(input)) => input,
            _ => arguments.to_string(),
        },
        Ok(Value::String(input)) => input,
        _ => arguments.to_string(),
    }
}

pub async fn process_anthropic_sse(
    stream: ByteStream,
    tx_event: mpsc::Sender<Result<ResponseEvent, ApiError>>,
    idle_timeout: Duration,
    telemetry: Option<Arc<dyn SseTelemetry>>,
    tool_names: AnthropicToolNameMap,
) {
    let mut stream = stream.eventsource();
    let mut state = AnthropicStreamState {
        tool_names,
        ..Default::default()
    };
    let _ = tx_event
        .send(Ok(ResponseEvent::Created {
            response_id: None,
            cyber_access_program: None,
        }))
        .await;

    loop {
        let start = Instant::now();
        let response = timeout(idle_timeout, stream.next()).await;
        if let Some(t) = telemetry.as_ref() {
            t.on_sse_poll(&response, start.elapsed());
        }
        let sse = match response {
            Ok(Some(Ok(sse))) => sse,
            Ok(Some(Err(e))) => {
                debug!("Anthropic SSE Error: {e:#}");
                let _ = tx_event.send(Err(ApiError::Stream(e.to_string()))).await;
                return;
            }
            Ok(None) => {
                let _ = tx_event
                    .send(Err(ApiError::Stream(
                        "stream closed before Anthropic message_stop".into(),
                    )))
                    .await;
                return;
            }
            Err(_) => {
                let _ = tx_event
                    .send(Err(ApiError::Stream("idle timeout waiting for SSE".into())))
                    .await;
                return;
            }
        };

        trace!("Anthropic SSE event: {}", &sse.data);
        let event = match serde_json::from_str::<AnthropicStreamEvent>(&sse.data) {
            Ok(event) => event,
            Err(e) => {
                debug!(
                    "Failed to parse Anthropic SSE event: {e}, data: {}",
                    &sse.data
                );
                continue;
            }
        };

        match state.apply_event(event, &tx_event).await {
            Ok(true) => return,
            Ok(false) => {}
            Err(err) => {
                let _ = tx_event.send(Err(err)).await;
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use bytes::Bytes;
    use codex_client::TransportError;
    use futures::stream;
    use serde_json::json;

    async fn run_anthropic_sse(events: Vec<Value>) -> Vec<ResponseEvent> {
        run_anthropic_sse_results(events, AnthropicToolNameMap::new())
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect()
    }

    async fn run_anthropic_sse_results(
        events: Vec<Value>,
        tool_names: AnthropicToolNameMap,
    ) -> Vec<Result<ResponseEvent, ApiError>> {
        let mut body = String::new();
        for event in events {
            body.push_str(&format!("data: {event}\n\n"));
        }

        let stream = stream::iter(vec![Ok::<Bytes, TransportError>(Bytes::from(body))]);
        let (tx, mut rx) = mpsc::channel::<Result<ResponseEvent, ApiError>>(16);
        tokio::spawn(process_anthropic_sse(
            Box::pin(stream),
            tx,
            Duration::from_secs(5),
            None,
            tool_names,
        ));

        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        events
    }

    #[tokio::test]
    async fn parses_text_delta_and_usage() {
        let events = run_anthropic_sse(vec![
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg-1",
                    "usage": {"input_tokens": 10, "output_tokens": 1}
                }
            }),
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "text", "text": ""}
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "hello"}
            }),
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 2}
            }),
            json!({"type": "message_stop"}),
        ])
        .await;

        assert_matches!(events[0], ResponseEvent::Created { .. });
        assert_matches!(
            events[1],
            ResponseEvent::OutputItemAdded(ResponseItem::Message { .. })
        );
        assert_matches!(
            &events[2],
            ResponseEvent::OutputTextDelta(text) if text == "hello"
        );
        assert_matches!(
            &events[3],
            ResponseEvent::OutputItemDone(ResponseItem::Message { content, .. })
                if content == &vec![ContentItem::OutputText { annotations: None, logprobs: None, text: "hello".to_string() }]
        );
        assert_matches!(
            &events[4],
            ResponseEvent::Completed { response_id, token_usage: Some(usage), end_turn, usage_metadata: _, reasoning_removals: _, engine_timing: _, interrupted: _, cyber_access_program: _ }
                if response_id == "msg-1"
                    && usage.input_tokens == 10
                    && usage.output_tokens == 2
                    && usage.total_tokens == 12
                    && end_turn == &Some(true)
        );
    }

    #[tokio::test]
    async fn usage_includes_cached_input_tokens_in_context_total() {
        let events = run_anthropic_sse(vec![
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg-1",
                    "usage": {
                        "input_tokens": 10,
                        "cache_creation_input_tokens": 20,
                        "cache_read_input_tokens": 30,
                        "output_tokens": 1
                    }
                }
            }),
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 2}
            }),
            json!({"type": "message_stop"}),
        ])
        .await;

        assert_matches!(
            events.last(),
            Some(ResponseEvent::Completed { token_usage: Some(usage), .. })
                if usage.input_tokens == 60
                    && usage.cached_input_tokens == 30
                    && usage.cache_creation_input_tokens == 20
                    && usage.output_tokens == 2
                    && usage.total_tokens == 62
        );
    }

    #[tokio::test]
    async fn parses_thinking_delta_as_reasoning() {
        let events = run_anthropic_sse(vec![
            json!({
                "type": "message_start",
                "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "think"}
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "signature_delta", "signature": "signature"}
            }),
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 2}
            }),
            json!({"type": "message_stop"}),
        ])
        .await;

        assert_matches!(
            events[1],
            ResponseEvent::OutputItemAdded(ResponseItem::Reasoning { .. })
        );
        assert_matches!(
            &events[2],
            ResponseEvent::ReasoningContentDelta { delta, content_index: 0 }
                if delta == "think"
        );
        assert_matches!(
            &events[3],
            ResponseEvent::OutputItemDone(ResponseItem::Reasoning {
                content: Some(content),
                encrypted_content: Some(encrypted_content),
                ..
            }) if encrypted_content == "signature"
                && content == &vec![ReasoningItemContent::ReasoningText {
                    text: "think".to_string(),
                }]
        );
        assert_matches!(
            &events[4],
            ResponseEvent::Completed { response_id, end_turn, .. }
                if response_id == "msg-1" && end_turn == &Some(true)
        );
    }

    #[tokio::test]
    async fn interleaved_thinking_blocks_become_ordered_items() {
        let events = run_anthropic_sse(vec![
            json!({
                "type": "message_start",
                "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
            }),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "plan"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig-1"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Reading the files."}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "content_block_start", "index": 2, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "thinking_delta", "thinking": "which file"}}),
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "signature_delta", "signature": "sig-2"}}),
            json!({"type": "content_block_stop", "index": 2}),
            json!({"type": "content_block_start", "index": 3, "content_block": {"type": "tool_use", "id": "toolu-1", "name": "shell", "input": {}}}),
            json!({"type": "content_block_delta", "index": 3, "delta": {"type": "input_json_delta", "partial_json": "{\"cmd\":\"ls\"}"}}),
            json!({"type": "content_block_stop", "index": 3}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 9}}),
            json!({"type": "message_stop"}),
        ])
        .await;

        // Each block is announced, streamed and finished before the next one starts.
        let lifecycle: Vec<String> = events
            .iter()
            .filter_map(|event| match event {
                ResponseEvent::OutputItemAdded(ResponseItem::Reasoning { id, .. }) => {
                    Some(format!("added {}", id.as_ref().unwrap().as_str()))
                }
                ResponseEvent::OutputItemDone(ResponseItem::Reasoning {
                    id,
                    content,
                    encrypted_content,
                    ..
                }) => Some(format!(
                    "done {} {:?} {}",
                    id.as_ref().unwrap().as_str(),
                    content,
                    encrypted_content.as_deref().unwrap_or("-")
                )),
                ResponseEvent::OutputItemAdded(ResponseItem::Message { .. }) => {
                    Some("added message".to_string())
                }
                ResponseEvent::OutputItemDone(ResponseItem::Message { content, .. }) => {
                    Some(format!("done message {content:?}"))
                }
                ResponseEvent::OutputItemAdded(ResponseItem::FunctionCall { .. }) => {
                    Some("added tool".to_string())
                }
                ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { arguments, .. }) => {
                    Some(format!("done tool {arguments}"))
                }
                _ => None,
            })
            .collect();
        let text = |text: &str| {
            vec![ReasoningItemContent::ReasoningText {
                text: text.to_string(),
            }]
        };
        assert_eq!(
            lifecycle,
            vec![
                "added rs_anthropic_reasoning_msg-1_0".to_string(),
                format!(
                    "done rs_anthropic_reasoning_msg-1_0 {:?} sig-1",
                    Some(text("plan"))
                ),
                "added message".to_string(),
                format!(
                    "done message {:?}",
                    vec![ContentItem::OutputText {
                        annotations: None,
                        logprobs: None,
                        text: "Reading the files.".to_string(),
                    }]
                ),
                "added rs_anthropic_reasoning_msg-1_2".to_string(),
                format!(
                    "done rs_anthropic_reasoning_msg-1_2 {:?} sig-2",
                    Some(text("which file"))
                ),
                "added tool".to_string(),
                "done tool {\"cmd\":\"ls\"}".to_string(),
            ]
        );
        assert_matches!(
            events.last(),
            Some(ResponseEvent::Completed {
                end_turn: Some(false),
                ..
            })
        );
    }

    #[tokio::test]
    async fn parses_redacted_thinking_as_reasoning() {
        let events = run_anthropic_sse(vec![
            json!({
                "type": "message_start",
                "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
            }),
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "redacted_thinking", "data": "redacted-data"}
            }),
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 2}
            }),
            json!({"type": "message_stop"}),
        ])
        .await;

        assert_matches!(
            events[1],
            ResponseEvent::OutputItemAdded(ResponseItem::Reasoning { .. })
        );
        assert_matches!(
            &events[2],
            ResponseEvent::OutputItemDone(ResponseItem::Reasoning {
                content: None,
                encrypted_content: Some(encrypted_content),
                ..
            }) if encrypted_content == "redacted-data"
        );
    }

    #[tokio::test]
    async fn parses_streaming_tool_use() {
        let events = run_anthropic_sse_results(
            vec![
                json!({
                    "type": "message_start",
                    "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
                }),
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu-1",
                        "name": "mcp__calendar__lookup_order",
                        "input": {}
                    }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": "{\"id\":\"ord_123\"}"}
                }),
                json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": "tool_use"},
                    "usage": {"output_tokens": 5}
                }),
                json!({"type": "message_stop"}),
            ],
            AnthropicToolNameMap::from([(
                "mcp__calendar__lookup_order".to_string(),
                crate::endpoint::anthropic::AnthropicToolName {
                    namespace: Some("mcp__calendar__".to_string()),
                    name: "lookup_order".to_string(),
                    custom: false,
                },
            )]),
        )
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect::<Vec<_>>();

        assert_matches!(
            events[1],
            ResponseEvent::OutputItemAdded(ResponseItem::FunctionCall { .. })
        );
        assert_matches!(
            &events[2],
            ResponseEvent::ToolCallInputDelta { item_id, call_id: Some(call_id), delta }
                if item_id == "toolu-1" && call_id == "toolu-1" && delta == "{\"id\":\"ord_123\"}"
        );
        assert_matches!(
            &events[3],
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall {
                namespace,
                name,
                arguments,
                call_id,
                ..
            }) if namespace.as_deref() == Some("mcp__calendar__")
                && name == "lookup_order"
                && arguments == "{\"id\":\"ord_123\"}"
                && call_id == "toolu-1"
        );
        assert_matches!(
            &events[4],
            ResponseEvent::Completed { end_turn, .. } if end_turn == &Some(false)
        );
    }

    #[tokio::test]
    async fn message_id_is_stable_when_tool_use_follows_text() {
        let events = run_anthropic_sse(vec![
            json!({
                "type": "message_start",
                "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
            }),
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "text", "text": ""}
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "preamble"}
            }),
            json!({
                "type": "content_block_start",
                "index": 1,
                "content_block": {
                    "type": "tool_use",
                    "id": "toolu-1",
                    "name": "shell",
                    "input": {"cmd": "ls"}
                }
            }),
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": "tool_use"},
                "usage": {"output_tokens": 5}
            }),
            json!({"type": "message_stop"}),
        ])
        .await;

        let added_id = assert_matches!(
            &events[1],
            ResponseEvent::OutputItemAdded(ResponseItem::Message { id, .. }) => id.clone()
        );
        assert_matches!(
            &events[2],
            ResponseEvent::OutputTextDelta(text) if text == "preamble"
        );
        let done_id = assert_matches!(
            &events[4],
            ResponseEvent::OutputItemDone(ResponseItem::Message { id, .. }) => id.clone()
        );
        assert_matches!(added_id.as_ref(), Some(id) if id.as_str().starts_with("msg_"));
        assert_eq!(added_id, done_id);
        assert_matches!(
            &events[5],
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { call_id, .. })
                if call_id == "toolu-1"
        );
    }

    #[tokio::test]
    async fn reports_truncated_tool_use_json_before_emitting_done_item() {
        let events = run_anthropic_sse_results(
            vec![
                json!({
                    "type": "message_start",
                    "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
                }),
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu-1",
                        "name": "get_weather",
                        "input": {}
                    }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": "{\"city\":\"Hangzhou\",\"days\":["}
                }),
                json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": "max_tokens"},
                    "usage": {"output_tokens": 64000}
                }),
                json!({"type": "message_stop"}),
            ],
            AnthropicToolNameMap::new(),
        )
        .await;

        let error = events
            .iter()
            .find_map(|event| match event {
                Err(ApiError::InvalidToolArguments(error)) => Some(error),
                _ => None,
            })
            .expect("truncated tool arguments should return a typed error");
        assert_eq!(error.tool_name, "get_weather");
        assert_eq!(error.call_id, "toolu-1");
        assert!(error.argument_bytes > 0);
        assert!(error.message.contains("invalid JSON arguments"));
        assert!(error.to_string().contains("toolu-1"));
        assert!(!events.iter().any(|event| matches!(
            event,
            Ok(ResponseEvent::OutputItemDone(
                ResponseItem::FunctionCall { .. }
            ))
        )));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Ok(ResponseEvent::Completed { .. })))
        );
    }

    #[tokio::test]
    async fn reports_non_object_tool_use_json_before_emitting_done_item() {
        let events = run_anthropic_sse_results(
            vec![
                json!({
                    "type": "message_start",
                    "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
                }),
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu-1",
                        "name": "get_weather",
                        "input": {}
                    }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": "[]"}
                }),
                json!({"type": "message_stop"}),
            ],
            AnthropicToolNameMap::new(),
        )
        .await;

        let error = events
            .iter()
            .find_map(|event| match event {
                Err(ApiError::InvalidToolArguments(error)) => Some(error),
                _ => None,
            })
            .expect("non-object tool arguments should return a typed error");
        assert_eq!(error.tool_name, "get_weather");
        assert_eq!(error.call_id, "toolu-1");
        assert!(
            error
                .message
                .contains("arguments must be a JSON object, got an array")
        );
        assert!(!events.iter().any(|event| matches!(
            event,
            Ok(ResponseEvent::OutputItemDone(
                ResponseItem::FunctionCall { .. }
            ))
        )));
    }

    #[tokio::test]
    async fn emits_empty_tool_use_arguments_as_empty_object() {
        let events = run_anthropic_sse(vec![
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {
                    "type": "tool_use",
                    "id": "toolu-1",
                    "name": "get_weather",
                    "input": {}
                }
            }),
            json!({"type": "message_stop"}),
        ])
        .await;

        assert_matches!(
            &events[2],
            ResponseEvent::OutputItemDone(ResponseItem::FunctionCall { arguments, .. })
                if arguments == "{}"
        );
    }

    #[tokio::test]
    async fn tool_use_forces_end_turn_false_even_when_stop_reason_is_end_turn() {
        let events = run_anthropic_sse(vec![
            json!({
                "type": "message_start",
                "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
            }),
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {
                    "type": "tool_use",
                    "id": "toolu-1",
                    "name": "get_weather",
                    "input": {}
                }
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "input_json_delta", "partial_json": "{\"city\":\"Hangzhou\"}"}
            }),
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 5}
            }),
            json!({"type": "message_stop"}),
        ])
        .await;

        assert_matches!(
            events.last(),
            Some(ResponseEvent::Completed { end_turn, .. }) if end_turn == &Some(false)
        );
    }

    #[tokio::test]
    async fn parses_custom_tool_use_as_custom_tool_call() {
        let events = run_anthropic_sse_results(
            vec![
                json!({
                    "type": "message_start",
                    "message": {"id": "msg-1", "usage": {"input_tokens": 1, "output_tokens": 1}}
                }),
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu-custom",
                        "name": "apply_patch",
                        "input": {}
                    }
                }),
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": "{\"input\":\"*** Begin Patch\\n*** End Patch\"}"}
                }),
                json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": "tool_use"},
                    "usage": {"output_tokens": 5}
                }),
                json!({"type": "message_stop"}),
            ],
            AnthropicToolNameMap::from([(
                "apply_patch".to_string(),
                crate::endpoint::anthropic::AnthropicToolName {
                    namespace: None,
                    name: "apply_patch".to_string(),
                    custom: true,
                },
            )]),
        )
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect::<Vec<_>>();

        assert_matches!(
            events[1],
            ResponseEvent::OutputItemAdded(ResponseItem::CustomToolCall { .. })
        );
        assert_matches!(
            &events[3],
            ResponseEvent::OutputItemDone(ResponseItem::CustomToolCall {
                call_id,
                name,
                input,
                ..
            }) if call_id == "toolu-custom"
                && name == "apply_patch"
                && input == "*** Begin Patch\n*** End Patch"
        );
    }
}
