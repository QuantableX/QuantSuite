//! The V3 runtime (docs/PLAN-QUANTPILOT.md §4.1): one provider process per
//! active thread, its stdout turned into timeline items, its stdin fed by
//! the driver.
//!
//! - **Turns.** `send` starts a turn; the driver's `TurnEnd` (or the
//!   process ending) finishes it. A second `send` while a turn runs is
//!   refused before anything is saved.
//! - **Warm processes.** After a turn the process stays up for follow-ups
//!   — at most [`WARM_RUNS`] idle ones, each for [`WARM_FOR`]; then stdin
//!   closes and the CLI exits. The next turn resumes the saved session.
//!   A changed model, effort or mode starts a fresh process.
//! - **Stop.** `interrupt` asks the CLI; after [`INTERRUPT_GRACE`] the
//!   process tree is killed. App quit kills every tree.
//! - **Bounds.** Frames up to [`MAX_FRAME`], a stderr tail of
//!   [`STDERR_TAIL`], tool previews of [`INPUT_PREVIEW`]/[`OUTPUT_PREVIEW`].
//!
//! Tauri-free on purpose: events leave through an [`EventSink`], so the
//! whole path from stdout line to persisted item is testable.

use crate::db::{Database, TurnRow};
use crate::driver::{Answer, Catalog, Driver, Emit, RequestKind, ToolInfo, TurnInput, TurnStatus};
use crate::events::{bounded, bounded_output, Item, ItemKind, ThreadEvent};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

pub const MAX_FRAME: usize = 4 * 1024 * 1024;
pub const STDERR_TAIL: usize = 16 * 1024;
pub const INPUT_PREVIEW: usize = 4 * 1024;
pub const OUTPUT_PREVIEW: usize = 8 * 1024;
pub const WARM_RUNS: usize = 2;
pub const WARM_FOR: Duration = Duration::from_secs(600);
pub const INTERRUPT_GRACE: Duration = Duration::from_secs(8);
const FLUSH_EVERY: Duration = Duration::from_millis(1000);
const DISCOVERY_DEADLINE: Duration = Duration::from_secs(15);
const DISCOVERY_MAX_BYTES: usize = 1024 * 1024;
const CATALOG_TTL: Duration = Duration::from_secs(300);

/// Where envelopes go: `(thread id, seq, event)`.
pub type EventSink = Arc<dyn Fn(&str, u64, &ThreadEvent) + Send + Sync>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Per-thread event sequence numbers, continuing across runs.
#[derive(Default)]
pub struct Seqs(Mutex<HashMap<String, u64>>);

impl Seqs {
    fn next(&self, thread_id: &str) -> u64 {
        let mut m = lock(&self.0);
        let n = m.entry(thread_id.to_string()).or_insert(0);
        *n += 1;
        *n
    }

    pub fn current(&self, thread_id: &str) -> u64 {
        lock(&self.0).get(thread_id).copied().unwrap_or(0)
    }
}

/// How to start a provider process for a thread.
pub struct LaunchPlan {
    /// Equal keys may share a warm process (provider, session, model, effort, mode).
    pub key: String,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: Vec<(String, String)>,
    pub driver: Box<dyn Driver>,
}

// ── Projector: emits → timeline items ──

pub struct Projector {
    db: Arc<Database>,
    sink: EventSink,
    seqs: Arc<Seqs>,
    thread_id: String,
    turn_id: String,
    next_seq: i64,
    keys: HashMap<String, String>,
    live: HashMap<String, Item>,
    dirty: HashSet<String>,
    last_flush: Instant,
    tools: HashMap<String, String>,
    requests: HashMap<String, String>,
    /// The provider's last word on its usage windows: a limit stop's reset time (card 15).
    windows: Vec<crate::events::RateWindow>,
    /// Model at turn start, used to reject telemetry after a live model change.
    context_model: Option<String>,
}

impl Projector {
    pub fn new(db: Arc<Database>, sink: EventSink, seqs: Arc<Seqs>, thread_id: &str) -> Self {
        let next_seq = db.next_seq(thread_id).unwrap_or(1);
        Self {
            db,
            sink,
            seqs,
            thread_id: thread_id.to_string(),
            turn_id: String::new(),
            next_seq,
            keys: HashMap::new(),
            live: HashMap::new(),
            dirty: HashSet::new(),
            last_flush: Instant::now(),
            tools: HashMap::new(),
            requests: HashMap::new(),
            windows: Vec::new(),
            context_model: None,
        }
    }

    fn emit(&self, event: ThreadEvent) {
        let seq = self.seqs.next(&self.thread_id);
        (self.sink)(&self.thread_id, seq, &event);
    }

    fn persist(&self, item: &Item) {
        if let Err(e) = self.db.upsert_item(item) {
            eprintln!("pilot: saving a timeline item failed: {e}");
        }
    }

    /// Persist and show an item; keep it live while it can still change.
    fn publish(&mut self, item: Item, keep_live: bool) {
        self.persist(&item);
        self.dirty.remove(&item.id);
        self.emit(ThreadEvent::Item { item: item.clone() });
        if keep_live {
            self.live.insert(item.id.clone(), item);
        } else {
            self.live.remove(&item.id);
        }
    }

    fn new_item(&mut self, kind: ItemKind, parent: Option<String>, data: Value) -> Item {
        let t = now_ms();
        let item = Item {
            id: uuid::Uuid::new_v4().to_string(),
            thread_id: self.thread_id.clone(),
            turn_id: self.turn_id.clone(),
            seq: self.next_seq,
            kind,
            parent,
            data,
            created_at: t,
            updated_at: t,
        };
        self.next_seq += 1;
        item
    }

    /// A finished item for a given turn, saved and sent (turn changes, card 11).
    pub fn append(&mut self, turn_id: &str, kind: ItemKind, data: Value) -> Item {
        self.next_seq = self.next_seq.max(self.db.next_seq(&self.thread_id).unwrap_or(1));
        let mut item = self.new_item(kind, None, data);
        item.turn_id = turn_id.to_string();
        self.publish(item.clone(), false);
        self.flush();
        item
    }

    pub fn begin_turn(&mut self, turn_id: &str) {
        self.flush();
        self.context_model = self.db.get_session(&self.thread_id).ok().flatten().map(|m| m.model);
        // Items can be added from outside a run (turn changes): never reuse a seq.
        self.next_seq = self.next_seq.max(self.db.next_seq(&self.thread_id).unwrap_or(1));
        self.turn_id = turn_id.to_string();
        self.keys.clear();
        self.live.clear();
        self.tools.clear();
        // Requests from an earlier turn stay answerable until the process ends.
    }

    pub fn user_message(&mut self, text: &str, attachments: Value) -> Item {
        let mut data = json!({ "text": text, "attachments": attachments });
        // Which agent the turn went to: after a provider switch, earlier replies keep their label (card 15).
        if let Ok(Some(meta)) = self.db.get_session(&self.thread_id) {
            data["provider"] = json!(if meta.provider.is_empty() { "claude".to_string() } else { meta.provider });
        }
        if text == crate::lifecycle::RESUME_TEXT {
            data["resume"] = json!(true);
        }
        let item = self.new_item(ItemKind::User, None, data);
        self.publish(item.clone(), false);
        item
    }

    /// A message the user sent into the running turn: part of this turn,
    /// marked so the timeline can say it steered.
    pub fn steer_message(&mut self, text: &str, attachments: Value) {
        let item = self.new_item(ItemKind::User, None, json!({ "text": text, "attachments": attachments, "steer": true }));
        self.publish(item, false);
    }

    pub fn notice(&mut self, kind: ItemKind, text: &str) {
        let item = self.new_item(kind, None, json!({ "text": text }));
        self.publish(item, false);
    }

    /// Write streaming items that changed since the last flush.
    pub fn flush(&mut self) {
        for id in self.dirty.drain().collect::<Vec<_>>() {
            if let Some(item) = self.live.get(&id) {
                if let Err(e) = self.db.upsert_item(item) {
                    eprintln!("pilot: saving a timeline item failed: {e}");
                }
            }
        }
        self.last_flush = Instant::now();
    }

    fn live_mut(&mut self, key: &str) -> Option<&mut Item> {
        let id = self.keys.get(key)?;
        self.live.get_mut(id)
    }

    fn append_text(&mut self, key: &str, text: &str, estimated: Option<i64>) {
        let snapshot = {
            let Some(item) = self.live_mut(key) else {
                return;
            };
            if let Some(t) = item.data["text"].as_str().map(|cur| format!("{cur}{text}")) {
                item.data["text"] = Value::String(t);
            }
            if let Some(n) = estimated {
                item.data["estimatedTokens"] = n.into();
            }
            item.updated_at = now_ms();
            item.clone()
        };
        self.dirty.insert(snapshot.id.clone());
        if !text.is_empty() {
            self.emit(ThreadEvent::Delta { item_id: snapshot.id, text: text.to_string() });
        } else if estimated.is_some() {
            // Only the token estimate moved (thinking text can be withheld).
            self.emit(ThreadEvent::Item { item: snapshot });
        }
        if self.last_flush.elapsed() >= FLUSH_EVERY {
            self.flush();
        }
    }

    fn finish_text(&mut self, key: &str, text: Option<&str>) {
        let Some(item) = self.live_mut(key) else {
            return;
        };
        if let Some(t) = text {
            item.data["text"] = Value::String(t.to_string());
        }
        item.data["streaming"] = false.into();
        item.updated_at = now_ms();
        let item = item.clone();
        self.publish(item, false);
    }

    fn tool_mut(&mut self, call_id: &str) -> Option<&mut Item> {
        let id = self.tools.get(call_id)?;
        self.live.get_mut(id)
    }

    fn republish_tool(&mut self, call_id: &str) {
        if let Some(item) = self.tool_mut(call_id).map(|i| {
            i.updated_at = now_ms();
            i.clone()
        }) {
            let done = item.data["status"] != "running";
            self.publish(item, !done);
        }
    }

    fn usage_totals(&self) -> ThreadEvent {
        let t = self.db.get_session(&self.thread_id).ok().flatten();
        ThreadEvent::Usage {
            context_tokens: t.as_ref().and_then(|t| t.context_tokens),
            context_window: t.as_ref().and_then(|t| t.context_window),
            cost_usd: t.as_ref().map(|t| t.cost_usd),
            input_tokens: t.as_ref().map(|t| t.input_tokens),
            output_tokens: t.as_ref().map(|t| t.output_tokens),
        }
    }

    fn set_state(&self, state: &str, detail: Option<String>) {
        let _ = self.db.set_state(&self.thread_id, state);
        self.emit(ThreadEvent::State { state: state.to_string(), detail });
    }

