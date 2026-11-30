//! Model streaming helpers shared by the agent loop and presentation layer.
//!
//! Providers emit [`ModelStreamEvent`]s while a completion is in flight. The
//! agent core accumulates them here so token usage and thinking text survive on
//! the final [`ModelResponse`], and so tool-call streaming can surface as turn
//! events without duplicating provider-specific parsing in the frontend.

use forge_model::{ModelError, StreamEventTx};
use forge_types::{ModelResponse, ModelStreamEvent, Usage};

use crate::{AgentSession, LoopError, TurnEvent};

// Auto's retry below and the ladder in `models/auto.rs` are checked by the
// Rust tests in `models/auto_verify.rs` and the TLA+ model in
// `verification/auto-model/`. See `scripts/verify-auto-model.md`.

/// Per-model-step state rebuilt from stream events before `apply_model_response`.
#[derive(Debug, Default, Clone)]
pub struct ModelStepAccumulator {
    pub text: String,
    pub thinking: String,
    pub usage: Option<Usage>,
    saw_event: bool,
}

/// Apply one stream event to the step accumulator.
pub fn accumulate_stream_event(acc: &mut ModelStepAccumulator, event: &ModelStreamEvent) {
    acc.saw_event = true;
    match event {
        ModelStreamEvent::TextDelta { text } => acc.text.push_str(text),
        ModelStreamEvent::ThinkingDelta { text } => acc.thinking.push_str(text),
        ModelStreamEvent::Usage { usage } => acc.usage = Some(usage.clone()),
        _ => {}
    }
}

/// Merge streamed fields into the provider's final response object.
pub fn merge_streamed_response(
    mut response: ModelResponse,
    acc: &ModelStepAccumulator,
) -> ModelResponse {
    if response.usage.is_none() {
        response.usage = acc.usage.clone();
    }
    if response
        .thinking
        .as_ref()
        .is_none_or(|thinking| thinking.is_empty())
        && !acc.thinking.is_empty()
    {
        response.thinking = Some(acc.thinking.clone());
    }
    response
}

/// Optional durable turn event for a stream event (tool-call start only today).
pub fn stream_turn_event(event: &ModelStreamEvent) -> Option<TurnEvent> {
    match event {
        ModelStreamEvent::ToolCallStart { id, name } => Some(TurnEvent {
            kind: "tool_stream".into(),
            detail: format!("{name} ({id})"),
        }),
        _ => None,
    }
}

/// Forward `event` to `forward` when present and update `acc` + session turn events.
pub fn observe_stream_event(
    session: &mut AgentSession,
    event: &ModelStreamEvent,
    forward: Option<&StreamEventTx>,
    acc: &mut ModelStepAccumulator,
) {
    accumulate_stream_event(acc, event);
    if let Some(turn) = stream_turn_event(event) {
        session.events.push(turn);
    }
    if let Some(tx) = forward {
        let _ = tx.send(event.clone());
    }
}

/// Maximum number of provider events allowed between the blocking relay and
/// the async agent loop. The provider-facing `std::sync::mpsc` API cannot be
/// made bounded here, but this prevents an unbounded Tokio queue in the core.
const STREAM_EVENT_BUFFER_CAPACITY: usize = 64;
/// Flush presentation deltas in bounded batches so a provider's rapid stream
/// cannot leave arbitrarily large text buffers queued for the UI.
const STREAM_DELTA_BATCH_BYTES: usize = 4096;

/// Combine adjacent text/thinking deltas for presentation. This does not alter
/// the session accumulator or durable turn events: those still observe every
/// provider event in order. All non-delta events remain distinct, including
/// usage, tool calls, and message boundaries.
fn coalesce_forward_events(events: Vec<ModelStreamEvent>) -> Vec<ModelStreamEvent> {
    let mut coalesced = Vec::with_capacity(events.len());
    for event in events {
        match (coalesced.last_mut(), event) {
            (
                Some(ModelStreamEvent::TextDelta { text: previous }),
                ModelStreamEvent::TextDelta { text },
            ) if previous.len() + text.len() <= STREAM_DELTA_BATCH_BYTES => {
                previous.push_str(&text)
            }
            (
                Some(ModelStreamEvent::ThinkingDelta { text: previous }),
                ModelStreamEvent::ThinkingDelta { text },
            ) if previous.len() + text.len() <= STREAM_DELTA_BATCH_BYTES => {
                previous.push_str(&text)
            }
            (_, event) => coalesced.push(event),
        }
    }
    coalesced
}

