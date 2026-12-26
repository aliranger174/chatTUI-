use super::*;
use crate::api::types::Failure;
use std::time::Duration;

#[tokio::test]
async fn openai_responses_uses_its_endpoint_and_streams_text_with_usage() {
    let reply = format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\n",
        json!({"type":"response.reasoning_summary_text.delta", "delta":"thinking"}),
        json!({"type":"response.output_text.delta", "delta":"done"}),
        json!({"type":"response.completed", "response":{
            "id":"resp_1", "status":"completed", "model":"fixture", "output":[],
            "usage":{"input_tokens":17, "output_tokens":4, "total_tokens":21}
        }})
    );
    let (client, mut posts) = fixture(
        ProviderKind::OpenAIResponses,
        "/proxy/v1?tenant=one",
        vec![reply],
    )
    .await;

    let (tx, mut rx) = mpsc::channel(8);
    let turn = client.stream_request(request("fixture"), tx).await.unwrap();
    assert!(turn.calls.is_empty());
    assert_eq!(turn.usage.unwrap().prompt_tokens, 17);
    assert_eq!(turn.usage.unwrap().completion_tokens, 4);
    assert_eq!(
        rx.recv().await,
        Some(StreamEvent::Reasoning("thinking".into()))
    );
    assert_eq!(rx.recv().await, Some(StreamEvent::Delta("done".into())));
    assert!(rx.try_recv().is_err());

    let (headers, body) = posts.recv().await.unwrap();
    assert!(headers.starts_with("POST /proxy/v1/responses?tenant=one HTTP/1.1"));
    assert_eq!(body["store"], false);
    assert_eq!(body["model"], "fixture");
    assert!(body["stream"].as_bool().unwrap());
    assert!(body["input"].as_array().is_some());
    assert!(body["max_output_tokens"].as_u64().is_some());
    assert_eq!(body["reasoning"]["summary"], "detailed");
    assert!(body.get("messages").is_none());
}

#[tokio::test]
async fn builtin_openai_provider_routes_through_responses() {
    use crate::config::Config;

    let reply = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"type":"response.output_text.delta", "delta":"done"}),
        json!({"type":"response.completed", "response":{
            "id":"resp_1", "status":"completed", "model":"fixture", "output":[]
        }})
    );
    let (base, mut posts) = serve_replies(ProviderKind::OpenAIResponses, "/v1", vec![reply]).await;
    let config = Config {
        model: "fixture".into(),
        api_key: Some("fake".into()),
        base_url: base,
        ..Config::default()
    };

    let client = config.api_client();
    run(&client, request("fixture")).await.unwrap();
    let (headers, _) = posts.recv().await.unwrap();
    assert!(headers.starts_with("POST /v1/responses HTTP/1.1"));
}

#[tokio::test]
async fn openai_responses_reports_output_limit_for_incomplete_generation() {
    let reply = format!(
        "data: {}\n\n",
        json!({"type":"response.incomplete", "response":{
            "id":"resp_1", "status":"incomplete", "model":"fixture",
            "incomplete_details":{"reason":"max_output_tokens"}, "output":[]
        }})
    );
    let (client, _posts) = fixture(ProviderKind::OpenAIResponses, "/v1", vec![reply]).await;

    let error = run(&client, request("fixture")).await.unwrap_err();
    assert!(error.to_string().contains("output token limit reached"));
}

#[tokio::test]
async fn openai_responses_recovers_identified_calls_from_an_interrupted_stream() {
    use crate::api::error::TruncatedTools;
    let reply = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"type":"response.output_item.added", "output_index":0, "item":{
            "id":"fc_1", "type":"function_call", "call_id":"call_1",
            "name":"read_file", "arguments":""
        }}),
        json!({"type":"response.function_call_arguments.delta", "output_index":0, "delta":"{"})
    );
    let (client, _posts) = fixture(ProviderKind::OpenAIResponses, "/v1", vec![reply]).await;

    let error = run(&client, request("fixture")).await.unwrap_err();
    assert!(error.is::<TruncatedTools>(), "{error}");
}

#[tokio::test]
async fn openai_responses_rejects_incomplete_tool_arguments_from_terminal_output() {
    use crate::api::error::TruncatedTools;
    let reply = format!(
        "data: {}\n\n",
        json!({"type":"response.incomplete", "response":{
            "id":"resp_1", "status":"incomplete", "model":"fixture",
            "incomplete_details":{"reason":"max_output_tokens"},
            "output":[{"type":"function_call", "call_id":"call_1",
                "name":"read_file", "arguments":"{"}]
        }})
    );
    let (client, _posts) = fixture(ProviderKind::OpenAIResponses, "/v1", vec![reply]).await;

    let error = run(&client, request("fixture")).await.unwrap_err();
    assert!(error.is::<TruncatedTools>(), "{error}");
}

#[tokio::test]
async fn openai_responses_tool_calls_replay_as_function_call_items() {
    let args = r#"{"path":"a"}"#;
    let reasoning = json!({
        "id":"rs_1", "type":"reasoning", "encrypted_content":"enc_1", "summary":[]
    });
    let call = json!({
        "id":"fc_1", "type":"function_call", "call_id":"call_1",
        "name":"read_file", "arguments":args
    });
    let first = format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: {}\n\ndata: {}\n\n",
        json!({"type":"response.output_item.done", "output_index":0, "item":reasoning}),
        json!({"type":"response.output_item.added", "output_index":1, "item":{
            "id":"fc_1", "type":"function_call", "call_id":"call_1",
            "name":"read_file", "arguments":""
        }}),
        json!({"type":"response.function_call_arguments.delta", "output_index":1, "delta":args}),
        json!({"type":"response.output_item.done", "output_index":1, "item":call}),
        json!({"type":"response.completed", "response":{
            "id":"resp_1", "status":"completed", "model":"fixture", "output":[reasoning, call]
        }})
    );
    let second = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"type":"response.output_text.delta", "delta":"done"}),
        json!({"type":"response.completed", "response":{
            "id":"resp_2", "status":"completed", "model":"fixture", "output":[]
        }})
    );
    let (client, mut posts) =
        fixture(ProviderKind::OpenAIResponses, "/v1", vec![first, second]).await;

    let first_turn = run(&client, request("fixture")).await.unwrap();
    assert_eq!(first_turn.calls.len(), 1);
    assert_eq!(first_turn.calls[0].id, "call_1");
    assert_eq!(first_turn.calls[0].name, "read_file");
    assert_eq!(first_turn.calls[0].arguments, args);
    assert_eq!(first_turn.calls[0].signature.as_deref(), Some("[\"enc_1\"]"));

    let mut follow_up = request("fixture");
    follow_up.messages = vec![
        Message::new(Role::User, "read two files"),
        Message::new(Role::Assistant, "").with_tool_calls(first_turn.calls),
        Message::tool_result("call_1", "file contents"),
    ];
    assert!(run(&client, follow_up).await.unwrap().calls.is_empty());

    let (_, first_body) = posts.recv().await.unwrap();
    let (_, follow_up_body) = posts.recv().await.unwrap();
    assert!(first_body["input"].as_array().is_some());
    let input = follow_up_body["input"].as_array().unwrap();
    assert!(input.iter().any(|item| item["type"] == "function_call"));
    assert!(input.iter().any(|item| {
        item["type"] == "reasoning" && item["encrypted_content"] == "enc_1"
    }));
    assert!(input
        .iter()
        .any(|item| item["type"] == "function_call_output"));
}

