mod responses;
use anyhow::Result;
use eg_core::ModelProtocol;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq)]
pub enum ClientProtocol {
    Openai,
    Anthropic,
    Responses,
    Native,
}
pub fn client(path: &str) -> ClientProtocol {
    if path.ends_with("/responses") {
        ClientProtocol::Responses
    } else if path.ends_with("/messages") {
        ClientProtocol::Anthropic
    } else if path.ends_with("/chat/completions") {
        ClientProtocol::Openai
    } else {
        ClientProtocol::Native
    }
}
pub fn request(path: &str, mut body: Value, target: &ModelProtocol) -> Result<(String, Value)> {
    let from = client(path);
    match (from, target) {
        (ClientProtocol::Responses, ModelProtocol::Anthropic | ModelProtocol::Ollama) => {
            let body = responses::request(body)?;
            request("/v1/chat/completions", body, target)
        }
        (ClientProtocol::Anthropic, ModelProtocol::Openai) => {
            let mut messages = Vec::new();
            if let Some(system) = body.get("system") {
                messages.push(json!({"role":"system","content":text(system)?}));
            }
            for message in body["messages"]
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("messages required"))?
            {
                let role = message["role"].as_str().unwrap_or("user");
                let mut output = json!({"role":role,"content":""});
                let mut content = Vec::new();
                let mut calls = Vec::new();
                let mut results = Vec::new();
                if let Some(blocks) = message["content"].as_array() {
                    for block in blocks {
                        match block["type"].as_str().unwrap_or_default(){
                        "text"=>content.push(json!({"type":"text","text":block["text"]})),
                        "tool_use"=>calls.push(json!({"id":block["id"],"type":"function","function":{"name":block["name"],"arguments":serde_json::to_string(&block["input"])?}})),
                        "tool_result"=>results.push(json!({"role":"tool","tool_call_id":block["tool_use_id"],"content":text(&block["content"])?})),
                        other=>anyhow::bail!("unsupported Anthropic block {other}; use a protocol-native target for this content"),
                    }
                    }
                } else {
                    content.push(json!({"type":"text","text":message["content"]}));
                }
                if !content.is_empty() {
                    output["content"] = json!(content);
                } else {
                    output["content"] = Value::Null;
                }
                if !calls.is_empty() {
                    output["tool_calls"] = json!(calls);
                }
                if !content.is_empty() || output.get("tool_calls").is_some() {
                    messages.push(output);
                }
                messages.extend(results);
            }
            body["messages"] = json!(messages);
            body.as_object_mut().unwrap().remove("system");
            if let Some(tools) = body.get("tools").and_then(Value::as_array) {
                body["tools"]=json!(tools.iter().map(|tool|json!({"type":"function","function":{"name":tool["name"],"description":tool.get("description").cloned().unwrap_or(json!("")),"parameters":tool["input_schema"]}})).collect::<Vec<_>>());
            }
            if let Some(choice) = body.get("tool_choice").cloned() {
                body["tool_choice"] = match choice["type"].as_str() {
                    Some("auto") => json!("auto"),
                    Some("any") => json!("required"),
                    Some("none") => json!("none"),
                    Some("tool") => json!({"type":"function","function":{"name":choice["name"]}}),
                    _ => anyhow::bail!("unsupported tool choice"),
                };
            }
            if let Some(stop) = body.as_object_mut().unwrap().remove("stop_sequences") {
                body["stop"] = stop;
            }
            for field in ["thinking", "metadata", "anthropic_version"] {
                body.as_object_mut().unwrap().remove(field);
            }
            Ok(("/v1/chat/completions".into(), body))
        }
        (ClientProtocol::Openai, ModelProtocol::Anthropic) => {
            let mut messages = Vec::new();
            let mut system = Vec::new();
            for message in body["messages"]
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("messages required"))?
            {
                match message["role"].as_str().unwrap_or("user"){
                    "system"|"developer"=>system.push(text(&message["content"])?),
                    "tool"=>messages.push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":message["tool_call_id"],"content":message["content"]}]})),
                    role=>{
                        let mut blocks=Vec::new();
                        if !message["content"].is_null(){let text=text(&message["content"])?;if !text.is_empty(){blocks.push(json!({"type":"text","text":text}));}}
                        for call in message["tool_calls"].as_array().into_iter().flatten(){blocks.push(json!({"type":"tool_use","id":call["id"],"name":call["function"]["name"],"input":serde_json::from_str::<Value>(call["function"]["arguments"].as_str().unwrap_or("{}"))?}));}
                        messages.push(json!({"role":role,"content":blocks}));
                    }
                }
            }
            body["messages"] = json!(messages);
            if !system.is_empty() {
                body["system"] = json!(system.join("\n"));
            }
            if let Some(tools) = body.get("tools").and_then(Value::as_array) {
                body["tools"]=json!(tools.iter().map(|tool|json!({"name":tool["function"]["name"],"description":tool["function"].get("description").cloned().unwrap_or(json!("")),"input_schema":tool["function"]["parameters"]})).collect::<Vec<_>>());
            }
            if let Some(choice) = body.get("tool_choice").cloned() {
                body["tool_choice"] = if choice.is_object() {
                    json!({"type":"tool","name":choice["function"]["name"]})
                } else {
                    json!({"type":match choice.as_str(){Some("required")=>"any",Some("none")=>"none",_=>"auto"}})
                };
            }
            if let Some(stop) = body.as_object_mut().unwrap().remove("stop") {
                body["stop_sequences"] = if stop.is_array() { stop } else { json!([stop]) };
            }
            for field in [
                "stream_options",
                "response_format",
                "max_completion_tokens",
                "frequency_penalty",
                "presence_penalty",
            ] {
                body.as_object_mut().unwrap().remove(field);
            }
            Ok(("/v1/messages".into(), body))
        }
        (ClientProtocol::Openai, ModelProtocol::Ollama) => {
            body["stream"] = json!(body["stream"].as_bool().unwrap_or(false));
            if let Some(limit) = body.get("max_tokens").cloned() {
                body["options"]["num_predict"] = limit;
            }
            if let Some(tools) = body.get("tools").cloned() {
                body["tools"] = tools;
            }
            body.as_object_mut().unwrap().remove("max_tokens");
            body.as_object_mut().unwrap().remove("stream_options");
            Ok(("/api/chat".into(), body))
        }
        (ClientProtocol::Anthropic, ModelProtocol::Ollama) => {
            let (_, openai) = request(path, body, &ModelProtocol::Openai)?;
            request("/v1/chat/completions", openai, &ModelProtocol::Ollama)
        }
        _ => Ok((path.into(), body)),
    }
}
fn text(value: &Value) -> Result<String> {
    if let Some(text) = value.as_str() {
        return Ok(text.into());
    }
    if value.is_null() {
        return Ok(String::new());
    }
    let mut result = Vec::new();
    for block in value
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("text or text blocks required"))?
    {
        ensure!(
            matches!(block["type"].as_str(), Some("text" | "input_text")),
            "cross-protocol content must be text"
        );
        result.push(block["text"].as_str().unwrap_or_default());
    }
    Ok(result.join("\n"))
}