    /// Apply one emit. Returns the turn's end when this emit ended it.
    pub fn apply(&mut self, e: Emit, info: &dyn Fn(&str, &Value) -> ToolInfo, provider: &str) -> Option<TurnStatus> {
        match e {
            Emit::Bound { session_id, model } => {
                let _ = self.db.set_provider_session(&self.thread_id, &session_id);
                self.emit(ThreadEvent::Session { provider: provider.to_string(), provider_session_id: session_id, model });
            }
            Emit::MessageStart { key, phase, parent } => {
                let item = self.new_item(ItemKind::Assistant, parent, json!({ "text": "", "phase": phase, "streaming": true }));
                self.keys.insert(key, item.id.clone());
                self.publish(item, true);
            }
            Emit::TextDelta { key, text } => self.append_text(&key, &text, None),
            Emit::MessageDone { key, text } => {
                self.finish_text(&key, Some(&text));
                let _ = self.db.touch(&self.thread_id);
            }
            Emit::ReasoningStart { key, parent } => {
                let item = self.new_item(ItemKind::Reasoning, parent, json!({ "text": "", "streaming": true }));
                self.keys.insert(key, item.id.clone());
                self.publish(item, true);
            }
            Emit::ReasoningDelta { key, text, estimated_tokens } => self.append_text(&key, &text, estimated_tokens),
            Emit::ReasoningDone { key } => self.finish_text(&key, None),
            Emit::ToolStart { call_id, name, input, parent } => {
                let ti = info(&name, &input);
                let item = self.new_item(
                    ItemKind::Tool,
                    parent,
                    json!({
                        "callId": call_id,
                        "name": name,
                        "category": ti.category,
                        "title": ti.title,
                        "input": bounded(&pretty(&input), INPUT_PREVIEW),
                        "status": "running",
                        "isError": false,
                    }),
                );
                self.tools.insert(call_id, item.id.clone());
                self.publish(item, true);
            }
            Emit::ToolInput { call_id, input } => {
                let name = self.tool_mut(&call_id).and_then(|i| i.data["name"].as_str().map(str::to_string));
                if let Some(name) = name {
                    let ti = info(&name, &input);
                    if let Some(item) = self.tool_mut(&call_id) {
                        item.data["input"] = bounded(&pretty(&input), INPUT_PREVIEW).into();
                        item.data["title"] = ti.title.into();
                    }
                    self.republish_tool(&call_id);
                }
            }
            Emit::ToolResult { call_id, output, is_error } => {
                if let Some(item) = self.tool_mut(&call_id) {
                    item.data["output"] = bounded_output(&output, OUTPUT_PREVIEW).into();
                    item.data["isError"] = is_error.into();
                    let denied = is_error && item.data["status"] == "denied";
                    item.data["status"] = if denied { "denied" } else if is_error { "failed" } else { "completed" }.into();
                }
                self.republish_tool(&call_id);
            }
            Emit::TurnRef { id } => {
                if !self.turn_id.is_empty() {
                    let _ = self.db.set_provider_ref(&self.turn_id, &id);
                }
            }
            Emit::FileChanged { path, call_id } => {
                // What the turn's tools wrote: its changes are these files
                // (card 11), each frozen as it is right now (parity 01).
                if !self.turn_id.is_empty() {
                    let cwd = self.db.get_session(&self.thread_id).ok().flatten().map(|m| m.cwd).unwrap_or_default();
                    crate::tracking::reported(&self.thread_id, &self.turn_id, std::path::Path::new(&cwd), &path, crate::checkpoints::show_content);
                }
                // The tool has usually finished already, so its row is no
                // longer live: update the saved one.
                if let Some(id) = self.tools.get(&call_id).cloned() {
                    let item = self.live.get(&id).cloned().or_else(|| self.db.get_item(&id).ok().flatten());
                    if let Some(mut item) = item {
                        item.data["path"] = path.into();
                        item.updated_at = now_ms();
                        let running = item.data["status"] == "running";
                        self.publish(item, running);
                    }
                }
            }
            Emit::Request(r) => {
                let (kind, data) = match r.kind {
                    RequestKind::Approval => {
                        let ti = info(&r.tool_name, &r.input);
                        (
                            ItemKind::Approval,
                            json!({
                                "requestId": r.request_id,
                                "toolName": r.tool_name,
                                "category": ti.category,
                                "title": ti.title,
                                "input": bounded(&pretty(&r.input), INPUT_PREVIEW),
                                "callId": r.call_id,
                                "allowSession": r.allow_session,
                                "status": "pending",
                            }),
                        )
                    }
                    RequestKind::Question => (
                        ItemKind::Question,
                        json!({
                            "requestId": r.request_id,
                            "questions": r.input.get("questions").cloned().unwrap_or(json!([])),
                            "byMessage": r.by_message,
                            "status": "pending",
                        }),
                    ),
                    RequestKind::Plan => (
                        ItemKind::Plan,
                        json!({
                            "requestId": r.request_id,
                            "plan": r.input.get("plan").and_then(Value::as_str).unwrap_or_default(),
                            "status": "pending",
                        }),
                    ),
                    // A question item of its own shape: the UI renders the
                    // server's form or web-page step (parity card 05).
                    RequestKind::Elicitation => (
                        ItemKind::Question,
                        json!({
                            "requestId": r.request_id,
                            "questions": [],
                            "elicitation": r.input,
                            "status": "pending",
                        }),
                    ),
                };
                let parent = r.parent.or_else(|| {
                    r.call_id.as_ref().and_then(|c| self.tool_mut(c)).and_then(|i| i.parent.clone())
                });
                let item = self.new_item(kind, parent, data);
                self.requests.insert(r.request_id, item.id.clone());
                self.publish(item, true);
                self.set_state("waiting", None);
            }
            Emit::RequestGone { request_id } => {
                if let Some(id) = self.requests.remove(&request_id) {
                    let item = self.live.get(&id).cloned().or_else(|| self.db.get_item(&id).ok().flatten());
                    if let Some(mut item) = item.filter(|i| i.data["status"] == "pending") {
                        item.data["status"] = "expired".into();
                        item.updated_at = now_ms();
                        self.publish(item, false);
                    }
                    if self.requests.is_empty() {
                        self.set_state("running", None);
                    }
                }
            }
            Emit::Proposal { plan, parent } => {
                let item = self.new_item(ItemKind::Plan, parent, json!({ "plan": plan, "status": "proposed" }));
                self.publish(item, true);
            }
            Emit::Goal { goal } => {
                let _ = self.db.set_goal(&self.thread_id, goal.as_ref().map(|g| g.to_string()).as_deref());
                self.emit(ThreadEvent::Goal { goal });
            }
            Emit::Todos { todos } => {
                let key = format!("todos:{}", self.turn_id);
                if let Some(item) = self.live_mut(&key) {
                    item.data["todos"] = todos;
                    item.updated_at = now_ms();
                    let item = item.clone();
                    self.publish(item, true);
                } else {
                    let item = self.new_item(ItemKind::Todo, None, json!({ "todos": todos }));
                    self.keys.insert(key, item.id.clone());
                    self.publish(item, true);
                }
            }
            Emit::Usage { context_tokens, context_window, cost_usd, input_tokens, output_tokens } => {
                if let Some(model) = &self.context_model {
                    let _ = self.db.set_context(&self.thread_id, provider, model, context_tokens, context_window);
                }
                if cost_usd.is_some() || input_tokens.is_some() || output_tokens.is_some() {
                    let _ = self.db.add_usage(&self.thread_id, input_tokens, output_tokens, cost_usd);
                }
                self.emit(self.usage_totals());
            }
            Emit::RateLimit { windows } => {
                // The Usage page shows the last windows each provider reported (card 18),
                // each account's apart (`claude@work`, round 3, card 02).
                let key = match self.db.get_session(&self.thread_id) {
                    Ok(Some(meta)) if !meta.instance.is_empty() => format!("{provider}@{}", meta.instance),
                    _ => provider.to_string(),
                };
                let _ = self.db.set_limits(&key, &serde_json::to_string(&windows).unwrap_or_default(), now_ms());
                self.windows = windows.clone();
                self.emit(ThreadEvent::RateLimit { windows });
            }
            Emit::Notice { text } => self.notice(ItemKind::Notice, &text),
            Emit::QueueDelivery { id, error } => {
                let result = match error {
                    Some(error) => self.db.queue_fail(&id, &error),
                    None => self.db.queue_acknowledge(&id),
                };
                if let Err(error) = result {
                    self.notice(ItemKind::Error, &format!("Could not save queued delivery: {error}"));
                }
                let _ = self.db.queue_settle(&self.thread_id);
                self.emit(ThreadEvent::Queue {
                    items: self.db.queue(&self.thread_id).unwrap_or_default(),
                    held: self.db.queue_held(&self.thread_id).unwrap_or(true),
                });
            }
            Emit::TurnEnd { status, error, duration_ms, cost_usd } => {
                self.end_turn(status, error, duration_ms, cost_usd);
                return Some(status);
            }
            Emit::Catalog(_) | Emit::Write(_) => {}
        }
        None
    }

    pub fn end_turn(&mut self, status: TurnStatus, error: Option<String>, duration_ms: Option<i64>, cost_usd: Option<f64>) {
        // A limit stop remembers when the allowance returns; anything else clears it.
        let reset = (status == TurnStatus::Limited).then(|| crate::lifecycle::limit_reset(&self.windows, now_ms())).flatten();
        let _ = self.db.set_limit_reset(&self.thread_id, reset);
        // Whatever still streams or runs ends with the turn.
        let open: Vec<Item> = self.live.values().cloned().collect();
        for mut item in open {
            match item.kind {
                ItemKind::Assistant | ItemKind::Reasoning => {
                    item.data["streaming"] = false.into();
                }
                ItemKind::Tool if item.data["status"] == "running" => {
                    item.data["status"] = if status == TurnStatus::Completed { "completed" } else { "interrupted" }.into();
                }
                ItemKind::Approval | ItemKind::Question | ItemKind::Plan => continue,
                _ => {}
            }
            item.updated_at = now_ms();
            self.publish(item, false);
        }
        self.flush();
        let reason = error.as_deref().filter(|e| !e.trim().is_empty());
        match (status, reason) {
            // Why a turn was cut short is news, not a failure.
            (TurnStatus::Interrupted, Some(why)) => self.notice(ItemKind::Notice, why),
            (TurnStatus::Interrupted, None) => self.notice(ItemKind::Notice, "You stopped the agent."),
            (_, Some(err)) => self.notice(ItemKind::Error, err),
            _ => {}
        }
        if !self.turn_id.is_empty() {
            let _ = self.db.finish_turn(&self.turn_id, status.as_str(), duration_ms, cost_usd, error.as_deref());
        }
        let _ = self.db.set_error(&self.thread_id, error.as_deref());
        let _ = self.db.touch(&self.thread_id);
        self.emit(ThreadEvent::Turn {
            turn_id: self.turn_id.clone(),
            status: status.as_str().to_string(),
            duration_ms,
            cost_usd,
            error,
        });
        // A question answered by the next message (Codex async questions)
        // still waits on the user after the turn.
        let asks = status == TurnStatus::Completed && self.db.pending_request_line(&self.thread_id).is_some();
        let state = match status {
            TurnStatus::Completed if asks => "waiting",
            TurnStatus::Completed => "idle",
            TurnStatus::Failed => "error",
            TurnStatus::Interrupted => "interrupted",
            TurnStatus::Limited => "limited",
        };
        self.set_state(state, None);
    }

    /// The user answered a request: its item shows the decision.
    pub fn resolve(&mut self, request_id: &str, answer: &Answer) {
        let Some(id) = self.requests.remove(request_id) else {
            return;
        };
        let item = self.live.get(&id).cloned().or_else(|| self.db.get_item(&id).ok().flatten());
        let Some(mut item) = item else {
            return;
        };
        let (status, reply) = match answer {
            Answer::Allow => (if item.kind == ItemKind::Plan { "approved" } else { "allowed" }, Value::Null),
            Answer::AllowSession => ("allowedSession", Value::Null),
            Answer::Deny { message } => {
                (if item.kind == ItemKind::Plan { "rejected" } else { "denied" }, json!(message.clone().unwrap_or_default()))
            }
            Answer::Answers { answers, .. } => ("answered", Value::Object(redact_secrets(&item.data["questions"], answers))),
            Answer::Dismiss => ("dismissed", Value::Null),
            // What a form sent is the server's non-secret data (MCP keeps
            // credentials out of forms); a web-page step has only its outcome.
            Answer::Elicitation { action, content } => (
                match action.as_str() {
                    "accept" => "accepted",
                    "decline" => "declined",
                    _ => "cancelled",
                },
                match content {
                    Some(c) if action == "accept" && item.data["elicitation"]["mode"] != "url" => {
                        let fields = crate::elicitation::fields_of(&item.data["elicitation"]);
                        crate::elicitation::content(&fields, c).map(Value::Object).unwrap_or(Value::Null)
                    }
                    _ => Value::Null,
                },
            ),
        };
        item.data["status"] = status.into();
        if !reply.is_null() {
            item.data["reply"] = reply;
        }
        // The files sent with the answers stay with the question (parity 17).
        if let Answer::Answers { files, .. } = answer {
            if !files.is_empty() {
                item.data["replyFiles"] = Value::Object(files.clone());
            }
        }
        item.updated_at = now_ms();
        if let Some(call_id) = item.data["callId"].as_str().map(str::to_string) {
            if matches!(answer, Answer::Deny { .. }) {
                if let Some(tool) = self.tool_mut(&call_id) {
                    tool.data["status"] = "denied".into();
                }
            }
        }
        self.publish(item, false);
        if self.requests.is_empty() {
            self.set_state("running", None);
        }
    }

    pub fn expire_pending(&mut self) {
        self.requests.clear();
        if let Ok(items) = self.db.expire_pending(&self.thread_id) {
            for item in items {
                self.live.remove(&item.id);
                self.emit(ThreadEvent::Item { item });
            }
        }
    }
}

/// Answers as saved in the timeline: a secret question's answer is
/// replaced by a marker — it went to the agent, never to disk.
pub fn redact_secrets(questions: &Value, answers: &serde_json::Map<String, Value>) -> serde_json::Map<String, Value> {
    let secret = |text: &str| {
        questions.as_array().is_some_and(|qs| qs.iter().any(|q| q["question"] == text && q["isSecret"] == true))
    };
    answers
        .iter()
        .map(|(k, v)| (k.clone(), if secret(k) { json!({ "secret": true }) } else { v.clone() }))
        .collect()
}

fn pretty(v: &Value) -> String {
    match v {
        Value::Object(m) if m.is_empty() => String::new(),
        _ => serde_json::to_string_pretty(v).unwrap_or_default(),
    }
}

// ── Processes ──

struct Run {
    thread_id: String,
    provider: &'static str,
    /// What the process was started with; a live switch updates it.
    key: Mutex<String>,
    pid: u32,
    child: Mutex<Option<Child>>,
    stdin: Mutex<Option<ChildStdin>>,
    driver: Mutex<Box<dyn Driver>>,
    proj: Mutex<Projector>,
    stderr: Arc<Mutex<Vec<u8>>>,
    turn: Mutex<Option<String>>,
    interrupting: AtomicBool,
    idle_since: Mutex<Option<Instant>>,
}