#[tokio::test]
async fn large_write_reaches_disk_intact_and_the_agent_receives_the_result() {
    use crate::app::App;
    use crate::config::{Config, CustomProvider};

    let content = format!("{}\n\"quoted\"\\end\n", "界".repeat(700_000));
    let arguments = json!({"path":"large.txt", "content":content}).to_string();
    let calls = json!({"tool_calls":[{"index":0,"id":"w","function":{
        "name":"write_file", "arguments":arguments
    }}]});
    let (base, mut posts) = serve_replies(
        ProviderKind::OpenAICompatible,
        "/v1",
        vec![
            openai(calls, "tool_calls"),
            openai(json!({"content":"done"}), "stop"),
        ],
    )
    .await;
    let mut app = App::new(
        Config {
            provider: "fixture".into(),
            model: "fixture".into(),
            api_key: Some("fake".into()),
            base_url: base,
            custom_providers: vec![CustomProvider {
                id: "fixture".into(),
                name: None,
                protocol: Default::default(),
                api_type: Default::default(),
                base_url: String::new(),
                api_key: None,
                model: None,
            }],
            ..Config::default()
        },
        SessionManager::for_tests(),
    );
    let root = std::env::temp_dir().join(format!("chat-tui-write-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    app.sandbox.set_target(root.to_str().unwrap()).unwrap();
    app.sessions.add_message("user", "write the file").unwrap();
    app.start_stream().unwrap();
    let mut reviewed = false;
    tokio::time::timeout(Duration::from_secs(20), async {
        while app.streaming {
            app.receive_token().await;
            if let Some(approval) = app.approval_request() {
                assert!(!reviewed && !root.join("large.txt").exists());
                assert!(matches!(&approval.review, crate::sandbox::Review::File { after, .. } if *after == content));
                reviewed = true;
                app.answer_approval(true);
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    assert!(reviewed);
    let actual = std::fs::read_to_string(root.join("large.txt"));
    std::fs::remove_dir_all(root).unwrap();
    assert!(actual.is_ok_and(|text| text == content));
    let (_, first) = posts.try_recv().unwrap();
    assert!(first.get("max_tokens").is_none() && first.get("max_completion_tokens").is_none());
    let (_, follow) = posts.try_recv().unwrap();
    let messages = follow["messages"].as_array().unwrap();
    let call = &messages[messages.len() - 2]["tool_calls"][0];
    assert_eq!(call["id"], "w");
    let args: Value =
        serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(args["path"], "large.txt");
    assert!(args["content"].as_str().unwrap().contains("omitted"));
    assert_eq!(messages.last().unwrap()["content"], "wrote large.txt (+2)");
    let saved =
        std::mem::replace(&mut app.sessions, SessionManager::for_tests()).reload_for_tests();
    assert!(saved.messages[1].tool_calls.as_ref().unwrap()[0].arguments == arguments);
    assert_eq!(saved.messages.last().unwrap().content, "done");
}

#[tokio::test]
async fn an_incomplete_model_list_does_not_show_gateway_query_values() {
    let reply = "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{";
    let (client, _posts) = fixture(
        ProviderKind::OpenAICompatible,
        "/v1?tenant=private-value",
        vec![reply.into()],
    )
    .await;
    let error = client.list_models().await.unwrap_err();
    assert!(!format!("{error:#}").contains("private-value"));
}

#[tokio::test]
async fn a_converted_request_over_the_shared_limit_allows_context_recovery() {
    let backend = ProviderKind::OpenAICompatible.build(
        "fake".into(),
        "http://127.0.0.1:9/v1".into(),
        HttpTimeouts::default(),
    );
    let mut req = request("fixture");
    let args = json!({"path":"a", "content":"x".repeat(crate::api::types::MAX_REQUEST_BYTES - 80)});
    req.messages.push(
        Message::new(Role::Assistant, "").with_tool_calls(vec![ToolCall::new(
            "w",
            "write_file",
            args.to_string(),
        )]),
    );
    req.messages.push(Message::tool_result("w", "wrote a (+1)"));
    let (tx, _rx) = mpsc::channel(1);
    let error = backend.stream_completion(&req, tx).await.unwrap_err();
    assert!(matches!(error, Failure::ContextLimit(_)), "{error:?}");
}

#[tokio::test]
async fn read_only_requests_keep_the_smaller_frame_budget() {
    let reply = openai(
        json!({"content":"done", "extra":"x".repeat(2 * 1024 * 1024)}),
        "stop",
    );
    let (client, _posts) = fixture(ProviderKind::OpenAICompatible, "/v1", vec![reply]).await;
    let err = run(&client, request("fixture")).await.unwrap_err();
    assert!(err.to_string().contains("frame exceeded 2 MiB"));
}

#[tokio::test]
async fn write_requests_leave_output_length_to_the_provider_and_stream_anthropic_input() {
    for (kind, reply) in [
        (
            ProviderKind::Anthropic,
            anthropic(
                &[(
                    json!({"type":"text","text":""}),
                    Some(json!({"type":"text_delta", "text":"done"})),
                )],
                "end_turn",
            ),
        ),
        (ProviderKind::Gemini, gemini(json!([{"text":"done"}]), true)),
        (
            ProviderKind::Ollama,
            "{\"message\":{\"content\":\"done\"},\"done\":true,\"done_reason\":\"stop\"}\n".into(),
        ),
    ] {
        let (client, mut posts) = fixture(kind, "/", vec![reply]).await;
        run(
            &client,
            request("fixture").with_tools(crate::tools::all_tools()),
        )
        .await
        .unwrap();
        let (_, body) = posts.recv().await.unwrap();
        match kind {
            ProviderKind::Anthropic => {
                assert!(body["max_tokens"].as_u64().unwrap() > 8192);
                for tool in body["tools"].as_array().unwrap() {
                    assert_eq!(
                        tool["eager_input_streaming"] == true,
                        tool["name"] == "write_file"
                    );
                }
            }
            ProviderKind::Gemini => assert!(body["generationConfig"]["maxOutputTokens"].is_null()),
            ProviderKind::Ollama => assert!(body["options"]["num_predict"].is_null()),
            _ => unreachable!(),
        }
    }
}

#[tokio::test]
async fn gateway_clean_close_accepts_only_finished_text_and_keeps_usage() {
    let answer = json!({"choices":[{"delta":{"content":"done"}}]});
    let stop = json!({"choices":[{"delta":{},"finish_reason":"stop"}]});
    let usage = json!({"choices":[{"delta":{"content":null}}],"usage":{"prompt_tokens":17,"completion_tokens":4}});
    let chat = format!("data: {answer}\n\ndata: {stop}\n\ndata: {usage}\n\n");
    let summary = openai(json!({"content":"done"}), "stop").replace("\n\ndata: [DONE]\n\n", "");
    let (client, _posts) =
        fixture(ProviderKind::OpenAICompatible, "/v1", vec![chat, summary]).await;
    let turn = run(&client, request("fixture")).await.unwrap();
    assert!(turn.calls.is_empty());
    assert_eq!(turn.usage.unwrap().prompt_tokens, 17);
    assert_eq!(turn.usage.unwrap().completion_tokens, 4);
    let (text, _, _) = client
        .summarize(request("fixture").messages, "fixture")
        .await
        .unwrap();
    assert_eq!(text, "done");
}

#[tokio::test]
async fn gateway_empty_fields_on_continuations_leave_the_call_intact() {
    let start = json!({"choices":[{"delta":{"tool_calls":[
        {"index":4,"id":"a","function":{"name":"read_file","arguments":"{"}}
    ]}, "finish_reason":""}]});
    let last = openai(
        json!({"tool_calls":[{"index":4,"id":"","function":{"name":"","arguments":r#""path":"second"}"#}}]}),
        "tool_calls",
    );
    let (client, _posts) = fixture(
        ProviderKind::OpenAICompatible,
        "/v1",
        vec![format!("data: {start}\n\n{last}")],
    )
    .await;
    let turn = run(&client, request("fixture")).await.unwrap();
    assert_eq!(
        turn.calls,
        [ToolCall::new("a", "read_file", r#"{"path":"second"}"#)]
    );
}

#[tokio::test]
async fn gateway_anonymous_arguments_require_one_unambiguous_call() {
    let first = json!({"id":"a","function":{"name":"read_file","arguments":"{"}});
    let other = json!({"id":"b","function":{"name":"read_file","arguments":r#"{"path":"b"}"#}});
    let end = openai(
        json!({"tool_calls":[{"function":{"arguments":r#""path":"a"}"#}}]}),
        "tool_calls",
    );
    for (calls, ambiguous) in [(json!([first]), false), (json!([other, first]), true)] {
        let start = json!({"choices":[{"delta":{"tool_calls":calls}}]});
        let reply = format!("data: {start}\n\n{end}");
        let (client, _posts) = fixture(ProviderKind::OpenAICompatible, "/v1", vec![reply]).await;
        let turn = run(&client, request("fixture")).await;
        if ambiguous {
            assert!(turn.is_err());
        } else {
            assert_eq!(
                turn.unwrap().calls,
                [ToolCall::new("a", "read_file", r#"{"path":"a"}"#)]
            );
        }
    }
}

#[test]
fn direct_openai_text_still_requires_done() {
    let checks = super::super::FrameChecks {
        finish_reason: Some("stop".into()),
        ..Default::default()
    };
    assert!(checks
        .eof(genai::adapter::AdapterKind::OpenAI, true, true)
        .is_err());
}

#[tokio::test]
async fn gateway_tool_recovery_is_limited_to_identifiable_offered_calls() {
    use crate::api::error::TruncatedTools;
    let chunk = json!({"choices":[{"delta":{"content":"Checking.","tool_calls":[
        {"id":"a","index":0,"function":{"name":"read_file","arguments":"{"}}
    ]}}]});
    let stream = format!("data: {chunk}\n\n");
    for (reply, recover) in [
        (format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 10000\r\nConnection: close\r\n\r\n{stream}"), true),
        (stream.replace("read_file", "not_offered"), false),
        (format!("{stream}data: {{\"error\":{{\"message\":\"overloaded\"}}}}\n\n"), false),
        (format!("{stream}data: {{bad\n\n"), false),
        (format!("{stream}{}", openai(json!({}), "content_filter")), false),
    ] {
        let (client, _posts) = fixture(ProviderKind::OpenAICompatible, "/v1", vec![reply.clone()]).await;
        let error = run(&client, request("fixture")).await.unwrap_err();
        assert_eq!(error.is::<TruncatedTools>(), recover, "{reply}: {error}");
    }
}

#[tokio::test]
async fn gateway_clean_close_does_not_hide_partial_or_conflicting_output() {
    let done = openai(json!({"content":"done"}), "stop").replace("data: [DONE]\n\n", "");
    let partial = "data: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\n";
    for reply in [
        partial.to_string(),
        done.replace("stop", "length"),
        done.replace("stop", "content_filter"),
        done.replace("content", "reasoning_content"),
        done.replace("done", " "),
        done.replace("\"content\"", "\"function_call\":{},\"content\""),
        done.replace("\"index\":0", "\"index\":1"),
        format!("{done}{partial}"),
        format!("{done}data: {{\"error\":{{\"message\":\"overloaded\"}}}}\n\n"),
        format!("{done}data: {{broken\n\n"),
    ] {
        let (client, _posts) =
            fixture(ProviderKind::OpenAICompatible, "/v1", vec![reply.clone()]).await;
        assert!(run(&client, request("fixture")).await.is_err(), "{reply}");
    }
}

#[tokio::test]
async fn gateway_keepalives_do_not_break_an_answer_or_hide_malformed_data() {
    let start = "data: {\"choices\":[{\"delta\":{\"content\":\"do\"}}]}\n\n";
    let end = openai(json!({"content":"ne"}), "stop");
    for (frame, success) in [("ping", true), ("keep-alive", true), ("{bad", false)] {
        let stream = format!("{start}data: {frame}\n\n{end}");
        let (client, _posts) = fixture(ProviderKind::OpenAICompatible, "/v1", vec![stream]).await;
        let (tx, mut rx) = mpsc::channel(8);
        let result = client.stream_request(request("fixture"), tx).await;
        if success {
            result.unwrap();
            assert_eq!(rx.recv().await, Some(StreamEvent::Delta("do".into())));
            assert_eq!(rx.recv().await, Some(StreamEvent::Delta("ne".into())));
        } else {
            assert!(result.unwrap_err().to_string().contains("JSON"));
        }
    }
}

#[tokio::test]
async fn gateway_truncated_tool_after_text_sends_only_an_error_then_continues() {
    use crate::app::App;
    use crate::config::{Config, CustomProvider};

    let chunk = json!({"choices":[{"delta":{"content":"Checking.","tool_calls":[
        {"id":"c1","index":0,"function":{"name":"read_file","arguments":r#"{"path":"unfinished"#}}
    ]}}]});
    for end in [
        "",
        "data: {\"choices\":",
        "data: [DONE]\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
    ] {
        let (base, mut posts) = serve_replies(
            ProviderKind::OpenAICompatible,
            "/v1",
            vec![
                format!("data: {chunk}\n\n{end}"),
                openai(json!({"content":"done"}), "stop"),
            ],
        )
        .await;
        let config = Config {
            provider: "fixture".into(),
            model: "fixture".into(),
            api_key: Some("fake".into()),
            base_url: base,
            custom_providers: vec![CustomProvider {
                id: "fixture".into(),
                name: None,
                protocol: Default::default(),
                api_type: Default::default(),
                base_url: String::new(),
                api_key: None,
                model: None,
            }],
            ..Config::default()
        };
        let mut app = App::new(config, SessionManager::for_tests());
        app.sandbox
            .set_target(std::env::temp_dir().to_str().unwrap())
            .unwrap();
        app.sessions.add_message("user", "test").unwrap();
        app.start_stream().unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while app.streaming {
                app.receive_token().await;
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        posts.try_recv().unwrap();
        let (_, follow) = posts
            .try_recv()
            .unwrap_or_else(|_| panic!("no follow-up for {end:?}: {:?}", app.cells));
        let messages = follow["messages"].as_array().unwrap();
        let assistant = &messages[messages.len() - 2];
        assert_eq!(assistant["content"], "Checking.");
        assert_eq!(assistant["tool_calls"][0]["function"]["arguments"], "{}");
        let result = messages.last().unwrap();
        assert_eq!(result["tool_call_id"], "c1");
        assert!(result["content"].as_str().unwrap().contains("truncated"));
        assert!(!follow.to_string().contains("unfinished"));
        assert_eq!(
            app.sessions.current().messages.last().unwrap().content,
            "done"
        );
    }
}

#[tokio::test]
async fn incomplete_and_truncated_streams_never_return_tools() {
    let calls = json!({"tool_calls":[{"index":0, "id":"one","function":{"name":"read_file","arguments":r#"{"path":"x"}"#}}]});
    let complete = openai(calls.clone(), "tool_calls");
    for reply in [
        complete.replace("data: [DONE]\n\n", ""),
        openai(calls.clone(), "length"),
        openai(calls.clone(), "stop"),
        openai(calls, ""),
        openai(json!({}), "tool_calls"),
        openai(json!({"reasoning_content":"thinking"}), "stop"),
        String::from("data: [DONE]\n\n"),
    ] {
        let (client, _posts) = fixture(ProviderKind::OpenAICompatible, "/v1", vec![reply]).await;
        assert!(run(&client, request("fixture")).await.is_err());
    }
}

#[tokio::test]
async fn split_tool_arguments_keep_their_indexes_and_trailing_usage() {
    let first = json!({"choices":[{"delta":{"tool_calls":[
        {"index":0,"id":"a","function":{"name":"read_file","arguments":"{"}},
        {"index":1,"id":"b","function":{"name":"read_file","arguments":"{"}}
    ]}}]});
    let last = json!({"choices":[{"finish_reason":"tool_calls","delta":{"tool_calls":[
        {"index":1,"function":{"arguments":r#""path":"second"}"#}},
        {"index":0,"function":{"arguments":r#""path":"first"}"#}}
    ]}}]});
    let usage = json!({"choices":[],"usage":{"prompt_tokens":17,"completion_tokens":4}});
    let reply = format!("data: {first}\n\ndata: {last}\n\ndata: {usage}\n\ndata: [DONE]\n\n");
    let (client, _posts) = fixture(ProviderKind::OpenAICompatible, "/v1", vec![reply]).await;
    let turn = run(&client, request("fixture")).await.unwrap();
    assert_eq!(
        turn.calls,
        [
            ToolCall::new("a", "read_file", r#"{"path":"first"}"#),
            ToolCall::new("b", "read_file", r#"{"path":"second"}"#),
        ]
    );
    assert_eq!(turn.usage.unwrap().prompt_tokens, 17);
    assert_eq!(turn.usage.unwrap().completion_tokens, 4);
}

#[tokio::test]
async fn gemini_incomplete_or_truncated_calls_cannot_execute() {
    let call = json!([{"functionCall":{"id":"a","name":"read_file","args":{"path":"a"}}}]);
    let complete = gemini(call.clone(), true);
    for reply in [
        gemini(call, false),
        complete.replace("STOP", "MAX_TOKENS") + &complete,
    ] {
        let (client, _posts) = fixture(ProviderKind::Gemini, "/v1beta", vec![reply]).await;
        assert!(run(&client, request("gemini-2.5-flash")).await.is_err());
    }
}

#[tokio::test]
async fn gemini_requires_one_complete_candidate_and_unambiguous_function_parts() {
    let parts = json!([{"functionCall":{"id":"a","name":"read_file","args":{"path":"a"}}}]);
    let start = gemini(parts.clone(), false);
    for tail in [
        json!([{"content":{"parts":{}},"finishReason":"STOP"}]),
        json!([{"content":{"parts":[{"text":123}]},"finishReason":"STOP"}]),
        json!([{"content":{"parts":[{}]},"finishReason":"STOP"}]),
        json!([{"content":{"parts":[{"toolCall":{},"functionCall":{"name":"read_file","args":{"path":"b"}}}]},"finishReason":"STOP"}]),
        json!([{"content":{"parts":[{"thought":"false","text":"text"}]},"finishReason":"STOP"}]),
        json!([{"finishReason":"STOP"}, {"content":{"parts":parts}}]),
        json!([{"index":1,"finishReason":"STOP"}]),
        json!([{"content":{"parts":[null]},"finishReason":"STOP"}]),
    ] {
        let reply = format!("{start}data: {}\n\n", json!({"candidates":tail}));
        let (client, _posts) = fixture(ProviderKind::Gemini, "/v1beta", vec![reply]).await;
        assert!(
            run(&client, request("gemini-2.5-flash")).await.is_err(),
            "{tail}"
        );
    }
    for extra in [
        json!({"id":false}),
        json!({"willContinue":true}),
        json!({"partialArgs":[]}),
    ] {
        let mut incomplete = parts.clone();
        incomplete[0]["functionCall"]
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let (client, _posts) = fixture(
            ProviderKind::Gemini,
            "/v1beta",
            vec![gemini(incomplete, true)],
        )
        .await;
        assert!(
            run(&client, request("gemini-2.5-flash")).await.is_err(),
            "{extra}"
        );
    }
    for candidate in [
        json!({"finishReason":"STOP"}),
        json!({"content":{"role":"model"},"finishReason":"STOP"}),
    ] {
        let tail = json!({"candidates":[candidate],"usageMetadata":{"promptTokenCount":12}});
        let (client, _posts) = fixture(
            ProviderKind::Gemini,
            "/v1beta",
            vec![format!("{start}data: {tail}\n\n")],
        )
        .await;
        let turn = run(&client, request("gemini-2.5-flash")).await.unwrap();
        assert_eq!(turn.calls.len(), 1);
        assert_eq!(turn.usage.unwrap().prompt_tokens, 12);
    }
}

#[tokio::test]
async fn a_later_tool_finish_cannot_override_a_truncation() {
    let calls = json!({"tool_calls":[{"index":0, "id":"one","function":{"name":"read_file","arguments":r#"{"path":"x"}"#}}]});
    let truncated = json!({"choices":[{"delta":{},"finish_reason":"length"}]});
    let reply = format!("data: {truncated}\n\n{}", openai(calls, "tool_calls"));
    let (client, _posts) = fixture(ProviderKind::OpenAICompatible, "/v1", vec![reply]).await;
    assert!(run(&client, request("fixture")).await.is_err());
}

#[tokio::test]
async fn anthropic_truncation_cannot_be_overwritten_by_tool_use() {
    let calls = anthropic(
        &[(
            json!({"type":"tool_use","id":"a","name":"read_file","input":{}}),
            Some(json!({"type":"input_json_delta","partial_json":r#"{"path":"a"}"#})),
        )],
        "tool_use",
    );
    let earlier = json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"}});
    let reply = calls.replace(
        "event: message_delta",
        &format!("event: message_delta\ndata: {earlier}\n\nevent: message_delta"),
    );
    let (client, _posts) = fixture(ProviderKind::Anthropic, "/v1", vec![reply]).await;
    assert!(run(&client, request("claude-sonnet-5-5")).await.is_err());
}

#[tokio::test]
async fn a_closed_receiver_cancels_backoff() {
    for kind in [
        ProviderKind::OpenAICompatible,
        ProviderKind::Anthropic,
        ProviderKind::Gemini,
        ProviderKind::Ollama,
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let client = ApiClient::new(kind.build("fake".into(), base, HttpTimeouts::default()));
        let (tx, mut rx) = mpsc::channel(4);
        let task = tokio::spawn(async move { client.stream_request(request("fixture"), tx).await });
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = socket.read(&mut [0; 4096]).await.unwrap();
        socket
            .write_all(
                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 300\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(StreamEvent::Retry { wait_ms: 8000, .. })
        ));
        drop(rx);
        assert!(tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .unwrap()
            .unwrap()
            .is_err());
    }
}

#[tokio::test]
async fn a_malformed_or_ignored_tool_cannot_leave_an_executable_subset() {
    let valid =
        json!({"index":0,"id":"a","function":{"name":"read_file","arguments":r#"{"path":"a"}"#}});
    let mut replies = vec![];
    for bad in [
        json!(null),
        json!({"id":"b"}),
        json!({"index":1,"function":{}}),
        json!({"index":0,"id":"b","function":{"name":"read_file","arguments":""}}),
        json!({"index":0,"id":"b","function":{"arguments":""}}),
        json!({"index":0,"id":"a","function":{"name":"write_file","arguments":""}}),
        json!({"index":0,"id":false,"function":{"arguments":""}}),
        json!({"index":0,"type":"custom","function":{"arguments":""}}),
    ] {
        replies.push(openai(json!({"tool_calls":[valid,bad]}), "tool_calls"));
    }
    let snapshot = json!({"choices":[{"message":{"tool_calls":[valid]}}]});
    replies.push(format!(
        "data: {snapshot}\n\n{}",
        openai(json!({"tool_calls":[valid]}), "tool_calls")
    ));
    let first = json!({"choices":[{"delta":{"tool_calls":[valid]}}]});
    for bad in [
        json!([null, {"delta":{"tool_calls":[{}]}}]),
        json!({"delta":{"tool_calls":[{}]}}),
        json!([{"delta":[{"tool_calls":[{}]}]}]),
        json!([{"finish_reason":["length"]}]),
    ] {
        let frame = json!({"choices":bad});
        replies.push(format!(
            "data: {first}\n\ndata: {frame}\n\n{}",
            openai(json!({}), "tool_calls")
        ));
    }
    for reply in replies {
        let (client, _posts) =
            fixture(ProviderKind::OpenAICompatible, "/v1", vec![reply.clone()]).await;
        assert!(run(&client, request("fixture")).await.is_err(), "{reply}");
    }
}

#[tokio::test]
async fn anthropic_incomplete_blocks_and_conflicting_inputs_are_rejected() {
    for (input, closed) in [(json!({"path":"a"}), true), (json!({}), false)] {
        let mut reply = anthropic(
            &[(
                json!({"type":"tool_use","id":"a","name":"read_file","input":input}),
                Some(json!({"type":"input_json_delta","partial_json":r#"{"path":"b"}"#})),
            )],
            "tool_use",
        );
        if !closed {
            reply = reply
                .split("\n\n")
                .filter(|frame| !frame.contains("content_block_stop"))
                .collect::<Vec<_>>()
                .join("\n\n");
        }
        let (client, _posts) = fixture(ProviderKind::Anthropic, "/v1", vec![reply]).await;
        assert!(
            run(&client, request("claude-sonnet-5-5")).await.is_err(),
            "{input}"
        );
    }
}

#[tokio::test]
async fn anthropic_does_not_drop_block_data_beside_a_valid_call() {
    for block in [
        json!({"type":"text", "text":"would be lost"}),
        json!({"type":"thinking", "signature":false}),
        json!({"type":"redacted_thinking", "data":null}),
    ] {
        let reply = anthropic(
            &[
                (block.clone(), None),
                (
                    json!({"type":"tool_use","id":"a","name":"read_file","input":{}}),
                    Some(json!({"type":"input_json_delta","partial_json":r#"{"path":"a"}"#})),
                ),
            ],
            "tool_use",
        );
        let (client, _posts) = fixture(ProviderKind::Anthropic, "/v1", vec![reply]).await;
        assert!(run(&client, request("fixture")).await.is_err(), "{block}");
    }
}

#[tokio::test]
async fn oversized_thought_signatures_stop_streams_even_without_a_tool_call() {
    let signature = "s".repeat(crate::api::types::MAX_TOOL_ARGUMENT_BYTES + 1);
    for (kind, reply) in [
        (
            ProviderKind::Gemini,
            gemini(json!([{"text":"done", "thoughtSignature":signature}]), true),
        ),
        (
            ProviderKind::Anthropic,
            anthropic(
                &[
                    (
                        json!({"type":"thinking", "thinking":"", "signature":"s"}),
                        Some(json!({"type":"signature_delta", "signature":&signature[1..]})),
                    ),
                    (
                        json!({"type":"text", "text":""}),
                        Some(json!({"type":"text_delta", "text":"done"})),
                    ),
                ],
                "end_turn",
            ),
        ),
        (
            ProviderKind::Anthropic,
            anthropic(
                &[
                    (json!({"type":"redacted_thinking", "data":signature}), None),
                    (
                        json!({"type":"text", "text":""}),
                        Some(json!({"type":"text_delta", "text":"done"})),
                    ),
                ],
                "end_turn",
            ),
        ),
    ] {
        let (client, _posts) = fixture(kind, "/", vec![reply]).await;
        let req = request("fixture").with_tools(crate::tools::all_tools());
        let error = run(&client, req).await.unwrap_err();
        assert!(error.to_string().contains("signature"), "{kind:?}: {error}");
    }
}

#[tokio::test]
async fn anthropic_streaming_preserves_json_escapes_across_pings_and_deltas() {
    let call = json!({"type":"tool_use", "id":"w", "name":"write_file", "input":{}});
    let mut stream = anthropic(&[(call, None)], "tool_use");
    let mut deltas = String::new();
    for fragment in [r#"{"path":"x","content":"a\"#, r#"nb\u7"#, r#"54c"}"#] {
        let delta = json!({"type":"content_block_delta", "index":0,
            "delta":{"type":"input_json_delta", "partial_json":fragment}});
        deltas += &format!("event: ping\ndata: {{\"type\":\"ping\"}}\n\nevent: content_block_delta\ndata: {delta}\n\n");
    }
    stream.insert_str(stream.find("event: content_block_stop").unwrap(), &deltas);
    let (client, _posts) = fixture(ProviderKind::Anthropic, "/v1", vec![stream]).await;
    let req = request("fixture").with_tools(crate::tools::all_tools());
    let turn = run(&client, req).await.unwrap();
    assert_eq!(turn.calls.len(), 1);
    let args: Value = serde_json::from_str(&turn.calls[0].arguments).unwrap();
    assert_eq!(args, json!({"path":"x", "content":"a\nb界"}));
}

#[tokio::test]
async fn anthropic_requires_matching_events_and_complete_ordered_blocks_before_finish() {
    let valid = anthropic(
        &[(
            json!({"type":"tool_use","id":"a","name":"read_file","input":{}}),
            Some(json!({"type":"input_json_delta","partial_json":r#"{"path":"a"}"#})),
        )],
        "tool_use",
    );
    let finish = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n";
    for reply in [
        valid.replace(r#"data: {"type":"message_stop"}"#, "data: {bad"),
        valid.replace(
            r#""message":{"#,
            r#""message":{"content":[{"type":"text","text":"lost"}],"#,
        ),
        valid.replace(
            r#"data: {"type":"message_stop"}"#,
            r#"data: {"type":"ping"}"#,
        ),
        valid.replace(
            "event: content_block_start",
            &format!("{finish}event: content_block_start"),
        ),
        valid.replace(
            "event: content_block_stop",
            &format!("{finish}event: content_block_stop"),
        ),
        valid.replace(r#""index":0"#, r#""index":2"#),
        valid.replace("input_json_delta", "text_delta"),
        valid.split_once("\n\n").unwrap().1.to_string(),
    ] {
        let (client, _posts) = fixture(ProviderKind::Anthropic, "/v1", vec![reply.clone()]).await;
        assert!(run(&client, request("fixture")).await.is_err(), "{reply}");
    }
}

#[tokio::test]
async fn sdk_heartbeat_does_not_extend_progress_deadline() {
    let url = crate::api::providers::serve_sse(vec![
        (
            r#"{"choices":[]}"#.into(),
            Duration::from_millis(25)
        );
        20
    ])
    .await;
    let backend = ProviderKind::OpenAICompatible.build(
        "fake".into(),
        url,
        HttpTimeouts {
            idle: Duration::from_millis(120),
            ..Default::default()
        },
    );
    let (tx, _rx) = mpsc::channel(4);
    let result = backend.stream_completion(&request("fixture"), tx).await;
    assert!(matches!(result, Err(Failure::Transient(_))), "{result:?}");
}

#[tokio::test]
async fn stream_errors_before_output_retain_their_classification() {
    for message in ["context length exceeded", "overloaded"] {
        let frame = json!({"error":{"message":message}});
        let base =
            crate::api::providers::serve_sse(vec![(frame.to_string(), Duration::ZERO)]).await;
        let backend =
            ProviderKind::OpenAICompatible.build("fake".into(), base, HttpTimeouts::default());
        let (tx, _rx) = mpsc::channel(4);
        let error = backend
            .stream_completion(&request("fixture"), tx)
            .await
            .unwrap_err();
        if message == "overloaded" {
            assert!(matches!(error, Failure::Transient(_)), "{error:?}");
        } else {
            assert!(matches!(error, Failure::ContextLimit(_)), "{error:?}");
        }
    }
}

#[tokio::test]
async fn ollama_is_keyless_and_keeps_both_results_in_order() {
    let calls = json!({"message":{"tool_calls":[
        {"function":{"name":"read_file","arguments":{"path":"a"}}},
        {"function":{"name":"read_file","arguments":{"path":"b"}}}
    ]},"done":true,"done_reason":"stop"});
    let (client,mut posts) = fixture(ProviderKind::Ollama,"/local",vec![
        r#"{"models":[{"name":"z"},{"name":"Alpha"}]}"#.into(),
        format!("{calls}\n"),
        "{\"message\":{\"content\":\"done\"},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":5,\"eval_count\":2}\n".into(),
    ]).await;
    assert_eq!(client.list_models().await.unwrap(), ["Alpha", "z"]);
    let req = request("fixture:latest");
    let turn = run(&client, req.clone()).await.unwrap();
    let follow = run(&client, reload("local", req, turn)).await.unwrap();
    assert_eq!(follow.usage.unwrap().prompt_tokens, 5);
    for index in 0..3 {
        let (headers, body) = posts.recv().await.unwrap();
        assert!(!headers.to_ascii_lowercase().contains("authorization:"));
        if index == 0 {
            assert!(headers.starts_with("GET /local/api/tags "));
        } else {
            assert!(headers.starts_with("POST /local/api/chat "));
            assert_eq!(body["model"], "fixture:latest");
            assert_eq!(body["options"]["num_predict"], 8192);
        }
        if index == 2 {
            assert_eq!(body["messages"][2]["content"], "ONE");
            assert_eq!(body["messages"][3]["content"], "TWO");
        }
    }
}

#[tokio::test]
async fn repeated_ollama_tool_snapshots_are_ambiguous() {
    let frame = json!({"message":{"tool_calls":[{"function":{"name":"read_file","arguments":{"path":"a"}}}]},"done":false});
    let (client, _posts) = fixture(
        ProviderKind::Ollama,
        "",
        vec![format!(
            "{frame}\n{frame}\n{{\"done\":true,\"done_reason\":\"stop\"}}\n"
        )],
    )
    .await;
    assert!(run(&client, request("fixture")).await.is_err());
    let bad = json!({"message":{"tool_calls":{"bad":true}},"done":true,"done_reason":"stop"});
    let (client, _posts) =
        fixture(ProviderKind::Ollama, "", vec![format!("{frame}\n{bad}\n")]).await;
    assert!(run(&client, request("fixture")).await.is_err());
}

#[tokio::test]
async fn malformed_ollama_finish_cannot_be_hidden_by_a_later_stop() {
    let call = json!({"message":{"tool_calls":[{"id":"a","function":{"name":"read_file","arguments":{"path":"a"}}}]},"done":false});
    for invalid in [
        json!({"done":"true"}),
        json!({"done":false,"done_reason":"length"}),
    ] {
        let reply = format!("{call}\n{invalid}\n{{\"done\":true,\"done_reason\":\"stop\"}}\n");
        let (client, _posts) = fixture(ProviderKind::Ollama, "", vec![reply]).await;
        assert!(run(&client, request("fixture")).await.is_err(), "{invalid}");
    }
}

#[tokio::test]
async fn ollama_can_stream_separate_calls_only_with_distinct_explicit_ids() {
    let frame = |id: Value| {
        json!({"message":{"tool_calls":[{"id":id,
        "function":{"name":"read_file","arguments":{"path":"a"}}
    }]},"done":false})
    };
    for (second, valid) in [
        (json!("b"), true),
        (json!("a"), false),
        (json!(true), false),
        (Value::Null, false),
    ] {
        let reply = format!(
            "{}\n{}\n{{\"done\":true,\"done_reason\":\"stop\"}}\n",
            frame(json!("a")),
            frame(second)
        );
        let (client, _posts) = fixture(ProviderKind::Ollama, "", vec![reply]).await;
        let turn = run(&client, request("fixture")).await;
        if valid {
            let calls = turn.unwrap().calls;
            assert_eq!(
                calls.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
                ["a", "b"]
            );
        } else {
            assert!(turn.is_err());
        }
    }
}

#[tokio::test]
async fn gemini_accepts_prior_tool_history_but_checks_every_step_since_the_latest_prompt() {
    let (client, mut posts) = fixture(
        ProviderKind::Gemini,
        "/v1beta",
        vec![gemini(json!([{"text":"done"}]), true)],
    )
    .await;
    let mut req = request("gemini-3-flash");
    let call = |id: &str| ToolCall::new(id, "read_file", json!({"path":id}).to_string());
    req.messages.extend([
        Message::new(Role::Assistant, "").with_tool_calls(vec![call("old")]),
        Message::tool_result("old", "previous result"),
        Message::new(Role::Assistant, "previous answer"),
        Message::new(Role::User, "now use Gemini"),
        Message::new(Role::Assistant, "").with_tool_calls(vec![call("a")]),
        Message::tool_result("a", "one"),
        Message::new(Role::Assistant, "").with_tool_calls(vec![call("b").with_signature("sig-b")]),
        Message::tool_result("b", "two"),
    ]);
    let error = run(&client, req.clone()).await.unwrap_err();
    assert!(error.to_string().contains("missing Gemini tool signature"));
    assert!(posts.try_recv().is_err());

    req.messages[5].tool_calls.as_mut().unwrap()[0].signature = Some("sig-a".into());
    run(&client, req).await.unwrap();
    let (_, body) = posts.recv().await.unwrap();
    let turns = &body["contents"];
    assert_eq!(turns[1]["parts"][0]["functionCall"]["id"], "old");
    assert_eq!(turns[2]["parts"][0]["functionResponse"]["id"], "old");
    assert_eq!(turns[5]["parts"][0]["thoughtSignature"], "sig-a");
    assert_eq!(turns[7]["parts"][0]["thoughtSignature"], "sig-b");
}

#[tokio::test]
async fn gemini_parallel_calls_require_a_signature_on_the_first_call_only() {
    for signed in [0, 1] {
        let mut parts = json!([
            {"functionCall":{"id":"a","name":"read_file","args":{"path":"a"}}},
            {"functionCall":{"id":"b","name":"read_file","args":{"path":"b"}}}
        ]);
        parts[signed]["thoughtSignature"] = json!("opaque");
        let (client, mut posts) = fixture(
            ProviderKind::Gemini,
            "/v1beta",
            vec![
                gemini(parts.clone(), true),
                gemini(json!([{"text":"done"}]), true),
            ],
        )
        .await;
        let req = request("gemini-3-flash");
        let turn = run(&client, req.clone()).await;
        if signed == 1 {
            assert!(turn.is_err(), "{turn:?}");
        } else {
            run(&client, reload("gemini", req, turn.unwrap()))
                .await
                .unwrap();
            posts.recv().await.unwrap();
            let (_, follow) = posts.recv().await.unwrap();
            assert_eq!(follow["contents"][1]["parts"], parts);
        }
    }
}

#[tokio::test]
async fn gemini_requires_a_real_signature_and_preserves_repeated_text_deltas() {
    let unsigned = gemini(
        json!([{"functionCall":{"name":"read_file","args":{"path":"a"}}}]),
        true,
    );
    let incremental = gemini(json!([{"text":"ha"}]), false)
        + &gemini(json!([{"text":"ha"}]), false)
        + &gemini(json!([{"text":"\n"}]), false)
        + &gemini(json!([{"text":"\n  code"}]), true);
    let (client, _posts) = fixture(
        ProviderKind::Gemini,
        "/v1beta",
        vec![unsigned.clone(), unsigned, incremental],
    )
    .await;
    for model in ["gemini-3-flash", "gemini-4-fixture"] {
        assert!(run(&client, request(model)).await.is_err());
    }
    let (text, _, _) = client
        .summarize(request("fixture").messages, "gemini-3-flash")
        .await
        .unwrap();
    assert_eq!(text, "haha\n\n  code");
}

#[tokio::test]
async fn explicit_no_retry_takes_precedence_over_rate_limiting() {
    let reply = "HTTP/1.1 429 Too Many Requests\r\nx-should-retry: false\r\nRetry-After: 60\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let kind = ProviderKind::OpenAICompatible;
    let (base, _posts) = serve_replies(kind, "/v1", vec![reply.into()]).await;
    let backend = kind.build("fake".into(), base, HttpTimeouts::default());
    let (tx, _rx) = mpsc::channel(1);
    let error = backend
        .stream_completion(&request("fixture"), tx)
        .await
        .unwrap_err();
    assert!(matches!(error, Failure::Fatal(message) if message.contains("429")));
}

#[tokio::test]
async fn summary_reports_truncation_without_echoing_conversation_or_provider_payload() {
    let stream = openai(json!({"content":"private notes"}), "length");
    let (client, _posts) = fixture(ProviderKind::OpenAICompatible, "/v1", vec![stream]).await;
    let error = client
        .summarize(request("fixture").messages, "fixture")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("length"));
    assert!(!error.to_string().contains("private notes"));
}

#[tokio::test]
async fn a_missing_summary_does_not_imply_a_token_limit_or_expose_provider_text() {
    let refusal = openai(json!({}), "private reason");
    let (client, _posts) = fixture(ProviderKind::OpenAICompatible, "/v1", vec![refusal]).await;
    let error = client
        .summarize(request("fixture").messages, "fixture")
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("private reason"));
    assert!(!error.to_string().contains("length limit"));
}

#[tokio::test]
async fn throttling_retries_once_but_visible_reasoning_prevents_retry() {
    let limited =
        "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let broken = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"why\"}}]}\n\ndata: {\"error\":{\"message\":\"overloaded\"}}\n\n";
    let (client, mut posts) = fixture(
        ProviderKind::OpenAICompatible,
        "/v1",
        vec![
            limited.into(),
            openai(json!({"content":"done"}), "stop"),
            broken.into(),
        ],
    )
    .await;
    let (tx, mut events) = mpsc::channel(8);
    client.stream_request(request("fixture"), tx).await.unwrap();
    assert!(matches!(
        events.recv().await,
        Some(StreamEvent::Retry { attempt: 1, .. })
    ));
    assert_eq!(posts.recv().await.unwrap().1, posts.recv().await.unwrap().1);
    let (tx, mut events) = mpsc::channel(8);
    assert!(client.stream_request(request("fixture"), tx).await.is_err());
    assert_eq!(
        events.recv().await,
        Some(StreamEvent::Reasoning("why".into()))
    );
    assert_eq!(events.recv().await, None);
}

#[tokio::test]
async fn anthropic_summary_rejects_truncation_and_keeps_its_own_token_limit() {
    let stream = anthropic(
        &[(
            json!({"type":"text","text":""}),
            Some(json!({"type":"text_delta","text":"partial"})),
        )],
        "max_tokens",
    );
    let (client, mut posts) = fixture(ProviderKind::Anthropic, "/v1", vec![stream]).await;
    assert!(client
        .summarize(request("fixture").messages, "claude-sonnet-5-5")
        .await
        .is_err());
    let (_, body) = posts.recv().await.unwrap();
    assert_eq!(body["max_tokens"], crate::context::SUMMARY_OUTPUT);
    assert!(body.get("tools").is_none());
}

#[tokio::test]
async fn unindexed_calls_keep_their_ids_and_malformed_arguments_fail_closed() {
    let tool =
        |id: &str, args: &str| json!({"id":id,"function":{"name":"read_file","arguments":args}});
    let frame = |last: &str| {
        openai(
            json!({"tool_calls":[tool("a",r#"{"path":"a"}"#),tool("b",last)]}),
            "tool_calls",
        )
    };
    let (client, _posts) = fixture(
        ProviderKind::OpenAICompatible,
        "/v1",
        vec![frame(r#"{"path":"b"}"#), frame("{")],
    )
    .await;
    let turn = run(&client, request("fixture")).await.unwrap();
    assert_eq!(turn.calls.len(), 2);
    assert_eq!(turn.calls[1].id, "b");
    assert!(run(&client, request("fixture")).await.is_err());
}

#[test]
fn explicit_effort_on_unknown_families_is_rejected() {
    for (kind, model) in [
        (ProviderKind::Anthropic, "claude-opus-5-5"),
        (ProviderKind::Gemini, "unknown"),
    ] {
        for effort in [ReasoningEffort::Off, ReasoningEffort::High] {
            assert!(crate::api::providers::validate_effort(kind, model, effort).is_err());
        }
        assert!(crate::api::providers::validate_effort(kind, model, ReasoningEffort::Auto).is_ok());
    }
}
