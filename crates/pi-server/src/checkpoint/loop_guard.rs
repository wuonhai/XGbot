//! A projection of committed receipts. Nothing here is a second journal.
//! A retry reuses the same Step. Only a settled batch advances the window.
use super::*;
use pi_session::DEFAULT_REPEAT_TOOL_THRESHOLDS;
use sha2::{Digest, Sha256};

pub(super) const VERSION: u8 = 1;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Pattern {
    Repeat,
    Alternating,
    Batch,
    Error,
    Poll,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Report {
    kind: Pattern,
    tool: String,
    count: usize,
    period: usize,
}

impl Report {
    pub(super) fn note(&self) -> crate::ContextNote {
        let [_, warning, stop] = DEFAULT_REPEAT_TOOL_THRESHOLDS;
        let advice = if self.count >= stop {
            "Stop the loop. Explain what is blocking progress or choose a different strategy."
        } else if self.count >= warning {
            "Change strategy or summarize the evidence you have."
        } else {
            "Check the existing results before calling another tool."
        };
        let unit = if matches!(self.kind, Pattern::Batch) {
            "identical batches"
        } else {
            "calls"
        };
        crate::ContextNote {
            priority: i32::MAX,
            text: format!(
                "Loop guard: {} {unit} without new results (period {}, last tool {}). {}",
                self.count, self.period, self.tool, advice
            ),
        }
    }
}

#[derive(PartialEq)]
struct Observation {
    input: [u8; 32],
    output: [u8; 32],
}

fn digest(value: impl Serialize) -> [u8; 32] {
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, &value).expect("serializable journal fields");
    hash.finalize().into()
}

#[derive(Default)]
pub(super) struct Guard {
    previous: Option<Observation>,
    older: Option<Observation>,
    repeated: usize,
    alternating: usize,
    batch: Option<[u8; 32]>,
    batch_count: usize,
}

impl Guard {
    fn observe(
        &mut self,
        name: &str,
        mut args: Value,
        result: &ToolResultMessage,
        version: u8,
    ) -> Option<Report> {
        // Keep offsets, file paths and all other semantic arguments. Only map
        // key order, call IDs, timings and transport metadata are immaterial.
        args.sort_all_objects();
        let current = Observation {
            input: digest((name, args)),
            output: match result
                .details
                .as_ref()
                .and_then(|d| d["spillSha256"].as_str())
            {
                Some(hash) if version >= 1 && hash.len() == 64 => digest((result.is_error, hash)),
                _ => digest((result.is_error, &result.content)),
            },
        };
        self.repeated = if self.previous.as_ref() == Some(&current) {
            self.repeated + 1
        } else {
            1
        };
        // Require distinct inputs for A/B. A single poll with changing output
        // must not look like an alternating loop.
        self.alternating = if self
            .previous
            .as_ref()
            .is_some_and(|p| p.input != current.input)
        {
            if self.older.as_ref() == Some(&current) {
                self.alternating + 1
            } else {
                2
            }
        } else {
            1
        };
        self.older = self.previous.replace(current);
        let (kind, count, period) = if self.alternating >= 4 {
            (Pattern::Alternating, self.alternating, 2)
        } else if self.repeated >= DEFAULT_REPEAT_TOOL_THRESHOLDS[0] {
            let kind = match name {
                _ if result.is_error => Pattern::Error,
                "wait_agent" | "job_output" => Pattern::Poll,
                _ => Pattern::Repeat,
            };
            (kind, self.repeated, 1)
        } else {
            return None;
        };
        Some(Report {
            kind,
            tool: name.to_owned(),
            count,
            period,
        })
    }
}

impl Turn {
    pub(super) fn settle_guard(&mut self) {
        let Some(step) = self.steps.last_mut() else {
            return;
        };
        if step.guard_settled || step.status() != "completed" {
            return;
        }
        step.guard_settled = true;
        let mut batch = Sha256::new();
        let mut width = 0;
        let mut last_name = "";
        // Read declaration order, never completion order or lexical call IDs.
        for block in &step.answer.as_ref().expect("completed answer").content {
            let ContentBlock::ToolCall(tc) = block else {
                continue;
            };
            let call = &step.calls[&tc.id];
            let result = call.result.as_ref().expect("settled receipt");
            if call.skipped().is_some() || tc.name == "ask_user_question" {
                self.guard = Guard::default();
                width = 0;
                batch = Sha256::new();
                step.report = None;
                continue;
            }
            if matches!(
                tc.name.as_str(),
                "todo_write" | "team_task_update" | "update_goal"
            ) {
                continue;
            }
            let args = call
                .args
                .clone()
                .unwrap_or_else(|| Value::Object(tc.arguments.clone()));
            step.report = self
                .guard
                .observe(&tc.name, args, result, self.guard_version);
            if self.guard_version >= 1 {
                let obs = self.guard.previous.as_ref().expect("current observation");
                batch.update(obs.input);
                batch.update(obs.output);
                width += 1;
                last_name = &tc.name;
            }
        }
        // Short periods are already covered by the per-call window. Longer
        // batches keep a single ordered digest independent of their size.
        if width < 3 {
            self.guard.batch = None;
            return;
        }
        let fingerprint = batch.finalize().into();
        self.guard.batch_count = if self.guard.batch.replace(fingerprint) == Some(fingerprint) {
            self.guard.batch_count + 1
        } else {
            1
        };
        let count = self.guard.batch_count;
        if count >= DEFAULT_REPEAT_TOOL_THRESHOLDS[0]
            && step.report.as_ref().is_none_or(|r| r.count < count)
        {
            step.report = Some(Report {
                kind: Pattern::Batch,
                tool: last_name.to_owned(),
                count,
                period: width,
            });
        }
    }
}

impl Step {
    pub(super) fn guard_pause(&self) -> Option<Report> {
        self.report
            .as_ref()
            .filter(|r| !self.guard_ack && r.count >= DEFAULT_REPEAT_TOOL_THRESHOLDS[2])
            .cloned()
    }
}