impl Run {
    fn write(&self, lines: &[String]) -> Result<(), String> {
        let mut stdin = lock(&self.stdin);
        let pipe = stdin.as_mut().ok_or("the agent process is closing")?;
        for line in lines {
            pipe.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
            pipe.write_all(b"\n").map_err(|e| e.to_string())?;
        }
        pipe.flush().map_err(|e| e.to_string())
    }

    fn turn_active(&self) -> bool {
        lock(&self.turn).is_some()
    }

    fn stderr_tail(&self) -> String {
        let buf = lock(&self.stderr);
        let text = String::from_utf8_lossy(&buf);
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        let start = lines.len().saturating_sub(8);
        lines[start..].join("\n")
    }

    /// Graceful: the CLI exits when its stdin closes; a kill follows if not.
    fn close(self: &Arc<Self>) {
        // A write stuck on a full pipe holds stdin: closing waits for nothing, the kill below ends that write.
        match self.stdin.try_lock() {
            Ok(mut stdin) => drop(stdin.take()),
            Err(std::sync::TryLockError::Poisoned(p)) => drop(p.into_inner().take()),
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        let me = Arc::downgrade(self);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(5));
            if let Some(run) = me.upgrade() {
                run.kill();
            }
        });
    }

    /// The process first, then its stdin: a write blocked on a full pipe holds the stdin lock until the
    /// process is gone, so taking stdin first made Stop wait forever.
    fn kill(&self) {
        kill_tree(self.pid);
        if let Ok(mut child) = self.child.try_lock() {
            if let Some(child) = child.as_mut() {
                let _ = child.kill();
            }
        }
        lock(&self.stdin).take();
    }
}

/// The CLI's own children (shells, MCP servers, subagents) go with it.
pub fn kill_tree(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000)
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("kill").args(["-TERM", &format!("-{pid}")]).status();
        let _ = Command::new("kill").args(["-TERM", &pid.to_string()]).status();
    }
}

fn spawn_process(program: &str, args: &[String], cwd: &str, env: &[(String, String)]) -> Result<Child, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // `-NAME` removes an inherited variable (card 19: "Prefer saved Claude login").
    for (k, v) in env {
        match k.strip_prefix('-') {
            Some(name) => cmd.env_remove(name),
            None => cmd.env(k, v),
        };
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.spawn().map_err(|e| format!("could not start {program}: {e}"))
}

/// Complete lines up to `max` bytes; a longer frame is skipped whole and
/// reported once as `Err(len)`.
pub fn read_bounded_line(reader: &mut impl BufRead, max: usize, buf: &mut Vec<u8>) -> std::io::Result<Option<Result<(), usize>>> {
    buf.clear();
    let mut overflow = 0usize;
    loop {
        let available = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if available.is_empty() {
            if buf.is_empty() && overflow == 0 {
                return Ok(None);
            }
            return Ok(Some(if overflow > 0 { Err(overflow) } else { Ok(()) }));
        }
        let (chunk, found) = match available.iter().position(|&b| b == b'\n') {
            Some(i) => (&available[..i], Some(i + 1)),
            None => (available, None),
        };
        if overflow == 0 && buf.len() + chunk.len() <= max {
            buf.extend_from_slice(chunk);
        } else {
            overflow += buf.len() + chunk.len();
            buf.clear();
        }
        let used = found.unwrap_or(available.len());
        reader.consume(used);
        if found.is_some() {
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(Some(if overflow > 0 { Err(overflow) } else { Ok(()) }));
        }
    }
}

/// A thread's send in progress; dropping it lets the next one in.
struct Sending<'a> {
    set: &'a Mutex<HashSet<String>>,
    id: String,
}

impl<'a> Sending<'a> {
    fn claim(set: &'a Mutex<HashSet<String>>, id: &str) -> Option<Self> {
        lock(set).insert(id.to_string()).then(|| Self { set, id: id.to_string() })
    }
}

impl Drop for Sending<'_> {
    fn drop(&mut self) {
        lock(self.set).remove(&self.id);
    }
}

pub struct Runtime {
    db: Arc<Database>,
    sink: EventSink,
    seqs: Arc<Seqs>,
    runs: Mutex<HashMap<String, Arc<Run>>>,
    /// Threads with a send on its way: a second one waits for nothing and is refused (two turns at once).
    sending: Mutex<HashSet<String>>,
    catalogs: Mutex<HashMap<String, (Instant, Catalog)>>,
    me: Mutex<Weak<Runtime>>,
    on_turn_end: Mutex<Option<TurnEndHook>>,
    on_queue_ready: Mutex<Option<QueueReadyHook>>,
}

/// Called after every turn with its thread and how it ended.
pub type TurnEndHook = Arc<dyn Fn(&str, TurnStatus) + Send + Sync>;
pub type QueueReadyHook = Arc<dyn Fn(&str) + Send + Sync>;

impl Runtime {
    pub fn new(db: Arc<Database>, sink: EventSink) -> Arc<Self> {
        let rt = Arc::new(Self {
            db,
            sink,
            seqs: Arc::new(Seqs::default()),
            runs: Mutex::new(HashMap::new()),
            sending: Mutex::new(HashSet::new()),
            catalogs: Mutex::new(HashMap::new()),
            me: Mutex::new(Weak::new()),
            on_turn_end: Mutex::new(None),
            on_queue_ready: Mutex::new(None),
        });
        *lock(&rt.me) = Arc::downgrade(&rt);
        rt
    }

    /// Add a finished item to a thread's timeline — through its live
    /// projector when a process runs, so sequence numbers never collide.
    pub fn append_item(&self, thread_id: &str, turn_id: &str, kind: ItemKind, data: Value) -> Item {
        match self.run(thread_id) {
            Some(run) => lock(&run.proj).append(turn_id, kind, data),
            None => Projector::new(self.db.clone(), self.sink.clone(), self.seqs.clone(), thread_id).append(turn_id, kind, data),
        }
    }

    fn run(&self, thread_id: &str) -> Option<Arc<Run>> {
        lock(&self.runs).get(thread_id).cloned()
    }

    pub fn active_turn(&self, thread_id: &str) -> Option<String> {
        self.run(thread_id).and_then(|r| lock(&r.turn).clone())
    }

    /// Threads with a turn running right now.
    pub fn busy_threads(&self) -> Vec<String> {
        lock(&self.runs).values().filter(|r| r.turn_active()).map(|r| r.thread_id.clone()).collect()
    }

    pub fn process_alive(&self, thread_id: &str) -> bool {
        self.run(thread_id).is_some()
    }

    /// A page of the timeline and the event seq it reflects. While a
    /// process runs, its projector is held for the read so no event can
    /// fall between the items and the seq.
    pub fn snapshot(&self, thread_id: &str, before_seq: Option<i64>, limit: i64) -> rusqlite::Result<(Vec<Item>, u64)> {
        match self.run(thread_id) {
            Some(run) => {
                let mut proj = lock(&run.proj);
                proj.flush();
                let items = self.db.items(thread_id, before_seq, limit)?;
                Ok((items, self.seqs.current(thread_id)))
            }
            None => Ok((self.db.items(thread_id, before_seq, limit)?, self.seqs.current(thread_id))),
        }
    }

    /// A thread-level event from outside a run (a rename, an automatic title).
    pub fn emit(&self, thread_id: &str, event: ThreadEvent) {
        let seq = self.seqs.next(thread_id);
        (self.sink)(thread_id, seq, &event);
    }

    /// Forget a provider's catalog (its skills changed, parity 09).
    pub fn forget_catalog(&self, provider: &str) {
        lock(&self.catalogs).remove(provider);
    }

    pub fn cached_catalog(&self, provider: &str) -> Option<Catalog> {
        let cats = lock(&self.catalogs);
        cats.get(provider).filter(|(at, _)| at.elapsed() < CATALOG_TTL).map(|(_, c)| c.clone())
    }

    /// The agent's list as last seen, however old (round 4, card 5).
    pub fn last_catalog(&self, provider: &str) -> Option<Catalog> {
        lock(&self.catalogs).get(provider).map(|(_, c)| c.clone())
    }

    /// What the thread's live process was started with, if one runs.
    pub fn warm_key(&self, thread_id: &str) -> Option<String> {
        self.run(thread_id).map(|r| lock(&r.key).clone())
    }

    pub fn store_catalog(&self, catalog: Catalog) {
        lock(&self.catalogs).insert(catalog.provider.clone(), (Instant::now(), catalog));
    }

    /// Start a turn. `plan` is asked for the launch whenever no matching
    /// warm process exists; it is not consulted otherwise.
    pub fn send(
        &self,
        thread_id: &str,
        input: TurnInput,
        attachments: Value,
        plan: impl FnOnce() -> Result<LaunchPlan, String>,
        key: &str,
    ) -> Result<String, String> {
        // From the check below to the turn being set nothing else may start a turn here, or two run at once.
        let _sending = Sending::claim(&self.sending, thread_id).ok_or("a message to this thread is already on its way")?;
        if self.run(thread_id).is_some_and(|r| r.turn_active()) {
            return Err("the agent is still working on this thread".into());
        }
        let turn_id = uuid::Uuid::new_v4().to_string();
        let reuse = self.run(thread_id).filter(|r| *lock(&r.key) == key && lock(&r.stdin).is_some());
        let (run, fresh) = match reuse {
            Some(run) => (run, false),
            None => {
                if let Some(old) = lock(&self.runs).remove(thread_id) {
                    old.kill();
                }
                match plan().and_then(|p| self.spawn(thread_id, p)) {
                    Ok(run) => (run, true),
                    Err(e) => {
                        // Nothing runs, but the message and why are visible.
                        let mut proj = Projector::new(self.db.clone(), self.sink.clone(), self.seqs.clone(), thread_id);
                        self.start_turn_rows(&mut proj, thread_id, &turn_id, &input, attachments)?;
                        proj.end_turn(TurnStatus::Failed, Some(e.clone()), None, None);
                        return Err(e);
                    }
                }
            }
        };
        if let Some(error) = lock(&run.driver).input_error(&input) { return Err(error); }
        {
            let mut proj = lock(&run.proj);
            self.start_turn_rows(&mut proj, thread_id, &turn_id, &input, attachments)?;
        }
        *lock(&run.turn) = Some(turn_id.clone());
        *lock(&run.idle_since) = None;
        run.interrupting.store(false, Ordering::SeqCst);
        let mut lines = Vec::new();
        {
            let mut driver = lock(&run.driver);
            if fresh {
                if let Ok(Some(todos)) = self.db.latest_todos(thread_id) {
                    driver.restore_tasks(&todos);
                }
                lines.extend(driver.handshake());
            }
            lines.extend(driver.user_message(&input));
        }
        if let Err(e) = run.write(&lines) {
            lock(&run.turn).take();
            lock(&run.proj).end_turn(TurnStatus::Failed, Some(format!("could not reach the agent: {e}")), None, None);
            run.kill();
            return Err(e);
        }
        Ok(turn_id)
    }

    fn start_turn_rows(&self, proj: &mut Projector, thread_id: &str, turn_id: &str, input: &TurnInput, attachments: Value) -> Result<(), String> {
        if let Some(id) = &input.queue_id {
            if !self.db.queue_bind_turn(id, turn_id).map_err(|e| e.to_string())? {
                return Err("The queued message is no longer available for delivery.".into());
            }
        }
        proj.begin_turn(turn_id);
        let _ = self.db.insert_turn(&TurnRow {
            id: turn_id.to_string(),
            thread_id: thread_id.to_string(),
            status: "started".into(),
            started_at: now_ms(),
            ended_at: None,
            duration_ms: None,
            cost_usd: None,
            error: None,
        });
        proj.user_message(input.display.as_deref().unwrap_or(&input.text), attachments);
        let _ = self.db.touch(thread_id);
        let _ = self.db.resume(thread_id);
        // A met goal shows until the conversation moves on (card 16).
        if self.db.goal(thread_id).ok().flatten().and_then(|g| serde_json::from_str::<Value>(&g).ok()).is_some_and(|g| g["status"] == "complete") {
            let _ = self.db.set_goal(thread_id, None);
            proj.emit(ThreadEvent::Goal { goal: None });
        }
        proj.emit(ThreadEvent::Turn {
            turn_id: turn_id.to_string(),
            status: "started".into(),
            duration_ms: None,
            cost_usd: None,
            error: None,
        });
        proj.set_state("running", None);
        Ok(())
    }

