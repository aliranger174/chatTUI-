//! Send requests through the full SDK path and inspect what the local server receives.
use crate::api::client::ApiClient;
use crate::api::providers::{HttpTimeouts, ProviderKind};
use crate::api::types::{
    CompletedTurn, CompletionRequest, Message, ReasoningEffort, Role, StreamEvent, ToolCall,
    ToolDefinition,
};
use crate::session::manager::{SessionManager, ToolCallRecord};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

async fn fixture(
    kind: ProviderKind,
    path: &str,
    replies: Vec<String>,
) -> (ApiClient, mpsc::Receiver<(String, Value)>) {
    let (base, rx) = serve_replies(kind, path, replies).await;
    (
        ApiClient::new(kind.build(
            if kind == ProviderKind::Ollama {
                String::new()
            } else {
                "fake".into()
            },
            base,
            HttpTimeouts::default(),
        )),
        rx,
    )
}

async fn serve_replies(
    kind: ProviderKind,
    path: &str,
    replies: Vec<String>,
) -> (String, mpsc::Receiver<(String, Value)>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}{path}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel(replies.len());
    tokio::spawn(async move {
        for reply in replies {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut headers).await.unwrap(), 0);
            }
            let len = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap_or(0);
            let mut body = vec![0; len];
            reader.read_exact(&mut body).await.unwrap();
            let body = if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body).unwrap()
            };
            tx.send((headers, body)).await.unwrap();
            let response = if reply.starts_with("HTTP/") {
                reply
            } else {
                let media = if kind == ProviderKind::Ollama {
                    "application/x-ndjson"
                } else {
                    "text/event-stream"
                };
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {media}\r\nConnection: close\r\n\r\n{reply}"
                )
            };
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    (base, rx)
}

fn request(model: &str) -> CompletionRequest {
    CompletionRequest::new(vec![Message::new(Role::User, "read two files")], model.into(), None)
        .with_tools(vec![ToolDefinition {
            name: "read_file".into(), description: "Read a file".into(),
            parameters: json!({"type":"object", "properties":{"path":{"type":"string"}}, "required":["path"]}),
        }])
}

async fn run(client: &ApiClient, req: CompletionRequest) -> anyhow::Result<CompletedTurn> {
    let (tx, mut rx) = mpsc::channel(32);
    let turn = client.stream_request(req, tx).await?;
    if turn.calls.is_empty() {
        assert_eq!(rx.recv().await, Some(StreamEvent::Delta("done".into())));
    }
    Ok(turn)
}

// Persist actual calls and two synthetic results, then build a follow-up from disk.
fn reload(provider: &str, mut req: CompletionRequest, turn: CompletedTurn) -> CompletionRequest {
    assert_eq!(turn.calls.len(), 2);
    let mut sessions = SessionManager::for_tests();
    sessions
        .add_message("user", &req.messages[0].content)
        .unwrap();
    let records = turn
        .calls
        .iter()
        .map(|call| ToolCallRecord {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
            signature: call.signature.clone(),
        })
        .collect();
    sessions
        .add_assistant_with_tools(String::new(), None, None, records, provider, &req.model)
        .unwrap();
    for (call, result) in turn.calls.iter().zip(["ONE", "TWO"]) {
        sessions.add_tool_result(&call.id, result, false).unwrap();
    }
    let saved = sessions.reload_for_tests();
    req.messages = saved
        .messages
        .into_iter()
        .map(|m| {
            let tool_calls = m.tool_calls.as_ref().map(|calls| {
                calls
                    .iter()
                    .map(|c| ToolCall {
                        id: c.id.clone(),
                        name: c.name.clone(),
                        arguments: c.arguments.clone(),
                        signature: m
                            .replay_signature(c, provider, &req.model)
                            .map(str::to_owned),
                    })
                    .collect()
            });
            Message {
                role: Role::from(m.role.as_str()),
                content: m.content,
                tool_call_id: m.tool_call_id,
                tool_calls,
            }
        })
        .collect();
    req
}

