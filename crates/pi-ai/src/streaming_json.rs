//! Incremental, O(N) tolerant JSON parser matching `pi-mono/packages/ai/src/utils/streaming-json.ts`.

use std::sync::LazyLock;

use regex::Regex;

use crate::json_parse::{parse_tool_call_arguments, ParsedToolCallArguments};
use crate::types::{JsonObject, JsonValue};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonPathSegment {
    Key(String),
    Index(usize),
}

impl From<&str> for JsonPathSegment {
    fn from(s: &str) -> Self {
        Self::Key(s.to_string())
    }
}

impl From<String> for JsonPathSegment {
    fn from(s: String) -> Self {
        Self::Key(s)
    }
}

impl From<usize> for JsonPathSegment {
    fn from(i: usize) -> Self {
        Self::Index(i)
    }
}

pub type JsonPath = Vec<JsonPathSegment>;

#[derive(Debug, Clone, PartialEq)]
pub enum JsonChange {
    Set { path: JsonPath, value: JsonValue },
    Append { path: JsonPath, text: String },
}

impl Drop for JsonChange {
    fn drop(&mut self) {
        if let JsonChange::Set { value, .. } = self {
            let owned = std::mem::replace(value, JsonValue::Null);
            drop_json_value_iteratively(owned);
        }
    }
}

#[derive(Debug, Clone)]
enum Slot {
    Root,
    Member(String),
    Element(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerKind {
    Object,
    Array,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FramePhase {
    Key,
    Colon,
    Value,
    Comma,
}

#[derive(Debug)]
enum Container {
    Object(JsonObject),
    Array(Vec<JsonValue>),
}

impl Container {
    fn kind(&self) -> ContainerKind {
        match self {
            Container::Object(_) => ContainerKind::Object,
            Container::Array(_) => ContainerKind::Array,
        }
    }

    fn into_value(self) -> JsonValue {
        match self {
            Container::Object(m) => JsonValue::Object(m),
            Container::Array(a) => JsonValue::Array(a),
        }
    }

    fn clone_value(&self) -> JsonValue {
        match self {
            Container::Object(m) => {
                let mut out = JsonObject::with_capacity(m.len());
                for (k, v) in m {
                    out.insert(k.clone(), clone_json_value_iteratively(v));
                }
                JsonValue::Object(out)
            }
            Container::Array(a) => {
                JsonValue::Array(a.iter().map(clone_json_value_iteratively).collect())
            }
        }
    }
}

/// Drops a potentially deeply nested `JsonValue` without recursion so deep arrays/objects never overflow the call stack.
pub fn drop_json_value_iteratively(root: JsonValue) {
    let mut stack = vec![root];
    while let Some(val) = stack.pop() {
        match val {
            JsonValue::Array(arr) => stack.extend(arr),
            JsonValue::Object(map) => {
                for (_, v) in map {
                    stack.push(v);
                }
            }
            _ => {}
        }
    }
}

/// Clones a potentially deeply nested `JsonValue` without recursion.
pub fn clone_json_value_iteratively(root: &JsonValue) -> JsonValue {
    enum Task<'a> {
        Visit(&'a JsonValue),
        BuildArray(usize),
        BuildObject(Vec<String>),
    }

    match root {
        JsonValue::Null => return JsonValue::Null,
        JsonValue::Bool(b) => return JsonValue::Bool(*b),
        JsonValue::Number(n) => return JsonValue::Number(n.clone()),
        JsonValue::String(s) => return JsonValue::String(s.clone()),
        _ => {}
    }

    let mut tasks = vec![Task::Visit(root)];
    let mut results: Vec<JsonValue> = Vec::new();

    while let Some(task) = tasks.pop() {
        match task {
            Task::Visit(val) => match val {
                JsonValue::Null => results.push(JsonValue::Null),
                JsonValue::Bool(b) => results.push(JsonValue::Bool(*b)),
                JsonValue::Number(n) => results.push(JsonValue::Number(n.clone())),
                JsonValue::String(s) => results.push(JsonValue::String(s.clone())),
                JsonValue::Array(arr) => {
                    tasks.push(Task::BuildArray(arr.len()));
                    for item in arr.iter().rev() {
                        tasks.push(Task::Visit(item));
                    }
                }
                JsonValue::Object(map) => {
                    let keys: Vec<String> = map.keys().cloned().collect();
                    tasks.push(Task::BuildObject(keys));
                    for (_, v) in map.iter().rev() {
                        tasks.push(Task::Visit(v));
                    }
                }
            },
            Task::BuildArray(len) => {
                let start = results.len() - len;
                let items: Vec<JsonValue> = results.drain(start..).collect();
                results.push(JsonValue::Array(items));
            }
            Task::BuildObject(keys) => {
                let start = results.len() - keys.len();
                let vals: Vec<JsonValue> = results.drain(start..).collect();
                let mut map = JsonObject::with_capacity(keys.len());
                for (k, v) in keys.into_iter().zip(vals) {
                    map.insert(k, v);
                }
                results.push(JsonValue::Object(map));
            }
        }
    }

    results.pop().expect("cloned root value")
}

#[derive(Debug)]
struct Frame {
    container: Container,
    slot: Option<Slot>,
    path: Option<JsonPath>,
    reports_inside: bool,
    size: usize,
    /// Total cost of cloning this container (nodes + string byte weight).
    copy_cost: usize,
    key: Option<String>,
    phase: FramePhase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StringTarget {
    Key,
    Value,
}

#[derive(Debug)]
struct OpenString {
    target: StringTarget,
    slot: Option<Slot>,
    text: String,
    escape: String,
    pending_high_surrogate: Option<u16>,
    path: Option<JsonPath>,
    change_index: Option<usize>,
}

const MAX_REPORTED_DEPTH: usize = 32;
const CREDIT_PER_APPEND: usize = 256;
const CREDIT_PER_CHARACTER: usize = 8;
const MAX_PENDING_SCALAR_LENGTH: usize = 64;

static NUMBER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?$").expect("number regex")
});
static NUMBER_WITHOUT_EXP_DIGITS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(-?(?:0|[1-9]\d*)(?:\.\d+)?)[eE][+-]?$").expect("mantissa regex")
});

