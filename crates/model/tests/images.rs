//! The images a tool returned, as each API is sent them, and requests
//! without any, which stay exactly as they were before images were.

use mensor_mind::{Content, Media, Message, ModelRequest, Role, Tool};
use mensor_model::{Config, Credential, Exchange, ToolImages};
use serde_json::{Value, json};

/// A conversation whose first result carries `images`.
fn request(images: Vec<Media>) -> ModelRequest {
    ModelRequest {
        seen: 4,
        model: None,
        effort: None,
        system: Some("Be brief.".into()),
        messages: vec![
            Message {
                role: Role::User,
                content: vec![Content::Text("list the files".into())],
            },
            Message {
                role: Role::Assistant,
                content: vec![
                    Content::Text("Looking.".into()),
                    Content::ToolUse {
                        id: "tu_1".into(),
                        name: "bash".into(),
                        input: json!({"command": "ls"}),
                    },
                    Content::ToolUse {
                        id: "tu_2".into(),
                        name: "bash".into(),
                        input: json!({"command": "cat x"}),
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![
                    Content::ToolResult {
                        tool_use: "tu_1".into(),
                        text: "a.txt\nb.txt".into(),
                        error: false,
                        images,
                    },
                    Content::ToolResult {
                        tool_use: "tu_2".into(),
                        text: "no such file".into(),
                        error: true,
                        images: Vec::new(),
                    },
                    Content::Text("and then stop".into()),
                ],
            },
        ],
        tools: vec![Tool {
            name: "bash".into(),
            description: "Run a command.".into(),
            input: json!({"type": "object", "properties": {"command": {"type": "string"}}}),
        }],
        text_only: false,
    }
}

fn png() -> Media {
    Media {
        media_type: "image/png".into(),
        width: 64,
        height: 32,
        data: "iVBORw0KGgo=".into(),
    }
}

fn configs(placed: ToolImages) -> [Config; 3] {
    [
        Config::messages(Credential::ApiKey("sk".into()), "claude-opus-5-5"),
        Config::chat("sk", "gpt-6.1"),
        Config::responses("sk", "gpt-6.2"),
    ]
    .map(|mut config| {
        config.tool_images = placed;
        config
    })
}

fn body(config: &Config, request: &ModelRequest) -> String {
    Exchange::new(config, request).post().body
}

fn sent(config: &Config, request: &ModelRequest) -> Value {
    serde_json::from_str(&body(config, request)).unwrap()
}

/// The bodies mensor 0.1.7 sent for `request(vec![])`, byte for byte.
const MESSAGES_0_1_7: &str = r#"{"model":"claude-opus-5-5","max_tokens":16000,"stream":true,"system":"Be brief.","tools":[{"name":"bash","description":"Run a command.","input_schema":{"properties":{"command":{"type":"string"}},"type":"object"}}],"messages":[{"role":"user","content":[{"type":"text","text":"list the files"}]},{"role":"assistant","content":[{"type":"text","text":"Looking."},{"type":"tool_use","id":"tu_1","name":"bash","input":{"command":"ls"}},{"type":"tool_use","id":"tu_2","name":"bash","input":{"command":"cat x"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu_1","content":"a.txt\nb.txt"},{"type":"tool_result","tool_use_id":"tu_2","content":"no such file","is_error":true},{"type":"text","text":"and then stop"}]}],"cache_control":{"type":"ephemeral"},"fallbacks":"default","thinking":{"display":"summarized","type":"adaptive"}}"#;
const CHAT_0_1_7: &str = r#"{"model":"gpt-6.1","stream":true,"stream_options":{"include_usage":true},"messages":[{"role":"system","content":"Be brief."},{"role":"user","content":"list the files"},{"role":"assistant","content":"Looking.","tool_calls":[{"id":"tu_1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"ls\"}"}},{"id":"tu_2","type":"function","function":{"name":"bash","arguments":"{\"command\":\"cat x\"}"}}]},{"role":"tool","content":"a.txt\nb.txt","tool_call_id":"tu_1"},{"role":"tool","content":"Error: no such file","tool_call_id":"tu_2"},{"role":"user","content":"and then stop"}],"tools":[{"type":"function","function":{"name":"bash","description":"Run a command.","parameters":{"properties":{"command":{"type":"string"}},"type":"object"}}}]}"#;
const RESPONSES_0_1_7: &str = r#"{"model":"gpt-6.2","instructions":"Be brief.","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"list the files"}]},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Looking."}]},{"type":"function_call","call_id":"tu_1","name":"bash","arguments":"{\"command\":\"ls\"}"},{"type":"function_call","call_id":"tu_2","name":"bash","arguments":"{\"command\":\"cat x\"}"},{"type":"function_call_output","call_id":"tu_1","output":"a.txt\nb.txt"},{"type":"function_call_output","call_id":"tu_2","output":"Error: no such file"},{"type":"message","role":"user","content":[{"type":"input_text","text":"and then stop"}]}],"tools":[{"type":"function","name":"bash","description":"Run a command.","parameters":{"properties":{"command":{"type":"string"}},"type":"object"},"strict":false}],"stream":true,"store":false,"include":["reasoning.encrypted_content"]}"#;

#[test]
fn a_request_without_images_is_sent_byte_for_byte_as_before() {
    for placed in [ToolImages::InResult, ToolImages::AfterResults] {
        let [messages, chat, responses] = configs(placed);
        let request = request(Vec::new());
        assert_eq!(body(&messages, &request), MESSAGES_0_1_7);
        assert_eq!(body(&chat, &request), CHAT_0_1_7);
        assert_eq!(body(&responses, &request), RESPONSES_0_1_7);
    }
}

#[test]
fn each_api_puts_images_where_it_takes_them_by_default() {
    let request = request(vec![png()]);
    let defaults = [
        Config::messages(Credential::ApiKey("sk".into()), "claude-opus-5-5"),
        Config::chat("sk", "gpt-6.1"),
        Config::responses("sk", "gpt-6.2"),
    ];
    let [messages, chat, responses] = configs(ToolImages::InResult);
    assert_eq!(body(&defaults[0], &request), body(&messages, &request));
    assert_eq!(body(&defaults[2], &request), body(&responses, &request));
    // Chat Completions refuses an image in a tool message.
    let [_, after, _] = configs(ToolImages::AfterResults);
    assert_eq!(body(&defaults[1], &request), body(&after, &request));
    assert_eq!(chat.api.tool_images(), ToolImages::AfterResults);
}

#[test]
fn images_go_in_the_tools_result_when_a_host_says() {
    let request = request(vec![png()]);
    let [messages, chat, responses] = configs(ToolImages::InResult);

    let sent_messages = sent(&messages, &request);
    let results = &sent_messages["messages"][2]["content"];
    assert_eq!(
        results[0],
        json!({"type": "tool_result", "tool_use_id": "tu_1", "content": [
            {"type": "text", "text": "a.txt\nb.txt"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}},
        ]})
    );
    assert_eq!(
        results[1],
        json!({"type": "tool_result", "tool_use_id": "tu_2", "content": "no such file", "is_error": true})
    );

    let sent_chat = sent(&chat, &request);
    assert_eq!(
        sent_chat["messages"][3],
        json!({"role": "tool", "tool_call_id": "tu_1", "content": [
            {"type": "text", "text": "a.txt\nb.txt"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}},
        ]})
    );
    assert_eq!(
        sent_chat["messages"][4]["content"],
        json!("Error: no such file")
    );
    assert_eq!(
        sent_chat["messages"][5],
        json!({"role": "user", "content": "and then stop"})
    );

    let sent_responses = sent(&responses, &request);
    let output = sent_responses["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["call_id"] == "tu_1" && item["type"] == "function_call_output")
        .unwrap();
    assert_eq!(
        output["output"],
        json!([
            {"type": "input_text", "text": "a.txt\nb.txt"},
            {"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgo="},
        ])
    );
}

#[test]
fn images_after_the_results_follow_them_in_the_users_turn() {
    let request = request(vec![png()]);
    let [messages, chat, responses] = configs(ToolImages::AfterResults);
    let named = "(Images from the result of tool use tu_1:)";

    let sent_messages = sent(&messages, &request);
    let turn = sent_messages["messages"][2]["content"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(turn[0]["content"], json!("a.txt\nb.txt"));
    assert_eq!(turn[1]["type"], "tool_result");
    assert_eq!(turn[2], json!({"type": "text", "text": named}));
    assert_eq!(
        turn[3],
        json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}})
    );
    assert_eq!(turn[4]["text"], "and then stop");
    assert_eq!(turn.len(), 5);

    let sent_chat = sent(&chat, &request);
    assert_eq!(sent_chat["messages"][3]["content"], json!("a.txt\nb.txt"));
    assert_eq!(
        sent_chat["messages"][5],
        json!({"role": "user", "content": [
            {"type": "text", "text": named},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}},
            {"type": "text", "text": "and then stop"},
        ]})
    );

    let sent_responses = sent(&responses, &request);
    let input = sent_responses["input"].as_array().unwrap();
    assert_eq!(
        input.last().unwrap(),
        &json!({"type": "message", "role": "user", "content": [
            {"type": "input_text", "text": named},
            {"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgo="},
            {"type": "input_text", "text": "and then stop"},
        ]})
    );
    let output = input
        .iter()
        .find(|item| item["call_id"] == "tu_1" && item["type"] == "function_call_output");
    assert_eq!(output.unwrap()["output"], json!("a.txt\nb.txt"));
}
