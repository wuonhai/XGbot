//! A managed provider call is a single generation attempt. Only the host
//! can re-dispatch, after settling that attempt and checking the live gates.
use super::*;
use pi_ai::{AbortSignal, ProviderResponse, TranscriptContext};
use std::time::Duration;

const MAX_AUTO_RETRIES: usize = 2;

#[derive(Default, Clone, Copy)]
pub(crate) struct ResponseHint {
    pub(crate) status: Option<u16>,
    pub(crate) delay_ms: Option<u64>,
    pub(crate) retryable: Option<bool>,
}

impl From<&ProviderResponse> for ResponseHint {
    fn from(response: &ProviderResponse) -> Self {
        let status = response.status;
        Self {
            status: Some(status),
            delay_ms: pi_ai::parse_retry_after_ms(&response.headers)
                .filter(|ms| *ms > 0.0)
                .map(|ms| ms.ceil() as u64),
            retryable: (status >= 400).then(|| {
                matches!(status, 408 | 409 | 429 | 500..=599)
                    && pi_ai::retry::is_retryable_http_error(Some(status), &response.headers)
            }),
        }
    }
}

/// Only non-sensitive facts are shared with policy hooks. No response body,
/// provider headers, partial text or tool arguments are included.
#[derive(Debug, Clone)]
pub struct RequestError {
    pub turn: usize,
    pub step: usize,
    pub attempt: u32,
    pub status: Option<u16>,
    pub partial: bool,
    pub transient: bool,
    pub auto_retries: usize,
    pub retry_after_ms: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RetryPlan {
    pub attempt: u32,
    status: Option<u16>,
    delay_ms: u64,
}

impl Journal {
    pub fn model_stream(&self) -> pi_agent::StreamFn {
        let stream = pi_agent::stream_simple_fn();
        let journal = self.clone();
        Arc::new(move |model, input, options| {
            let mut options = options.unwrap_or_default();
            options.base.max_retries = Some(0);
            let previous = options.base.on_response.take();
            let log = journal.clone();
            log.lock().response = ResponseHint::default();
            options.base.on_response = Some(Arc::new(move |response, model| {
                log.lock().response = ResponseHint::from(&response);
                if let Some(cb) = &previous {
                    cb(response, model);
                }
            }));
            stream(model, input, Some(options))
        })
    }
}

impl Recorder {
    pub(super) async fn retry_input(
        &self,
        answer: &AssistantMessage,
        signal: Option<AbortSignal>,
    ) -> Result<Option<TranscriptContext>, PiAgentError> {
        let signal = signal.unwrap_or_default();
        if signal.is_aborted() {
            return Ok(None);
        }
        let error = {
            let s = self.journal.lock();
            let turn = s.h.turns.last().expect("recorded answer");
            let step = turn.steps.last().expect("recorded step");
            let hint = s.response;
            let transient = !pi_ai::is_context_overflow(answer, None)
                && !pi_ai::retry::is_provider_limit_error(
                    answer.error_message.as_deref().unwrap_or_default(),
                )
                && hint
                    .retryable
                    .unwrap_or_else(|| pi_ai::is_retryable_assistant_error(answer));
            RequestError {
                turn: s.h.turns.len(),
                step: turn.steps.len(),
                attempt: step.attempt,
                status: hint.status,
                transient,
                auto_retries: step.retries.len(),
                partial: step.has_output() || !answer.content.is_empty(),
                retry_after_ms: hint.delay_ms,
            }
        };
        if let Some(reason) = self.tx.request_error(&error) {
            self.journal
                .lock()
                .pause(Pause::RequestError(reason))
                .map_err(PiAgentError::Stream)?;
            return Ok(None);
        }
        // Once output has been exposed, keep the failed attempt for inspection
        // and require an explicit resume. Never silently replace rendered text.
        if !error.transient || error.partial || error.auto_retries >= MAX_AUTO_RETRIES {
            return Ok(None);
        }
        let delay_ms = error
            .retry_after_ms
            .unwrap_or_else(|| pi_ai::deepseek_retry_delay_ms(error.auto_retries as u32 + 1));
        if delay_ms > pi_ai::retry::DEFAULT_MAX_AGENT_RETRY_DELAY_MS {
            return Ok(None);
        }
        if !self
            .journal
            .lock()
            .model_allowed(false)
            .map_err(PiAgentError::Stream)?
        {
            return Ok(None);
        }
        let plan = RetryPlan {
            attempt: error.attempt,
            status: error.status,
            delay_ms,
        };
        let mut event = self.journal.cursor();
        event["type"] = json!("retry_wait");
        event["retry"] = json!(plan);
        self.tx.send(ServerEvent::Lifecycle("retry_wait", event));
        tokio::select! {
            biased;
            _ = signal.cancelled() => return Ok(None),
            _ = self.journal.wait_for_pause() => return Ok(None),
            _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
        }
        let input = {
            let mut s = self.journal.lock();
            if signal.is_aborted() || !s.model_allowed(false).map_err(PiAgentError::Stream)? {
                return Ok(None);
            }
            let input =
                s.h.step()
                    .expect("recorded step")
                    .transcript(&s.h.messages)
                    .map_err(|e| PiAgentError::Stream(e.to_string()))?;
            s.append(Record::AutoRetry { plan })
                .map_err(PiAgentError::Stream)?;
            input
        };
        self.journal.emit(&self.tx, "attempt_start");
        Ok(Some(input))
    }
}
