use crate::api::types::{CompletionRequest, Failure, ReasoningEffort, Role, ToolCall};
use genai::adapter::AdapterKind;
use genai::chat::{
    self, ChatMessage, ChatOptions, ChatRequest, ContentPart, MessageContent,
    ReasoningEffort as Effort, StreamEnd, Tool, ToolChoice, ToolResponse,
};
use serde_json::{json, Value};

// genai reserves the literal name "web_search" for Anthropic's hosted tool.
// Keep local search subject to chatTUI's normal approval and execution path.
const ANTHROPIC_SEARCH: &str = "chattui_web_search";

fn wire_name(kind: AdapterKind, name: &str) -> &str {
    match (kind, name) {
        (AdapterKind::Anthropic, "web_search") => ANTHROPIC_SEARCH,
        _ => name,
    }
}

pub(super) fn request(
    kind: AdapterKind,
    req: &CompletionRequest,
    first_party: bool,
) -> Result<(ChatRequest, ChatOptions), Failure> {
    let mut opts = ChatOptions::default()
        .with_stream_accumulation(true)
        .with_include_usage(true)
        .with_include_reasoning(true);
    // The input budget reserves space for a reply. Capping file generation
    // at that reserve can cut off valid JSON. Anthropic's SDK supplies its
    // required model-specific maximum when no override is provided.
    if !req.offers_write_file() {
        opts = opts.with_max_tokens(
            req.max_output_tokens
                .try_into()
                .map_err(|_| Failure::Fatal("output token limit is too large".into()))?,
        );
    }
    opts.reasoning_effort = effort(kind, req);
    if kind != AdapterKind::Anthropic
        || matches!(
            req.reasoning_effort,
            ReasoningEffort::Auto | ReasoningEffort::Off
        )
    {
        opts.temperature = req.temperature.map(f64::from);
    }
    if first_party && kind == AdapterKind::OpenAI {
        opts.extra_body = Some(json!({"store":false}));
    }
    let mut chat = ChatRequest::default();
    if !req.tools.is_empty() {
        chat = chat.with_tools(req.tools.iter().map(|tool| {
            let definition = Tool::new(wire_name(kind, &tool.name))
                .with_description(&tool.description)
                .with_schema(tool.parameters.clone());
            if kind == AdapterKind::Anthropic && tool.name == "write_file" {
                definition.with_eager_input_streaming(true)
            } else {
                definition
            }
        }));
        opts.tool_choice = Some(match req.tool_choice.as_deref() {
            Some("none") => ToolChoice::None,
            Some("required") => ToolChoice::Required,
            _ => ToolChoice::Auto,
        });
    }

    // Gemini checks each step since the last user prompt. Earlier turns can
    // come from a different model and have no compatible signature.
    let turn_start = req
        .messages
        .iter()
        .rposition(|m| m.role == Role::User && !m.content.trim().is_empty())
        .unwrap_or(0);
    let mut previous_calls: &[ToolCall] = &[];
    for (position, msg) in req.messages.iter().enumerate() {
        let message = match msg.role {
            Role::System => ChatMessage::system(&msg.content),
            Role::User => ChatMessage::user(&msg.content),
            Role::Assistant => {
                previous_calls = msg.tool_calls.as_deref().unwrap_or_default();
                let mut content = MessageContent::default();
                if !msg.content.is_empty() {
                    content.push(&msg.content);
                }
                for (index, call) in previous_calls.iter().enumerate() {
                    let args: Value = serde_json::from_str(&call.arguments)
                        .map_err(|_| Failure::Fatal("invalid tool arguments in history".into()))?;
                    let signatures = replay_signature(kind, call, &mut content)?;
                    if kind == AdapterKind::Gemini && position >= turn_start && index == 0 {
                        super::check_first_signature(&req.model, call.signature.as_deref())?;
                    }
                    content.push(chat::ToolCall {
                        call_id: replay_id(kind, call),
                        fn_name: wire_name(kind, &call.name).to_owned(),
                        fn_arguments: args,
                        thought_signatures: signatures,
                    });
                }
                ChatMessage::assistant(content)
            }
            Role::Tool => {
                let call = previous_calls
                    .iter()
                    .find(|call| Some(&call.id) == msg.tool_call_id.as_ref())
                    .ok_or_else(|| Failure::Fatal("tool result has no matching call".into()))?;
                let response = ToolResponse::new(replay_id(kind, call), &msg.content)
                    .with_fn_name(wire_name(kind, &call.name));
                if kind == AdapterKind::Anthropic {
                    if let Some(last) = chat
                        .messages
                        .last_mut()
                        .filter(|m| m.role == chat::ChatRole::Tool)
                    {
                        last.content.push(response);
                        continue;
                    }
                }
                ChatMessage::from(response)
            }
        };
        chat.messages.push(message);
    }
    Ok((chat, opts))
}