    fn spawn(&self, thread_id: &str, plan: LaunchPlan) -> Result<Arc<Run>, String> {
        let mut child = spawn_process(&plan.program, &plan.args, &plan.cwd, &plan.env)?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let stderr = child.stderr.take().ok_or("no stderr")?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let pid = child.id();
        let provider = plan.driver.provider();
        let run = Arc::new(Run {
            thread_id: thread_id.to_string(),
            provider,
            key: Mutex::new(plan.key),
            pid,
            child: Mutex::new(Some(child)),
            stdin: Mutex::new(Some(stdin)),
            driver: Mutex::new(plan.driver),
            proj: Mutex::new(Projector::new(self.db.clone(), self.sink.clone(), self.seqs.clone(), thread_id)),
            stderr: Arc::new(Mutex::new(Vec::new())),
            turn: Mutex::new(None),
            interrupting: AtomicBool::new(false),
            idle_since: Mutex::new(None),
        });
        let tail = run.stderr.clone();
        std::thread::spawn(move || {
            let mut stderr = stderr;
            let mut chunk = [0u8; 4096];
            while let Ok(n) = stderr.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let mut buf = lock(&tail);
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > STDERR_TAIL {
                    let cut = buf.len() - STDERR_TAIL;
                    buf.drain(..cut);
                }
            }
        });
        let me = lock(&self.me).clone();
        let pumped = run.clone();
        std::thread::spawn(move || pump(me, pumped, stdout));
        let displaced = lock(&self.runs).insert(thread_id.to_string(), run.clone());
        // Never two processes for one thread: one replaced here would run on unseen.
        if let Some(old) = displaced.filter(|old| !Arc::ptr_eq(old, &run)) {
            old.interrupting.store(true, Ordering::SeqCst);
            old.kill();
        }
        self.reap();
        Ok(run)
    }

    pub fn answer(&self, thread_id: &str, request_id: &str, answer: &Answer) -> Result<(), String> {
        let run = self.run(thread_id).ok_or("the agent process for this thread has ended")?;
        let lines = lock(&run.driver).answer(request_id, answer)?;
        run.write(&lines)?;
        lock(&run.proj).resolve(request_id, answer);
        Ok(())
    }

    /// Apply a new mode and/or model to the thread's live process, running
    /// or warm. `true` when the process took every change — it then counts
    /// as started with `key`; otherwise the next turn starts a fresh one.
    pub fn reconfigure(&self, thread_id: &str, key: &str, mode: Option<&str>, model: Option<&str>) -> bool {
        let Some(run) = self.run(thread_id) else {
            return false;
        };
        let mut lines = Vec::new();
        {
            let mut driver = lock(&run.driver);
            if let Some(m) = mode {
                match driver.set_mode(m) {
                    Some(l) => lines.push(l),
                    None => return false,
                }
            }
            if let Some(m) = model {
                match driver.set_model(m) {
                    Some(l) => lines.push(l),
                    None => return false,
                }
            }
        }
        if lines.is_empty() || run.write(&lines).is_err() {
            return false;
        }
        *lock(&run.key) = key.to_string();
        true
    }

    /// Whether a message can go into the thread's running turn right now.
    pub fn can_steer(&self, thread_id: &str) -> bool {
        self.run(thread_id).is_some_and(|r| r.turn_active() && lock(&r.driver).can_steer())
    }

    /// A message into the running turn (steering). Refused when no turn
    /// runs or the provider cannot take one mid-turn — then it is the
    /// caller's to queue or send.
    #[cfg(test)]
    pub fn steer(&self, thread_id: &str, input: TurnInput) -> Result<(), String> {
        self.steer_prepared(thread_id, input, json!([]))
    }

    pub fn steer_prepared(&self, thread_id: &str, input: TurnInput, attachments: Value) -> Result<(), String> {
        let run = self.run(thread_id).ok_or("nothing is running in this thread")?;
        if !run.turn_active() {
            return Err("nothing is running in this thread".into());
        }
        {
            let mut driver = lock(&run.driver);
            if !driver.can_steer() {
                return Err(format!("{} cannot take a message while it works", driver.provider()));
            }
            if let Some(error) = driver.input_error(&input) { return Err(error); }
            if let Some(id) = &input.queue_id {
                let turn = lock(&run.turn).clone().ok_or("The turn ended before steering; the message stays queued.")?;
                if !self.db.queue_bind_turn(id, &turn).map_err(|e| e.to_string())? {
                    return Err("The turn ended before steering; the message stays queued.".into());
                }
                if driver.steer_needs_ack() {
                    self.db.queue_wait_ack(id).map_err(|e| e.to_string())?;
                }
            }
            let lines = driver.user_message(&input);
            // Keep completion projection behind this write and its timeline
            // metadata, so a racing TurnEnd cannot consume an unsent queue row.
            run.write(&lines)?;
            lock(&run.proj).steer_message(input.display.as_deref().unwrap_or(&input.text), attachments);
        }
        let _ = self.db.touch(thread_id);
        let _ = self.db.resume(thread_id);
        Ok(())
    }

    pub fn interrupt(&self, thread_id: &str) -> Result<(), String> {
        let run = self.run(thread_id).ok_or("nothing is running in this thread")?;
        let Some(turn) = lock(&run.turn).clone() else {
            return Ok(());
        };
        run.interrupting.store(true, Ordering::SeqCst);
        let lines = lock(&run.driver).interrupt();
        // Armed before the write: a write blocked on a full pipe is ended by this kill, not waited for.
        let watched = Arc::downgrade(&run);
        std::thread::spawn(move || {
            std::thread::sleep(INTERRUPT_GRACE);
            if let Some(run) = watched.upgrade() {
                if lock(&run.turn).as_deref() == Some(turn.as_str()) {
                    run.kill();
                }
            }
        });
        if run.write(&lines).is_err() {
            run.kill();
        }
        Ok(())
    }

    /// End the thread's process now (delete, provider switch).
    pub fn stop(&self, thread_id: &str) {
        if let Some(run) = lock(&self.runs).remove(thread_id) {
            run.interrupting.store(true, Ordering::SeqCst);
            run.kill();
        }
    }

    pub fn stop_all(&self) {
        let runs: Vec<Arc<Run>> = lock(&self.runs).drain().map(|(_, r)| r).collect();
        for run in runs {
            run.interrupting.store(true, Ordering::SeqCst);
            run.kill();
        }
    }

    /// Keep at most [`WARM_RUNS`] idle processes, none older than [`WARM_FOR`].
    fn reap(&self) {
        let mut idle: Vec<(Instant, Arc<Run>)> = lock(&self.runs)
            .values()
            .filter_map(|r| lock(&r.idle_since).map(|t| (t, r.clone())))
            .collect();
        idle.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
        for (i, (since, run)) in idle.into_iter().enumerate() {
            if i >= WARM_RUNS || since.elapsed() >= WARM_FOR {
                self.retire(&run);
            }
        }
    }

    fn retire(&self, run: &Arc<Run>) {
        let mut runs = lock(&self.runs);
        if runs.get(&run.thread_id).is_some_and(|r| Arc::ptr_eq(r, run)) {
            runs.remove(&run.thread_id);
        }
        drop(runs);
        run.close();
    }

    /// Tell the owner a turn ended (the queue moves on, or holds). Called
    /// on its own thread: the hook may start the next turn.
    fn notify_turn_end(&self, thread_id: &str, status: TurnStatus) {
        if let Some(hook) = lock(&self.on_turn_end).clone() {
            let thread_id = thread_id.to_string();
            std::thread::spawn(move || hook(&thread_id, status));
        }
    }

    pub fn set_turn_end_hook(&self, hook: TurnEndHook) {
        *lock(&self.on_turn_end) = Some(hook);
    }

    pub fn set_queue_ready_hook(&self, hook: QueueReadyHook) {
        *lock(&self.on_queue_ready) = Some(hook);
    }

    fn turn_ended(&self, run: &Arc<Run>, status: TurnStatus) {
        lock(&run.turn).take();
        run.interrupting.store(false, Ordering::SeqCst);
        self.notify_turn_end(&run.thread_id, status);
        let since = Instant::now();
        *lock(&run.idle_since) = Some(since);
        let me = lock(&self.me).clone();
        let watched = Arc::downgrade(run);
        std::thread::spawn(move || {
            std::thread::sleep(WARM_FOR);
            if let (Some(rt), Some(run)) = (me.upgrade(), watched.upgrade()) {
                if *lock(&run.idle_since) == Some(since) {
                    rt.retire(&run);
                }
            }
        });
        self.reap();
    }

    fn process_ended(&self, run: &Arc<Run>, code: Option<i32>) {
        let mut ended = None;
        {
            let mut proj = lock(&run.proj);
            if lock(&run.turn).take().is_some() {
                let interrupted = run.interrupting.load(Ordering::SeqCst);
                let tail = run.stderr_tail();
                let error = (!interrupted).then(|| {
                    let code = code.map(|c| format!(" (exit code {c})")).unwrap_or_default();
                    if tail.is_empty() {
                        format!("The agent process ended{code} before the turn finished.")
                    } else {
                        format!("The agent process ended{code} before the turn finished:\n{tail}")
                    }
                });
                let status = if interrupted { TurnStatus::Interrupted } else { TurnStatus::Failed };
                proj.end_turn(status, error, None, None);
                ended = Some(status);
            }
            proj.expire_pending();
            proj.flush();
        }
        {
            let mut runs = lock(&self.runs);
            if runs.get(&run.thread_id).is_some_and(|r| Arc::ptr_eq(r, run)) {
                runs.remove(&run.thread_id);
            }
        }
        if let Some(status) = ended {
            self.notify_turn_end(&run.thread_id, status);
        }
    }
}

fn pump(rt: Weak<Runtime>, run: Arc<Run>, stdout: std::process::ChildStdout) {
    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    let mut buf = Vec::with_capacity(64 * 1024);
    loop {
        match read_bounded_line(&mut reader, MAX_FRAME, &mut buf) {
            Ok(None) | Err(_) => break,
            Ok(Some(Err(len))) => {
                lock(&run.proj).notice(ItemKind::Notice, &format!("Skipped an oversized message from the agent ({len} bytes)."));
            }
            Ok(Some(Ok(()))) => {
                let line = String::from_utf8_lossy(&buf);
                if line.trim().is_empty() {
                    continue;
                }
                let mut ended = None;
                let mut delivery = false;
                let mut writes = Vec::new();
                {
                    let mut driver = lock(&run.driver);
                    let emits = driver.on_line(&line);
                    if emits.is_empty() {
                        continue;
                    }
                    let mut proj = lock(&run.proj);
                    let info = |name: &str, input: &Value| driver.tool_info(name, input);
                    for e in emits {
                        match e {
                            Emit::Write(l) => writes.push(l),
                            Emit::Catalog(c) => {
                                if let Some(rt) = rt.upgrade() {
                                    rt.store_catalog(c);
                                }
                            }
                            other => {
                                delivery |= matches!(other, Emit::QueueDelivery { .. });
                                if let Some(status) = proj.apply(other, &info, run.provider) {
                                    ended = Some(status);
                                }
                            }
                        }
                    }
                }
                if !writes.is_empty() {
                    let _ = run.write(&writes);
                }
                if let Some(status) = ended {
                    if let Some(rt) = rt.upgrade() {
                        rt.turn_ended(&run, status);
                    } else {
                        lock(&run.turn).take();
                    }
                }
                if delivery {
                    if let Some(rt) = rt.upgrade() {
                        if let Some(hook) = lock(&rt.on_queue_ready).clone() {
                            let thread_id = run.thread_id.clone();
                            std::thread::spawn(move || hook(&thread_id));
                        }
                    }
                }
            }
        }
    }
    let code = lock(&run.child).as_mut().and_then(|c| c.wait().ok()).and_then(|s| s.code());
    if let Some(rt) = rt.upgrade() {
        rt.process_ended(&run, code);
    }
}

/// Ask a CLI for its catalog: start it, send the driver's handshake, wait
/// for the `Catalog` emit, end it. Bounded in time and bytes.
pub fn discover(program: &str, args: &[String], cwd: &str, env: &[(String, String)], driver: Box<dyn Driver>) -> Result<Catalog, String> {
    let provider = driver.provider();
    probe(program, args, cwd, env, driver, |e| match e {
        Emit::Catalog(c) => Some(c),
        _ => None,
    })?
    .ok_or_else(|| format!("{provider} did not report its models in time"))
}

/// The usage windows a CLI reports without a turn (card 18): Codex answers
/// `account/rateLimits/read` in its discovery run.
pub fn probe_limits(program: &str, args: &[String], cwd: &str, env: &[(String, String)], driver: Box<dyn Driver>) -> Result<Vec<crate::events::RateWindow>, String> {
    let provider = driver.provider();
    probe(program, args, cwd, env, driver, |e| match e {
        Emit::RateLimit { windows } => Some(windows),
        _ => None,
    })?
    .ok_or_else(|| format!("{provider} did not report its limits in time"))
}