pub struct Wire {
    client: ClientProtocol,
    upstream: ModelProtocol,
    streaming: bool,
    buffer: Vec<u8>,
    started: bool,
    saw_completion: bool,
    finished: bool,
    blocks: BTreeMap<i64, Tool>,
    text_block: Option<u64>,
    next_block: u64,
    input: u64,
    output: u64,
    model: String,
    response_stream: responses::Stream,
}
#[derive(Default)]
struct Tool {
    index: u64,
    id: String,
    name: String,
    pending: String,
    started: bool,
}
impl Wire {
    pub fn new(
        client: ClientProtocol,
        upstream: ModelProtocol,
        streaming: bool,
        model: String,
    ) -> Self {
        Self {
            client,
            upstream,
            streaming,
            buffer: vec![],
            started: false,
            saw_completion: false,
            finished: false,
            blocks: BTreeMap::new(),
            text_block: None,
            next_block: 0,
            input: 0,
            output: 0,
            response_stream: responses::Stream::new(model.clone()),
            model,
        }
    }
    pub fn converts(&self) -> bool {
        self.client == ClientProtocol::Responses
            || matches!(
                (self.client, &self.upstream),
                (
                    ClientProtocol::Anthropic,
                    ModelProtocol::Openai | ModelProtocol::Ollama
                ) | (
                    ClientProtocol::Openai,
                    ModelProtocol::Anthropic | ModelProtocol::Ollama
                )
            )
    }
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<u8>> {
        if !self.converts() {
            return Ok(bytes.to_vec());
        }
        self.buffer.extend_from_slice(bytes);
        ensure!(
            self.buffer.len() <= 4 * 1024 * 1024,
            "adapter frame exceeds 4 MiB"
        );
        if !self.streaming {
            return Ok(vec![]);
        }
        let mut output = Vec::new();
        while let Some(end) = self.buffer.iter().position(|b| *b == b'\n') {
            let line = self.buffer.drain(..=end).collect::<Vec<_>>();
            let data = if self.upstream == ModelProtocol::Ollama {
                line.as_slice()
            } else if let Some(data) = line
                .strip_prefix(b"data: ")
                .or_else(|| line.strip_prefix(b"data:"))
            {
                data
            } else {
                continue;
            };
            let data = std::str::from_utf8(data)?.trim();
            if data.is_empty() {
                continue;
            }
            if data == "[DONE]" {
                ensure!(
                    self.saw_completion,
                    "upstream stream ended without a finish reason"
                );
                self.finish_stream(&mut output)?;
                continue;
            }
            let value: Value = serde_json::from_str(data)?;
            if self.upstream == ModelProtocol::Anthropic {
                self.convert_anthropic_event(&value, &mut output)?;
            } else {
                let value = if self.upstream == ModelProtocol::Ollama {
                    ollama_openai(&value)
                } else {
                    value
                };
                if self.client == ClientProtocol::Anthropic {
                    self.emit_anthropic_chunk(&value, &mut output)?;
                } else if self.client == ClientProtocol::Responses {
                    output.extend(self.response_stream.feed(&value)?);
                    if value["choices"][0]["finish_reason"].is_string() {
                        self.saw_completion = true;
                    }
                } else {
                    emit_openai(&value, &mut output)?;
                    if value["choices"][0]["finish_reason"].is_string() {
                        self.saw_completion = true;
                        self.finish_stream(&mut output)?;
                    }
                }
            }
        }
        Ok(output)
    }
    pub fn finish(&mut self) -> Result<Vec<u8>> {
        if !self.converts() {
            return Ok(vec![]);
        }
        if !self.streaming {
            let value: Value = serde_json::from_slice(&self.buffer)?;
            let chat = if self.upstream == ModelProtocol::Anthropic {
                anthropic_openai(&value)?
            } else if self.upstream == ModelProtocol::Ollama {
                ollama_openai(&value)
            } else {
                value
            };
            let output = match self.client {
                ClientProtocol::Anthropic => openai_anthropic(&chat)?,
                ClientProtocol::Responses => responses::response(&chat)?,
                _ => chat,
            };
            return Ok(serde_json::to_vec(&output)?);
        }
        ensure!(
            self.saw_completion,
            "upstream stream ended without a finish reason"
        );
        let mut output = Vec::new();
        self.finish_stream(&mut output)?;
        Ok(output)
    }
    fn emit_anthropic_chunk(&mut self, value: &Value, output: &mut Vec<u8>) -> Result<()> {
        if !self.started {
            self.started = true;
            emit_anthropic(
                "message_start",
                json!({"message":{"id":value.get("id").cloned().unwrap_or(json!("eg-message")),"type":"message","role":"assistant","model":self.model,"content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":0,"output_tokens":0}}}),
                output,
            )?;
        }
        if let Some(usage) = value.get("usage") {
            self.input = usage["prompt_tokens"].as_u64().unwrap_or(self.input);
            self.output = usage["completion_tokens"].as_u64().unwrap_or(self.output);
        }
        let delta = &value["choices"][0]["delta"];
        if let Some(text) = delta["content"].as_str() {
            let index = if let Some(index) = self.text_block {
                index
            } else {
                let index = self.next_block;
                self.next_block += 1;
                self.text_block = Some(index);
                emit_anthropic(
                    "content_block_start",
                    json!({"index":index,"content_block":{"type":"text","text":""}}),
                    output,
                )?;
                index
            };
            emit_anthropic(
                "content_block_delta",
                json!({"index":index,"delta":{"type":"text_delta","text":text}}),
                output,
            )?;
        }
        for call in delta["tool_calls"].as_array().into_iter().flatten() {
            let key = call["index"].as_i64().unwrap_or_default();
            let tool = self.blocks.entry(key).or_insert_with(|| {
                let index = self.next_block;
                self.next_block += 1;
                Tool {
                    index,
                    ..Default::default()
                }
            });
            if let Some(id) = call["id"].as_str() {
                ensure!(
                    tool.id.is_empty() || tool.id == id,
                    "upstream changed tool call ID"
                );
                tool.id = id.into();
            }
            if let Some(name) = call["function"]["name"].as_str() {
                if tool.started {
                    ensure!(tool.name == name, "upstream changed active tool name");
                } else {
                    tool.name.push_str(name);
                }
            }
            if let Some(arguments) = call["function"]["arguments"].as_str() {
                tool.pending.push_str(arguments);
            }
            if !tool.started
                && !tool.id.is_empty()
                && !tool.name.is_empty()
                && !tool.pending.is_empty()
            {
                tool.started = true;
                emit_anthropic(
                    "content_block_start",
                    json!({"index":tool.index,"content_block":{"type":"tool_use","id":tool.id,"name":tool.name,"input":{}}}),
                    output,
                )?;
            }
            if tool.started && !tool.pending.is_empty() {
                let args = std::mem::take(&mut tool.pending);
                emit_anthropic(
                    "content_block_delta",
                    json!({"index":tool.index,"delta":{"type":"input_json_delta","partial_json":args}}),
                    output,
                )?;
            }
        }
        if let Some(reason) = value["choices"][0]["finish_reason"].as_str() {
            self.saw_completion = true;
            for tool in self.blocks.values_mut() {
                if !tool.started {
                    ensure!(
                        !tool.name.is_empty() && !tool.id.is_empty(),
                        "incomplete tool call"
                    );
                    tool.started = true;
                    emit_anthropic(
                        "content_block_start",
                        json!({"index":tool.index,"content_block":{"type":"tool_use","id":tool.id,"name":tool.name,"input":{}}}),
                        output,
                    )?;
                }
                emit_anthropic("content_block_stop", json!({"index":tool.index}), output)?;
            }
            if let Some(index) = self.text_block.take() {
                emit_anthropic("content_block_stop", json!({"index":index}), output)?;
            }
            let reason = if reason == "length" {
                "max_tokens"
            } else if !self.blocks.is_empty() {
                "tool_use"
            } else {
                "end_turn"
            };
            emit_anthropic(
                "message_delta",
                json!({"delta":{"stop_reason":reason,"stop_sequence":null},"usage":{"output_tokens":self.output}}),
                output,
            )?;
        }
        Ok(())
    }
    fn convert_anthropic_event(&mut self, value: &Value, output: &mut Vec<u8>) -> Result<()> {
        let event = value["type"].as_str().unwrap_or_default();
        let chunk = match event {
            "message_start" => {
                self.input = value["message"]["usage"]["input_tokens"]
                    .as_u64()
                    .unwrap_or(0);
                Some(
                    json!({"choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]}),
                )
            }
            "content_block_start" if value["content_block"]["type"] == "tool_use" => Some(
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":value["index"],"id":value["content_block"]["id"],"type":"function","function":{"name":value["content_block"]["name"],"arguments":""}}]},"finish_reason":null}]}),
            ),
            "content_block_delta" => {
                let delta = &value["delta"];
                Some(if delta["type"] == "text_delta" {
                    json!({"choices":[{"index":0,"delta":{"content":delta["text"]},"finish_reason":null}]})
                } else if delta["type"] == "input_json_delta" {
                    json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":value["index"],"function":{"arguments":delta["partial_json"]}}]},"finish_reason":null}]})
                } else {
                    return Ok(());
                })
            }
            "message_delta" => {
                self.output = value["usage"]["output_tokens"].as_u64().unwrap_or(0);
                Some(
                    json!({"choices":[{"index":0,"delta":{},"finish_reason":match value["delta"]["stop_reason"].as_str(){Some("tool_use")=>"tool_calls",Some("max_tokens")=>"length",_=>"stop"}}],"usage":{"prompt_tokens":self.input,"completion_tokens":self.output,"total_tokens":self.input+self.output}}),
                )
            }
            "message_stop" => {
                self.saw_completion = true;
                self.finish_stream(output)?;
                None
            }
            "error" => anyhow::bail!("Anthropic upstream stream error"),
            _ => None,
        };
        if let Some(mut chunk) = chunk {
            chunk["id"] = json!("eg-stream");
            chunk["object"] = json!("chat.completion.chunk");
            chunk["model"] = json!(self.model);
            if self.client == ClientProtocol::Responses {
                output.extend(self.response_stream.feed(&chunk)?);
            } else {
                emit_openai(&chunk, output)?;
            }
        }
        Ok(())
    }
    fn finish_stream(&mut self, output: &mut Vec<u8>) -> Result<()> {
        if !self.finished {
            self.finished = true;
            if self.client == ClientProtocol::Anthropic {
                emit_anthropic(
                    "message_delta",
                    json!({"delta":{},"usage":{"input_tokens":self.input,"output_tokens":self.output}}),
                    output,
                )?;
                emit_anthropic("message_stop", json!({}), output)?;
            } else if self.client == ClientProtocol::Responses {
                output.extend(self.response_stream.finish()?);
            } else {
                output.extend_from_slice(b"data: [DONE]\n\n");
            }
        }
        Ok(())
    }
}
fn emit_anthropic(event: &str, mut body: Value, output: &mut Vec<u8>) -> Result<()> {
    body["type"] = json!(event);
    output.extend_from_slice(
        format!(
            "event: {event}\ndata: {}\n\n",
            serde_json::to_string(&body)?
        )
        .as_bytes(),
    );
    Ok(())
}
fn emit_openai(value: &Value, output: &mut Vec<u8>) -> Result<()> {
    output.extend_from_slice(format!("data: {}\n\n", serde_json::to_string(value)?).as_bytes());
    Ok(())
}
fn openai_anthropic(value: &Value) -> Result<Value> {
    let message = &value["choices"][0]["message"];
    let mut content = Vec::new();
    if let Some(text) = message["content"].as_str() {
        content.push(json!({"type":"text","text":text}));
    }
    for call in message["tool_calls"].as_array().into_iter().flatten() {
        content.push(json!({"type":"tool_use","id":call["id"],"name":call["function"]["name"],"input":serde_json::from_str::<Value>(call["function"]["arguments"].as_str().unwrap_or("{}"))?}));
    }
    let stop = if value["choices"][0]["finish_reason"] == "length" {
        "max_tokens"
    } else if content.iter().any(|block| block["type"] == "tool_use") {
        "tool_use"
    } else {
        "end_turn"
    };
    Ok(
        json!({"id":value.get("id").cloned().unwrap_or(json!("eg-message")),"type":"message","role":"assistant","model":value["model"],"content":content,"stop_reason":stop,"stop_sequence":null,"usage":{"input_tokens":value["usage"]["prompt_tokens"],"output_tokens":value["usage"]["completion_tokens"]}}),
    )
}
fn anthropic_openai(value: &Value) -> Result<Value> {
    let mut text = String::new();
    let mut calls = Vec::new();
    for block in value["content"].as_array().into_iter().flatten() {
        match block["type"].as_str(){Some("text")=>text.push_str(block["text"].as_str().unwrap_or_default()),Some("tool_use")=>calls.push(json!({"id":block["id"],"type":"function","function":{"name":block["name"],"arguments":serde_json::to_string(&block["input"])?}})),_=>{}}
    }
    let mut message = json!({"role":"assistant","content":text});
    if !calls.is_empty() {
        message["tool_calls"] = json!(calls);
    }
    Ok(
        json!({"id":value["id"],"object":"chat.completion","model":value["model"],"choices":[{"index":0,"message":message,"finish_reason":match value["stop_reason"].as_str(){Some("max_tokens")=>"length",Some("tool_use")=>"tool_calls",_=>"stop"}}],"usage":{"prompt_tokens":value["usage"]["input_tokens"],"completion_tokens":value["usage"]["output_tokens"]}}),
    )
}
fn ollama_openai(value: &Value) -> Value {
    let mut message = value["message"].clone();
    if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for (index, call) in calls.iter_mut().enumerate() {
            call["index"] = json!(index);
            call["id"] = json!(format!("eg-call-{index}"));
            if call["function"]["arguments"].is_object() {
                call["function"]["arguments"] =
                    json!(serde_json::to_string(&call["function"]["arguments"]).unwrap());
            }
        }
    }
    let mut choice = json!({"index":0,"message":message,"delta":message,"finish_reason":null});
    if value["done"] == true {
        choice["finish_reason"] = json!(if message["tool_calls"]
            .as_array()
            .is_some_and(|v| !v.is_empty())
        {
            "tool_calls"
        } else {
            "stop"
        });
    }
    json!({"id":"eg-ollama","object":"chat.completion.chunk","model":value["model"],"choices":[choice],"usage":{"prompt_tokens":value["prompt_eval_count"].as_u64().unwrap_or(0),"completion_tokens":value["eval_count"].as_u64().unwrap_or(0)}})
}