// Older histories carry Claude's blocks as a JSON array and Gemini's signature
// as an opaque string. The SDK takes them on different content parts.
fn replay_signature(
    kind: AdapterKind,
    call: &ToolCall,
    content: &mut MessageContent,
) -> Result<Option<Vec<String>>, Failure> {
    let Some(signature) = call.signature.as_deref().filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let is_array = signature.trim_start().starts_with('[');
    if kind == AdapterKind::Gemini && !is_array {
        return Ok(Some(vec![signature.to_owned()]));
    }
    if kind == AdapterKind::OpenAIResp {
        let signatures = if is_array {
            serde_json::from_str::<Vec<String>>(signature)
                .map_err(|_| Failure::Fatal("invalid OpenAI Responses reasoning history".into()))?
        } else {
            vec![signature.to_owned()]
        };
        if signatures.is_empty() || signatures.iter().any(|value| value.is_empty()) {
            return Err(Failure::Fatal(
                "invalid OpenAI Responses reasoning history".into(),
            ));
        }
        return Ok(Some(signatures));
    }
    if kind == AdapterKind::Anthropic && is_array {
        let blocks: Vec<Value> = serde_json::from_str(signature)
            .map_err(|_| Failure::Fatal("invalid signed thinking history".into()))?;
        for block in blocks {
            if !matches!(
                block["type"].as_str(),
                Some("thinking" | "redacted_thinking")
            ) {
                return Err(Failure::Fatal(
                    "unexpected thinking block in history".into(),
                ));
            }
            content.push(ContentPart::from_custom(block, None));
        }
    }
    Ok(None)
}

// Retain the application's existing budgets on older models. The SDK's
// defaults can exceed chatTUI's output cap (e.g. High = 24,000 tokens).
fn effort(kind: AdapterKind, req: &CompletionRequest) -> Option<Effort> {
    use ReasoningEffort::*;
    let model = if kind == AdapterKind::Gemini {
        super::super::gemini_model_id(&req.model)
    } else {
        &req.model
    };
    let gemini = kind == AdapterKind::Gemini && model.starts_with("gemini-2.5-");
    let claude = kind == AdapterKind::Anthropic && super::super::claude_budget_only(model);
    Some(match req.reasoning_effort {
        Auto => return None,
        Off if gemini => Effort::Budget(0),
        Off if kind == AdapterKind::Gemini && model.starts_with("gemini-3") => Effort::Minimal,
        Off => Effort::Zero,
        Low if claude => Effort::Budget(1024),
        Medium if claude => Effort::Budget(2048),
        High if claude => Effort::Budget(4096),
        Low if gemini => Effort::Budget(1000),
        Medium if gemini => Effort::Budget(2000),
        High if gemini => Effort::Budget(8000),
        Low => Effort::Low,
        Medium => Effort::Medium,
        High => Effort::High,
        XHigh => Effort::XHigh,
        Max => Effort::Max,
    })
}

fn replay_id(kind: AdapterKind, call: &ToolCall) -> String {
    // Gemini's SDK omits synthetic IDs on the wire. Translate the old local format too.
    if kind == AdapterKind::Gemini {
        if let Some((name, index)) = call.id.rsplit_once(':') {
            if name == call.name && index.parse::<usize>().is_ok() {
                return format!("call#{name}#{index}");
            }
        }
    }
    call.id.clone()
}