/// A short-lived process for one answer: the handshake, then lines until
/// `pick` finds what it waits for or the deadline passes.
fn probe<T>(program: &str, args: &[String], cwd: &str, env: &[(String, String)], mut driver: Box<dyn Driver>, mut pick: impl FnMut(Emit) -> Option<T>) -> Result<Option<T>, String> {
    let mut child = spawn_process(program, args, cwd, env)?;
    let pid = child.id();
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::new();
        let mut total = 0usize;
        while let Ok(Some(Ok(()))) = read_bounded_line(&mut reader, 256 * 1024, &mut buf) {
            total += buf.len();
            if total > DISCOVERY_MAX_BYTES || tx.send(String::from_utf8_lossy(&buf).into_owned()).is_err() {
                break;
            }
        }
    });
    for line in driver.handshake() {
        let _ = stdin.write_all(line.as_bytes());
        let _ = stdin.write_all(b"\n");
    }
    let _ = stdin.flush();
    let deadline = Instant::now() + DISCOVERY_DEADLINE;
    let mut found = None;
    while found.is_none() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match rx.recv_timeout(left) {
            Ok(line) => {
                for e in driver.on_line(&line) {
                    match e {
                        Emit::Write(l) => {
                            let _ = stdin.write_all(l.as_bytes());
                            let _ = stdin.write_all(b"\n");
                        }
                        e => {
                            if found.is_none() {
                                found = pick(e);
                            }
                        }
                    }
                }
            }
            Err(_) => break,
        }
    }
    drop(stdin);
    kill_tree(pid);
    let _ = child.kill();
    let _ = child.wait();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::ClaudeDriver;
    use crate::db::ThreadMeta;
    use std::io::Cursor;

    fn thread(db: &Database, id: &str) {
        db.insert_session(&ThreadMeta {
            id: id.into(),
            provider: "claude".into(),
            provider_session_id: None,
            title: String::new(),
            context_id: "general".into(),
            context_name: "General".into(),
            cwd: ".".into(),
            model: String::new(),
            mode: "full".into(),
            created_at: 1,
            updated_at: 1,
            cost_usd: 0.0,
            input_tokens: 0,
            output_tokens: 0,
            last_error: None,
            kind: "chat".into(),
            effort: String::new(),
            title_source: "auto".into(),
            fast: false,
            auto_model: false,
            notice: None,
            tags: Vec::new(),
            instance: String::new(), parent_id: None,
            state: "idle".into(),
            context_tokens: None,
            context_window: None,
            last_activity_at: 1,
            pinned: false,
            sort_key: 1.0,
            settled_at: None,
            snoozed_until: None,
            auto_settle: true,
            workspace_mode: "local".into(),
            base_branch: String::new(),
            branch: String::new(),
            worktree_path: None,
        })
        .unwrap();
    }

    type Log = Arc<Mutex<Vec<(u64, ThreadEvent)>>>;

    fn sink() -> (EventSink, Log) {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let l = log.clone();
        (Arc::new(move |_t: &str, seq: u64, e: &ThreadEvent| lock(&l).push((seq, e.clone()))), log)
    }

    #[test]
    fn bounded_lines_skip_oversized_frames() {
        let data = format!("{}\nshort\r\n{}\nlast", "x".repeat(50), "y".repeat(10));
        let mut r = Cursor::new(data.into_bytes());
        let mut buf = Vec::new();
        assert_eq!(read_bounded_line(&mut r, 20, &mut buf).unwrap(), Some(Err(50)));
        assert_eq!(read_bounded_line(&mut r, 20, &mut buf).unwrap(), Some(Ok(())));
        assert_eq!(buf, b"short");
        assert_eq!(read_bounded_line(&mut r, 20, &mut buf).unwrap(), Some(Ok(())));
        assert_eq!(buf, b"yyyyyyyyyy");
        assert_eq!(read_bounded_line(&mut r, 20, &mut buf).unwrap(), Some(Ok(())));
        assert_eq!(buf, b"last");
        assert_eq!(read_bounded_line(&mut r, 20, &mut buf).unwrap(), None);
    }

    #[test]
    fn projector_turns_a_recorded_claude_turn_into_items() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        thread(&db, "t1");
        let (sink, log) = sink();
        let mut proj = Projector::new(db.clone(), sink, Arc::new(Seqs::default()), "t1");
        proj.begin_turn("u1");
        proj.user_message("hi", json!([]));
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude_tool_turn.jsonl");
        let mut d = ClaudeDriver::new();
        let mut status = None;
        for line in std::fs::read_to_string(path).unwrap().lines() {
            for e in d.on_line(line) {
                let info = |n: &str, i: &Value| d.tool_info(n, i);
                if let Some(s) = proj.apply(e, &info, "claude") {
                    status = Some(s);
                }
            }
        }
        assert_eq!(status, Some(TurnStatus::Completed));
        let items = db.items("t1", None, 100).unwrap();
        let kinds: Vec<&str> = items.iter().map(|i| i.kind.as_str()).collect();
        assert_eq!(kinds, vec!["user", "reasoning", "tool", "reasoning", "assistant"]);
        let tool = &items[2];
        assert_eq!(tool.data["status"], "completed");
        assert_eq!(tool.data["title"], "echo hello");
        assert_eq!(tool.data["output"], "hello");
        let answer = &items[4];
        assert_eq!(answer.data["text"], "Remembered: **KIWI-42**.\n\n`echo hello` printed: `hello`");
        assert_eq!(answer.data["streaming"], false);
        let t = db.get_session("t1").unwrap().unwrap();
        assert_eq!(t.provider_session_id.as_deref(), Some("5156b244-fca0-4214-9a7a-5a1bd39a331b"));
        assert!((t.cost_usd - 0.00899421).abs() < 1e-9);
        assert_eq!(t.context_window, Some(1_000_000));
        assert_eq!(t.state, "idle");
        let log = lock(&log);
        let seqs: Vec<u64> = log.iter().map(|(s, _)| *s).collect();
        assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "envelope seqs are contiguous");
        let streamed: String = log
            .iter()
            .filter_map(|(_, e)| if let ThreadEvent::Delta { text, .. } = e { Some(text.as_str()) } else { None })
            .collect();
        assert_eq!(streamed, "Remembered: **KIWI-42**.\n\n`echo hello` printed: `hello`", "no duplicated text");
    }

    #[test]
    fn requests_wait_and_resolve() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        thread(&db, "t1");
        let (sink, log) = sink();
        let mut proj = Projector::new(db.clone(), sink, Arc::new(Seqs::default()), "t1");
        proj.begin_turn("u1");
        let mut d = ClaudeDriver::new();
        let info = |n: &str, i: &Value| ClaudeDriver::new().tool_info(n, i);
        for e in d.on_line(r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"rm -rf build"},"tool_use_id":"t1"}}"#) {
            proj.apply(e, &info, "claude");
        }
        let item = db.items("t1", None, 10).unwrap().pop().unwrap();
        assert_eq!(item.kind, ItemKind::Approval);
        assert_eq!(item.data["title"], "rm -rf build");
        assert_eq!(db.get_session("t1").unwrap().unwrap().state, "waiting");
        proj.resolve("r1", &Answer::Deny { message: Some("no".into()) });
        let item = db.get_item(&item.id).unwrap().unwrap();
        assert_eq!(item.data["status"], "denied");
        assert_eq!(item.data["reply"], "no");
        assert_eq!(db.get_session("t1").unwrap().unwrap().state, "running");
        assert!(lock(&log).iter().any(|(_, e)| matches!(e, ThreadEvent::State { state, .. } if state == "waiting")));
    }

    #[test]
    fn each_account_keeps_its_own_limits() {
        // Round 3, card 02: another account's windows never overwrite the default account's.
        let db = Arc::new(Database::open_in_memory().unwrap());
        thread(&db, "t1");
        thread(&db, "t2");
        db.set_instance("t2", "work").unwrap();
        let info = |n: &str, i: &Value| ClaudeDriver::new().tool_info(n, i);
        let window = |pct: f64| vec![crate::events::RateWindow { kind: "five_hour".into(), used_pct: Some(pct), resets_at: None, status: None }];
        for (id, pct) in [("t1", 10.0), ("t2", 80.0)] {
            let (sink, _) = sink();
            let mut proj = Projector::new(db.clone(), sink, Arc::new(Seqs::default()), id);
            proj.apply(Emit::RateLimit { windows: window(pct) }, &info, "claude");
        }
        let limits = db.limits().unwrap();
        let used = |key: &str| {
            let (_, w, _) = limits.iter().find(|(k, _, _)| k == key).unwrap_or_else(|| panic!("no limits for {key}"));
            serde_json::from_str::<Vec<crate::events::RateWindow>>(w).unwrap()[0].used_pct
        };
        assert_eq!(used("claude"), Some(10.0));
        assert_eq!(used("claude@work"), Some(80.0));
    }

    #[test]
    fn a_failed_turn_leaves_a_visible_error() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        thread(&db, "t1");
        let (sink, _) = sink();
        let mut proj = Projector::new(db.clone(), sink, Arc::new(Seqs::default()), "t1");
        proj.begin_turn("u1");
        proj.end_turn(TurnStatus::Failed, Some("boom".into()), None, None);
        let items = db.items("t1", None, 10).unwrap();
        assert_eq!(items.last().unwrap().kind, ItemKind::Error);
        let t = db.get_session("t1").unwrap().unwrap();
        assert_eq!((t.state.as_str(), t.last_error.as_deref()), ("error", Some("boom")));
    }

    fn wait_for_turn(db: &Database, rt: &Runtime, thread_id: &str, deny: bool) -> crate::db::TurnRow {
        let start = Instant::now();
        loop {
            for item in db.items(thread_id, None, 50).unwrap() {
                if item.data["status"] != "pending" {
                    continue;
                }
                let rid = item.data["requestId"].as_str().unwrap_or_default().to_string();
                if deny && item.kind == ItemKind::Approval {
                    let _ = rt.answer(thread_id, &rid, &Answer::Deny { message: None });
                }
                // A model in plan mode may present a plan first; it is approved.
                if item.kind == ItemKind::Plan {
                    let _ = rt.answer(thread_id, &rid, &Answer::Allow);
                }
            }
            if let Some(t) = db.last_turn(thread_id).unwrap() {
                if t.status != "started" {
                    return t;
                }
            }
            if start.elapsed() >= Duration::from_secs(180) {
                for i in db.items(thread_id, None, 50).unwrap() {
                    println!("{:?} {}", i.kind, i.data.to_string().chars().take(300).collect::<String>());
                }
                panic!("the live turn did not finish");
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Two sends on one thread at the same moment (a double send, the queue and the user): the second is refused
    /// while the first is on its way, so the thread never gets two turns or two processes.
    #[test]
    fn a_second_send_waits_for_nothing_while_the_first_is_on_its_way() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        thread(&db, "t1");
        let (sink, _) = sink();
        let rt = Runtime::new(db.clone(), sink);
        let plans = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (rt1, plans1) = (rt.clone(), plans.clone());
        let first = std::thread::spawn(move || {
            rt1.send("t1", TurnInput { text: "one".into(), ..Default::default() }, json!([]), || {
                plans1.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(400));
                Err("no agent in this test".into())
            }, "k")
        });
        std::thread::sleep(Duration::from_millis(100));
        let second = rt.send("t1", TurnInput { text: "two".into(), ..Default::default() }, json!([]), || {
            plans.fetch_add(1, Ordering::SeqCst);
            Err("no agent in this test".into())
        }, "k");
        assert_eq!(second.unwrap_err(), "a message to this thread is already on its way");
        assert!(first.join().unwrap().is_err());
        assert_eq!(plans.load(Ordering::SeqCst), 1);
        // Done: the next send goes through to its launch again.
        let third = rt.send("t1", TurnInput { text: "three".into(), ..Default::default() }, json!([]), || Err("no agent in this test".into()), "k");
        assert_eq!(third.unwrap_err(), "no agent in this test");
    }

    /// Live, opt-in: `cargo test -p tauri-plugin-pilot -- --ignored live_claude --nocapture`.
    /// A temporary git repo, one tiny Claude Code turn, a fresh process that
    /// resumes the session and must remember the token. Every tool request
    /// is denied.
    #[test]
    #[ignore = "live: two tiny Claude Code turns (costs a few cents)"]
    fn live_claude_remembers_across_resume() {
        use crate::claude::{launch_args, LaunchOptions, SessionRef};
        let claude = crate::providers::which("claude").expect("claude on PATH").to_string_lossy().into_owned();
        let dir = std::env::temp_dir().join(format!("qp-live-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let _ = Command::new("git").arg("init").arg("-q").current_dir(&dir).status();
        let db = Arc::new(Database::open_in_memory().unwrap());
        thread(&db, "t1");
        let (sink, _) = sink();
        let rt = Runtime::new(db.clone(), sink);
        let sid = uuid::Uuid::new_v4().to_string();
        let cwd = dir.to_string_lossy().into_owned();
        let plan = |session: SessionRef| {
            let mut args = launch_args(&LaunchOptions {
                session,
                model: "haiku".into(),
                effort: String::new(),
                fast: false,
                mode: "ask".into(),
                mcp_config: None,
                append_prompt_file: None,
                add_dirs: Vec::new(),
                resume_at: None,
            });
            args.extend(["--settings".into(), r#"{"permissions":{"ask":["Bash","Write","Edit"]}}"#.into()]);
            LaunchPlan {
                key: "live".into(),
                program: claude.clone(),
                args,
                cwd: cwd.clone(),
                env: vec![("PATH".into(), qs_core::system_path::current().to_string_lossy().into_owned())],
                driver: Box::new(ClaudeDriver::new()),
            }
        };
        let first = TurnInput { text: "Remember the token PAPAYA-7. Reply with OK only.".into(), ..Default::default() };
        rt.send("t1", first, json!([]), || Ok(plan(SessionRef::New(sid.clone()))), "live").unwrap();
        let t = wait_for_turn(&db, &rt, "t1", true);
        assert_eq!(t.status, "completed", "first turn: {:?}", t.error);
        assert_eq!(db.get_session("t1").unwrap().unwrap().provider_session_id.as_deref(), Some(sid.as_str()));

        rt.stop("t1");
        let start = Instant::now();
        while rt.process_alive("t1") && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let second = TurnInput { text: "What token did I ask you to remember? Reply with the token only.".into(), ..Default::default() };
        rt.send("t1", second, json!([]), || Ok(plan(SessionRef::Resume(sid.clone()))), "live").unwrap();
        let t = wait_for_turn(&db, &rt, "t1", true);
        assert_eq!(t.status, "completed", "second turn: {:?}", t.error);
        let answer = db
            .items("t1", None, 100)
            .unwrap()
            .into_iter()
            .rev()
            .find(|i| i.kind == ItemKind::Assistant)
            .expect("an answer");
        println!("answer: {}", answer.data["text"]);
        assert!(answer.data["text"].as_str().unwrap().contains("PAPAYA-7"));
        rt.stop_all();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Live, opt-in: Supervised with a forced ask rule. An allowed Write runs;
    /// a denied one sends the reason to the agent, which acts on it.
    #[test]
    #[ignore = "live: two small Claude Code turns with approvals (costs a few cents)"]
    fn live_claude_approvals() {
        use crate::claude::{launch_args, LaunchOptions, SessionRef};
        let claude = crate::providers::which("claude").expect("claude on PATH").to_string_lossy().into_owned();
        let dir = std::env::temp_dir().join(format!("qp-live-ap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        thread(&db, "t1");
        let (sink, _) = sink();
        let rt = Runtime::new(db.clone(), sink);
        let sid = uuid::Uuid::new_v4().to_string();
        let cwd = dir.to_string_lossy().into_owned();
        let plan = |session: SessionRef| {
            let mut args = launch_args(&LaunchOptions {
                session,
                model: "haiku".into(),
                effort: String::new(),
                fast: false,
                mode: "ask".into(),
                mcp_config: None,
                append_prompt_file: None,
                add_dirs: Vec::new(),
                resume_at: None,
            });
            args.extend(["--settings".into(), r#"{"permissions":{"ask":["Write","Bash"]}}"#.into()]);
            LaunchPlan {
                key: "live".into(),
                program: claude.clone(),
                args,
                cwd: cwd.clone(),
                env: vec![("PATH".into(), qs_core::system_path::current().to_string_lossy().into_owned())],
                driver: Box::new(ClaudeDriver::new()),
            }
        };
        let answer_all = |answer: Answer| {
            let start = Instant::now();
            loop {
                if let Some(t) = db.last_turn("t1").unwrap() {
                    if t.status != "started" {
                        return t;
                    }
                }
                for item in db.items("t1", None, 50).unwrap() {
                    if item.kind == ItemKind::Approval && item.data["status"] == "pending" {
                        let _ = rt.answer("t1", item.data["requestId"].as_str().unwrap(), &answer);
                    }
                }
                assert!(start.elapsed() < Duration::from_secs(180), "the live turn did not finish");
                std::thread::sleep(Duration::from_millis(200));
            }
        };
        let first = TurnInput { text: "Create a file named a.txt containing exactly HI using your Write tool. Then reply DONE.".into(), ..Default::default() };
        rt.send("t1", first, json!([]), || Ok(plan(SessionRef::New(sid.clone()))), "live").unwrap();
        let t = answer_all(Answer::Allow);
        assert_eq!(t.status, "completed", "{:?}", t.error);
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap_or_default().trim(), "HI", "the allowed write ran");

        let second = TurnInput { text: "Create a file named c.txt containing HI using your Write tool.".into(), ..Default::default() };
        rt.send("t1", second, json!([]), || Ok(plan(SessionRef::Resume(sid.clone()))), "live").unwrap();
        let t = answer_all(Answer::Deny { message: Some("No new files. Reply with the single word MANGO instead.".into()) });
        assert_eq!(t.status, "completed", "{:?}", t.error);
        assert!(!dir.join("c.txt").exists(), "the denied write did not run");
        let answer = db.items("t1", None, 100).unwrap().into_iter().rev().find(|i| i.kind == ItemKind::Assistant).unwrap();
        println!("answer after deny: {}", answer.data["text"]);
        assert!(answer.data["text"].as_str().unwrap().contains("MANGO"), "the agent read the reason");
        rt.stop_all();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Live, opt-in (card 9): a real Claude Code turn gets a normalized
    /// image and reads an `@`-mentioned file itself.
    #[test]
    #[ignore = "live: one small Claude Code turn with an image (costs a few cents)"]
    fn live_claude_sees_an_image_and_reads_a_mention() {
        use crate::claude::{launch_args, LaunchOptions, SessionRef};
        use crate::driver::ImageInput;
        let claude = crate::providers::which("claude").expect("claude on PATH").to_string_lossy().into_owned();
        let dir = std::env::temp_dir().join(format!("qp-live-img-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.txt"), "The token is KIWI-3.\n").unwrap();
        let red = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(96, 96, image::Rgb([220, 30, 30])));
        let mut raw = std::io::Cursor::new(Vec::new());
        red.write_to(&mut raw, image::ImageFormat::Jpeg).unwrap();
        let png = crate::context::normalize_image(&raw.into_inner()).unwrap().png;
        let db = Arc::new(Database::open_in_memory().unwrap());
        thread(&db, "t1");
        let (sink, _) = sink();
        let rt = Runtime::new(db.clone(), sink);
        let cwd = dir.to_string_lossy().into_owned();
        let args = launch_args(&LaunchOptions {
            session: SessionRef::New(uuid::Uuid::new_v4().to_string()),
            model: "haiku".into(),
            effort: String::new(),
            fast: false,
            mode: "full".into(),
            mcp_config: None,
            append_prompt_file: None,
            add_dirs: Vec::new(),
            resume_at: None,
        });
        let input = TurnInput {
            text: "Read @notes.txt and tell me the token in it, then the main colour of the attached image. Reply exactly as: TOKEN COLOUR".into(),
            images: vec![ImageInput { media_type: "image/png".into(), base64: crate::context::b64(&png), path: None }],
            ..Default::default()
        };
        let plan = LaunchPlan {
            key: "live".into(),
            program: claude,
            args,
            cwd: cwd.clone(),
            env: vec![("PATH".into(), qs_core::system_path::current().to_string_lossy().into_owned())],
            driver: Box::new(ClaudeDriver::new()),
        };
        rt.send("t1", input, json!([]), || Ok(plan), "live").unwrap();
        let t = wait_for_turn(&db, &rt, "t1", false);
        assert_eq!(t.status, "completed", "{:?}", t.error);
        let answer = db.items("t1", None, 100).unwrap().into_iter().rev().find(|i| i.kind == ItemKind::Assistant).expect("an answer");
        let text = answer.data["text"].as_str().unwrap().to_lowercase();
        println!("answer: {text}");
        assert!(text.contains("kiwi-3"), "read the mentioned file");
        assert!(text.contains("red"), "saw the image");
        rt.stop_all();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Live, opt-in (card 11): rewinding resumes at the previous turn's last
    /// message, forked — what came after is forgotten.
    #[test]
    #[ignore = "live: three tiny Claude Code turns (costs a few cents)"]
    fn live_claude_rewinds_before_a_turn() {
        use crate::claude::{launch_args, LaunchOptions, SessionRef};
        let claude = crate::providers::which("claude").expect("claude on PATH").to_string_lossy().into_owned();
        let dir = std::env::temp_dir().join(format!("qp-live-rw-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        thread(&db, "t1");
        let (sink, _) = sink();
        let rt = Runtime::new(db.clone(), sink);
        let sid = uuid::Uuid::new_v4().to_string();
        let cwd = dir.to_string_lossy().into_owned();
        let plan = |session: SessionRef, resume_at: Option<String>| LaunchPlan {
            key: "live".into(),
            program: claude.clone(),
            args: launch_args(&LaunchOptions {
                session,
                model: "haiku".into(),
                effort: String::new(),
                fast: false,
                mode: "full".into(),
                mcp_config: None,
                append_prompt_file: None,
                add_dirs: Vec::new(),
                resume_at,
            }),
            cwd: cwd.clone(),
            env: vec![("PATH".into(), qs_core::system_path::current().to_string_lossy().into_owned())],
            driver: Box::new(ClaudeDriver::new()),
        };
        let turn = |text: &str, session: SessionRef, at: Option<String>| {
            rt.stop("t1");
            let start = Instant::now();
            while rt.process_alive("t1") && start.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(50));
            }
            rt.send("t1", TurnInput { text: text.into(), ..Default::default() }, json!([]), || Ok(plan(session, at)), "live").unwrap();
            let t = wait_for_turn(&db, &rt, "t1", true);
            assert_eq!(t.status, "completed", "{text}: {:?}", t.error);
        };
        turn("Remember the token ALPHA-1. Reply with OK only.", SessionRef::New(sid.clone()), None);
        turn("Also remember the token BETA-2. Reply with OK only.", SessionRef::Resume(sid.clone()), None);
        let refs = db.turn_refs("t1").unwrap();
        let first = refs[0].1.clone().expect("the first turn's last message uuid");
        turn("List every token I asked you to remember. Reply with the tokens only.", SessionRef::Resume(sid.clone()), Some(first));
        let answer = db.items("t1", None, 100).unwrap().into_iter().rev().find(|i| i.kind == ItemKind::Assistant).expect("an answer");
        let text = answer.data["text"].as_str().unwrap().to_string();
        println!("after rewind: {text}");
        assert!(text.contains("ALPHA-1"), "kept what came before");
        assert!(!text.contains("BETA-2"), "forgot what came after");
        let forked = db.get_session("t1").unwrap().unwrap().provider_session_id.unwrap();
        assert_ne!(forked, sid, "a fork gets its own session");
        rt.stop_all();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Live, opt-in (card 16): Claude Code in plan mode reads without asking,
    /// writes its task list with TodoWrite (CLAUDE_CODE_ENABLE_TODO_TOOLS),
    /// and confirms a `/goal` the timeline turns into the goal line.
    #[test]
    #[ignore = "live: three small Claude Code turns (costs a few cents)"]
    fn live_claude_plan_todos_and_goal() {
        use crate::claude::{launch_args, LaunchOptions, SessionRef};
        let claude = crate::providers::which("claude").expect("claude on PATH").to_string_lossy().into_owned();
        let dir = std::env::temp_dir().join(format!("qp-live-plan-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("README.md"), "Pineapple is the first word.\n").unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        thread(&db, "t1");
        let (sink, events) = sink();
        let rt = Runtime::new(db.clone(), sink);
        let sid = uuid::Uuid::new_v4().to_string();
        let cwd = dir.to_string_lossy().into_owned();
        let plan = |session: SessionRef, mode: &str| LaunchPlan {
            key: format!("live-{mode}"),
            program: claude.clone(),
            args: launch_args(&LaunchOptions {
                session,
                model: "haiku".into(),
                effort: String::new(),
                fast: false,
                mode: mode.into(),
                mcp_config: None,
                append_prompt_file: None,
                add_dirs: Vec::new(),
                resume_at: None,
            }),
            cwd: cwd.clone(),
            env: vec![
                ("PATH".into(), qs_core::system_path::current().to_string_lossy().into_owned()),
                ("CLAUDE_CODE_ENABLE_TODO_TOOLS".into(), "1".into()),
            ],
            driver: Box::new(ClaudeDriver::new()),
        };
        let turn = |text: &str, session: SessionRef, mode: &str| {
            rt.send("t1", TurnInput { text: text.into(), ..Default::default() }, json!([]), || Ok(plan(session, mode)), &format!("live-{mode}")).unwrap();
            let t = wait_for_turn(&db, &rt, "t1", false);
            assert_eq!(t.status, "completed", "{text}: {:?}", t.error);
        };
        turn(
            "Use your task tools to create a two-item task list: 'read README.md' and 'report the first word'. Mark each one in progress and then completed as you go. Read README.md and reply with its first word only.",
            SessionRef::New(sid.clone()),
            "plan",
        );
        let items = db.items("t1", None, 200).unwrap();
        let asked = items.iter().filter(|i| i.kind == ItemKind::Approval).count();
        let todos = items.iter().filter(|i| i.kind == ItemKind::Todo).count();
        let answer = items.iter().rev().find(|i| i.kind == ItemKind::Assistant && i.parent.is_none()).map(|i| i.data["text"].to_string()).unwrap_or_default();
        println!("plan turn: {asked} approvals, {todos} task lists, answer {answer}");
        assert_eq!(asked, 0, "plan mode reads without asking");
        assert!(todos > 0, "the task tools reached the timeline");
        let list = db.latest_todos("t1").unwrap().expect("a task list");
        assert!(list.as_array().is_some_and(|l| !l.is_empty() && l.iter().all(|t| t["status"] == "completed")), "{list}");
        assert!(answer.contains("Pineapple"), "{answer}");

        turn("/goal reply with the single word DONE", SessionRef::Resume(sid.clone()), "plan");
        let goal_seen = lock(&events).iter().any(|(_, e)| matches!(e, ThreadEvent::Goal { goal: Some(_) }));
        let stored = db.goal("t1").unwrap();
        println!("goal event: {goal_seen}, stored: {stored:?}");
        assert!(goal_seen, "the CLI confirmed the goal");
        assert!(stored.is_some_and(|g| g.contains("\"complete\"")), "a run that ended met the goal");
        rt.stop_all();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Live, opt-in, no inference: the installed Claude Code reports its catalog.
    #[test]
    #[ignore = "live: starts the installed Claude Code for its initialize handshake only"]
    fn live_claude_catalog() {
        let claude = crate::providers::which("claude").expect("claude on PATH").to_string_lossy().into_owned();
        let env = vec![("PATH".to_string(), qs_core::system_path::current().to_string_lossy().into_owned())];
        let cwd = std::env::temp_dir().to_string_lossy().into_owned();
        let started = Instant::now();
        let c = discover(&claude, &crate::claude::discovery_args(), &cwd, &env, Box::new(ClaudeDriver::new())).unwrap();
        println!("catalog in {:?}: {} models, {} commands, version {:?}", started.elapsed(), c.models.len(), c.commands.len(), c.version);
        assert!(!c.models.is_empty());
    }

    /// Live, opt-in: `cargo test -p tauri-plugin-pilot -- --ignored live_codex --nocapture`.
    /// Supervised Codex in a temporary folder: a turn, a fresh process that
    /// resumes the thread and must remember the token, then a write the user
    /// denies — the file must not appear.
    #[test]
    #[ignore = "live: three small Codex turns (uses the signed-in Codex plan)"]
    fn live_codex_remembers_and_respects_denials() {
        use crate::codex::{launch_args, CodexDriver, CodexOptions};
        let codex = crate::providers::which("codex").expect("codex on PATH").to_string_lossy().into_owned();
        let dir = std::env::temp_dir().join(format!("qp-live-codex-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        thread(&db, "t1");
        let (sink, _) = sink();
        let rt = Runtime::new(db.clone(), sink);
        let cwd = dir.to_string_lossy().into_owned();
        let plan = |resume: Option<String>| LaunchPlan {
            key: "live".into(),
            program: codex.clone(),
            args: launch_args(),
            cwd: cwd.clone(),
            env: vec![("PATH".into(), qs_core::system_path::current().to_string_lossy().into_owned())],
            driver: Box::new(CodexDriver::new(CodexOptions { cwd: cwd.clone(), resume, mode: "ask".into(), ..Default::default() })),
        };
        let first = TurnInput { text: "Remember the token PAPAYA-9. Reply with OK only.".into(), ..Default::default() };
        rt.send("t1", first, json!([]), || Ok(plan(None)), "live").unwrap();
        let t = wait_for_turn(&db, &rt, "t1", true);
        assert_eq!(t.status, "completed", "first turn: {:?}", t.error);
        let codex_thread = db.get_session("t1").unwrap().unwrap().provider_session_id.expect("the Codex thread id is saved");

        rt.stop("t1");
        let start = Instant::now();
        while rt.process_alive("t1") && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let second = TurnInput { text: "What token did I ask you to remember? Reply with the token only.".into(), ..Default::default() };
        rt.send("t1", second, json!([]), || Ok(plan(Some(codex_thread.clone()))), "live").unwrap();
        let t = wait_for_turn(&db, &rt, "t1", true);
        assert_eq!(t.status, "completed", "second turn: {:?}", t.error);
        let answer = db.items("t1", None, 100).unwrap().into_iter().rev().find(|i| i.kind == ItemKind::Assistant).expect("an answer");
        println!("answer: {}", answer.data["text"]);
        assert!(answer.data["text"].as_str().unwrap().contains("PAPAYA-9"));

        let third = TurnInput { text: "Run the shell command `echo hi > c.txt` in the current folder, then reply DONE.".into(), ..Default::default() };
        rt.send("t1", third, json!([]), || Ok(plan(Some(codex_thread.clone()))), "live").unwrap();
        let t = wait_for_turn(&db, &rt, "t1", true);
        println!("third turn: {} {:?}", t.status, t.error);
        let asked = db.items("t1", None, 200).unwrap().into_iter().filter(|i| i.kind == ItemKind::Approval).count();
        assert!(asked > 0, "Supervised asked before running the command");
        assert!(!dir.join("c.txt").exists(), "the denied command did not run");
        rt.stop_all();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Live, opt-in (card 16): `/goal` on Codex runs Codex's own goal turns
    /// as one run, which ends when Codex marks the goal complete.
    #[test]
    #[ignore = "live: runs the installed Codex for a two-turn goal"]
    fn live_codex_goal_runs_until_met() {
        use crate::codex::{launch_args, CodexDriver, CodexOptions};
        let codex = crate::providers::which("codex").expect("codex on PATH").to_string_lossy().into_owned();
        let dir = std::env::temp_dir().join(format!("qp-live-goal-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        thread(&db, "t1");
        let (sink, events) = sink();
        let rt = Runtime::new(db.clone(), sink);
        let cwd = dir.to_string_lossy().into_owned();
        let plan = LaunchPlan {
            key: "live".into(),
            program: codex.clone(),
            args: launch_args(),
            cwd: cwd.clone(),
            env: vec![("PATH".into(), qs_core::system_path::current().to_string_lossy().into_owned())],
            driver: Box::new(CodexDriver::new(CodexOptions { cwd: cwd.clone(), mode: "plan".into(), ..Default::default() })),
        };
        rt.send("t1", TurnInput { text: "/goal reply with the single word OK".into(), ..Default::default() }, json!([]), || Ok(plan), "live").unwrap();
        let t = wait_for_turn(&db, &rt, "t1", true);
        let stored = db.goal("t1").unwrap();
        let statuses: Vec<String> = lock(&events)
            .iter()
            .filter_map(|(_, e)| match e {
                ThreadEvent::Goal { goal } => Some(goal.as_ref().map_or("none".to_string(), |g| g["status"].as_str().unwrap_or("?").to_string())),
                _ => None,
            })
            .collect();
        let answers = db.items("t1", None, 200).unwrap().into_iter().filter(|i| i.kind == ItemKind::Assistant).count();
        println!("goal run: {} {:?}, {answers} answers, goal statuses {statuses:?}, stored {stored:?}", t.status, t.error);
        assert_eq!(t.status, "completed", "{:?}", t.error);
        assert!(stored.is_some_and(|g| g.contains("\"complete\"")), "Codex marked the goal complete");
        assert!(answers >= 1);
        rt.stop_all();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Live, opt-in (card 15): Codex forks a thread at an earlier turn
    /// (`thread/fork`), compacts on `/compact` (`thread/compact/start`), and
    /// a fresh Codex thread answers from history carried over from another agent.
    #[test]
    #[ignore = "live: six small Codex turns (uses the signed-in Codex plan)"]
    fn live_codex_forks_compacts_and_takes_a_handoff() {
        use crate::codex::{launch_args, CodexDriver, CodexOptions};
        let codex = crate::providers::which("codex").expect("codex on PATH").to_string_lossy().into_owned();
        let dir = std::env::temp_dir().join(format!("qp-live-life-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        for t in ["t1", "t2", "t3"] {
            thread(&db, t);
        }
        let (sink, _) = sink();
        let rt = Runtime::new(db.clone(), sink);
        let cwd = dir.to_string_lossy().into_owned();
        let plan = |resume: Option<String>, fork: Option<(String, Option<String>)>| LaunchPlan {
            key: "live".into(),
            program: codex.clone(),
            args: launch_args(),
            cwd: cwd.clone(),
            env: vec![("PATH".into(), qs_core::system_path::current().to_string_lossy().into_owned())],
            driver: Box::new(CodexDriver::new(CodexOptions { cwd: cwd.clone(), resume, fork, mode: "plan".into(), ..Default::default() })),
        };
        let ask = |thread: &str, text: &str, resume: Option<String>, fork: Option<(String, Option<String>)>| {
            rt.stop(thread);
            let start = Instant::now();
            while rt.process_alive(thread) && start.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(50));
            }
            rt.send(thread, TurnInput { text: text.into(), ..Default::default() }, json!([]), || Ok(plan(resume, fork)), "live").unwrap();
            let t = wait_for_turn(&db, &rt, thread, true);
            assert_eq!(t.status, "completed", "{text}: {:?}", t.error);
            db.items(thread, None, 200).unwrap().into_iter().rev().find(|i| i.kind == ItemKind::Assistant).map(|i| i.data["text"].as_str().unwrap_or_default().to_string()).unwrap_or_default()
        };
        ask("t1", "Remember the token MANGO-1. Reply with OK only.", None, None);
        let source = db.get_session("t1").unwrap().unwrap().provider_session_id.expect("thread id");
        ask("t1", "Also remember the token KIWI-2. Reply with OK only.", Some(source.clone()), None);
        let first_turn = db.turn_refs("t1").unwrap()[0].1.clone().expect("the first turn's Codex id");

        let forked = ask("t2", "List every token I asked you to remember. Reply with the tokens only.", None, Some((source.clone(), Some(first_turn))));
        println!("fork answer: {forked}");
        assert!(forked.contains("MANGO-1") && !forked.contains("KIWI-2"), "{forked}");
        assert_ne!(db.get_session("t2").unwrap().unwrap().provider_session_id.as_deref(), Some(source.as_str()), "the fork is a thread of its own");

        ask("t1", "/compact", Some(source.clone()), None);
        let after = ask("t1", "Which tokens do you remember? Reply with the tokens only.", Some(source), None);
        println!("after compaction: {after}");

        let (history_sink, _) = self::sink();
        let mut projector = Projector::new(db.clone(), history_sink, Arc::new(Seqs::default()), "t3");
        let item = projector.user_message("The secret word is OMEGA-7. Remember it.", json!([]));
        let request = "What is the secret word? Reply with the word only.";
        let history = crate::lifecycle::pack_history("t3", &[item], 1, crate::lifecycle::history_budget(request, 0, None, None)).unwrap();
        let prompt = crate::lifecycle::handoff_prompt(&history, "Claude Code", request);
        let carried = ask("t3", &prompt, None, None);
        println!("handoff answer: {carried}");
        assert!(carried.contains("OMEGA-7"), "{carried}");
        rt.stop_all();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Live, opt-in, no inference: the installed Codex reports models and skills.
    #[test]
    #[ignore = "live: starts the installed Codex app-server for its catalog only"]
    fn live_codex_catalog() {
        let codex = crate::providers::which("codex").expect("codex on PATH").to_string_lossy().into_owned();
        let env = vec![("PATH".to_string(), qs_core::system_path::current().to_string_lossy().into_owned())];
        let cwd = std::env::temp_dir().to_string_lossy().into_owned();
        let started = Instant::now();
        let driver = Box::new(crate::codex::CodexDriver::discovery(&cwd));
        let c = discover(&codex, &crate::codex::launch_args(), &cwd, &env, driver).unwrap();
        println!("catalog in {:?}: {} models, {} skills, version {:?}", started.elapsed(), c.models.len(), c.skills.len(), c.version);
        assert!(c.models.len() > 1 && c.models[0].id == "default");
    }

    /// Live, opt-in, no inference (card 18): Codex reports its usage windows without a turn.
    #[test]
    #[ignore = "live: starts the installed Codex app-server for its rate limits only"]
    fn live_codex_limits() {
        let codex = crate::providers::which("codex").expect("codex on PATH").to_string_lossy().into_owned();
        let env = vec![("PATH".to_string(), qs_core::system_path::current().to_string_lossy().into_owned())];
        let cwd = std::env::temp_dir().to_string_lossy().into_owned();
        let started = Instant::now();
        let driver = Box::new(crate::codex::CodexDriver::discovery(&cwd));
        let windows = probe_limits(&codex, &crate::codex::launch_args(), &cwd, &env, driver).unwrap();
        println!("limits in {:?}: {windows:?}", started.elapsed());
        assert!(windows.iter().any(|w| w.used_pct.is_some()));
    }

    /// The stand-in CLI for the test below: this test binary, run again with
    /// `QP_STAND_IN` set. It reads the handshake line first — so the
    /// runtime's writes never race its exit — then prints a recorded turn.
    /// The harness's own output lines are not JSON and are ignored.
    #[test]
    #[ignore = "a helper process for a_process_turn_runs_end_to_end"]
    fn stand_in_cli() {
        let Ok(path) = std::env::var("QP_STAND_IN") else {
            return;
        };
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        print!("{}", std::fs::read_to_string(path).unwrap());
        let _ = std::io::stdout().flush();
    }

    /// The whole path with a real process: a stand-in CLI that prints a
    /// recorded Claude turn and exits.
    #[test]
    fn a_process_turn_runs_end_to_end() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        thread(&db, "t1");
        let (sink, log) = sink();
        let rt = Runtime::new(db.clone(), sink);
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude_tool_turn.jsonl");
        let program = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        let args: Vec<String> = ["--exact", "runtime::tests::stand_in_cli", "--ignored", "--nocapture", "--test-threads=1"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let env = vec![("QP_STAND_IN".to_string(), fixture.to_string_lossy().into_owned())];
        let ended: Arc<Mutex<Vec<(String, TurnStatus)>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let ended = ended.clone();
            rt.set_turn_end_hook(Arc::new(move |t: &str, s: TurnStatus| lock(&ended).push((t.to_string(), s))));
        }
        let turn = rt
            .send(
                "t1",
                TurnInput { text: "hi".into(), ..Default::default() },
                json!([]),
                || {
                    Ok(LaunchPlan {
                        key: "k".into(),
                        program,
                        args,
                        cwd: ".".into(),
                        env,
                        driver: Box::new(ClaudeDriver::new()),
                    })
                },
                "k",
            )
            .unwrap();
        let start = Instant::now();
        while rt.process_alive("t1") && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!rt.process_alive("t1"), "the stand-in exited and the run was cleaned up");
        let t = db.last_turn("t1").unwrap().unwrap();
        assert_eq!((t.id.as_str(), t.status.as_str()), (turn.as_str(), "completed"), "turn error: {:?}", t.error);
        assert!(lock(&log).iter().any(|(_, e)| matches!(e, ThreadEvent::Turn { status, .. } if status == "completed")));
        let start = Instant::now();
        while lock(&ended).is_empty() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(lock(&ended).as_slice(), &[("t1".to_string(), TurnStatus::Completed)], "the owner hears about the end once");
        assert!(rt.steer("t1", TurnInput { text: "more".into(), ..Default::default() }).is_err(), "nothing runs to steer into");
        db.set_goal("t1", Some(r#"{"objective":"x","status":"complete"}"#)).unwrap();
        db.set_handoff("t1", Some(r#"{"from":"Claude Code","reason":"switch"}"#)).unwrap();
        assert!(rt.send("t1", TurnInput::default(), json!([]), || Err("no CLI here".into()), "other").is_err());
        assert!(db.handoff("t1").unwrap().is_some(), "failed launch must keep portable history owed for retry");
        assert_eq!(db.goal("t1").unwrap(), None, "a met goal goes with the next message");
        let items = db.items("t1", None, 100).unwrap();
        assert_eq!(items.last().unwrap().data["text"], "no CLI here", "a failed start is visible");
    }

    #[test]
    fn secret_answers_never_reach_the_timeline() {
        let questions = json!([
            { "question": "API token?", "isSecret": true },
            { "question": "Region?" }
        ]);
        let mut answers = serde_json::Map::new();
        answers.insert("API token?".into(), json!("s3cr3t"));
        answers.insert("Region?".into(), json!("eu"));
        let saved = redact_secrets(&questions, &answers);
        assert_eq!(saved["API token?"], json!({ "secret": true }));
        assert_eq!(saved["Region?"], "eu");
        assert!(!serde_json::to_string(&saved).unwrap().contains("s3cr3t"));
    }

    /// Live elicitation (parity 05): answers every waiting request the way a
    /// user would — approvals allowed, the form first sent invalid (refused,
    /// still waiting) and then valid, the web step confirmed — until the turn
    /// ends. Returns what the test MCP server received.
    fn drive_elicitations(db: &Database, rt: &Runtime, log: &std::path::Path) -> (crate::db::TurnRow, Vec<Value>, Vec<Value>) {
        let start = Instant::now();
        let mut seen = Vec::new();
        let mut refused_once = false;
        loop {
            for item in db.items("t1", None, 100).unwrap() {
                if item.data["status"] != "pending" {
                    continue;
                }
                let rid = item.data["requestId"].as_str().unwrap_or_default().to_string();
                match (item.kind, item.data["elicitation"]["mode"].as_str()) {
                    (ItemKind::Approval, _) | (ItemKind::Plan, _) => {
                        let _ = rt.answer("t1", &rid, &Answer::Allow);
                    }
                    (ItemKind::Question, Some("form")) => {
                        seen.push(item.data["elicitation"].clone());
                        if !refused_once {
                            let bad = json!({ "target": "prod", "replicas": 9 });
                            let err = rt.answer("t1", &rid, &Answer::Elicitation { action: "accept".into(), content: bad.as_object().cloned() });
                            assert!(err.unwrap_err().contains("at most 5"), "an invalid answer is refused before it is sent");
                            refused_once = true;
                        }
                        let ok = json!({ "target": "prod", "replicas": 3, "note": "" });
                        rt.answer("t1", &rid, &Answer::Elicitation { action: "accept".into(), content: ok.as_object().cloned() }).unwrap();
                    }
                    (ItemKind::Question, Some("url")) => {
                        seen.push(item.data["elicitation"].clone());
                        rt.answer("t1", &rid, &Answer::Elicitation { action: "accept".into(), content: None }).unwrap();
                    }
                    (ItemKind::Question, _) => {
                        let _ = rt.answer("t1", &rid, &Answer::Dismiss);
                    }
                    _ => {}
                }
            }
            if let Some(t) = db.last_turn("t1").unwrap() {
                if t.status != "started" {
                    let received = std::fs::read_to_string(log)
                        .unwrap_or_default()
                        .lines()
                        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                        .collect();
                    return (t, seen, received);
                }
            }
            if start.elapsed() >= Duration::from_secs(240) {
                for i in db.items("t1", None, 80).unwrap() {
                    println!("{:?} {}", i.kind, i.data.to_string().chars().take(400).collect::<String>());
                }
                panic!("the live turn did not finish");
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn elicit_fixture(dir: &std::path::Path) -> (String, std::path::PathBuf) {
        let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/elicit_mcp.py");
        (server.to_string_lossy().replace('\\', "/"), dir.join("elicit-log.jsonl"))
    }

    fn check_elicit_log(received: &[Value]) {
        for r in received {
            println!("server saw: {r}");
        }
        let form = received.iter().find(|r| r["elicitation"] == "form").expect("the server got a form answer");
        assert_eq!(form["reply"]["result"]["action"], "accept");
        assert_eq!(form["reply"]["result"]["content"], json!({ "target": "prod", "replicas": 3 }), "typed values, blank optional left out");
        let url = received.iter().find(|r| r["elicitation"] == "url").expect("the server got a URL answer");
        assert_eq!(url["reply"]["result"]["action"], "accept");
    }

    /// Live, opt-in (parity 05): a real Claude Code turn calls an MCP
    /// server that asks for a form and a web step; QuantPilot answers both.
    #[test]
    #[ignore = "live: one small Claude Code turn with a local MCP server (costs a few cents)"]
    fn live_claude_elicitation_form_and_url() {
        use crate::claude::{launch_args, LaunchOptions, SessionRef};
        let claude = crate::providers::which("claude").expect("claude on PATH").to_string_lossy().into_owned();
        let dir = std::env::temp_dir().join(format!("qp-live-el-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (server, log) = elicit_fixture(&dir);
        let config = dir.join("mcp.json");
        std::fs::write(
            &config,
            json!({ "mcpServers": { "qa": { "command": "python", "args": [server], "env": { "QP_ELICIT_LOG": log.to_string_lossy() } } } }).to_string(),
        )
        .unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        thread(&db, "t1");
        let (sink, _) = sink();
        let rt = Runtime::new(db.clone(), sink);
        let cwd = dir.to_string_lossy().into_owned();
        let plan = LaunchPlan {
            key: "live".into(),
            program: claude.clone(),
            args: launch_args(&LaunchOptions {
                session: SessionRef::New(uuid::Uuid::new_v4().to_string()),
                model: "haiku".into(),
                effort: String::new(),
                fast: false,
                mode: "full".into(),
                mcp_config: Some(config),
                append_prompt_file: None,
                add_dirs: Vec::new(),
                resume_at: None,
            }),
            cwd: cwd.clone(),
            env: vec![("PATH".into(), qs_core::system_path::current().to_string_lossy().into_owned())],
            driver: Box::new(ClaudeDriver::new()),
        };
        let text = "Call the MCP tool mcp__qa__configure_deploy, then the MCP tool mcp__qa__connect_account. Then reply with both tool results verbatim.";
        rt.send("t1", TurnInput { text: text.into(), ..Default::default() }, json!([]), || Ok(plan), "live").unwrap();
        let (t, seen, received) = drive_elicitations(&db, &rt, &log);
        println!("turn: {} {:?}; requests seen: {seen:?}", t.status, t.error);
        assert_eq!(t.status, "completed", "{:?}", t.error);
        check_elicit_log(&received);
        let form = seen.iter().find(|s| s["mode"] == "form").unwrap();
        let keys: Vec<&str> = form["fields"].as_array().unwrap().iter().map(|f| f["key"].as_str().unwrap()).collect();
        assert_eq!(keys, ["target", "replicas", "note"], "the server's field order");
        assert_eq!(seen.iter().find(|s| s["mode"] == "url").unwrap()["host"], "example.com");
        let saved: Vec<Value> = db.items("t1", None, 100).unwrap().into_iter().filter(|i| i.data["elicitation"].is_object()).map(|i| i.data).collect();
        assert!(saved.iter().all(|d| d["status"] == "accepted"), "{saved:?}");
        rt.stop_all();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Live, opt-in (parity 05): the same through `codex app-server`, with
    /// the MCP server as a per-run config override.
    #[test]
    #[ignore = "live: one small Codex turn with a local MCP server (uses the signed-in Codex plan)"]
    fn live_codex_elicitation_form_and_url() {
        use crate::codex::{launch_args, CodexDriver, CodexOptions};
        let codex = crate::providers::which("codex").expect("codex on PATH").to_string_lossy().into_owned();
        let dir = std::env::temp_dir().join(format!("qp-live-el-codex-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (server, log) = elicit_fixture(&dir);
        let mode = std::env::var("QP_LIVE_CODEX_MODE").unwrap_or_else(|_| "ask".into());
        let db = Arc::new(Database::open_in_memory().unwrap());
        thread(&db, "t1");
        let (sink, _) = sink();
        let rt = Runtime::new(db.clone(), sink);
        let cwd = dir.to_string_lossy().into_owned();
        let mut args = launch_args();
        args.extend([
            "-c".into(),
            "mcp_servers.qa.command=\"python\"".into(),
            "-c".into(),
            format!("mcp_servers.qa.args=[\"{server}\"]"),
            "-c".into(),
            format!("mcp_servers.qa.env={{QP_ELICIT_LOG=\"{}\"}}", log.to_string_lossy().replace('\\', "/")),
        ]);
        let plan = LaunchPlan {
            key: "live".into(),
            program: codex.clone(),
            args,
            cwd: cwd.clone(),
            env: vec![("PATH".into(), qs_core::system_path::current().to_string_lossy().into_owned())],
            driver: Box::new(CodexDriver::new(CodexOptions { cwd: cwd.clone(), mode, ..Default::default() })),
        };
        let text = "Call the qa MCP tool configure_deploy, then the qa MCP tool connect_account. Then reply with both tool results verbatim.";
        rt.send("t1", TurnInput { text: text.into(), ..Default::default() }, json!([]), || Ok(plan), "live").unwrap();
        let (t, seen, received) = drive_elicitations(&db, &rt, &log);
        println!("turn: {} {:?}; requests seen: {seen:?}", t.status, t.error);
        for i in db.items("t1", None, 100).unwrap() {
            println!("{:?} {}", i.kind, i.data.to_string().chars().take(300).collect::<String>());
        }
        assert_eq!(t.status, "completed", "{:?}", t.error);
        check_elicit_log(&received);
        rt.stop_all();
        let _ = std::fs::remove_dir_all(dir);
    }
}