fn openai(delta: Value, reason: &str) -> String {
    let frame = json!({"choices":[{"index":0, "delta":delta, "finish_reason":reason}]});
    format!("data: {frame}\n\ndata: [DONE]\n\n")
}

#[test]
fn endpoints_keep_paths_and_queries_and_only_direct_openai_disables_storage() {
    use super::{endpoint_url, is_direct_openai};
    for base in [
        "https://host/proxy/v1?project=a%20b/",
        "https://host/proxy/v1/?project=a%20b/",
    ] {
        for path in ["", "chat/completions", "models"] {
            assert_eq!(
                endpoint_url(base, path).unwrap().as_str(),
                format!("https://host/proxy/v1/{path}?project=a%20b/")
            );
        }
    }
    for invalid in [
        "/relative",
        "file:///tmp/data",
        "https://host/#fragment",
        "https://name@host/",
    ] {
        assert!(endpoint_url(invalid, "models").is_err());
    }
    for (base, direct) in [
        ("https://api.openai.com/v1", true),
        ("https://api.openai.com/v1/?project=one", true),
        ("https://gateway.example/deep/v1?project=one/", false),
    ] {
        assert_eq!(
            is_direct_openai(&endpoint_url(base, "chat/completions").unwrap()),
            direct
        );
    }
}

#[tokio::test]
async fn model_picker_uses_configured_path_credentials_and_response_shape() {
    use ProviderKind::*;
    for (kind, auth, body, expected) in [
        (
            OpenAICompatible,
            "authorization: bearer fake",
            json!({"data":[{"id":"Z"},{"id":"a"}]}),
            ["a", "Z"],
        ),
        (
            OpenAIResponses,
            "authorization: bearer fake",
            json!({"data":[{"id":"Z"},{"id":"a"}]}),
            ["a", "Z"],
        ),
        (
            OpenAICompatible,
            "authorization: bearer fake",
            json!([{"id":"Z"},{"id":"a"}]),
            ["a", "Z"],
        ),
        (
            Anthropic,
            "x-api-key: fake",
            json!({"data":[{"id":"Z"},{"id":"a"}]}),
            ["a", "Z"],
        ),
        (
            Gemini,
            "x-goog-api-key: fake",
            json!({"models":[{"name":"models/Z"},{"displayName":"a"}]}),
            ["a", "models/Z"],
        ),
    ] {
        let (client, mut posts) =
            fixture(kind, "/proxy/v1?tenant=one", vec![body.to_string()]).await;
        assert_eq!(client.list_models().await.unwrap(), expected);
        let (headers, body) = posts.recv().await.unwrap();
        assert!(body.is_null());
        assert!(headers.starts_with("GET /proxy/v1/models?tenant=one HTTP/1.1"));
        let headers = headers.to_ascii_lowercase();
        assert!(headers.contains(auth));
        if kind == Anthropic {
            assert!(headers.contains("anthropic-version: 2023-06-01"));
        }
    }
}