pub fn responses_chat_request(body: Value) -> Result<Value> {
    responses::request(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fragmented_tools_round_trip_across_both_streaming_protocols() {
        let mut wire = Wire::new(
            ClientProtocol::Anthropic,
            ModelProtocol::Openai,
            true,
            "fixture".into(),
        );
        let chunks = [
            json!({"choices":[{"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":"{\"a\":"}}]}}]}),
            json!({"choices":[{"delta":{"role":"assistant","tool_calls":[{"index":0,"function":{"arguments":"1}"}}]},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3}}),
        ];
        let input = chunks
            .iter()
            .map(|chunk| format!("data: {chunk}\n\n"))
            .collect::<String>()
            + "data: [DONE]\n\n";
        let mut output = Vec::new();
        for byte in input.bytes() {
            output.extend(wire.feed(&[byte]).unwrap());
        }
        output.extend(wire.finish().unwrap());
        let output = String::from_utf8(output).unwrap();
        assert_eq!(output.matches("event: message_start").count(), 1);
        assert_eq!(output.matches("event: message_stop").count(), 1);
        assert!(output.contains("input_json_delta"));
        assert!(output.contains("\"stop_reason\":\"tool_use\""));
        let mut reverse = Wire::new(
            ClientProtocol::Openai,
            ModelProtocol::Anthropic,
            true,
            "fixture".into(),
        );
        let mut roundtrip = reverse.feed(output.as_bytes()).unwrap();
        roundtrip.extend(reverse.finish().unwrap());
        let roundtrip = String::from_utf8(roundtrip).unwrap();
        assert!(roundtrip.contains("\"finish_reason\":\"tool_calls\""));
        assert_eq!(roundtrip.matches("data: [DONE]").count(), 1);
    }
    #[test]
    fn tool_blocks_override_inconsistent_nonstream_finish_reasons() {
        let input = json!({"choices":[{"message":{"tool_calls":[{"id":"c","function":{"name":"read","arguments":"{}"}}]},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":2}});
        assert_eq!(openai_anthropic(&input).unwrap()["stop_reason"], "tool_use");
        let mut truncated = Wire::new(
            ClientProtocol::Anthropic,
            ModelProtocol::Openai,
            true,
            "fixture".into(),
        );
        truncated
            .feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n")
            .unwrap();
        assert!(truncated.finish().is_err());
    }
}
