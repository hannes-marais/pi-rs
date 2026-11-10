//! ACP/ACPIA transport against the real pi binary; no model credentials needed.
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

struct Client {
    child: Child,
    input: ChildStdin,
    output: Receiver<Value>,
}

#[test]
fn help_advertises_the_ia_extension_on_the_mode_line() {
    let output = Command::new(env!("CARGO_BIN_EXE_pi"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.lines().any(|line| line.contains("--mode <mode>")
        && line.contains("acp")
        && line.contains("ia.picode/rpc")));
}
impl Client {
    fn start(root: &std::path::Path) -> Self {
        let agent = root.join("agent");
        std::fs::create_dir_all(&agent).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_pi"))
            .args(["--mode", "acp", "--approve", "--no-extensions", "--no-mcp"])
            .current_dir(root)
            .env("PI_CODING_AGENT_DIR", agent)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, output) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str(&line) {
                    if tx.send(value).is_err() {
                        break;
                    }
                }
            }
        });
        Self {
            child,
            input,
            output,
        }
    }
    fn request(&mut self, request: Value) -> Value {
        self.request_with_events(request).0
    }
    fn request_with_events(&mut self, request: Value) -> (Value, Vec<Value>) {
        let id = request["id"].clone();
        writeln!(self.input, "{request}").unwrap();
        self.input.flush().unwrap();
        let mut events = Vec::new();
        loop {
            let reply = self
                .output
                .recv_timeout(Duration::from_secs(45))
                .expect("ACP response timed out");
            if reply.get("id") == Some(&id) {
                return (reply, events);
            }
            events.push(reply);
        }
    }
}

#[test]
fn standard_acp_streams_a_local_tool_result_without_ia_events() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let agent = cwd.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(cwd.join("local.txt"), "acp-local-fixture\n").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for (index, stream) in listener.incoming().take(2).enumerate() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut len = 0;
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((key, value)) = line.split_once(':') {
                    if key.eq_ignore_ascii_case("content-length") {
                        len = value.trim().parse::<usize>().unwrap();
                    }
                }
            }
            let mut request_body = vec![0; len];
            reader.read_exact(&mut request_body).unwrap();
            let delta = if index == 0 {
                json!({"role":"assistant","tool_calls":[{"index":0,"id":"call-local","type":"function","function":{"name":"bash","arguments":"{\"command\":\"cat local.txt\"}"}}]})
            } else {
                let request = String::from_utf8_lossy(&request_body);
                assert!(
                    request.contains("acp-local-fixture"),
                    "tool result must reach the model"
                );
                json!({"role":"assistant","content":"Local file read."})
            };
            let finish = if index == 0 { "tool_calls" } else { "stop" };
            let chunk = |delta: Value, finish: Value| {
                format!(
                    "data: {}\n\n",
                    json!({"id":"fixture","object":"chat.completion.chunk","created":0,"model":"fixture","choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
                )
            };
            let body = format!(
                "{}{}data: [DONE]\n\n",
                chunk(delta, Value::Null),
                chunk(json!({}), json!(finish))
            );
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
        }
    });
    std::fs::write(agent.join("models.json"), json!({"providers":{"fixture":{"baseUrl":format!("http://127.0.0.1:{port}/v1"),"api":"openai-completions","apiKey":"fixture","models":[{"id":"fixture","name":"Fixture","reasoning":false,"contextWindow":32000,"maxTokens":4096}]}}}).to_string()).unwrap();
    std::fs::write(
        agent.join("settings.json"),
        json!({"defaultProvider":"fixture","defaultModel":"fixture","defaultThinkingLevel":"off"})
            .to_string(),
    )
    .unwrap();
    let mut client = Client::start(&cwd);
    client.request(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}));
    let opened = client.request(
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd,"mcpServers":[]}}),
    );
    let session = opened["result"]["sessionId"].as_str().unwrap();
    let (reply, events) = client.request_with_events(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"Read local.txt"}]}}));
    assert_eq!(reply["result"]["stopReason"], "end_turn");
    assert!(events.iter().all(|e| e["method"] != "_ia/event"));
    assert!(
        events
            .iter()
            .any(|e| e["params"]["update"]["sessionUpdate"] == "tool_call")
    );
    assert!(events.iter().any(
        |e| e["params"]["update"]["sessionUpdate"] == "tool_call_update"
            && e.to_string().contains("acp-local-fixture")
    ));
    assert!(events.iter().any(
        |e| e["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
            && e.to_string().contains("Local file read.")
    ));
}
impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn acpia_negotiates_and_preserves_pi_commands_and_errors() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let mut client = Client::start(&cwd);
    let initial = client.request(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{"_meta":{"ia.picode/rpc":true}}}}));
    assert_eq!(initial["result"]["protocolVersion"], 1);
    assert_eq!(
        initial["result"]["agentCapabilities"]["_meta"]["ia.picode/rpc"],
        true
    );
    let wrong = client.request(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/does-not-exist","mcpServers":[]}}));
    assert_eq!(wrong["error"]["code"], -32602);
    let opened = client.request(
        json!({"jsonrpc":"2.0","id":3,"method":"session/new","params":{"cwd":cwd,"mcpServers":[]}}),
    );
    let session = opened["result"]["sessionId"].as_str().expect("session id");
    let state = client.request(json!({"jsonrpc":"2.0","id":4,"method":"_ia/rpc","params":{"sessionId":session,"command":{"type":"get_state"}}}));
    assert_eq!(state["result"]["success"], true);
    assert!(state["result"]["data"]["sessionId"].is_string());
    std::fs::write(cwd.join("local.txt"), "local-acpia-ok\n").unwrap();
    let local = client.request(json!({"jsonrpc":"2.0","id":6,"method":"_ia/rpc","params":{"sessionId":session,"command":{"type":"bash","command":"cat local.txt"}}}));
    assert_eq!(local["result"]["success"], true);
    assert!(
        local["result"]["data"]["output"]
            .as_str()
            .unwrap_or_default()
            .contains("local-acpia-ok")
    );
    let bad = client.request(json!({"jsonrpc":"2.0","id":5,"method":"_ia/rpc","params":{"sessionId":session,"command":{"type":"not_a_command"}}}));
    assert_eq!(bad["result"]["success"], false);
    assert_eq!(bad["result"]["command"], "not_a_command");
    // Messages can exceed the bridge's duplex buffer (for example, images).
    let large = client.request(json!({"jsonrpc":"2.0","id":7,"method":"_ia/rpc","params":{"sessionId":session,"command":{"type":"not_a_command","padding":"x".repeat(2 * 1024 * 1024)}}}));
    assert_eq!(large["result"]["success"], false);
    assert_eq!(large["result"]["command"], "not_a_command");
}

#[test]
fn acpia_extension_requires_client_negotiation() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().canonicalize().unwrap();
    let mut client = Client::start(&cwd);
    client.request(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}));
    let opened = client.request(
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd,"mcpServers":[]}}),
    );
    let session = opened["result"]["sessionId"].as_str().unwrap();
    let reply = client.request(json!({"jsonrpc":"2.0","id":3,"method":"_ia/rpc","params":{"sessionId":session,"command":{"type":"get_state"}}}));
    assert_eq!(reply["error"]["code"], -32600);
}