#[cfg(test)]
mod batch_tests {
    use super::*;

    #[test]
    fn coalescing_caps_delta_batch_size() {
        let events = coalesce_forward_events(vec![
            ModelStreamEvent::TextDelta {
                text: "x".repeat(STREAM_DELTA_BATCH_BYTES),
            },
            ModelStreamEvent::TextDelta { text: "y".into() },
        ]);
        assert_eq!(events.len(), 2);
    }
}

/// Observe every event in `events`, then forward a coalesced presentation view.
fn observe_stream_events(
    session: &mut AgentSession,
    events: Vec<ModelStreamEvent>,
    forward: Option<&StreamEventTx>,
    acc: &mut ModelStepAccumulator,
) {
    for event in &events {
        accumulate_stream_event(acc, event);
        if let Some(turn) = stream_turn_event(event) {
            session.events.push(turn);
        }
    }
    if let Some(tx) = forward {
        for event in coalesce_forward_events(events) {
            let _ = tx.send(event);
        }
    }
}

/// Drain at most one bounded queue's worth of immediately ready events.
fn drain_ready_stream_events(
    rx: &mut tokio::sync::mpsc::Receiver<ModelStreamEvent>,
    first: ModelStreamEvent,
    session: &mut AgentSession,
    forward: Option<&StreamEventTx>,
    acc: &mut ModelStepAccumulator,
) {
    let mut events = vec![first];
    while events.len() < STREAM_EVENT_BUFFER_CAPACITY {
        let Ok(event) = rx.try_recv() else {
            break;
        };
        events.push(event);
    }
    observe_stream_events(session, events, forward, acc);
}

async fn wait_for_optional_cancel(token: Option<tokio_util::sync::CancellationToken>) {
    let Some(token) = token else {
        return std::future::pending::<()>().await;
    };
    token.cancelled().await;
}

enum ModelAttemptError {
    Rejected { error: ModelError, status: u16 },
    Other(LoopError),
}

impl From<LoopError> for ModelAttemptError {
    fn from(error: LoopError) -> Self {
        Self::Other(error)
    }
}

impl ModelAttemptError {
    fn into_loop(self) -> LoopError {
        match self {
            Self::Rejected { error, .. } => LoopError::Model(error),
            Self::Other(error) => error,
        }
    }
}

impl AgentSession {
    /// Prepare, complete, and drain stream events for one model step.
    pub async fn run_model_step_with_stream(
        &mut self,
        turn: u32,
        forward: Option<StreamEventTx>,
    ) -> Result<ModelResponse, LoopError> {
        let req = self.prepare_model_step(turn).await?;
        match self.stream_model_request(req, forward.clone()).await {
            Err(ModelAttemptError::Rejected { error, status }) => {
                if self.turn_cancel_token.is_cancelled() {
                    return Err(LoopError::Cancelled);
                }
                if !self.recover_auto_model(status).await? {
                    return Err(LoopError::Model(error));
                }
                if self.turn_cancel_token.is_cancelled() {
                    return Err(LoopError::Cancelled);
                }
                // The fallback may have a smaller context window, so resolve
                // compaction again rather than reuse the first request.
                let req = self.prepare_model_step(turn).await?;
                self.stream_model_request(req, forward)
                    .await
                    .map_err(ModelAttemptError::into_loop)
            }
            result => result.map_err(ModelAttemptError::into_loop),
        }
    }

