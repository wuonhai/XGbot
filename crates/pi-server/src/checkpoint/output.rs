//! Text-only display projection. Never converted back into agent messages.
use super::*;

fn visible(answer: &AssistantMessage) -> Vec<&str> {
    answer
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(t) if !t.text.is_empty() => Some(t.text.as_str()),
            _ => None,
        })
        .collect()
}

#[derive(Default)]
pub(super) struct Draft {
    seq: u64,
    blocks: Vec<String>,
    failure: Option<StopReason>,
}

// Most snapshots extend only the last block. Keep the identical blocks and
// optionally the old bytes of the first changed block. Rewrites replace the
// suffix rather than appending a second copy of the provider's snapshot.
#[derive(Serialize, Deserialize)]
pub(super) struct Patch {
    block: usize,
    keep: usize,
    tail: Vec<String>,
}

impl Patch {
    fn between(old: &[String], new: &[&str]) -> Option<Self> {
        let block = old
            .iter()
            .zip(new)
            .take_while(|(a, b)| a.as_str() == **b)
            .count();
        if block == old.len() && block == new.len() {
            return None;
        }
        let keep = match (old.get(block), new.get(block)) {
            (Some(prev), Some(next)) if next.starts_with(prev.as_str()) => prev.len(),
            _ => 0,
        };
        let tail = new[block..]
            .iter()
            .enumerate()
            .map(|(i, s)| {
                if i == 0 {
                    s[keep..].to_owned()
                } else {
                    s.to_string()
                }
            })
            .collect();
        Some(Self { block, keep, tail })
    }
}

impl Draft {
    pub(super) fn apply(&mut self, seq: u64, mut patch: Patch) -> Result<(), String> {
        let block = patch.block;
        if block > self.blocks.len()
            || (patch.keep > 0
                && (self.blocks.get(block).map(String::len) != Some(patch.keep)
                    || patch.tail.is_empty()))
        {
            return Err("Invalid stream suffix".into());
        }
        if patch.keep > 0 {
            self.blocks[block].push_str(&patch.tail.remove(0));
            self.blocks.truncate(block + 1);
        } else {
            self.blocks.truncate(block);
        }
        self.blocks.extend(patch.tail);
        self.seq = seq;
        Ok(())
    }
}

impl Step {
    pub(super) fn has_output(&self) -> bool {
        self.drafts
            .get(&self.attempt)
            .is_some_and(|draft| !draft.blocks.is_empty())
    }

    pub(super) fn settle_output(&mut self, seq: u64, message: &AssistantMessage) {
        if !matches!(message.stop_reason, StopReason::Error | StopReason::Aborted) {
            // The full Answer is already durable and owns the transcript now.
            self.drafts.remove(&self.attempt);
            return;
        }
        let draft = self.drafts.entry(self.attempt).or_default();
        let text = visible(message);
        // Providers sometimes return an empty or shortened error envelope.
        if !text.is_empty()
            && text.len() >= draft.blocks.len()
            && draft
                .blocks
                .iter()
                .zip(&text)
                .all(|(old, new)| new.starts_with(old.as_str()))
        {
            draft.blocks = text.into_iter().map(str::to_owned).collect();
            draft.seq = seq;
        }
        draft.failure = Some(message.stop_reason);
    }

    pub(super) fn outputs(&self, turn: usize, step: usize, running: bool) -> Vec<Value> {
        let mut outputs: Vec<_> = self
            .drafts
            .iter()
            .filter(|(_, d)| !d.blocks.is_empty())
            .map(|(attempt, d)| {
                let status = match d.failure {
                    Some(StopReason::Aborted) => "aborted",
                    Some(_) => "failed",
                    None if running && *attempt == self.attempt => "streaming",
                    None => "interrupted",
                };
                json!({"turn":turn,"step":step,"attempt":attempt,"seq":d.seq,
                "status":status,"blocks":d.blocks})
            })
            .collect();
        for old in &self.truncated_attempts {
            let blocks = visible(&old.answer);
            if !blocks.is_empty() {
                outputs.push(json!({"turn":turn,"step":step,"attempt":old.attempt,
                    "status":"truncated","blocks":blocks}));
            }
        }
        outputs.sort_by_key(|o| o["attempt"].as_u64());
        outputs
    }
}

impl Journal {
    pub(super) fn record_output(&self, message: &AssistantMessage) -> Result<(), String> {
        let mut s = self.lock();
        let Some(step) = s.h.step() else {
            return Ok(());
        };
        // Replayed MessageStart and terminal messages already have a receipt.
        if step.answer.is_some() || step.current_failure().is_some() {
            return Ok(());
        }
        let attempt = step.attempt;
        let old = step
            .drafts
            .get(&attempt)
            .map_or(&[][..], |d| d.blocks.as_slice());
        if let Some(patch) = Patch::between(old, &visible(message)) {
            s.append_output(attempt, patch)?;
        }
        Ok(())
    }