#[tokio::test]
async fn model_picker_rejects_oversized_or_empty_lists() {
    let large = json!({"data":[{"id":"a".repeat(super::MAX_HTTP_BODY_BYTES)}]});
    let (client, _posts) = fixture(
        ProviderKind::OpenAICompatible,
        "/v1",
        vec![large.to_string(), r#"{"data":[]}"#.into()],
    )
    .await;
    assert!(client
        .list_models()
        .await
        .unwrap_err()
        .to_string()
        .contains("1 MiB"));
    assert!(client.list_models().await.is_err());
}

#[tokio::test]
async fn sdk_serializes_the_registered_shell_and_web_tool_schemas() {
    let answer = json!({"type":"text_delta","text":"done"});
    for (kind, reply, schema) in [
        (
            ProviderKind::OpenAICompatible,
            openai(json!({"content":"done"}), "stop"),
            "parameters",
        ),
        (
            ProviderKind::Anthropic,
            anthropic(
                &[(json!({"type":"text","text":""}), Some(answer))],
                "end_turn",
            ),
            "input_schema",
        ),
        (
            ProviderKind::Gemini,
            gemini(json!([{"text":"done"}]), true),
            "parametersJsonSchema",
        ),
    ] {
        let (client, mut posts) = fixture(kind, "/v1", vec![reply]).await;
        run(
            &client,
            request("fixture").with_tools(crate::tools::all_tools()),
        )
        .await
        .unwrap();
        let (_, body) = posts.recv().await.unwrap();
        let tools = &body["tools"];
        let definitions = if kind == ProviderKind::Gemini {
            &tools[0]["functionDeclarations"]
        } else {
            tools
        };
        for (name, key) in [
            ("web_search", "query"),
            ("fetch_url", "url"),
            ("bash", "command"),
        ] {
            let name = match (kind, name) {
                (ProviderKind::Anthropic, "web_search") => "chattui_web_search",
                _ => name,
            };
            let declaration = definitions
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool.get("function").unwrap_or(tool))
                .find(|tool| tool["name"] == name)
                .unwrap();
            assert_eq!(declaration[schema]["required"], json!([key]), "{kind:?}");
            if name == "bash" {
                let fields = &declaration[schema]["properties"];
                assert_eq!(fields["network"]["type"], "boolean", "{kind:?}");
                assert_eq!(fields["reason"]["type"], "string", "{kind:?}");
            }
        }
        if kind == ProviderKind::Anthropic {
            assert!(tools
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| tool["name"] != "web_search" && tool.get("type").is_none()));
        }
    }
}

