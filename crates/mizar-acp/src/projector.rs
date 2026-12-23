use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agent_client_protocol::v2::schema;
use base64::Engine as _;
use cordis::{Context, CordisError};
use mizar_agent_loop::{
    AgentReasoningDeltaEvent, AgentRetryEvent, AgentStepStartEvent, AgentTextDeltaEvent,
    AgentToolCallDraftEvent, AgentToolCallDraftIdEvent, AgentToolCallEvent, AgentToolResultEvent,
    AgentToolUpdateEvent, AgentTurnInputEvent, AgentUsageEvent, EVENT_AGENT_REASONING_DELTA,
    EVENT_AGENT_RETRY, EVENT_AGENT_STEP_START, EVENT_AGENT_TEXT_DELTA, EVENT_AGENT_TOOL_CALL,
    EVENT_AGENT_TOOL_CALL_DRAFT, EVENT_AGENT_TOOL_CALL_DRAFT_ID, EVENT_AGENT_TOOL_RESULT,
    EVENT_AGENT_TOOL_UPDATE, EVENT_AGENT_TURN_INPUT, EVENT_AGENT_USAGE,
};
use mizar_handoff::{
    EVENT_HANDOFF_END, EVENT_HANDOFF_START, HandoffEndEvent, HandoffOutcome, HandoffRuntime,
    HandoffStartEvent,
};
use mizar_skills::EVENT_SKILLS_CHANGE;
use uuid::Uuid;

use crate::commands::build_available_commands;
use crate::foreground::ForegroundState;
use crate::git_patch::{FileChangeOp, build_v2_diff};
use crate::prompt::{ACP_MESSAGE_ID_META_KEY, InsertionWaiters};
use crate::replay::{ReplayGate, classify_tool_kind, format_tool_title};
use crate::terminal::TerminalStreamState;

#[derive(Default)]
struct StreamStepState {
    step_window: Option<u64>,
    compaction: Option<ActiveCompaction>,
    text_message_id: Option<String>,
    thought_message_id: Option<String>,
    announced_tool_calls: HashSet<String>,
    bash_calls: HashSet<String>,
}

struct ActiveCompaction {
    id: String,
    context_window: u64,
}

pub type ActiveSessionLookup =
    Arc<dyn Fn(&str) -> Option<(PathBuf, ForegroundState)> + Send + Sync>;
pub type AllActiveSessionsLookup = Arc<dyn Fn() -> Vec<(String, PathBuf)> + Send + Sync>;

pub struct ProjectorDeps {
    pub app_ctx: Context,
    pub scope_ctx: Context,
    pub replay: ReplayGate,
    pub insertion_waiters: InsertionWaiters,
    pub lookup_session: ActiveSessionLookup,
    pub all_active_sessions: AllActiveSessionsLookup,
}