    pub fn outputs(&self, messages: &[AgentMessage]) -> Vec<Value> {
        let s = self.lock();
        let mut rows = Vec::new();
        for (i, turn) in s.h.turns.iter().enumerate() {
            for (j, step) in turn.steps.iter().enumerate() {
                let last = j + 1 == turn.steps.len();
                rows.extend(step.outputs(i + 1, j + 1, last && turn.status == Status::Running));
                // Answer is synced before MessageEnd. A crash in that gap can
                // leave the session tree one answer behind the journal.
                if last && turn.status == Status::Interrupted {
                    if let Some(answer) = &step.answer {
                        let blocks = visible(answer);
                        if !blocks.is_empty()
                            && !messages.iter().any(|m| m.as_assistant() == Some(answer))
                        {
                            rows.push(json!({"turn":i+1,"step":j+1,"attempt":step.attempt,
                                "status":"recorded","blocks":blocks}));
                        }
                    }
                }
            }
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_snapshots_round_trip_without_copying_unchanged_prefixes() {
        let mut draft = Draft::default();
        for (i, blocks) in [
            vec!["一"],
            vec!["一🧩"],
            vec!["一🧩", "second\n"],
            vec!["一🧩", "second\nline"],
            vec!["第一段", "新的第二段"],
            vec!["第一段"],
            vec![],
        ]
        .iter()
        .enumerate()
        {
            let patch = Patch::between(&draft.blocks, blocks).unwrap();
            if i == 1 {
                assert_eq!(patch.tail, ["🧩"]);
            }
            if i == 3 {
                assert_eq!(patch.tail, ["line"]);
            }
            draft.apply(i as u64, patch).unwrap();
            assert_eq!(draft.blocks, *blocks);
            assert!(Patch::between(&draft.blocks, blocks).is_none());
        }
    }

    #[test]
    fn rapid_streaming_deltas_coalesce_fsyncs_without_losing_output_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("stream_sync.jsonl");
        let journal = Journal::open(&session_path).unwrap();
        journal
            .initialize(Settings {
                session_id: "s-sync".into(),
                model: crate::default_deepseek_anthropic_model(),
                thinking: ThinkingLevel::Off,
                system_prompt: String::new(),
                confirm_tools: vec![],
                web: false,
                enable_ui: false,
                extensions: vec![],
                compaction: Some(pi_session::CompactionSettings::default()),
            })
            .unwrap();
        {
            let mut s = journal.lock();
            s.append(Record::Begin {
                guard_version: loop_guard::VERSION,
                budget: RunBudget::default(),
                prompt: "hi".into(),
                user_bytes: Some(2),
                memory: None,
                leaf: None,
                key: None,
            })
            .unwrap();
            s.append(Record::Request {
                leaf: "leaf-1".into(),
                keep: 0,
                tail: vec![],
            })
            .unwrap();
        }
        let make_msg = |text: String, ts: u64| AssistantMessage {
            content: vec![ContentBlock::text(text)],
            api: "anthropic-messages".into(),
            provider: "deepseek".into(),
            model: "deepseek-flash".into(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            thinking_level: None,
            diagnostics: None,
            usage: Default::default(),
            stop_reason: StopReason::Stop,
            deferred: None,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp: ts,
            duration_ms: None,
        };
        let syncs_before_stream = journal.sync_count();
        let mut accumulated = String::new();
        for i in 0..60 {
            accumulated.push_str(if i % 2 == 0 { "你" } else { "好" });
            let msg = make_msg(accumulated.clone(), 1);
            journal.record_output(&msg).unwrap();
        }
        let syncs_after_stream = journal.sync_count();
        let stream_syncs = syncs_after_stream - syncs_before_stream;
        assert!(
            stream_syncs <= 4,
            "60 rapid small deltas should coalesce sync_data() calls, got {stream_syncs}"
        );
        // Reopening must recover every single streamed character intact.
        drop(journal);
        let reopened = Journal::open(&session_path).unwrap();
        let outputs = reopened.outputs(&[]);
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0]["status"], "interrupted");
        assert_eq!(outputs[0]["blocks"], json!([accumulated]));
        // Recording a durability boundary (`Answer`) must immediately sync_data().
        let before_answer = reopened.sync_count();
        reopened
            .lock()
            .append(Record::Answer {
                message: Box::new(make_msg(accumulated, 2)),
            })
            .unwrap();
        assert_eq!(reopened.sync_count(), before_answer + 1);
    }
}