#[tokio::test]
async fn anthropic_search_is_a_local_call_and_replays_with_its_wire_name() {
    let call = |id: &str, name: &str| {
        (
            json!({"type":"tool_use","id":id,"name":name,"input":{}}),
            Some(json!({"type":"input_json_delta","partial_json":r#"{"query":"rust"}"#})),
        )
    };
    let calls = anthropic(
        &[
            call("a", "chattui_web_search"),
            call("b", "chattui_web_search"),
        ],
        "tool_use",
    );
    let invalid = anthropic(&[call("c", "web_search")], "tool_use");
    let (client, mut posts) = fixture(ProviderKind::Anthropic, "/v1", vec![calls, invalid]).await;
    let req = request("claude-sonnet-5-5").with_tools(crate::tools::all_tools());
    let turn = run(&client, req.clone()).await.unwrap();
    assert!(turn.calls.iter().all(|call| call.name == "web_search"));
    let follow = reload("anthropic", req, turn);
    assert!(run(&client, follow).await.is_err());
    posts.recv().await.unwrap();
    let (_, body) = posts.recv().await.unwrap();
    assert_eq!(
        body["messages"][1]["content"][0]["name"],
        "chattui_web_search"
    );
}

#[tokio::test]
async fn compatible_chat_and_summary_preserve_route_auth_and_literal_model() {
    let calls = json!({"tool_calls":[
        {"index":0,"id":"a","type":"function","function":{"name":"read_file","arguments":r#"{"path":"a"}"#}},
        {"index":1,"id":"b","type":"function","function":{"name":"read_file","arguments":r#"{"path":"b"}"#}}
    ]});
    let answer = openai(json!({"content":"done"}), "stop");
    let (client, mut posts) = fixture(
        ProviderKind::OpenAICompatible,
        "/proxy/v1?tenant=fixture",
        vec![openai(calls, "tool_calls"), answer.clone(), answer],
    )
    .await;
    let req = request("custom-max").with_reasoning_effort(ReasoningEffort::XHigh);
    let turn = run(&client, req.clone()).await.unwrap();
    let follow = reload("custom", req, turn).with_reasoning_effort(ReasoningEffort::Max);
    run(&client, follow).await.unwrap();
    let summary = client
        .summarize(vec![Message::new(Role::User, "summarize")], "custom")
        .await
        .unwrap();
    assert_eq!(summary.0, "done");
    for i in 0..3 {
        let (headers, body) = posts.recv().await.unwrap();
        assert!(
            headers.starts_with("POST /proxy/v1/chat/completions?tenant=fixture HTTP/1.1"),
            "{headers}"
        );
        assert!(headers
            .to_ascii_lowercase()
            .contains("authorization: bearer fake"));
        assert!(body.get("store").is_none());
        if i == 2 {
            assert_eq!(body["model"], "custom");
            assert_eq!(body["max_tokens"], crate::context::SUMMARY_OUTPUT);
            assert!(body.get("tools").is_none());
            assert!(body.get("reasoning_effort").is_none());
        } else {
            assert_eq!(body["model"], "custom-max");
            assert_eq!(
                body["reasoning_effort"],
                if i == 0 { "xhigh" } else { "max" }
            );
            assert_eq!(body["max_tokens"], crate::context::OUTPUT_RESERVE);
            assert_eq!(body["tools"][0]["function"]["name"], "read_file");
        }
        if i == 1 {
            for (index, (id, result)) in [("a", "ONE"), ("b", "TWO")].iter().enumerate() {
                assert_eq!(body["messages"][1]["tool_calls"][index]["id"], *id);
                let response = &body["messages"][index + 2];
                assert_eq!(response["tool_call_id"], *id);
                assert_eq!(response["content"], *result);
            }
        }
    }
}

fn anthropic(blocks: &[(Value, Option<Value>)], finish: &str) -> String {
    let event = |data: Value| {
        format!(
            "event: {}\ndata: {data}\n\n",
            data["type"].as_str().unwrap()
        )
    };
    let mut stream = event(json!({"type":"message_start", "message":{"usage":{
        "input_tokens":7, "cache_read_input_tokens":5, "cache_creation_input_tokens":3
    }}}));
    for (index, (block, delta)) in blocks.iter().enumerate() {
        stream += &event(json!({"type":"content_block_start","index":index,"content_block":block}));
        if let Some(delta) = delta {
            stream += &event(json!({"type":"content_block_delta","index":index,"delta":delta}));
        }
        stream += &event(json!({"type":"content_block_stop","index":index}));
    }
    stream += &event(
        json!({"type":"message_delta","delta":{"stop_reason":finish}, "usage":{"output_tokens":9}}),
    );
    stream + &event(json!({"type":"message_stop"}))
}

#[tokio::test]
async fn anthropic_replays_empty_signed_and_redacted_blocks_and_both_results_after_reload() {
    let call = |id: &str| {
        (
            json!({"type":"tool_use","id":id,"name":"read_file","input":{}}),
            Some(json!({"type":"input_json_delta","partial_json":json!({"path":id}).to_string()})),
        )
    };
    let redacted = json!({"type":"redacted_thinking","data":"opaque"});
    let calls = anthropic(
        &[
            (
                json!({"type":"thinking","thinking":"","signature":"sig"}),
                Some(json!({"type":"signature_delta","signature":"-1"})),
            ),
            (redacted.clone(), None),
            call("a"),
            call("b"),
        ],
        "tool_use",
    );
    let answer = anthropic(
        &[(
            json!({"type":"text","text":""}),
            Some(json!({"type":"text_delta","text":"done"})),
        )],
        "end_turn",
    );
    let (client, mut posts) = fixture(ProviderKind::Anthropic, "/v1", vec![calls, answer]).await;
    let req = request("claude-sonnet-5-5").with_reasoning_effort(ReasoningEffort::XHigh);
    let turn = run(&client, req.clone()).await.unwrap();
    assert_eq!(turn.usage.unwrap().prompt_tokens, 15);
    assert_eq!(turn.usage.unwrap().completion_tokens, 9);
    let follow = reload("anthropic", req, turn).with_reasoning_effort(ReasoningEffort::Max);
    run(&client, follow).await.unwrap();
    let (headers, first) = posts.recv().await.unwrap();
    assert!(
        headers.starts_with("POST /v1/messages HTTP/1.1"),
        "{headers}"
    );
    assert!(headers.to_ascii_lowercase().contains("x-api-key: fake"));
    let (_, second) = posts.recv().await.unwrap();
    for (body, effort) in [(&first, "xhigh"), (&second, "max")] {
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], effort);
        assert_eq!(body["max_tokens"], crate::context::OUTPUT_RESERVE);
    }
    let parts = &second["messages"][1]["content"];
    assert_eq!(
        parts[0],
        json!({"type":"thinking", "thinking":"", "signature":"sig-1"})
    );
    assert_eq!(parts[1], redacted);
    for (index, (id, result)) in [("a", "ONE"), ("b", "TWO")].iter().enumerate() {
        assert_eq!(parts[index + 2]["id"], *id);
        let block = &second["messages"][2]["content"][index];
        assert_eq!(block["tool_use_id"], *id);
        assert_eq!(block["content"], *result);
    }
}

fn gemini(parts: Value, done: bool) -> String {
    let mut candidate = json!({"content":{"role":"model", "parts":parts}});
    if done {
        candidate["finishReason"] = json!("STOP");
    }
    format!("data: {}\n\n", json!({"candidates":[candidate]}))
}

#[tokio::test]
async fn gemini_ambiguous_split_and_snapshot_calls_do_not_produce_an_executable_turn() {
    let a =
        json!({"functionCall":{"name":"read_file", "args":{"path":"a"}},"thoughtSignature":"sig"});
    let b = json!({"functionCall":{"name":"read_file", "args":{"path":"b"}}});
    for next in [json!([b]), json!([a, b])] {
        let stream = gemini(json!([a]), false) + &gemini(next, true);
        let (client, mut posts) = fixture(ProviderKind::Gemini, "/v1beta", vec![stream]).await;
        let error = run(&client, request("gemini-3-flash")).await.unwrap_err();
        assert!(error.to_string().contains("duplicate"), "{error}");
        assert!(posts.try_recv().is_ok());
    }
}

#[tokio::test]
async fn gemini_replays_provider_ids_and_signatures_with_grouped_results_after_reload() {
    let parts = json!([
        {"functionCall":{"id":"a", "name":"read_file", "args":{"path":"a"}},"thoughtSignature":"sig-a"},
        {"functionCall":{"id":"b", "name":"read_file", "args":{"path":"b"}},"thoughtSignature":"sig-b"}
    ]);
    let (client, mut posts) = fixture(
        ProviderKind::Gemini,
        "/v1beta",
        vec![
            gemini(parts.clone(), true),
            gemini(json!([{"text":"done"}]), true),
        ],
    )
    .await;
    let req = request("models/gemini-3-flash").with_reasoning_effort(ReasoningEffort::Low);
    let turn = run(&client, req.clone()).await.unwrap();
    run(&client, reload("gemini", req, turn)).await.unwrap();
    let (headers, body) = posts.recv().await.unwrap();
    assert!(
        headers.starts_with(
            "POST /v1beta/models/gemini-3-flash:streamGenerateContent?alt=sse HTTP/1.1"
        ),
        "{headers}"
    );
    assert!(headers
        .to_ascii_lowercase()
        .contains("x-goog-api-key: fake"));
    assert_eq!(
        body["generationConfig"]["maxOutputTokens"],
        crate::context::OUTPUT_RESERVE
    );
    assert_eq!(
        body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "LOW"
    );
    let (_, follow) = posts.recv().await.unwrap();
    assert_eq!(follow["contents"][1]["parts"], parts);
    assert_eq!(follow["contents"][2]["role"], "user");
    for (index, (id, result)) in [("a", "ONE"), ("b", "TWO")].iter().enumerate() {
        let response = &follow["contents"][2]["parts"][index]["functionResponse"];
        assert_eq!(response["id"], *id);
        assert_eq!(response["name"], "read_file");
        assert_eq!(response["response"]["content"], *result);
    }
}

#[path = "transport_tests.rs"]
mod transport;