#[derive(Debug, Default)]
pub struct StreamingJsonParser {
    root: Option<JsonValue>,
    done: bool,
    stack: Vec<Frame>,
    string: Option<OpenString>,
    scalar: String,
    scalar_slot: Option<Slot>,
    path_cost: usize,
    credit: usize,
    dirty: bool,
    snapshot: Option<JsonValue>,
    snapshot_generation: u64,
    changes: Vec<JsonChange>,
}

impl StreamingJsonParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn append(&mut self, text: &str) -> Vec<JsonChange> {
        self.credit = self
            .credit
            .saturating_add(CREDIT_PER_APPEND)
            .saturating_add(CREDIT_PER_CHARACTER.saturating_mul(text.len()));
        self.changes.clear();
        if let Some(open) = self.string.as_mut() {
            open.change_index = None;
        }

        let mut index = 0usize;
        let bytes = text.as_bytes();
        while index < bytes.len() && !self.done {
            if self.string.is_some() {
                index = self.read_string(text, index);
            } else if !self.scalar.is_empty() {
                index = self.read_scalar(text, index);
            } else {
                let ch = text[index..].chars().next().expect("non-empty slice");
                index += ch.len_utf8();
                self.structural(ch);
            }
        }

        std::mem::take(&mut self.changes)
    }

    /// Refreshes the cached snapshot if dirty and affordable under copy-credit budgeting,
    /// returning an O(1) borrowed reference to the snapshot.
    pub fn snapshot_ref(&mut self) -> Option<&JsonValue> {
        if !self.dirty {
            return self.snapshot.as_ref();
        }
        let pending = self.pending_scalar();
        let cost = if self.done && self.stack.is_empty() {
            0
        } else {
            self.path_cost.saturating_add(usize::from(pending.is_some()))
        };
        if cost > self.credit {
            return self.snapshot.as_ref();
        }
        self.credit = self.credit.saturating_sub(cost);
        self.dirty = false;
        if let Some(old) = self.snapshot.take() {
            drop_json_value_iteratively(old);
        }
        self.snapshot = self.copy_open_path(pending);
        self.snapshot_generation = self.snapshot_generation.wrapping_add(1);
        self.snapshot.as_ref()
    }

    pub fn snapshot(&mut self) -> Option<JsonValue> {
        self.snapshot_ref().map(clone_json_value_iteratively)
    }

    pub fn snapshot_generation(&self) -> u64 {
        self.snapshot_generation
    }

    fn read_string(&mut self, text: &str, start: usize) -> usize {
        let mut run_start = start;
        for (rel, ch) in text[start..].char_indices() {
            let index = start + rel;
            let has_escape = !self.string.as_ref().expect("open string").escape.is_empty();
            if has_escape {
                if self.continue_escape(ch) {
                    run_start = index + ch.len_utf8();
                    continue;
                }
                run_start = index;
            }
            if ch == '"' {
                if index > run_start {
                    self.append_string(&text[run_start..index]);
                }
                self.end_string();
                return index + 1;
            }
            if ch == '\\' {
                if index > run_start {
                    self.append_string(&text[run_start..index]);
                }
                self.string.as_mut().expect("open string").escape.push('\\');
                run_start = index + 1;
            }
        }
        if text.len() > run_start {
            self.append_string(&text[run_start..]);
        }
        text.len()
    }

    fn read_scalar(&mut self, text: &str, start: usize) -> usize {
        let mut end = start;
        for (rel, ch) in text[start..].char_indices() {
            if is_delimiter(ch) {
                break;
            }
            end = start + rel + ch.len_utf8();
        }
        if end > start {
            self.scalar.push_str(&text[start..end]);
            if self.scalar_slot.is_some() {
                self.dirty = true;
            }
        }
        if end < text.len() {
            self.end_scalar();
        }
        end
    }

    fn structural(&mut self, ch: char) {
        match ch {
            ' ' | '\t' | '\n' | '\r' => {}
            '"' => self.start_string(),
            '{' => self.open_container(Container::Object(JsonObject::new())),
            '[' => self.open_container(Container::Array(Vec::new())),
            '}' | ']' => self.close_container(),
            ':' => {
                if let Some(frame) = self.stack.last_mut() {
                    if frame.container.kind() == ContainerKind::Object
                        && frame.phase == FramePhase::Colon
                    {
                        frame.phase = FramePhase::Value;
                    }
                }
            }
            ',' => {
                if let Some(frame) = self.stack.last_mut() {
                    frame.phase = match frame.container.kind() {
                        ContainerKind::Array => FramePhase::Value,
                        ContainerKind::Object => FramePhase::Key,
                    };
                }
            }
            _ => {
                self.scalar.clear();
                self.scalar.push(ch);
                self.scalar_slot = self.value_slot();
                if self.scalar_slot.is_some() {
                    self.dirty = true;
                }
            }
        }
    }

    fn value_slot(&self) -> Option<Slot> {
        let Some(frame) = self.stack.last() else {
            return if self.root.is_none() {
                Some(Slot::Root)
            } else {
                None
            };
        };
        match &frame.container {
            Container::Array(arr) => Some(Slot::Element(arr.len())),
            Container::Object(_) => {
                if matches!(frame.phase, FramePhase::Value | FramePhase::Colon) {
                    frame.key.clone().map(Slot::Member)
                } else {
                    None
                }
            }
        }
    }

    fn reported_path(&self, slot: Option<&Slot>) -> Option<JsonPath> {
        let slot = slot?;
        match slot {
            Slot::Root => Some(Vec::new()),
            Slot::Member(k) => {
                let frame = self.stack.last()?;
                if !frame.reports_inside {
                    return None;
                }
                let mut path = frame.path.clone()?;
                path.push(JsonPathSegment::Key(k.clone()));
                Some(path)
            }
            Slot::Element(i) => {
                let frame = self.stack.last()?;
                if !frame.reports_inside {
                    return None;
                }
                let mut path = frame.path.clone()?;
                path.push(JsonPathSegment::Index(*i));
                Some(path)
            }
        }
    }

    fn start_string(&mut self) {
        if let Some(frame) = self.stack.last() {
            if frame.container.kind() == ContainerKind::Object
                && matches!(frame.phase, FramePhase::Key | FramePhase::Comma)
            {
                self.string = Some(OpenString {
                    target: StringTarget::Key,
                    slot: None,
                    text: String::new(),
                    escape: String::new(),
                    pending_high_surrogate: None,
                    path: None,
                    change_index: None,
                });
                return;
            }
        }

        let slot = self.value_slot();
        let path = self.reported_path(slot.as_ref());
        self.place(slot.as_ref(), JsonValue::String(String::new()), 0);
        let change_index = path.as_ref().map(|p| {
            let idx = self.changes.len();
            self.changes.push(JsonChange::Set {
                path: p.clone(),
                value: JsonValue::String(String::new()),
            });
            idx
        });
        self.string = Some(OpenString {
            target: StringTarget::Value,
            slot,
            text: String::new(),
            escape: String::new(),
            pending_high_surrogate: None,
            path,
            change_index,
        });
    }

    fn flush_pending_surrogate(&mut self) {
        let pending = self
            .string
            .as_mut()
            .and_then(|s| s.pending_high_surrogate.take());
        if pending.is_some() {
            self.append_decoded_text("\u{FFFD}");
        }
    }

    fn continue_escape(&mut self, ch: char) -> bool {
        let escape_is_backslash = self.string.as_ref().expect("open string").escape == "\\";
        if escape_is_backslash {
            if let Some(decoded) = simple_escape(ch) {
                self.string.as_mut().expect("open string").escape.clear();
                self.flush_pending_surrogate();
                let mut buf = [0u8; 4];
                self.append_decoded_text(decoded.encode_utf8(&mut buf));
                return true;
            }
            if ch == 'u' {
                self.string.as_mut().expect("open string").escape.push('u');
                return true;
            }
            self.string.as_mut().expect("open string").escape.clear();
            self.flush_pending_surrogate();
            self.append_decoded_text("\\");
            return false;
        }

        if ch.is_ascii_hexdigit() {
            let done_hex = {
                let open = self.string.as_mut().expect("open string");
                open.escape.push(ch);
                if open.escape.len() < 6 {
                    return true;
                }
                let hex = open.escape[2..6].to_string();
                open.escape.clear();
                hex
            };
            let code = u16::from_str_radix(&done_hex, 16).expect("4 hex digits");
            let pending_hi = self
                .string
                .as_mut()
                .expect("open string")
                .pending_high_surrogate
                .take();
            match (pending_hi, code) {
                (Some(hi), 0xDC00..=0xDFFF) => {
                    let cp =
                        0x10000 + (((hi as u32 - 0xD800) << 10) | (code as u32 - 0xDC00));
                    if let Some(c) = char::from_u32(cp) {
                        let mut buf = [0u8; 4];
                        self.append_decoded_text(c.encode_utf8(&mut buf));
                    }
                }
                (Some(_), 0xD800..=0xDBFF) => {
                    self.append_decoded_text("\u{FFFD}");
                    self.string
                        .as_mut()
                        .expect("open string")
                        .pending_high_surrogate = Some(code);
                }
                (Some(_), other) => {
                    self.append_decoded_text("\u{FFFD}");
                    if let Some(c) = char::from_u32(other as u32) {
                        let mut buf = [0u8; 4];
                        self.append_decoded_text(c.encode_utf8(&mut buf));
                    }
                }
                (None, 0xD800..=0xDBFF) => {
                    self.string
                        .as_mut()
                        .expect("open string")
                        .pending_high_surrogate = Some(code);
                }
                (None, 0xDC00..=0xDFFF) => {
                    self.append_decoded_text("\u{FFFD}");
                }
                (None, other) => {
                    if let Some(c) = char::from_u32(other as u32) {
                        let mut buf = [0u8; 4];
                        self.append_decoded_text(c.encode_utf8(&mut buf));
                    }
                }
            }
            return true;
        }

        let literal = {
            let open = self.string.as_mut().expect("open string");
            std::mem::take(&mut open.escape)
        };
        self.flush_pending_surrogate();
        self.append_decoded_text(&literal);
        false
    }

    fn append_string(&mut self, text: &str) {
        self.flush_pending_surrogate();
        self.append_decoded_text(text);
    }

    fn append_decoded_text(&mut self, text: &str) {
        let (target, slot, path, change_idx) = {
            let open = self.string.as_mut().expect("open string");
            open.text.push_str(text);
            (
                open.target,
                open.slot.clone(),
                open.path.clone(),
                open.change_index,
            )
        };
        if target != StringTarget::Value {
            return;
        }

        self.append_to_placed_string(slot.as_ref(), text);

        let Some(path) = path else {
            return;
        };
        if let Some(idx) = change_idx {
            if idx + 1 == self.changes.len() {
                match &mut self.changes[idx] {
                    JsonChange::Set {
                        value: JsonValue::String(s),
                        ..
                    } => {
                        s.push_str(text);
                        return;
                    }
                    JsonChange::Append { text: t, .. } => {
                        t.push_str(text);
                        return;
                    }
                    _ => {}
                }
            }
        }
        let new_idx = self.changes.len();
        self.changes.push(JsonChange::Append {
            path,
            text: text.to_string(),
        });
        if let Some(open) = self.string.as_mut() {
            open.change_index = Some(new_idx);
        }
    }

    fn append_to_placed_string(&mut self, slot: Option<&Slot>, piece: &str) {
        let Some(slot) = slot else {
            return;
        };
        self.dirty = true;
        let weight = piece.len() / 16;
        match slot {
            Slot::Root => {
                if let Some(JsonValue::String(s)) = self.root.as_mut() {
                    s.push_str(piece);
                }
            }
            Slot::Element(index) => {
                if let Some(frame) = self.stack.last_mut() {
                    if let Container::Array(arr) = &mut frame.container {
                        if let Some(JsonValue::String(s)) = arr.get_mut(*index) {
                            s.push_str(piece);
                            frame.copy_cost = frame.copy_cost.saturating_add(weight);
                            self.path_cost = self.path_cost.saturating_add(weight);
                        }
                    }
                }
            }
            Slot::Member(key) => {
                if let Some(frame) = self.stack.last_mut() {
                    if let Container::Object(map) = &mut frame.container {
                        if let Some(JsonValue::String(s)) = map.get_mut(key) {
                            s.push_str(piece);
                            frame.copy_cost = frame.copy_cost.saturating_add(weight);
                            self.path_cost = self.path_cost.saturating_add(weight);
                        }
                    }
                }
            }
        }
    }

    fn end_string(&mut self) {
        self.flush_pending_surrogate();
        let open = self.string.take().expect("open string");
        if open.target == StringTarget::Key {
            if let Some(frame) = self.stack.last_mut() {
                frame.key = Some(open.text);
                frame.phase = FramePhase::Colon;
            }
            return;
        }
        self.value_ended();
    }

    fn end_scalar(&mut self) {
        let token = std::mem::take(&mut self.scalar);
        let slot = self.scalar_slot.take();
        if let Some(value) = scalar_value(&token) {
            self.place(slot.as_ref(), value.clone(), 0);
            if let Some(path) = self.reported_path(slot.as_ref()) {
                self.changes.push(JsonChange::Set { path, value });
            }
        }
        self.value_ended();
    }

    fn pending_scalar(&self) -> Option<(Slot, JsonValue)> {
        let slot = self.scalar_slot.as_ref()?;
        if self.scalar.is_empty() || self.scalar.len() > MAX_PENDING_SCALAR_LENGTH {
            return None;
        }
        let value = pending_scalar_value(&self.scalar)?;
        Some((slot.clone(), value))
    }

    fn open_container(&mut self, container: Container) {
        let slot = self.value_slot();
        let path = self.reported_path(slot.as_ref());
        let is_array = container.kind() == ContainerKind::Array;

        self.place(slot.as_ref(), JsonValue::Null, 0);

        let reports_inside = path
            .as_ref()
            .is_some_and(|p| p.len() < MAX_REPORTED_DEPTH);
        let phase = if is_array {
            FramePhase::Value
        } else {
            FramePhase::Key
        };

        if let Some(p) = &path {
            self.changes.push(JsonChange::Set {
                path: p.clone(),
                value: if is_array {
                    JsonValue::Array(Vec::new())
                } else {
                    JsonValue::Object(JsonObject::new())
                },
            });
        }

        self.stack.push(Frame {
            container,
            slot,
            path,
            reports_inside,
            size: 0,
            copy_cost: 1,
            key: None,
            phase,
        });
        self.path_cost = self.path_cost.saturating_add(1);
        self.dirty = true;
    }

    fn close_container(&mut self) {
        let Some(frame) = self.stack.pop() else {
            return;
        };
        let subtree_cost = frame.copy_cost;
        self.path_cost = self.path_cost.saturating_sub(subtree_cost);
        self.dirty = true;
        let finished = frame.container.into_value();
        if let Some(path) = frame.path {
            if !frame.reports_inside {
                self.changes.push(JsonChange::Set {
                    path,
                    value: clone_json_value_iteratively(&finished),
                });
            }
        }
        self.place(frame.slot.as_ref(), finished, subtree_cost);
        self.value_ended();
    }

    fn value_ended(&mut self) {
        if let Some(frame) = self.stack.last_mut() {
            frame.phase = FramePhase::Comma;
        } else if self.root.is_some() {
            self.done = true;
        }
    }

    fn place(&mut self, slot: Option<&Slot>, value: JsonValue, extra_cost: usize) {
        let Some(slot) = slot else {
            return;
        };
        self.dirty = true;
        match slot {
            Slot::Root => {
                if let Some(old) = self.root.replace(value) {
                    drop_json_value_iteratively(old);
                }
            }
            Slot::Element(index) => {
                let frame = self.stack.last_mut().expect("parent frame");
                if let Container::Array(arr) = &mut frame.container {
                    if *index == arr.len() {
                        arr.push(value);
                        frame.size += 1;
                        let delta = 1usize.saturating_add(extra_cost);
                        frame.copy_cost = frame.copy_cost.saturating_add(delta);
                        self.path_cost = self.path_cost.saturating_add(delta);
                    } else if *index < arr.len() {
                        let old = std::mem::replace(&mut arr[*index], value);
                        drop_json_value_iteratively(old);
                        frame.copy_cost = frame.copy_cost.saturating_add(extra_cost);
                        self.path_cost = self.path_cost.saturating_add(extra_cost);
                    }
                }
            }
            Slot::Member(key) => {
                let frame = self.stack.last_mut().expect("parent frame");
                if let Container::Object(map) = &mut frame.container {
                    let is_new = !map.contains_key(key);
                    if is_new {
                        frame.size += 1;
                    }
                    let delta = usize::from(is_new).saturating_add(extra_cost);
                    frame.copy_cost = frame.copy_cost.saturating_add(delta);
                    self.path_cost = self.path_cost.saturating_add(delta);
                    if let Some(old) = map.insert(key.clone(), value) {
                        drop_json_value_iteratively(old);
                    }
                }
            }
        }
    }

    fn copy_open_path(&self, pending: Option<(Slot, JsonValue)>) -> Option<JsonValue> {
        if self.stack.is_empty() {
            if let Some((Slot::Root, val)) = pending {
                return Some(val);
            }
            return self.root.as_ref().map(clone_json_value_iteratively);
        }

        let mut child: Option<JsonValue> = None;
        let mut child_slot: Option<Slot> = None;
        for depth in (0..self.stack.len()).rev() {
            let frame = &self.stack[depth];
            let mut copy = frame.container.clone_value();
            if depth + 1 == self.stack.len() {
                if let Some((ref slot, ref val)) = pending {
                    set_slot_value(&mut copy, slot, clone_json_value_iteratively(val));
                }
            }
            if let (Some(ch), Some(slot)) = (child.take(), child_slot.take()) {
                set_slot_value(&mut copy, &slot, ch);
            }
            child = Some(copy);
            child_slot = frame.slot.clone();
        }

        match child_slot {
            Some(Slot::Root) => child,
            _ => self.root.as_ref().map(clone_json_value_iteratively),
        }
    }
}