pub fn attach_event_projector(deps: ProjectorDeps) -> Result<(), CordisError> {
    let streams: Arc<Mutex<HashMap<String, StreamStepState>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let terminals: Arc<Mutex<HashMap<String, TerminalStreamState>>> =
        Arc::new(Mutex::new(HashMap::new()));

    {
        let streams = Arc::clone(&streams);
        let app_ctx = deps.app_ctx.clone();
        deps.scope_ctx
            .on(EVENT_AGENT_STEP_START, move |ev: &AgentStepStartEvent| {
                // The selected model can change while this request is in flight.
                let window = app_ctx.get::<HandoffRuntime>("handoff").map(|handoff| {
                    handoff.context_window(ev.provider.as_deref(), ev.model.as_deref())
                });
                let mut map = streams.lock().unwrap();
                let st = map.entry(ev.session.id.clone()).or_default();
                st.step_window = window;
                st.text_message_id = None;
                st.thought_message_id = None;
            })?;
    }

    {
        let streams = Arc::clone(&streams);
        let replay = deps.replay.clone();
        let lookup = Arc::clone(&deps.lookup_session);
        deps.scope_ctx
            .on(EVENT_AGENT_TEXT_DELTA, move |ev: &AgentTextDeltaEvent| {
                if ev.text.is_empty() || lookup(&ev.session.id).is_none() {
                    return;
                }
                let msg_id = {
                    let mut map = streams.lock().unwrap();
                    let st = map.entry(ev.session.id.clone()).or_default();
                    st.text_message_id
                        .get_or_insert_with(|| format!("mizar-asst-{}", Uuid::new_v4()))
                        .clone()
                };
                let sid = schema::SessionId::new(ev.session.id.clone());
                let chunk = schema::ContentChunk::new(
                    schema::ContentBlock::from(ev.text.clone()),
                    schema::MessageId::new(msg_id),
                );
                replay.emit(&sid, schema::SessionUpdate::AgentMessageChunk(chunk));
            })?;
    }

    {
        let streams = Arc::clone(&streams);
        let replay = deps.replay.clone();
        let lookup = Arc::clone(&deps.lookup_session);
        deps.scope_ctx.on(
            EVENT_AGENT_REASONING_DELTA,
            move |ev: &AgentReasoningDeltaEvent| {
                if ev.text.is_empty() || lookup(&ev.session.id).is_none() {
                    return;
                }
                let msg_id = {
                    let mut map = streams.lock().unwrap();
                    let st = map.entry(ev.session.id.clone()).or_default();
                    st.thought_message_id
                        .get_or_insert_with(|| format!("mizar-thought-{}", Uuid::new_v4()))
                        .clone()
                };
                let sid = schema::SessionId::new(ev.session.id.clone());
                let chunk = schema::ContentChunk::new(
                    schema::ContentBlock::from(ev.text.clone()),
                    schema::MessageId::new(msg_id),
                );
                replay.emit(&sid, schema::SessionUpdate::AgentThoughtChunk(chunk));
            },
        )?;
    }

    {
        let streams = Arc::clone(&streams);
        let replay = deps.replay.clone();
        let lookup = Arc::clone(&deps.lookup_session);
        deps.scope_ctx
            .on(EVENT_AGENT_RETRY, move |ev: &AgentRetryEvent| {
                if !ev.reset_draft || lookup(&ev.session.id).is_none() {
                    return;
                }
                let (old_text, old_thought) = {
                    let mut map = streams.lock().unwrap();
                    let Some(st) = map.get_mut(&ev.session.id) else {
                        return;
                    };
                    (st.text_message_id.take(), st.thought_message_id.take())
                };
                let sid = schema::SessionId::new(ev.session.id.clone());
                if let Some(id) = old_text {
                    replay.emit(
                        &sid,
                        schema::SessionUpdate::AgentMessage(
                            schema::AgentMessage::new(id).content(Vec::new()),
                        ),
                    );
                }
                if let Some(id) = old_thought {
                    replay.emit(
                        &sid,
                        schema::SessionUpdate::AgentThought(
                            schema::AgentThought::new(id).content(Vec::new()),
                        ),
                    );
                }
            })?;
    }

    {
        let streams = Arc::clone(&streams);
        let replay = deps.replay.clone();
        let lookup = Arc::clone(&deps.lookup_session);
        deps.scope_ctx.on(
            EVENT_AGENT_TOOL_CALL_DRAFT,
            move |ev: &AgentToolCallDraftEvent| {
                if lookup(&ev.session.id).is_none() {
                    return;
                }
                let is_new = {
                    let mut map = streams.lock().unwrap();
                    let st = map.entry(ev.session.id.clone()).or_default();
                    st.announced_tool_calls.insert(ev.call_id.clone())
                };
                if !is_new {
                    return;
                }
                let sid = schema::SessionId::new(ev.session.id.clone());
                let upd = schema::ToolCallUpdate::new(ev.call_id.clone())
                    .name(ev.name.clone())
                    .title(format_tool_title(&ev.name, None))
                    .kind(classify_tool_kind(&ev.name))
                    .status(schema::ToolCallStatus::Pending);
                replay.emit(&sid, schema::SessionUpdate::ToolCallUpdate(upd));
            },
        )?;
    }

    {
        let streams = Arc::clone(&streams);
        deps.scope_ctx.on(
            EVENT_AGENT_TOOL_CALL_DRAFT_ID,
            move |ev: &AgentToolCallDraftIdEvent| {
                let mut map = streams.lock().unwrap();
                if let Some(st) = map.get_mut(&ev.session.id)
                    && st.announced_tool_calls.remove(&ev.previous_id)
                {
                    st.announced_tool_calls.insert(ev.call_id.clone());
                }
            },
        )?;
    }

    {
        let streams = Arc::clone(&streams);
        let terminals = Arc::clone(&terminals);
        let replay = deps.replay.clone();
        let lookup = Arc::clone(&deps.lookup_session);
        deps.scope_ctx
            .on(EVENT_AGENT_TOOL_CALL, move |ev: &AgentToolCallEvent| {
                let Some((cwd, foreground)) = lookup(&ev.session.id) else {
                    return;
                };
                foreground.start_item(ev.call.id.clone());

                let parsed_args =
                    serde_json::from_str::<serde_json::Value>(&ev.call.arguments).ok();
                let raw_input = parsed_args
                    .clone()
                    .unwrap_or_else(|| serde_json::Value::String(ev.call.arguments.clone()));
                let sid = schema::SessionId::new(ev.session.id.clone());
                let is_bash = ev.call.name == "bash";

                {
                    let mut map = streams.lock().unwrap();
                    let st = map.entry(ev.session.id.clone()).or_default();
                    st.announced_tool_calls.insert(ev.call.id.clone());
                    if is_bash {
                        st.bash_calls.insert(ev.call.id.clone());
                    }
                }

                if is_bash {
                    let command = parsed_args
                        .as_ref()
                        .and_then(|v| v.get("command"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_owned();
                    let term_upd = {
                        let mut term_map = terminals.lock().unwrap();
                        let term_state = term_map.entry(ev.session.id.clone()).or_default();
                        term_state.start_terminal(&ev.call.id, command, cwd.clone())
                    };
                    replay.emit(&sid, term_upd);
                }

                let mut upd = schema::ToolCallUpdate::new(ev.call.id.clone())
                    .name(ev.call.name.clone())
                    .title(format_tool_title(&ev.call.name, parsed_args.as_ref()))
                    .kind(classify_tool_kind(&ev.call.name))
                    .status(schema::ToolCallStatus::InProgress)
                    .raw_input(raw_input)
                    .capabilities(
                        schema::ToolCallCapabilities::new()
                            .cancel(schema::ToolCallCancelCapabilities::new()),
                    );

                if is_bash {
                    upd = upd.content(vec![schema::ToolCallContent::Terminal(
                        schema::Terminal::new(ev.call.id.clone()),
                    )]);
                } else if let Some(loc) = extract_input_location(parsed_args.as_ref(), &cwd) {
                    upd = upd.locations(vec![loc]);
                }

                replay.emit(&sid, schema::SessionUpdate::ToolCallUpdate(upd));
            })?;
    }

    {
        let terminals = Arc::clone(&terminals);
        let replay = deps.replay.clone();
        let lookup = Arc::clone(&deps.lookup_session);
        deps.scope_ctx
            .on(EVENT_AGENT_TOOL_UPDATE, move |ev: &AgentToolUpdateEvent| {
                if lookup(&ev.session.id).is_none() {
                    return;
                }
                let sid = schema::SessionId::new(ev.session.id.clone());

                if let Some(encoded) = ev
                    .details
                    .as_ref()
                    .and_then(|d| d.get("terminal_chunk_base64"))
                    .and_then(|v| v.as_str())
                    && let Ok(raw_bytes) = base64::engine::general_purpose::STANDARD.decode(encoded)
                {
                    let chunk_upd = {
                        let mut term_map = terminals.lock().unwrap();
                        let term_state = term_map.entry(ev.session.id.clone()).or_default();
                        term_state.push_raw_bytes(&ev.tool_call_id, &raw_bytes)
                    };
                    if let Some(upd) = chunk_upd {
                        replay.emit(&sid, upd);
                    }
                    return;
                }

                if ev.name != "bash" && !ev.preview.is_empty() {
                    let chunk = schema::ToolCallContentChunk::new(
                        ev.tool_call_id.clone(),
                        schema::ToolCallContent::Content(Box::new(schema::Content::new(
                            schema::ContentBlock::from(ev.preview.clone()),
                        ))),
                    );
                    replay.emit(&sid, schema::SessionUpdate::ToolCallContentChunk(chunk));
                }
            })?;
    }

    {
        let streams = Arc::clone(&streams);
        let terminals = Arc::clone(&terminals);
        let replay = deps.replay.clone();
        let lookup = Arc::clone(&deps.lookup_session);
        deps.scope_ctx
            .on(EVENT_AGENT_TOOL_RESULT, move |ev: &AgentToolResultEvent| {
                let Some((_cwd, foreground)) = lookup(&ev.session.id) else {
                    return;
                };
                foreground.complete_item(&ev.tool_call_id);

                let sid = schema::SessionId::new(ev.session.id.clone());
                let was_bash = {
                    let mut map = streams.lock().unwrap();
                    map.get_mut(&ev.session.id)
                        .is_some_and(|st| st.bash_calls.remove(&ev.tool_call_id))
                };

                let cancelled = ev
                    .details
                    .as_ref()
                    .and_then(|d| d.get("cancelled"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    || ev
                        .error
                        .as_ref()
                        .is_some_and(|err| err.code == "tool.cancelled");

                let status = if cancelled {
                    schema::ToolCallStatus::Cancelled
                } else if ev.is_error || ev.blocked {
                    schema::ToolCallStatus::Failed
                } else {
                    schema::ToolCallStatus::Completed
                };

                if was_bash || ev.name == "bash" {
                    let exit_code = ev
                        .details
                        .as_ref()
                        .and_then(|d| d.get("exit_code"))
                        .and_then(|v| v.as_i64());
                    let signal = ev
                        .details
                        .as_ref()
                        .and_then(|d| d.get("signal"))
                        .and_then(|v| v.as_str())
                        .map(str::to_owned);
                    let finish_upd = {
                        let mut term_map = terminals.lock().unwrap();
                        let term_state = term_map.entry(ev.session.id.clone()).or_default();
                        term_state.finish_terminal(
                            &ev.tool_call_id,
                            exit_code,
                            signal,
                            Some(ev.content.as_str()),
                        )
                    };
                    replay.emit(&sid, finish_upd);

                    let mut upd = schema::ToolCallUpdate::new(ev.tool_call_id.clone())
                        .status(status)
                        .capabilities(Option::<schema::ToolCallCapabilities>::None);
                    if let Some(details) = &ev.details {
                        upd = upd.raw_output(details.clone());
                    }
                    replay.emit(&sid, schema::SessionUpdate::ToolCallUpdate(upd));
                    return;
                }

                let mut upd = schema::ToolCallUpdate::new(ev.tool_call_id.clone())
                    .status(status)
                    .capabilities(Option::<schema::ToolCallCapabilities>::None);

                if let Some((diff, loc)) = extract_result_diff(ev.details.as_ref()) {
                    upd = upd.content(vec![schema::ToolCallContent::Diff(Box::new(diff))]);
                    if let Some(location) = loc {
                        upd = upd.locations(vec![location]);
                    }
                } else if !ev.content.is_empty() {
                    upd = upd.content(vec![schema::ToolCallContent::Content(Box::new(
                        schema::Content::new(schema::ContentBlock::from(ev.content.clone())),
                    ))]);
                }

                if let Some(details) = &ev.details {
                    upd = upd.raw_output(details.clone());
                }
                replay.emit(&sid, schema::SessionUpdate::ToolCallUpdate(upd));
            })?;
    }

    {
        let waiters = deps.insertion_waiters.clone();
        deps.scope_ctx
            .on(EVENT_AGENT_TURN_INPUT, move |ev: &AgentTurnInputEvent| {
                if let Some(msg_id) = ev
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get(ACP_MESSAGE_ID_META_KEY))
                    .and_then(|v| v.as_str())
                {
                    waiters.notify_inserted(msg_id, ev.seq);
                }
            })?;
    }

    {
        let replay = deps.replay.clone();
        let lookup = Arc::clone(&deps.lookup_session);
        let streams = Arc::clone(&streams);
        deps.scope_ctx
            .on(EVENT_AGENT_USAGE, move |ev: &AgentUsageEvent| {
                if lookup(&ev.session.id).is_none() {
                    return;
                }
                let sid = schema::SessionId::new(ev.session.id.clone());
                let used = ev.usage.total_tokens;
                // Manual compaction can emit usage without an agent step.
                let size = streams.lock().unwrap().get(&ev.session.id).and_then(|st| {
                    st.compaction
                        .as_ref()
                        .map(|c| c.context_window)
                        .or(st.step_window)
                });
                let mut upd = schema::UsageUpdate::new().used(used);
                if let Some(window) = size {
                    upd = upd.size(window);
                }
                replay.emit(&sid, schema::SessionUpdate::UsageUpdate(upd));
            })?;
    }

    {
        let streams = Arc::clone(&streams);
        let replay = deps.replay.clone();
        let lookup = Arc::clone(&deps.lookup_session);
        deps.scope_ctx
            .on(EVENT_HANDOFF_START, move |ev: &HandoffStartEvent| {
                if lookup(&ev.session_id).is_none() {
                    return;
                }
                let cid = format!("mizar-handoff-{}", Uuid::new_v4());
                let compaction = ActiveCompaction {
                    id: cid.clone(),
                    context_window: ev.context_window,
                };
                streams
                    .lock()
                    .unwrap()
                    .entry(ev.session_id.clone())
                    .or_default()
                    .compaction = Some(compaction);
                let sid = schema::SessionId::new(ev.session_id.clone());
                replay.emit(
                    &sid,
                    schema::SessionUpdate::CompactionUpdate(
                        schema::CompactionUpdate::new(cid)
                            .status(schema::CompactionStatus::InProgress),
                    ),
                );
            })?;
    }
    {
        let streams = Arc::clone(&streams);
        let replay = deps.replay.clone();
        let lookup = Arc::clone(&deps.lookup_session);
        deps.scope_ctx
            .on(EVENT_HANDOFF_END, move |ev: &HandoffEndEvent| {
                if lookup(&ev.session_id).is_none() {
                    return;
                }
                let cid = streams
                    .lock()
                    .unwrap()
                    .get_mut(&ev.session_id)
                    .and_then(|st| st.compaction.take())
                    .map(|c| c.id)
                    .unwrap_or_else(|| format!("mizar-handoff-{}", Uuid::new_v4()));
                let sid = schema::SessionId::new(ev.session_id.clone());
                let status = match ev.outcome {
                    HandoffOutcome::Sealed | HandoffOutcome::Skipped => {
                        schema::CompactionStatus::Completed
                    }
                    HandoffOutcome::Failed => schema::CompactionStatus::Failed,
                };
                let mut upd = schema::CompactionUpdate::new(cid).status(status);
                if let Some(summary) = &ev.summary_preview {
                    upd = upd.summary(vec![schema::ContentBlock::from(summary.clone())]);
                }
                if matches!(ev.outcome, HandoffOutcome::Failed)
                    && let Some(reason) = &ev.skipped_reason
                {
                    upd = upd.error(reason.clone());
                }
                replay.emit(&sid, schema::SessionUpdate::CompactionUpdate(upd));
            })?;
    }

    {
        let app_ctx = deps.app_ctx.clone();
        let replay = deps.replay.clone();
        let all_sessions = Arc::clone(&deps.all_active_sessions);
        deps.scope_ctx.on(EVENT_SKILLS_CHANGE, move |_: &()| {
            let sessions = all_sessions();
            let app_ctx = app_ctx.clone();
            let replay = replay.clone();
            tokio::spawn(async move {
                for (sid_str, cwd) in sessions {
                    let commands = build_available_commands(&app_ctx, cwd).await;
                    let sid = schema::SessionId::new(sid_str);
                    replay.emit(
                        &sid,
                        schema::SessionUpdate::AvailableCommandsUpdate(
                            schema::AvailableCommandsUpdate::new(commands),
                        ),
                    );
                }
            });
        })?;
    }

    {
        let replay = deps.replay.clone();
        let lookup = Arc::clone(&deps.lookup_session);
        deps.scope_ctx.on(
            mizar_session::EVENT_SESSION_TITLE_UPDATED,
            move |ev: &mizar_session::SessionTitleUpdatedPayload| {
                if lookup(&ev.session.id).is_none() {
                    return;
                }
                let sid = schema::SessionId::new(ev.session.id.clone());
                let upd = match &ev.title {
                    Some(t) => schema::SessionInfoUpdate::new().title(t.clone()),
                    None => schema::SessionInfoUpdate::new().title(Option::<String>::None),
                };
                replay.emit(&sid, schema::SessionUpdate::SessionInfoUpdate(upd));
            },
        )?;
    }

    {
        let streams = Arc::clone(&streams);
        let terminals = Arc::clone(&terminals);
        deps.scope_ctx.on(
            mizar_session::EVENT_SESSION_UNLOADED,
            move |ev: &mizar_session::SessionUnloadedPayload| {
                streams.lock().unwrap().remove(&ev.session_id);
                terminals.lock().unwrap().remove(&ev.session_id);
            },
        )?;
    }

    Ok(())
}

fn extract_input_location(
    args: Option<&serde_json::Value>,
    cwd: &Path,
) -> Option<schema::ToolCallLocation> {
    let raw_path = args?.get("path")?.as_str()?;
    let path = PathBuf::from(raw_path);
    let abs = if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    };
    let mut loc = schema::ToolCallLocation::new(schema::AbsolutePath::new(abs));
    if let Some(line) = args
        .and_then(|v| v.get("offset"))
        .and_then(|v| v.as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n >= 1)
    {
        loc = loc.line(line);
    }
    Some(loc)
}

fn extract_result_diff(
    details: Option<&serde_json::Value>,
) -> Option<(schema::Diff, Option<schema::ToolCallLocation>)> {
    let d = details?;
    let abs_path_str = d.get("abs_path")?.as_str()?;
    let abs_path = PathBuf::from(abs_path_str);
    if !abs_path.is_absolute() {
        return None;
    }
    let op = match d.get("operation")?.as_str()? {
        "add" => FileChangeOp::Add,
        "modify" => FileChangeOp::Modify,
        "delete" => FileChangeOp::Delete,
        _ => return None,
    };
    let old_content = d.get("old_content").and_then(|v| v.as_str());
    let new_content = d.get("new_content").and_then(|v| v.as_str());
    let diff = build_v2_diff(op, &abs_path, old_content, new_content);

    let mut loc = schema::ToolCallLocation::new(schema::AbsolutePath::new(abs_path));
    if let Some(line) = d
        .get("first_changed_line")
        .and_then(|v| v.as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n >= 1)
    {
        loc = loc.line(line);
    }
    Some((diff, Some(loc)))
}
