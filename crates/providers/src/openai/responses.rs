//! Stateless Responses transport for text chat with functions on models which
//! reject tools on Chat Completions. Keep the public chat wire format.
use bytes::Bytes;
use lumen_core::{ChatRequest, MessageContent, ProviderError};
use serde_json::{json, Value};

fn invalid() -> ProviderError {
    ProviderError::Translation("invalid OpenAI Responses tool exchange".into())
}

pub(super) fn required(req: &ChatRequest) -> bool {
    matches!(req.model.as_str(), "gpt-6.3-astra" | "gpt-6.2-sol")
        && (req
            .extra
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|t| !t.is_empty())
            || req.messages.iter().any(|m| m.role == "tool"))
}

fn invalid_input() -> ProviderError {
    ProviderError::UnsupportedInput {
        provider: "openai".into(),
        reason: "invalid Responses text or function input".into(),
    }
}

fn messages(req: &ChatRequest) -> Result<Vec<Value>, ProviderError> {
    let mut input = Vec::new();
    for message in &req.messages {
        let text = match &message.content {
            Some(MessageContent::Text(s)) => Some(s.clone()),
            None => None,
            Some(MessageContent::Parts(parts)) => {
                let mut text = String::new();
                for part in parts {
                    text.push_str(part.text_str().ok_or_else(invalid_input)?);
                }
                Some(text)
            }
        };
        if message.role == "tool" {
            let id = message
                .extra
                .get("tool_call_id")
                .and_then(Value::as_str)
                .ok_or_else(invalid_input)?;
            input.push(json!({"type":"function_call_output","call_id":id,"output":text.ok_or_else(invalid_input)?}));
            continue;
        }
        if message.role == "assistant" {
            // Only replay opaque state, never accept arbitrary Responses items.
            if let Some(state) = message.extra.get("lumen_encrypted_state") {
                for blob in state.as_array().ok_or_else(invalid_input)? {
                    input.push(json!({"type":"reasoning","summary":[],"encrypted_content":blob.as_str().ok_or_else(invalid_input)?}));
                }
            }
        }
        if let Some(s) = text.filter(|s| !s.is_empty()) {
            let mut item = json!({"role":message.role,"content":s});
            if message.role == "assistant"
                && message.extra.get("phase").is_some_and(Value::is_string)
            {
                item["phase"] = message.extra["phase"].clone();
            }
            input.push(item);
        }
        if let Some(calls) = message.extra.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                input.push(json!({"type":"function_call","call_id":call["id"].as_str().ok_or_else(invalid_input)?,
                "name":call["function"]["name"].as_str().ok_or_else(invalid_input)?,
                "arguments":call["function"]["arguments"].as_str().ok_or_else(invalid_input)?}));
            }
        }
    }
    Ok(input)
}

pub(super) fn request(req: &ChatRequest) -> Result<Value, ProviderError> {
    for (field, unsupported) in [
        ("n", req.n.is_some_and(|n| n != 1)),
        ("stop", req.stop.is_some()),
        ("store", req.extra.get("store") == Some(&Value::Bool(true))),
    ] {
        if unsupported {
            return Err(ProviderError::UnsupportedField {
                provider: "openai".into(),
                field: field.into(),
            });
        }
    }
    let input = messages(req)?;
    let mut body = json!({"model":req.model,"input":input,"store":false,"include":["reasoning.encrypted_content"]});
    if let Some(tools) = req.extra.get("tools").and_then(Value::as_array) {
        let mut functions = Vec::new();
        for tool in tools {
            if tool["type"] != "function" {
                return Err(invalid_input());
            }
            let mut f = tool["function"]
                .as_object()
                .ok_or_else(invalid_input)?
                .clone();
            f.insert("type".into(), json!("function"));
            // Responses defaults to strict schemas. Chat functions often have optional arguments.
            f.entry("strict").or_insert(json!(false));
            functions.push(Value::Object(f));
        }
        body["tools"] = Value::Array(functions);
    }
    if let Some(t) = req.temperature {
        body["temperature"] = json!(t);
    }
    if let Some(p) = req.top_p {
        body["top_p"] = json!(p);
    }
    for (key, value) in &req.extra {
        if value.is_null() {
            continue;
        }
        match key.as_str() {
            "tools"
            | "max_completion_tokens"
            | "tool_choice"
            | "response_format"
            | "parallel_tool_calls"
            | "reasoning_effort"
            | "store" => {}
            "user"
            | "metadata"
            | "service_tier"
            | "safety_identifier"
            | "prompt_cache_key"
            | "prompt_cache_retention" => body[key] = value.clone(),
            _ => {
                return Err(ProviderError::UnsupportedField {
                    provider: "openai".into(),
                    field: key.clone(),
                })
            }
        }
    }
    if let Some(cap) = req.effective_max_tokens() {
        body["max_output_tokens"] = json!(cap);
    }
    if let Some(effort) = req.extra.get("reasoning_effort") {
        body["reasoning"] = json!({"effort":effort});
    }
    if let Some(choice) = req.extra.get("tool_choice") {
        body["tool_choice"] = if choice["type"] == "function" {
            json!({"type":"function","name":choice["function"]["name"]})
        } else {
            choice.clone()
        };
    }
    if let Some(parallel) = req.extra.get("parallel_tool_calls") {
        body["parallel_tool_calls"] = parallel.clone();
    }
    if let Some(format) = req.extra.get("response_format").filter(|v| !v.is_null()) {
        let mut format = if format["type"] == "json_schema" {
            format["json_schema"].clone()
        } else {
            format.clone()
        };
        if !format.is_object() {
            return Err(invalid_input());
        }
        format["type"] = req.extra["response_format"]["type"].clone();
        body["text"] = json!({"format":format});
    }
    Ok(body)
}