impl Drop for StreamingJsonParser {
    fn drop(&mut self) {
        if let Some(root) = self.root.take() {
            drop_json_value_iteratively(root);
        }
        if let Some(snap) = self.snapshot.take() {
            drop_json_value_iteratively(snap);
        }
        for frame in self.stack.drain(..) {
            drop_json_value_iteratively(frame.container.into_value());
        }
        self.changes.clear();
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReplaceResult {
    pub delta: Option<String>,
    pub arguments: JsonObject,
}

#[derive(Debug, Default)]
pub struct ToolCallArgumentsStream {
    text: String,
    parser: StreamingJsonParser,
    last_generation: u64,
    arguments: JsonObject,
}

impl ToolCallArgumentsStream {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn append(&mut self, delta: &str) -> &JsonObject {
        self.text.push_str(delta);
        self.parser.append(delta);
        self.partial()
    }

    pub fn replace(&mut self, text: &str) -> ReplaceResult {
        if let Some(delta) = text.strip_prefix(&self.text) {
            let delta_str = delta.to_string();
            let arguments = if delta_str.is_empty() {
                self.partial().clone()
            } else {
                self.append(&delta_str).clone()
            };
            return ReplaceResult {
                delta: Some(delta_str),
                arguments,
            };
        }
        self.text.clear();
        self.parser = StreamingJsonParser::new();
        self.last_generation = 0;
        self.arguments = JsonObject::new();
        let arguments = self.append(text).clone();
        ReplaceResult {
            delta: None,
            arguments,
        }
    }

    pub fn finish(&self) -> ParsedToolCallArguments {
        parse_tool_call_arguments(Some(&self.text))
    }

    fn partial(&mut self) -> &JsonObject {
        let _ = self.parser.snapshot_ref();
        let gen = self.parser.snapshot_generation();
        if gen == self.last_generation {
            return &self.arguments;
        }
        self.last_generation = gen;
        self.arguments = match self.parser.snapshot_ref() {
            Some(JsonValue::Object(map)) => {
                let mut out = JsonObject::with_capacity(map.len());
                for (k, v) in map {
                    out.insert(k.clone(), clone_json_value_iteratively(v));
                }
                out
            }
            _ => JsonObject::new(),
        };
        &self.arguments
    }
}

fn simple_escape(ch: char) -> Option<char> {
    match ch {
        '"' => Some('"'),
        '\\' => Some('\\'),
        '/' => Some('/'),
        'b' => Some('\u{0008}'),
        'f' => Some('\u{000C}'),
        'n' => Some('\n'),
        'r' => Some('\r'),
        't' => Some('\t'),
        _ => None,
    }
}

fn is_delimiter(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '\t' | '\n' | '\r' | ',' | ':' | '{' | '}' | '[' | ']' | '"'
    )
}

fn parse_json_number(token: &str) -> Option<JsonValue> {
    if let Ok(v) = serde_json::from_str::<JsonValue>(token) {
        if v.is_number() {
            return Some(v);
        }
    }
    if let Ok(f) = token.parse::<f64>() {
        if f.is_finite() {
            return serde_json::Number::from_f64(f).map(JsonValue::Number);
        }
    }
    None
}

fn scalar_value(token: &str) -> Option<JsonValue> {
    match token {
        "true" => return Some(JsonValue::Bool(true)),
        "false" => return Some(JsonValue::Bool(false)),
        "null" => return Some(JsonValue::Null),
        _ => {}
    }
    if NUMBER_RE.is_match(token) {
        return parse_json_number(token);
    }
    None
}

fn pending_scalar_value(token: &str) -> Option<JsonValue> {
    if "true".starts_with(token) {
        return Some(JsonValue::Bool(true));
    }
    if "false".starts_with(token) {
        return Some(JsonValue::Bool(false));
    }
    if "null".starts_with(token) {
        return Some(JsonValue::Null);
    }
    if NUMBER_RE.is_match(token) {
        return parse_json_number(token);
    }
    if let Some(caps) = NUMBER_WITHOUT_EXP_DIGITS_RE.captures(token) {
        if let Some(m) = caps.get(1) {
            return parse_json_number(m.as_str());
        }
    }
    None
}

fn set_slot_value(container: &mut JsonValue, slot: &Slot, value: JsonValue) {
    match (container, slot) {
        (JsonValue::Array(arr), Slot::Element(idx)) => {
            if *idx < arr.len() {
                let old = std::mem::replace(&mut arr[*idx], value);
                drop_json_value_iteratively(old);
            } else if *idx == arr.len() {
                arr.push(value);
            }
        }
        (JsonValue::Object(map), Slot::Member(key)) => {
            if let Some(old) = map.insert(key.clone(), value) {
                drop_json_value_iteratively(old);
            }
        }
        _ => {}
    }
}
