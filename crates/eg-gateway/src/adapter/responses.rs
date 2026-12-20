use anyhow::Result;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub fn request(mut input: Value) -> Result<Value> {
    let mut messages = Vec::new();
    if let Some(instructions) = input["instructions"].as_str() {
        messages.push(json!({"role":"system","content":instructions}));
    }
    if let Some(text) = input["input"].as_str() {
        messages.push(json!({"role":"user","content":text}));
    }
    for item in input["input"].as_array().into_iter().flatten() {
        match item["type"].as_str().unwrap_or("message"){
            "message"=>{
                let mut text=String::new();
                if let Some(content)=item["content"].as_str(){text=content.into();}
                for block in item["content"].as_array().into_iter().flatten(){ensure!(matches!(block["type"].as_str(),Some("input_text"|"output_text"|"text")),"Responses cross-provider conversion requires text input");text.push_str(block["text"].as_str().unwrap_or_default());}
                messages.push(json!({"role":item["role"],"content":text}));
            }
            "function_call"=>messages.push(json!({"role":"assistant","content":null,"tool_calls":[{"id":item["call_id"],"type":"function","function":{"name":item["name"],"arguments":item["arguments"]}}]})),
            "function_call_output"=>messages.push(json!({"role":"tool","tool_call_id":item["call_id"],"content":item["output"]})),
            "reasoning"=>{},
            other=>anyhow::bail!("unsupported Responses input item {other}"),
        }
    }
    let mut tools = Vec::new();
    for tool in input["tools"].as_array().into_iter().flatten() {
        ensure!(
            tool["type"] == "function",
            "cross-provider Responses tools must be functions"
        );
        tools.push(json!({"type":"function","function":{"name":tool["name"],"description":tool.get("description").cloned().unwrap_or(json!("")),"parameters":tool["parameters"]}}));
    }
    input["messages"] = json!(messages);
    if !tools.is_empty() {
        input["tools"] = json!(tools);
    } else {
        input.as_object_mut().unwrap().remove("tools");
    }
    if let Some(limit) = input.get("max_output_tokens").cloned() {
        input["max_tokens"] = limit;
    }
    for field in [
        "input",
        "instructions",
        "max_output_tokens",
        "previous_response_id",
        "store",
        "include",
        "reasoning",
        "text",
        "metadata",
        "truncation",
        "prompt_cache_key",
        "safety_identifier",
    ] {
        input.as_object_mut().unwrap().remove(field);
    }
    Ok(input)
}

pub fn response(chat: &Value) -> Result<Value> {
    let mut stream = Stream::new(chat["model"].as_str().unwrap_or_default().into());
    let message = &chat["choices"][0]["message"];
    let calls = message["tool_calls"].as_array().map(|calls| {
        calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                let mut call = call.clone();
                call["index"] = json!(index);
                call
            })
            .collect::<Vec<_>>()
    });
    let mut delta = message.clone();
    if let Some(calls) = calls {
        delta["tool_calls"] = json!(calls);
    }
    stream.feed(&json!({"choices":[{"delta":delta,"finish_reason":chat["choices"][0]["finish_reason"]}],"usage":chat["usage"]}))?;
    stream.finish()?;
    Ok(stream.envelope(true))
}