    async fn stream_model_request(
        &mut self,
        req: forge_model::ModelRequest,
        forward: Option<StreamEventTx>,
    ) -> Result<ModelResponse, ModelAttemptError> {
        if self.turn_cancel_token.is_cancelled() {
            return Err(LoopError::Cancelled.into());
        }
        let allow_recovery = self.model.prompt_transport_key(&req) != "claude-agent";
        let (tx, std_rx) = std::sync::mpsc::channel();
        let (async_tx, mut rx) = tokio::sync::mpsc::channel(STREAM_EVENT_BUFFER_CAPACITY);
        let relay = tokio::task::spawn_blocking(move || {
            while let Ok(event) = std_rx.recv() {
                // `blocking_send` applies backpressure to the relay without
                // blocking Tokio's worker threads. It returns when cancellation
                // drops the receiver, so the relay cannot keep a cancelled step
                // alive.
                if async_tx.blocking_send(event).is_err() {
                    break;
                }
            }
        });
        let model = self.model.clone();
        let mut handle =
            crate::IsolatedTask::spawn(
                async move { model.complete_with_stream(req, Some(tx)).await },
            );

        let mut acc = ModelStepAccumulator::default();
        let cancel_token = self.cancel_token.clone();
        let turn_cancel_token = self.turn_cancel_token.clone();
        let mut stream_open = true;
        // For the timing log: a gap between the last streamed event and the
        // call returning is time the turn spent waiting on the provider.
        let started = std::time::Instant::now();
        let mut last_event = None;
        let response = loop {
            if handle.is_finished() {
                tracing::debug!(
                    target: "forge::timing",
                    total_ms = started.elapsed().as_millis() as u64,
                    after_last_event_ms = last_event
                        .map(|at: std::time::Instant| at.elapsed().as_millis() as u64),
                    "model call returned"
                );
                break handle
                    .join()
                    .await
                    .map_err(|error| LoopError::Other(format!("model task join: {error}")))?
                    .ok_or(LoopError::Cancelled)?;
            }
            // `cancel_token` is only ever `Some` for a subagent session (see
            // `AgentSession::cancel_token`'s doc comment); a root turn is
            // cancelled through `turn_cancel_token` instead.
            tokio::select! {
                event = rx.recv(), if stream_open => {
                    if let Some(event) = event {
                        last_event = Some(std::time::Instant::now());
                        drain_ready_stream_events(
                            &mut rx,
                            event,
                            self,
                            forward.as_ref(),
                            &mut acc,
                        );
                    } else {
                        stream_open = false;
                    }
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {
                }
                _ = wait_for_optional_cancel(cancel_token.clone()) => {
                    handle.abort();
                    return Err(LoopError::Cancelled.into());
                }
                _ = turn_cancel_token.cancelled() => {
                    handle.abort();
                    return Err(LoopError::Cancelled.into());
                }
            }
        };
        let recovery_status = match &response {
            Err(ModelError::ProviderStatus {
                status: status @ (400 | 404 | 422 | 429),
                ..
            }) if allow_recovery => Some(*status),
            Err(_) => return Err(LoopError::Model(response.unwrap_err()).into()),
            Ok(_) => None,
        };
        // The relay may be blocked in `blocking_send` because the bounded
        // channel is full. Drain until it closes *before* joining it: joining
        // first would deadlock precisely when a fast model finishes after a
        // large stream burst. Once the model task has returned its sender is
        // dropped, so the relay eventually closes `rx` after preserving every
        // pending provider event.
        //
        // A provider that retains a sender clone keeps `rx` open past the
        // response, so the drain must keep observing cancellation rather than
        // waiting on a channel that can never close. Already-queued events are
        // still preserved; cancellation only stops the drain from waiting
        // forever on a source that will never end. Returning drops `rx`, which
        // unblocks the relay's `blocking_send`/`recv` so its thread exits.
        self.drain_stream_after_response(
            &mut rx,
            forward.as_ref(),
            &mut acc,
            cancel_token,
            &turn_cancel_token,
        )
        .await?;
        relay
            .await
            .map_err(|error| LoopError::Other(format!("stream relay join: {error}")))?;
        match response {
            Ok(response) => Ok(merge_streamed_response(response, &acc)),
            Err(error) => match recovery_status.filter(|_| !acc.saw_event) {
                Some(status) => Err(ModelAttemptError::Rejected { error, status }),
                None => Err(LoopError::Model(error).into()),
            },
        }
    }

    async fn drain_stream_after_response(
        &mut self,
        rx: &mut tokio::sync::mpsc::Receiver<ModelStreamEvent>,
        forward: Option<&StreamEventTx>,
        acc: &mut ModelStepAccumulator,
        cancel_token: Option<tokio_util::sync::CancellationToken>,
        turn_cancel_token: &tokio_util::sync::CancellationToken,
    ) -> Result<(), LoopError> {
        loop {
            tokio::select! {
                event = rx.recv() => {
                    let Some(event) = event else {
                        break;
                    };
                    drain_ready_stream_events(rx, event, self, forward, acc);
                }
                _ = wait_for_optional_cancel(cancel_token.clone()) => {
                    return Err(LoopError::Cancelled);
                }
                _ = turn_cancel_token.cancelled() => {
                    return Err(LoopError::Cancelled);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_types::Usage;

    #[test]
    fn merge_streamed_response_prefers_stream_usage_and_thinking() {
        let acc = ModelStepAccumulator {
            thinking: "reasoning".into(),
            usage: Some(Usage {
                prompt_tokens: 9,
                completion_tokens: 3,
                ..Default::default()
            }),
            ..Default::default()
        };
        let merged = merge_streamed_response(
            ModelResponse {
                text: "answer".into(),
                tool_calls: vec![],
                usage: None,
                thinking: None,
            },
            &acc,
        );
        assert_eq!(merged.usage.unwrap().prompt_tokens, 9);
        assert_eq!(merged.thinking.as_deref(), Some("reasoning"));
    }

    #[test]
    fn stream_turn_event_maps_tool_call_start() {
        let event = stream_turn_event(&ModelStreamEvent::ToolCallStart {
            id: "c1".into(),
            name: "bash".into(),
        })
        .unwrap();
        assert_eq!(event.kind, "tool_stream");
        assert!(event.detail.contains("bash"));
    }

    #[test]
    fn coalescing_combines_only_adjacent_display_deltas() {
        let events = coalesce_forward_events(vec![
            ModelStreamEvent::TextDelta {
                text: "one ".into(),
            },
            ModelStreamEvent::TextDelta { text: "two".into() },
            ModelStreamEvent::Usage {
                usage: Usage::default(),
            },
            ModelStreamEvent::TextDelta {
                text: "three".into(),
            },
            ModelStreamEvent::ThinkingDelta { text: "a".into() },
            ModelStreamEvent::ThinkingDelta { text: "b".into() },
            ModelStreamEvent::MessageEnd,
        ]);

        assert!(matches!(
            &events[0],
            ModelStreamEvent::TextDelta { text } if text == "one two"
        ));
        assert!(matches!(events[1], ModelStreamEvent::Usage { .. }));
        assert!(matches!(
            &events[2],
            ModelStreamEvent::TextDelta { text } if text == "three"
        ));
        assert!(matches!(
            &events[3],
            ModelStreamEvent::ThinkingDelta { text } if text == "ab"
        ));
        assert!(matches!(events[4], ModelStreamEvent::MessageEnd));
    }

    /// Models a provider that returns from `complete_with_stream` while a
    /// clone of the synchronous sender stays alive past the response, so the
    /// std channel never closes. The final drain must still observe
    /// cancellation rather than waiting on a channel that can never end.
    ///
    /// The retained clone is handed back through `held` rather than leaked on
    /// purpose: the relay's `std::sync::mpsc::Receiver::recv` parks while any
    /// sender lives, and the Tokio runtime waits for blocking-pool tasks on
    /// shutdown. The test drops the clone before returning so the relay exits.
    struct LeakyStreamingModel {
        held: std::sync::Arc<std::sync::Mutex<Option<forge_model::StreamEventTx>>>,
    }

    #[async_trait::async_trait]
    impl forge_model::ModelClient for LeakyStreamingModel {
        async fn complete(
            &self,
            _req: forge_model::ModelRequest,
        ) -> Result<ModelResponse, forge_model::ModelError> {
            unreachable!("streaming path only")
        }

        async fn complete_with_stream(
            &self,
            _req: forge_model::ModelRequest,
            tx: Option<forge_model::StreamEventTx>,
        ) -> Result<ModelResponse, forge_model::ModelError> {
            let tx = tx.expect("core supplies a stream sender");
            tx.send(ModelStreamEvent::TextDelta { text: "x".into() })
                .unwrap();
            // Retain a clone: the channel stays open after this returns.
            *self.held.lock().unwrap() = Some(tx.clone());
            Ok(ModelResponse {
                text: "done".into(),
                tool_calls: vec![],
                usage: None,
                thinking: None,
            })
        }
    }

    #[tokio::test]
    async fn final_drain_observes_turn_cancel_when_provider_retains_sender() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::LoopConfig {
            workspace: dir.path().to_path_buf(),
            journal_dir: dir.path().join("j"),
            enable_governance: false,
            ..Default::default()
        };
        let held = std::sync::Arc::new(std::sync::Mutex::new(None));
        let mut session = AgentSession::create(
            cfg,
            std::sync::Arc::new(LeakyStreamingModel { held: held.clone() }),
            forge_tools::ToolRegistry::new(),
        )
        .await
        .unwrap();
        session.messages.push(forge_types::Message::new(
            forge_types::MessageRole::User,
            "hello",
        ));

        let token = session.begin_turn_cancellation_scope();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            token.cancel();
        });

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            session.run_model_step_with_stream(0, None),
        )
        .await
        .expect("final drain must observe cancellation instead of hanging");

        assert!(matches!(result, Err(LoopError::Cancelled)));

        // Release the retained sender so the relay's blocking `recv` returns
        // and runtime shutdown does not wait on a parked blocking thread.
        drop(held.lock().unwrap().take());
    }
}
