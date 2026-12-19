//! Transcript system-message and tool-declaration replay helpers
//! matching `pi-mono/packages/ai/src/utils/transcript.ts` and `utils/text.ts`.

use std::collections::HashSet;

use indexmap::IndexMap;

use crate::types::{
    Context, Message, SystemContent, SystemMessage, Tool, ToolReference, TranscriptContext,
};

#[derive(Debug, Clone, PartialEq)]
pub struct ToolStateChanges {
    pub tools_added: Vec<Tool>,
    pub tools_removed: Vec<ToolReference>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptToolSupport {
    None,
    Additions,
    Changes,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptTools {
    pub request_tools: Vec<Tool>,
    pub folded_system_messages: usize,
}

pub fn content_text_system(content: &SystemContent, separator: &str) -> String {
    match content {
        SystemContent::Text(s) => s.clone(),
        SystemContent::Blocks(blocks) => blocks
            .iter()
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join(separator),
    }
}

pub fn get_system_message_text(message: &SystemMessage) -> String {
    let mut parts = Vec::new();
    let base = content_text_system(&message.content, "\n");
    if !base.is_empty() {
        parts.push(base);
    }
    if let Some(sections) = &message.sections {
        for text in sections.values().flatten() {
            if !text.is_empty() {
                parts.push(text.clone());
            }
        }
    }
    parts.join("\n\n")
}

pub fn render_system_message_update(message: &SystemMessage) -> String {
    let mut parts = Vec::new();
    let text = content_text_system(&message.content, "\n");
    if !text.is_empty() {
        parts.push(text);
    }
    if let Some(sections) = &message.sections {
        for (name, value) in sections {
            match value {
                None => parts.push(format!("Removed system prompt section \"{name}\".")),
                Some(v) => parts.push(format!("Updated system prompt section \"{name}\":\n\n{v}")),
            }
        }
    }
    parts.join("\n\n")
}

pub fn create_initial_system_message(
    system_prompt: Option<&str>,
    tools: Option<&[Tool]>,
) -> Option<SystemMessage> {
    let has_prompt = system_prompt.is_some_and(|s| !s.is_empty());
    let has_tools = tools.is_some_and(|t| !t.is_empty());
    if !has_prompt && !has_tools {
        return None;
    }
    Some(SystemMessage {
        content: SystemContent::Text(system_prompt.unwrap_or("").to_string()),
        sections: None,
        tools_added: if has_tools {
            tools.map(|t| t.to_vec())
        } else {
            None
        },
        tools_removed: None,
        timestamp: 0,
    })
}

pub fn normalize_context(context: &Context) -> TranscriptContext {
    let initial = create_initial_system_message(
        context.system_prompt.as_deref(),
        context.tools.as_deref(),
    );
    let mut messages = Vec::with_capacity(context.messages.len() + usize::from(initial.is_some()));
    if let Some(sys) = initial {
        messages.push(Message::System(sys));
    }
    messages.extend(context.messages.iter().cloned());
    TranscriptContext { messages }
}

pub fn get_initial_system_message(messages: &[Message]) -> Option<&SystemMessage> {
    match messages.first() {
        Some(Message::System(sys)) => Some(sys),
        _ => None,
    }
}

pub fn without_initial_system_message(messages: &[Message]) -> &[Message] {
    if get_initial_system_message(messages).is_some() {
        &messages[1..]
    } else {
        messages
    }
}

pub fn get_current_tools(messages: &[Message]) -> Vec<Tool> {
    let mut tools: IndexMap<String, Tool> = IndexMap::new();
    for message in messages {
        let Message::System(sys) = message else {
            continue;
        };
        if let Some(removed) = &sys.tools_removed {
            for r in removed {
                tools.shift_remove(&r.name);
            }
        }
        if let Some(added) = &sys.tools_added {
            for t in added {
                tools.insert(t.name.clone(), t.clone());
            }
        }
    }
    tools.into_values().collect()
}

pub fn get_current_system_message(messages: &[Message]) -> Option<SystemMessage> {
    let mut content_parts: Vec<String> = Vec::new();
    let mut sections: IndexMap<String, Option<String>> = IndexMap::new();
    let mut timestamp: Option<u64> = None;

    for message in messages {
        let Message::System(sys) = message else {
            continue;
        };
        if timestamp.is_none() {
            timestamp = Some(sys.timestamp);
        }
        let text = content_text_system(&sys.content, "\n");
        if !text.is_empty() {
            content_parts.push(text);
        }
        if let Some(sec) = &sys.sections {
            for (name, val) in sec {
                match val {
                    None => {
                        sections.shift_remove(name);
                    }
                    Some(v) => {
                        sections.insert(name.clone(), Some(v.clone()));
                    }
                }
            }
        }
    }

    let tools = get_current_tools(messages);
    if timestamp.is_none() && tools.is_empty() {
        return None;
    }

    Some(SystemMessage {
        content: SystemContent::Text(content_parts.join("\n\n")),
        sections: if sections.is_empty() {
            None
        } else {
            Some(sections)
        },
        tools_added: if tools.is_empty() { None } else { Some(tools) },
        tools_removed: None,
        timestamp: timestamp.unwrap_or(0),
    })
}

pub fn get_current_system_prompt(messages: &[Message]) -> String {
    get_current_system_message(messages)
        .map(|m| get_system_message_text(&m))
        .unwrap_or_default()
}

pub fn collapse_system_messages(context: &TranscriptContext) -> TranscriptContext {
    let head = get_current_system_message(&context.messages);
    let mut messages = Vec::new();
    if let Some(sys) = head {
        messages.push(Message::System(sys));
    }
    messages.extend(
        context
            .messages
            .iter()
            .filter(|m| !matches!(m, Message::System(_)))
            .cloned(),
    );
    TranscriptContext { messages }
}

pub fn resolve_transcript(
    context: &TranscriptContext,
    supports_mid_convo_system_messages: bool,
) -> TranscriptContext {
    if supports_mid_convo_system_messages {
        context.clone()
    } else {
        collapse_system_messages(context)
    }
}

pub fn to_tool_declaration(tool: &Tool) -> Tool {
    Tool {
        name: tool.name.clone(),
        description: tool.description.clone(),
        parameters: tool.parameters.clone(),
        constrained_sampling: tool.constrained_sampling.clone(),
    }
}

pub fn declarations_equal(left: &Tool, right: &Tool) -> bool {
    let l = serde_json::to_string(&to_tool_declaration(left)).unwrap_or_default();
    let r = serde_json::to_string(&to_tool_declaration(right)).unwrap_or_default();
    l == r
}

pub fn get_tool_state_changes(previous: &[Tool], current: &[Tool]) -> ToolStateChanges {
    let prev_map: IndexMap<&str, &Tool> = previous.iter().map(|t| (t.name.as_str(), t)).collect();
    let curr_map: IndexMap<&str, &Tool> = current.iter().map(|t| (t.name.as_str(), t)).collect();

    let tools_added = current
        .iter()
        .filter(|tool| {
            prev_map
                .get(tool.name.as_str())
                .is_none_or(|prev| !declarations_equal(prev, tool))
        })
        .map(to_tool_declaration)
        .collect();

    let tools_removed = previous
        .iter()
        .filter(|tool| {
            curr_map
                .get(tool.name.as_str())
                .is_none_or(|curr| !declarations_equal(tool, curr))
        })
        .map(|tool| ToolReference {
            name: tool.name.clone(),
        })
        .collect();

    ToolStateChanges {
        tools_added,
        tools_removed,
    }
}

pub fn get_declared_tools(messages: &[Message]) -> Vec<Tool> {
    let mut defs: IndexMap<String, Tool> = IndexMap::new();
    for message in messages {
        let Message::System(sys) = message else {
            continue;
        };
        if let Some(added) = &sys.tools_added {
            for t in added {
                defs.insert(t.name.clone(), t.clone());
            }
        }
    }
    defs.into_values().collect()
}

pub fn has_tool_redefinitions(messages: &[Message]) -> bool {
    let mut declared: IndexMap<String, Tool> = IndexMap::new();
    for message in messages {
        let Message::System(sys) = message else {
            continue;
        };
        if let Some(added) = &sys.tools_added {
            for tool in added {
                if let Some(prev) = declared.get(&tool.name) {
                    if !declarations_equal(prev, tool) {
                        return true;
                    }
                }
                declared.insert(tool.name.clone(), tool.clone());
            }
        }
    }
    false
}

fn find_last_non_additive_tool_change(system_messages: &[&SystemMessage]) -> Option<usize> {
    let mut declared: HashSet<&str> = HashSet::new();
    let mut last: Option<usize> = None;
    for (idx, msg) in system_messages.iter().enumerate() {
        if msg.tools_removed.as_ref().is_some_and(|r| !r.is_empty()) {
            last = Some(idx);
        }
        if let Some(added) = &msg.tools_added {
            for tool in added {
                if declared.contains(tool.name.as_str()) {
                    last = Some(idx);
                }
                declared.insert(tool.name.as_str());
            }
        }
    }
    last
}

pub fn has_non_additive_tool_changes(messages: &[Message]) -> bool {
    let sys: Vec<&SystemMessage> = messages
        .iter()
        .filter_map(|m| match m {
            Message::System(s) => Some(s),
            _ => None,
        })
        .collect();
    find_last_non_additive_tool_change(&sys).is_some()
}

pub fn resolve_transcript_tools(
    messages: &[Message],
    support: TranscriptToolSupport,
) -> TranscriptTools {
    let sys_msgs: Vec<&SystemMessage> = messages
        .iter()
        .filter_map(|m| match m {
            Message::System(s) => Some(s),
            _ => None,
        })
        .collect();

    match support {
        TranscriptToolSupport::None => TranscriptTools {
            request_tools: get_current_tools(messages),
            folded_system_messages: sys_msgs.len(),
        },
        TranscriptToolSupport::Changes => TranscriptTools {
            request_tools: Vec::new(),
            folded_system_messages: 0,
        },
        TranscriptToolSupport::Additions => {
            let initial_folded = usize::from(get_initial_system_message(messages).is_some());
            let non_additive_folded = find_last_non_additive_tool_change(&sys_msgs)
                .map(|idx| idx + 1)
                .unwrap_or(0);
            let folded = initial_folded.max(non_additive_folded);
            let prefix_messages: Vec<Message> = sys_msgs
                .iter()
                .take(folded)
                .map(|s| Message::System((*s).clone()))
                .collect();
            TranscriptTools {
                request_tools: get_current_tools(&prefix_messages),
                folded_system_messages: folded,
            }
        }
    }
}