pub struct Stream {
    id: String,
    model: String,
    sequence: u64,
    started: bool,
    finished: bool,
    items: Vec<Value>,
    text: Option<usize>,
    tools: BTreeMap<i64, usize>,
    input: u64,
    output: u64,
    incomplete: bool,
}
impl Stream {
    pub fn new(model: String) -> Self {
        Self {
            id: format!("resp_{}", uuid::Uuid::new_v4().simple()),
            model,
            sequence: 0,
            started: false,
            finished: false,
            items: vec![],
            text: None,
            tools: BTreeMap::new(),
            input: 0,
            output: 0,
            incomplete: false,
        }
    }
    pub fn feed(&mut self, chunk: &Value) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        if !self.started {
            self.started = true;
            self.emit(
                "response.created",
                json!({"response":self.envelope(false)}),
                &mut output,
            )?;
            self.emit(
                "response.in_progress",
                json!({"response":self.envelope(false)}),
                &mut output,
            )?;
        }
        if let Some(usage) = chunk.get("usage") {
            self.input = usage["prompt_tokens"].as_u64().unwrap_or(self.input);
            self.output = usage["completion_tokens"].as_u64().unwrap_or(self.output);
        }
        let delta = &chunk["choices"][0]["delta"];
        if let Some(text) = delta["content"].as_str().filter(|text| !text.is_empty()) {
            let index = if let Some(index) = self.text {
                index
            } else {
                let index = self.items.len();
                let id = format!("msg_{}", uuid::Uuid::new_v4().simple());
                let item = json!({"id":id,"type":"message","role":"assistant","status":"in_progress","content":[]});
                self.items.push(item.clone());
                self.text = Some(index);
                self.emit(
                    "response.output_item.added",
                    json!({"output_index":index,"item":item}),
                    &mut output,
                )?;
                self.items[index]["content"] =
                    json!([{"type":"output_text","text":"","annotations":[]}]);
                self.emit("response.content_part.added",json!({"item_id":id,"output_index":index,"content_index":0,"part":self.items[index]["content"][0]}),&mut output)?;
                index
            };
            let mut full = self.items[index]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            full.push_str(text);
            self.items[index]["content"][0]["text"] = json!(full);
            self.emit("response.output_text.delta",json!({"item_id":self.items[index]["id"],"output_index":index,"content_index":0,"delta":text,"logprobs":[]}),&mut output)?;
        }
        for call in delta["tool_calls"].as_array().into_iter().flatten() {
            let key = call["index"].as_i64().unwrap_or_default();
            let index = if let Some(index) = self.tools.get(&key) {
                *index
            } else {
                let index = self.items.len();
                let id = format!("fc_{}", uuid::Uuid::new_v4().simple());
                let item = json!({"id":id,"type":"function_call","call_id":call["id"],"name":call["function"]["name"],"arguments":"","status":"in_progress"});
                self.items.push(item.clone());
                self.tools.insert(key, index);
                self.emit(
                    "response.output_item.added",
                    json!({"output_index":index,"item":item}),
                    &mut output,
                )?;
                index
            };
            if let Some(id) = call["id"].as_str() {
                self.items[index]["call_id"] = json!(id);
            }
            if let Some(name) = call["function"]["name"].as_str() {
                self.items[index]["name"] = json!(name);
            }
            if let Some(arguments) = call["function"]["arguments"].as_str() {
                let mut full = self.items[index]["arguments"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                full.push_str(arguments);
                self.items[index]["arguments"] = json!(full);
                self.emit("response.function_call_arguments.delta",json!({"item_id":self.items[index]["id"],"output_index":index,"delta":arguments}),&mut output)?;
            }
        }
        if chunk["choices"][0]["finish_reason"] == "length" {
            self.incomplete = true;
        }
        Ok(output)
    }
    pub fn finish(&mut self) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        if self.finished {
            return Ok(output);
        }
        self.finished = true;
        for index in 0..self.items.len() {
            let id = self.items[index]["id"].clone();
            if self.items[index]["type"] == "message" {
                self.emit("response.output_text.done",json!({"item_id":id,"output_index":index,"content_index":0,"text":self.items[index]["content"][0]["text"],"logprobs":[]}),&mut output)?;
                self.emit("response.content_part.done",json!({"item_id":id,"output_index":index,"content_index":0,"part":self.items[index]["content"][0]}),&mut output)?;
            } else {
                self.emit("response.function_call_arguments.done",json!({"item_id":id,"output_index":index,"arguments":self.items[index]["arguments"]}),&mut output)?;
            }
            self.items[index]["status"] = json!("completed");
            self.emit(
                "response.output_item.done",
                json!({"output_index":index,"item":self.items[index]}),
                &mut output,
            )?;
        }
        self.emit(
            if self.incomplete {
                "response.incomplete"
            } else {
                "response.completed"
            },
            json!({"response":self.envelope(true)}),
            &mut output,
        )?;
        Ok(output)
    }
    fn envelope(&self, done: bool) -> Value {
        json!({"id":self.id,"object":"response","created_at":eg_core::now_ms()/1000,"model":self.model,"status":if done{if self.incomplete{"incomplete"}else{"completed"}}else{"in_progress"},"error":null,"incomplete_details":if self.incomplete{json!({"reason":"max_output_tokens"})}else{Value::Null},"output":self.items,"parallel_tool_calls":true,"tool_choice":"auto","tools":[],"usage":{"input_tokens":self.input,"output_tokens":self.output,"total_tokens":self.input+self.output,"input_tokens_details":{"cached_tokens":0},"output_tokens_details":{"reasoning_tokens":0}}})
    }
    fn emit(&mut self, kind: &str, mut value: Value, output: &mut Vec<u8>) -> Result<()> {
        value["type"] = json!(kind);
        value["sequence_number"] = json!(self.sequence);
        self.sequence += 1;
        output.extend_from_slice(format!("event: {kind}\ndata: {value}\n\n").as_bytes());
        Ok(())
    }
}
