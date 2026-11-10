//! ACP over stdio, backed by the in-process Pi RPC session.
//! `_ia/rpc` and `_ia/event` retain Pi-specific capabilities for IA clients.
use crate::core::{
    agent_session_runtime::AgentSessionRuntime,
    output_guard::{flush_raw_stdout, take_over_stdout, write_raw_stdout},
};
use crate::modes::rpc::{
    jsonl::{JsonlLineReader, serialize_json_line},
    rpc_mode::{RpcIo, RpcOutput, run_rpc_session},
};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};
use tokio::{io::AsyncWriteExt, sync::mpsc};

fn emit(value: Value) {
    write_raw_stdout(&serialize_json_line(&value));
}
fn response(id: Value, result: Value) {
    emit(json!({"jsonrpc":"2.0","id":id,"result":result}));
}
fn error(id: Value, code: i32, message: &str) {
    emit(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}));
}
fn update(session: &str, value: Value) {
    emit(
        json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":session,"update":value}}),
    );
}

/// Runs one ACP connection, with one Pi session bound to the launch working directory.
pub async fn run_acp_mode(runtime: Arc<AgentSessionRuntime>) -> anyhow::Result<()> {
    take_over_stdout();
    let (mut rpc_input, rpc_reader) = tokio::io::duplex(1024 * 1024);
    // Drain commands independently: an attachment may exceed the duplex buffer.
    let (command_tx, mut command_rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        while let Some(line) = command_rx.recv().await {
            if rpc_input.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let output: RpcOutput = Arc::new(move |line| {
        let _ = tx.send(line);
    });
    let rpc = run_rpc_session(
        runtime,
        RpcIo {
            input: rpc_reader,
            output,
            handle_signals: false,
        },
    );
    tokio::pin!(rpc);
    let mut input = JsonlLineReader::new(tokio::io::stdin());
    let mut pending: HashMap<String, Value> = HashMap::new();
    let mut counter = 0u64;
    let mut initialized = false;
    let mut ia_client = false;
    let mut session: Option<String> = None;
    let mut turn: Option<Value> = None;
    let mut cancelled = false;
    let mut turn_error: Option<String> = None;
    loop {
        tokio::select! {
            result = &mut rpc => { result?; break; }
            line = input.next_line() => {
                let Some(line) = line? else { break; };
                let request: Value = match serde_json::from_str(&line) { Ok(v) => v, Err(_) => { error(Value::Null,-32700,"Invalid JSON"); continue; } };
                let id = request.get("id").cloned();
                let method = request.get("method").and_then(Value::as_str).unwrap_or("");
                let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
                match method {
                    "initialize" => {
                        if let Some(id) = id {
                            if initialized { error(id,-32600,"Already initialized"); continue; }
                            if params.get("protocolVersion").and_then(Value::as_u64) != Some(1) { error(id,-32602,"Only ACP protocol version 1 is supported"); continue; }
                            ia_client=params.pointer("/clientCapabilities/_meta/ia.picode~1rpc").and_then(Value::as_bool)==Some(true);
                            initialized=true; response(id,json!({"protocolVersion":1,"agentInfo":{"name":"pi-rs","version":env!("CARGO_PKG_VERSION")},"agentCapabilities":{"loadSession":false,"mcpCapabilities":{"http":false,"sse":false},"promptCapabilities":{"image":false,"audio":false},"_meta":{"ia.picode/rpc":true}}}));
                        }
                    }
                    "session/new" => {
                        if let Some(id)=id {
                            if !initialized { error(id,-32002,"Initialize the ACP connection first"); continue; }
                            if session.is_some() { error(id,-32600,"This process supports one session"); continue; }
                            if params.get("mcpServers").and_then(Value::as_array).is_some_and(|s| !s.is_empty()) { error(id,-32602,"ACP-supplied MCP servers are not yet supported; configure Pi's MCP servers"); continue; }
                            let cwd=params.get("cwd").and_then(Value::as_str).unwrap_or("");
                            let actual=std::env::current_dir().ok().and_then(|p| p.canonicalize().ok());
                            let requested=std::fs::canonicalize(cwd).ok();
                            if requested.is_none() || requested != actual { error(id,-32602,"Session cwd must match the agent process working directory"); continue; }
                            let sid=uuid::Uuid::new_v4().to_string(); session=Some(sid.clone()); response(id,json!({"sessionId":sid}));
                        }
                    }
                    "session/prompt" => {
                        let Some(id)=id else { continue; };
                        if params.get("sessionId").and_then(Value::as_str) != session.as_deref() || session.is_none() { error(id,-32602,"Unknown session"); continue; }
                        if turn.is_some() { error(id,-32600,"A prompt is already active"); continue; }
                        let Some(blocks)=params.get("prompt").and_then(Value::as_array) else { error(id,-32602,"Missing prompt"); continue; };
                        if blocks.iter().any(|b| b.get("type").and_then(Value::as_str)!=Some("text")) { error(id,-32602,"Only text prompts are supported"); continue; }
                        let message=blocks.iter().filter_map(|b|b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n");
                        turn=Some(id); cancelled=false; turn_error=None;
                        command_tx.send(serialize_json_line(&json!({"type":"prompt","id":"acp-prompt","message":message})))?;
                    }
                    "session/cancel" => {
                        if session.is_some() && params.get("sessionId").and_then(Value::as_str)==session.as_deref() && turn.is_some() {
                            cancelled=true; command_tx.send(serialize_json_line(&json!({"type":"abort","id":"acp-cancel"})))?;
                        }
                    }
                    "_ia/rpc" => {
                        if !ia_client { if let Some(id)=id { error(id,-32600,"ACPIA extension was not negotiated"); } continue; }
                        if session.is_none() || params.get("sessionId").and_then(Value::as_str)!=session.as_deref() { if let Some(id)=id { error(id,-32602,"Unknown session"); } continue; }
                        let Some(mut command)=params.get("command").cloned().filter(Value::is_object) else { if let Some(id)=id { error(id,-32602,"Missing Pi command"); } continue; };
                        if let Some(id)=id { counter+=1; let internal=format!("acpia-{counter}"); pending.insert(internal.clone(),id); command["id"]=json!(internal); }
                        command_tx.send(serialize_json_line(&command))?;
                    }
                    _ => { if let Some(id)=id { error(id,-32601,"Method not supported"); } }
                }
            }
            line = rx.recv() => {
                let Some(line)=line else { break; };
                let Ok(record)=serde_json::from_str::<Value>(&line) else { continue; };
                let kind=record.get("type").and_then(Value::as_str).unwrap_or("");
                if kind=="response" {
                    let rid=record.get("id").and_then(Value::as_str).unwrap_or("");
                    if let Some(id)=pending.remove(rid) { response(id,record); }
                    else if rid=="acp-prompt" && record.get("success").and_then(Value::as_bool)==Some(false) {
                        if let Some(id)=turn.take() { error(id,-32603,record.get("error").and_then(Value::as_str).unwrap_or("Pi prompt failed")); }
                    }
                    continue;
                }
                if let Some(sid)=session.as_deref() {
                    if ia_client { emit(json!({"jsonrpc":"2.0","method":"_ia/event","params":{"sessionId":sid,"event":record}})); }
                    match kind {
                        "extension_ui_request" if !ia_client => {
                            if let Some(request_id)=record["id"].as_str() {
                                command_tx.send(serialize_json_line(&json!({"type":"extension_ui_response","id":request_id,"cancelled":true})))?;
                                update(sid,json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Pi requested an extension dialog that this ACP client cannot display; the dialog was cancelled."}}));
                            }
                        }
                        "message_update" => {
                            let e=&record["assistantMessageEvent"];
                            let ty=match e["type"].as_str() {Some("text_delta")=>Some("agent_message_chunk"),Some("thinking_delta")=>Some("agent_thought_chunk"),_=>None};
                            if let (Some(ty),Some(delta))=(ty,e["delta"].as_str()) { update(sid,json!({"sessionUpdate":ty,"content":{"type":"text","text":delta}})); }
                        }
                        "tool_execution_start" => update(sid,json!({"sessionUpdate":"tool_call","toolCallId":record["toolCallId"],"title":record["toolName"],"kind":"other","status":"in_progress","rawInput":record["args"]})),
                        "tool_execution_end" => {
                            let status=if record["isError"].as_bool().unwrap_or(false) {"failed"} else {"completed"};
                            let content: Vec<Value> = record["result"]["content"].as_array().into_iter().flatten()
                                .filter(|block| block["type"] == "text" && block["text"].is_string())
                                .map(|block| json!({"type":"content","content":{"type":"text","text":block["text"]}}))
                                .collect();
                            update(sid,json!({"sessionUpdate":"tool_call_update","toolCallId":record["toolCallId"],"status":status,"content":content,"rawOutput":record["result"]}));
                        }
                        "message_end" => {
                            let message = &record["message"];
                            if message["role"] == "assistant" && message["stopReason"] == "error" {
                                turn_error = Some(message["errorMessage"].as_str().unwrap_or("Pi model request failed").to_string());
                            }
                        }
                        "agent_settled" => if let Some(id)=turn.take() {
                            if cancelled { response(id,json!({"stopReason":"cancelled"})); }
                            else if let Some(message)=turn_error.take() { error(id,-32603,&message); }
                            else { response(id,json!({"stopReason":"end_turn"})); }
                        },
                        _ => {}
                    }
                }
            }
        }
    }
    drop(command_tx);
    writer.abort();
    let _ = flush_raw_stdout().await;
    Ok(())
}