pub(super) fn calls(kind: AdapterKind, end: &StreamEnd) -> Result<Vec<ToolCall>, Failure> {
    let mut calls = Vec::new();
    let Some(content) = &end.captured_content else {
        return Ok(calls);
    };
    let mut blocks = Vec::new();
    let mut parts = content.into_iter();
    while let Some(part) = parts.next() {
        match part {
            ContentPart::ThoughtSignature(signature) if kind == AdapterKind::Anthropic => {
                let Some(ContentPart::ReasoningContent(thinking)) = parts.next() else {
                    return Err(Failure::Fatal("incomplete signed thinking block".into()));
                };
                blocks.push(json!({"type":"thinking", "thinking":thinking, "signature":signature}));
            }
            ContentPart::Custom(part)
                if kind == AdapterKind::Anthropic && part.data["type"] == "redacted_thinking" =>
            {
                blocks.push(part.data.clone());
            }
            ContentPart::ToolCall(tc) => {
                if !tc.fn_arguments.is_object() {
                    return Err(Failure::Fatal(
                        "tool arguments must be a JSON object".into(),
                    ));
                }
                let name = match (kind, tc.fn_name.as_str()) {
                    (AdapterKind::Anthropic, ANTHROPIC_SEARCH) => "web_search",
                    (AdapterKind::Anthropic, "web_search") => {
                        return Err(Failure::Fatal("unexpected hosted search call".into()));
                    }
                    (_, name) => name,
                };
                let mut call = ToolCall::new(&tc.call_id, name, tc.fn_arguments.to_string());
                if !blocks.is_empty() {
                    call.signature = Some(Value::Array(std::mem::take(&mut blocks)).to_string());
                } else if kind == AdapterKind::Gemini {
                    // Indexes can restart in each frame. Preserve them so duplicate
                    // IDs remain visible to whole-turn validation.
                    if let Some((name, index)) = tc
                        .call_id
                        .strip_prefix("call#")
                        .and_then(|id| id.rsplit_once('#'))
                    {
                        if name == tc.fn_name && index.parse::<usize>().is_ok() {
                            call.id = format!("{name}:{index}");
                        }
                    }
                    call.signature = match tc.thought_signatures.as_deref() {
                        Some([signature]) => Some(signature.clone()),
                        None | Some([]) => None,
                        _ => return Err(Failure::Fatal("ambiguous Gemini tool signatures".into())),
                    };
                } else if kind == AdapterKind::OpenAIResp {
                    call.signature = match tc.thought_signatures.as_deref() {
                        Some(signatures) if !signatures.is_empty() => Some(
                            Value::Array(signatures.iter().cloned().map(Value::String).collect())
                                .to_string(),
                        ),
                        Some(_) | None => None,
                    };
                }
                calls.push(call);
            }
            _ => {}
        }
    }
    Ok(calls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::Message;
    use genai::adapter::AdapterKind::*;

    fn call(id: &str, args: Value) -> ContentPart {
        ContentPart::ToolCall(chat::ToolCall {
            call_id: id.into(),
            fn_name: "read_file".into(),
            fn_arguments: args,
            thought_signatures: None,
        })
    }

    #[test]
    fn malformed_last_call_rejects_the_entire_response() {
        for bad in [json!(null), json!("{bad"), json!([])] {
            let end = StreamEnd {
                captured_content: Some(MessageContent::from_parts(vec![
                    call("a", json!({"path": "one"})),
                    call("b", bad),
                ])),
                ..Default::default()
            };
            assert!(calls(OpenAI, &end).is_err());
        }
    }

    #[test]
    fn bad_continuation_data_fails_before_dispatch() {
        let mut req = CompletionRequest::new(
            vec![
                Message::new(Role::Assistant, "").with_tool_calls(vec![ToolCall::new(
                    "a",
                    "read_file",
                    "{}",
                )]),
            ],
            "gemini-3.5-flash".into(),
            None,
        );
        for model in [
            "gemini-3.5-flash",
            "models/gemini-4-fixture",
            "publishers/google/models/gemini-3-flash",
            "gemini-10-test",
        ] {
            req.model = model.into();
            assert!(request(Gemini, &req, true).is_err(), "{model}");
        }
        req.model = "gemini-2.5-flash".into();
        assert!(request(Gemini, &req, true).is_ok());
        req.messages[0].tool_calls.as_mut().unwrap()[0].signature =
            Some(r#"[{"type":"tool_use"}]"#.into());
        assert!(request(Anthropic, &req, true).is_err());
        let end = StreamEnd {
            captured_content: Some(MessageContent::from_parts(vec![
                ContentPart::ThoughtSignature("sig".into()),
                call("a", json!({})),
            ])),
            ..Default::default()
        };
        assert!(calls(Anthropic, &end).is_err());
    }

    #[test]
    fn chat_and_summary_keep_their_limits_and_storage_policy() {
        let mut req = CompletionRequest::new(vec![], "gpt-5".into(), None);
        let (_, opts) = request(OpenAI, &req, true).unwrap();
        assert_eq!(opts.max_tokens, Some(8192));
        assert_eq!(opts.extra_body, Some(json!({"store": false})));
        req.max_output_tokens = 2048;
        let (summary, opts) = request(Anthropic, &req, true).unwrap();
        assert_eq!(opts.max_tokens, Some(2048));
        assert!(summary.tools.is_none());
        assert!(opts.tool_choice.is_none());
        assert!(opts.extra_body.is_none());
        for (kind, model, budget) in [
            (Anthropic, "claude-haiku-4-5", 4096),
            (Gemini, "gemini-2.5-flash", 8000),
            (Gemini, "publishers/google/models/gemini-2.5-flash", 8000),
        ] {
            let req = CompletionRequest::new(vec![], model.into(), None)
                .with_reasoning_effort(ReasoningEffort::High);
            let (_, opts) = request(kind, &req, true).unwrap();
            assert!(matches!(opts.reasoning_effort, Some(Effort::Budget(n)) if n == budget));
        }
    }

    #[test]
    fn gemini_off_uses_minimal_level_or_zero_budget() {
        for (model, expected) in [
            ("models/gemini-3-flash", "minimal"),
            ("publishers/google/models/gemini-3-flash", "minimal"),
            ("gemini-2.5-flash", "0"),
        ] {
            let req = CompletionRequest::new(vec![], model.into(), None)
                .with_reasoning_effort(ReasoningEffort::Off);
            let (_, opts) = request(Gemini, &req, true).unwrap();
            assert_eq!(opts.reasoning_effort.unwrap().to_string(), expected);
        }
    }

    #[test]
    fn explicit_effort_preserves_the_selected_level_on_compatible_endpoints() {
        for level in [ReasoningEffort::XHigh, ReasoningEffort::Max] {
            let req = CompletionRequest::new(vec![], "custom-high".into(), None)
                .with_reasoning_effort(level);
            let (_, opts) = request(OpenAI, &req, false).unwrap();
            assert_eq!(
                opts.reasoning_effort.unwrap().variant_name(),
                level.as_str()
            );
            assert!(opts.extra_body.is_none());
        }
    }

    #[test]
    fn signed_and_redacted_blocks_survive_replay_only_for_anthropic() {
        let redacted = json!({"type": "redacted_thinking", "data": "opaque"});
        let end = StreamEnd {
            captured_content: Some(MessageContent::from_parts(vec![
                ContentPart::ThoughtSignature("sig".into()),
                ContentPart::ReasoningContent(String::new()),
                ContentPart::from_custom(redacted.clone(), None),
                call("a", json!({"path": "one"})),
                call("b", json!({"path": "two"})),
            ])),
            ..Default::default()
        };
        let calls = calls(Anthropic, &end).unwrap();
        assert!(calls[1].signature.is_none());
        let req = CompletionRequest::new(
            vec![
                Message::new(Role::Assistant, "").with_tool_calls(calls),
                Message::tool_result("a", "ONE"),
                Message::tool_result("b", "TWO"),
            ],
            "claude-sonnet-5-5".into(),
            None,
        );
        let (anthropic, _) = request(Anthropic, &req, true).unwrap();
        let parts = &anthropic.messages[0].content;
        assert_eq!(
            parts.custom_parts()[0].data,
            json!({"type":"thinking", "signature":"sig", "thinking":""})
        );
        assert_eq!(parts.custom_parts()[1].data, redacted);
        assert_eq!(parts.tool_calls().len(), 2);
        assert_eq!(anthropic.messages.len(), 2);
        let results = anthropic.messages[1].content.tool_responses();
        assert_eq!(results[0].call_id, "a");
        assert_eq!(results[1].call_id, "b");
        let (openai, _) = request(OpenAI, &req, true).unwrap();
        assert_eq!(openai.messages.len(), 3);
        assert!(openai.messages[0].content.custom_parts().is_empty());
        assert_eq!(
            openai.messages[0].content.tool_calls()[0].thought_signatures,
            None
        );
    }

    #[test]
    fn gemini_duplicate_frame_indexes_remain_detectable() {
        let end = StreamEnd {
            captured_content: Some(MessageContent::from_parts(vec![
                call("call#read_file#0", json!({"path":"a"})),
                call("call#read_file#0", json!({"path":"b"})),
            ])),
            ..Default::default()
        };
        let captured = calls(Gemini, &end).unwrap();
        assert_eq!(captured[0].id, captured[1].id);
    }

    #[test]
    fn gemini_replays_each_signature_and_preserves_provider_ids() {
        let mut synthetic = call("call#read_file#0", json!({}))
            .into_tool_call()
            .unwrap();
        synthetic.thought_signatures = Some(vec!["signed".into()]);
        let end = StreamEnd {
            captured_content: Some(MessageContent::from_parts(vec![
                ContentPart::ToolCall(synthetic),
                call("g2", json!({})),
            ])),
            ..Default::default()
        };
        let captured = calls(Gemini, &end).unwrap();
        assert_eq!(captured[0].id, "read_file:0");
        assert_eq!(captured[1].id, "g2");
        let req = CompletionRequest::new(
            vec![
                Message::new(Role::Assistant, "").with_tool_calls(captured),
                Message::tool_result("read_file:0", "ONE"),
                Message::tool_result("g2", "TWO"),
            ],
            "gemini-3-pro".into(),
            None,
        );
        let (chat, _) = request(Gemini, &req, true).unwrap();
        let calls = chat.messages[0].content.tool_calls();
        assert_eq!(calls[0].thought_signatures.as_ref().unwrap(), &["signed"]);
        assert!(calls[1].thought_signatures.is_none());
        assert_eq!(calls[0].call_id, "call#read_file#0");
        assert_eq!(calls[1].call_id, "g2");
        for (index, call) in calls.iter().enumerate() {
            let result = chat.messages[index + 1].content.tool_responses()[0];
            assert_eq!(result.call_id, call.call_id);
            assert_eq!(result.fn_name.as_deref(), Some("read_file"));
        }
    }

    #[test]
    fn openai_responses_replays_encrypted_reasoning_with_tool_calls() {
        let mut signed_call = call("call_1", json!({"path":"a"}))
            .into_tool_call()
            .unwrap();
        signed_call.thought_signatures = Some(vec!["enc_1".into(), "enc_2".into()]);
        let end = StreamEnd {
            captured_content: Some(MessageContent::from_parts(vec![
                ContentPart::ThoughtSignature("enc_1".into()),
                ContentPart::ThoughtSignature("enc_2".into()),
                ContentPart::ToolCall(signed_call),
            ])),
            ..Default::default()
        };
        let calls = calls(OpenAIResp, &end).unwrap();
        assert_eq!(calls[0].signature.as_deref(), Some(r#"["enc_1","enc_2"]"#));

        let req = CompletionRequest::new(
            vec![
                Message::new(Role::Assistant, "").with_tool_calls(calls),
                Message::tool_result("call_1", "file contents"),
            ],
            "gpt-fixture".into(),
            None,
        );
        let (chat, _) = request(OpenAIResp, &req, true).unwrap();
        assert_eq!(
            chat.messages[0].content.tool_calls()[0]
                .thought_signatures
                .as_deref(),
            Some(["enc_1".into(), "enc_2".into()].as_slice())
        );
    }
}