pub(super) fn completion(bytes: &[u8]) -> Result<Bytes, ProviderError> {
    let response: Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    let incomplete = response["status"] == "incomplete";
    if !incomplete && response["status"] != "completed" {
        return Err(invalid());
    }
    let mut text = String::new();
    let mut phase = None;
    let mut refusal = String::new();
    let mut calls = Vec::new();
    let mut state = Vec::new();
    for item in response["output"].as_array().ok_or_else(invalid)? {
        match item["type"].as_str() {
            Some("message") => {
                phase = item["phase"].as_str();
                for part in item["content"].as_array().ok_or_else(invalid)? {
                    if let Some(r) = part["refusal"].as_str() {
                        refusal.push_str(r);
                    } else {
                        text.push_str(part["text"].as_str().ok_or_else(invalid)?);
                    }
                }
            }
            Some("function_call") if !incomplete && item["status"] != "incomplete" => {
                calls.push(
                    json!({"type":"function","id":item["call_id"].as_str().ok_or_else(invalid)?,
                "function":{"name":item["name"].as_str().ok_or_else(invalid)?,
                "arguments":item["arguments"].as_str().ok_or_else(invalid)?}}),
                );
            }
            Some("reasoning") => {
                if let Some(blob) = item["encrypted_content"].as_str() {
                    state.push(blob);
                }
            }
            _ => {}
        }
    }
    let mut message = json!({"role":"assistant","content":text});
    if let Some(phase) = phase {
        message["phase"] = json!(phase);
    }
    if !refusal.is_empty() {
        message["refusal"] = json!(refusal);
        if text.is_empty() {
            message["content"] = Value::Null;
        }
    }
    let finish = if incomplete && response["incomplete_details"]["reason"] == "content_filter" {
        "content_filter"
    } else if incomplete {
        "length"
    } else if calls.is_empty() {
        "stop"
    } else {
        if text.is_empty() {
            message["content"] = Value::Null;
        }
        message["tool_calls"] = Value::Array(calls);
        if !state.is_empty() {
            message["lumen_encrypted_state"] = json!(state);
        }
        "tool_calls"
    };
    let mut body = json!({"id":response["id"],"object":"chat.completion","model":response["model"],"created":response["created_at"],
       "choices":[{"index":0,"message":message,"finish_reason":finish}]});
    let usage = &response["usage"];
    if usage.is_object() {
        let prompt = usage["input_tokens"].as_u64().unwrap_or_default();
        let completion = usage["output_tokens"].as_u64().unwrap_or_default();
        body["usage"] = json!({"prompt_tokens":prompt,"completion_tokens":completion,
          "total_tokens":usage["total_tokens"].as_u64().unwrap_or_else(||prompt.saturating_add(completion)),
          "prompt_tokens_details":usage["input_tokens_details"],"completion_tokens_details":usage["output_tokens_details"]});
    }
    serde_json::to_vec(&body)
        .map(Bytes::from)
        .map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openai::OpenAiProvider;
    use lumen_core::{ChatProvider, ChatResponse};
    use tokio_util::sync::CancellationToken;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    fn chat(model: &str) -> ChatRequest {
        serde_json::from_value(json!({"model":model,"messages":[{"role":"user","content":"List"}],
            "tools":[{"type":"function","function":{"name":"list","parameters":{"type":"object","properties":{}}}}],
            "max_completion_tokens":256})).unwrap()
    }

    #[test]
    fn text_parts_and_controls() {
        let mut req: ChatRequest=serde_json::from_value(json!({"model":"gpt-6.2-sol","messages":[{"role":"user","content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]}],"response_format":null,"temperature":0.5,"top_p":0.25})).unwrap();
        let body = request(&req).unwrap();
        assert_eq!(body["input"][0]["content"], "ab");
        assert_eq!(body["temperature"], 0.5);
        assert_eq!(body["top_p"], 0.25);
        assert!(body.get("text").is_none());
        req.n = Some(2);
        assert!(matches!(
            request(&req),
            Err(ProviderError::UnsupportedField { .. })
        ));
        req.n = None;
        req.stop = Some(json!("stop"));
        assert!(request(&req).is_err());
    }

    #[tokio::test]
    async fn stateless_functions_keep_call_ids_and_usage() {
        let server = MockServer::start().await;
        let provider =
            OpenAiProvider::new(reqwest::Client::new(), "openai", Some(server.uri()), None)
                .with_native_developer_role(true);
        for model in ["gpt-6.3-astra", "gpt-6.2-sol"] {
            server.reset().await;
            Mock::given(method("POST"))
                .and(path("/responses"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id":"resp_1","status":"completed","created_at":1,"model":model,
                    "output":[{"type":"reasoning","encrypted_content":"opaque"},
                       {"type":"function_call","call_id":"c1","name":"list","arguments":"{}"}],
                    "usage":{"input_tokens":101,"output_tokens":25,"total_tokens":126,
                        "output_tokens_details":{"reasoning_tokens":8},
                        "input_tokens_details":{"cached_tokens":64}}
                })))
                .expect(1)
                .mount(&server)
                .await;
            let mut req = chat(model);
            let mut reply = provider
                .chat(req.clone(), CancellationToken::new())
                .await
                .unwrap();
            let sent: Value =
                serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
            assert_eq!(sent["store"], false);
            assert_eq!(sent["tools"][0]["strict"], false);
            assert_eq!(sent["tools"][0]["name"], "list");
            assert_eq!(sent["max_output_tokens"], 256);
            let usage = reply.usage.unwrap();
            assert_eq!(usage.total_tokens, 126);
            assert_eq!(usage.cached_tokens(), Some(64));
            assert_eq!(usage.reasoning_tokens(), Some(8));
            req.messages.push(reply.choices.remove(0).message);
            req.messages.push(
                serde_json::from_value(json!({"role":"tool","tool_call_id":"c1","content":"[]"}))
                    .unwrap(),
            );
            req.extra.clear();
            assert!(required(&req));
            let next = request(&req).unwrap();
            assert_eq!(next["input"][1]["encrypted_content"], "opaque");
            assert_eq!(next["input"][2]["call_id"], "c1");
            assert_eq!(
                next["input"][3],
                json!({"type":"function_call_output","call_id":"c1","output":"[]"})
            );
        }
    }

    #[test]
    fn plain_chats_and_other_models_are_unchanged() {
        assert!(!required(&chat("gpt-5.5")));
        let mut req = chat("gpt-6.3-astra");
        req.extra.clear();
        assert!(!required(&req));
    }

    #[test]
    fn translates_text_without_leaking_state_or_running_partial_calls() {
        for status in ["completed", "incomplete"] {
            let bytes = completion(
                &serde_json::to_vec(&json!({
                    "status":status,"created_at":1,"id":"resp_2","model":"gpt-6.2-sol",
                    "output":[{"type":"reasoning","encrypted_content":"opaque"},
                      {"type":"message","content":[{"type":"output_text","text":"Done"}]},
                      {"type":"function_call","status":"incomplete"}]
                }))
                .unwrap(),
            )
            .unwrap();
            let parsed: ChatResponse = serde_json::from_slice(&bytes).unwrap();
            assert!(parsed.choices[0].message.extra.is_empty());
            assert_eq!(
                parsed.choices[0].message.content,
                Some(MessageContent::Text("Done".into()))
            );
        }
    }
}
