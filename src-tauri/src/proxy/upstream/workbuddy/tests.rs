use super::*;
use axum::{routing::post, Router};
use std::{collections::BTreeMap, time::Duration};
use tower::ServiceExt;

struct NativeMock {
    task: tokio::task::JoinHandle<()>,
}
impl Drop for NativeMock {
    fn drop(&mut self) {
        self.task.abort();
        std::env::remove_var("STELLAR_TEST_WORKBUDDY_BASE");
    }
}
fn settings() -> Settings {
    Settings {
        enabled: true,
        models: BTreeMap::from([("wb-sonnet".into(), "claude-sonnet-4-6".into())]),
        ..Default::default()
    }
}
fn seed() -> String {
    let mut account = workbuddy::accounts::parse_import(json!({"uid":"mock-uid","nickname":"Mock account","accessToken":"native_secret","refreshToken":"refresh_secret","expiresAt":workbuddy::accounts::now()+3600})).unwrap();
    account.models.push(workbuddy::accounts::Model {
        id: "claude-sonnet-4-6".into(),
        name: "Sonnet".into(),
    });
    workbuddy::accounts::upsert(account).unwrap().id
}
async fn mock() -> NativeMock {
    serve(Router::new().route("/v2/chat/completions", post(upstream))).await
}
async fn serve(router: Router) -> NativeMock {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    std::env::set_var(
        "STELLAR_TEST_WORKBUDDY_BASE",
        format!("http://{}", listener.local_addr().unwrap()),
    );
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    NativeMock { task }
}
async fn upstream(headers: axum::http::HeaderMap, Json(body): Json<Value>) -> Response {
    assert_eq!(headers[header::AUTHORIZATION], "Bearer native_secret");
    assert_eq!(headers["x-user-id"], "mock-uid");
    for name in ["cookie", "x-api-key", "x-forwarded-for", "x-refresh-token"] {
        assert!(!headers.contains_key(name));
    }
    assert_eq!(body["model"], "claude-sonnet-4-6");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert_eq!(body["messages"][0]["role"], "system");
    let user_content = &body["messages"][1]["content"];
    if user_content == "reject-before-generation" {
        return Response::builder().header(header::CONTENT_TYPE,"text/event-stream")
            .body(Body::from("data: {\"error\":{\"message\":\"upstream credential diagnostic must not leak\"}}\n\n")).unwrap();
    }
    if let Some(mode @ ("reject-after-generation" | "incomplete-after-generation")) =
        user_content.as_str()
    {
        let reject = mode == "reject-after-generation";
        let stream = async_stream::stream! {
            yield Ok::<_, std::io::Error>(bytes::Bytes::from(format!("data: {}\n\ndata: {}\n\n",
                json!({"choices":[{"delta":{"content":"partial"}}]}),
                json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":20,"prompt_cache_hit_tokens":600}}))));
            // Commit the HTTP response before the upstream fails.
            tokio::time::sleep(Duration::from_millis(50)).await;
            if reject {
                yield Ok(bytes::Bytes::from_static(b"data: {\"error\":{\"message\":\"upstream credential diagnostic must not leak\"}}\n\n"));
            }
        };
        return Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from_stream(stream))
            .unwrap();
    }
    assert_eq!(user_content, "hello");
    let events = format!(
        "data: {}\r\n\r\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"你好"},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":20,"prompt_cache_hit_tokens":600,"credit":999}})
    );
    let chunks: Vec<Result<bytes::Bytes, std::io::Error>> = events
        .as_bytes()
        .chunks(7)
        .map(|part| Ok(bytes::Bytes::copy_from_slice(part)))
        .collect();
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(futures::stream::iter(chunks)))
        .unwrap()
}
fn request(path: &str, model: &str, stream: bool) -> Request {
    let mut payload = if path == "/v1/responses" || path == "/responses" {
        json!({"instructions":"caller","input":"hello"})
    } else if path == "/v1/messages" {
        json!({"system":"caller","messages":[{"role":"user","content":"hello"}],"max_tokens":1024})
    } else {
        json!({"messages":[{"role":"system","content":"caller"},{"role":"user","content":"hello"}],"max_tokens":1024})
    };
    payload["model"] = json!(model);
    payload["stream"] = json!(stream);
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer downstream_secret")
        .header("cookie", "private-cookie")
        .body(Body::from(payload.to_string()))
        .unwrap()
}
async fn middleware(State(settings): State<Settings>, request: Request, next: Next) -> Response {
    let (request, model) = crate::proxy::middleware::user_token_models::requested_model(request)
        .await
        .unwrap();
    let public_id = model.unwrap();
    // Fixture for a binding already admitted by the global registry layer.
    let published = request
        .extensions()
        .get::<crate::modules::model_registry::PublishedModel>()
        .cloned()
        .unwrap_or_else(|| crate::modules::model_registry::PublishedModel {
            id: "fixture".into(),
            public_id: public_id.clone(),
            display_name: public_id.clone(),
            source_id: if public_id == "wb-sonnet" {
                crate::modules::model_registry::WORKBUDDY_SOURCE
            } else {
                crate::modules::model_registry::ANTIGRAVITY_SOURCE
            }
            .into(),
            native_model: "claude-sonnet-4-6".into(),
            extra_native_models: Vec::new(),
            extra_targets: Vec::new(),
            enabled: true,
            legacy: false,
        });
    dispatch(settings, published, 5, Policy::default(), request, next).await
}
fn app(settings: Settings) -> Router {
    Router::new()
        .route("/v1/chat/completions", post(|| async { "google path" }))
        .route("/v1/responses", post(|| async { "google path" }))
        .route("/responses", post(|| async { "google path" }))
        .route("/v1/messages", post(|| async { "google path" }))
        .route("/v1/images/generations", post(|| async { "google path" }))
        .layer(axum::middleware::from_fn_with_state(settings, middleware))
}
#[tokio::test]
async fn workbuddy_native_stream_to_three_protocols_and_pool_release() {
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    let _mock = mock().await;
    let id = seed();
    for path in [
        "/v1/chat/completions",
        "/v1/responses",
        "/responses",
        "/v1/messages",
    ] {
        for stream in [false, true] {
            let response = app(settings())
                .oneshot(request(path, "wb-sonnet", stream))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["x-upstream-provider"], "workbuddy");
            assert_eq!(
                response.headers()["x-account-email"],
                "mock-uid@workbuddy-cn"
            );
            let data = to_bytes(response.into_body(), 100_000).await.unwrap();
            let data = String::from_utf8(data.to_vec()).unwrap();
            assert!(data.contains("你好"));
            assert!(data.contains("wb-sonnet"));
            assert!(!data.contains("credit"));
            if !stream {
                let value: Value = serde_json::from_str(&data).unwrap();
                let usage =
                    crate::proxy::pipeline::usage::CanonicalUsage::from_gemini(&value["usage"]);
                assert_eq!(usage.total_input_tokens, 1000);
                assert_eq!(usage.cached_tokens, 600);
                assert_eq!(usage.output_tokens, 20);
            }
        }
    }
    let observed = workbuddy::accounts::list().unwrap();
    assert_eq!(observed[0].in_flight, 0);
    assert_eq!(observed[0].health.successes, 8);
    assert_eq!(observed[0].health.failures, 0);
    workbuddy::accounts::set_enabled(&id, false).unwrap();
    let unavailable = app(settings())
        .oneshot(request("/v1/chat/completions", "wb-sonnet", false))
        .await
        .unwrap();
    assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
    let google = app(settings())
        .oneshot(request("/v1/chat/completions", "gemini-flash", false))
        .await
        .unwrap();
    assert_eq!(
        to_bytes(google.into_body(), 100).await.unwrap(),
        "google path"
    );
    let unsupported = app(settings())
        .oneshot(request("/v1/images/generations", "wb-sonnet", false))
        .await
        .unwrap();
    assert_eq!(unsupported.status(), StatusCode::BAD_REQUEST);
    let mut disabled = settings();
    disabled.enabled = false;
    assert_eq!(
        app(disabled)
            .oneshot(request("/v1/chat/completions", "wb-sonnet", false))
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}
/// The WorkBuddy request conversion with structured output left at its default (off).
fn convert(protocol: codec::Protocol, body: Value) -> Result<Value, String> {
    codec::request_for(protocol, body, dialect_from(None))
}

#[test]
fn workbuddy_structured_output_is_opt_in() {
    assert!(!dialect_from(None).structured_output);
    for off in ["", "0", "false", "no", "off", "maybe"] {
        assert!(!dialect_from(Some(off)).structured_output, "{off:?}");
    }
    for on in ["1", "true", " TRUE ", "yes", "on"] {
        assert!(dialect_from(Some(on)).structured_output, "{on:?}");
    }
    let body = json!({"messages":[{"role":"system","content":"s"},{"role":"user","content":"u"}],"response_format":{"type":"json_object"}});
    let refused = codec::request_for(codec::Protocol::Chat, body.clone(), dialect_from(None));
    assert!(refused.unwrap_err().contains("response_format"));
    let forwarded =
        codec::request_for(codec::Protocol::Chat, body, dialect_from(Some("true"))).unwrap();
    assert_eq!(forwarded["response_format"]["type"], "json_object");
}

#[test]
fn workbuddy_codec_preserves_tools_images_and_rejects_stateful_loss() {
    use codec::Protocol;
    let converted = convert(Protocol::Responses,json!({"input":[{"role":"user","content":[{"type":"input_text","text":"look"},{"type":"input_image","image_url":"https://example.com/a.png"}]},{"type":"function_call","call_id":"call_1","name":"weather","arguments":"{}"},{"type":"function_call_output","call_id":"call_1","output":"rain"}],"tools":[{"type":"function","name":"weather","parameters":{"type":"object"}}]})).unwrap();
    assert_eq!(
        converted["messages"][0]["content"][1]["image_url"]["url"],
        "https://example.com/a.png"
    );
    assert_eq!(converted["messages"][2]["tool_call_id"], "call_1");
    assert_eq!(converted["tools"][0]["function"]["name"], "weather");
    assert!(convert(
        Protocol::Responses,
        json!({"input":"hello","previous_response_id":"resp_other_user"})
    )
    .is_err());
    // A forced Chat tool without a name is a request error, not an account failure.
    assert!(convert(
        Protocol::Chat,
        json!({"messages":[{"role":"user","content":"hi"}],"tool_choice":{"type":"function"}})
    )
    .is_err());
    let converted = convert(Protocol::Responses,json!({"input":[{"role":"user","content":"hi"},{"type":"web_search_call","id":"ws_1","status":"completed","action":{"type":"search","query":"q"}}],"tools":[{"type":"web_search","external_web_access":false},{"type":"web_search_preview"}],"tool_choice":{"type":"web_search"}})).unwrap();
    assert!(converted.get("tools").is_none());
    assert_eq!(converted["tool_choice"], "auto");
    assert_eq!(converted["messages"].as_array().unwrap().len(), 1);
    assert!(convert(
        Protocol::Responses,
        json!({"input":"hello","tools":[{"type":"file_search"}]})
    )
    .is_err());
    let converted = convert(Protocol::Responses,json!({"input":[{"type":"custom_tool_call","call_id":"call_p","name":"apply_patch","input":"*** Begin Patch"},{"type":"custom_tool_call_output","call_id":"call_p","output":"ok"}],"tools":[{"type":"custom","name":"apply_patch","description":"Edit files","format":{"type":"grammar","syntax":"lark","definition":"start: patch"}}],"tool_choice":{"type":"custom","name":"apply_patch"}})).unwrap();
    assert_eq!(converted["tools"][0]["function"]["name"], "apply_patch");
    assert_eq!(
        converted["tools"][0]["function"]["parameters"]["required"][0],
        "input"
    );
    assert!(
        converted["tools"][0]["function"]["parameters"]["properties"]["input"]["description"]
            .as_str()
            .unwrap()
            .contains("start: patch")
    );
    assert_eq!(
        converted["messages"][0]["tool_calls"][0]["function"]["arguments"],
        r#"{"input":"*** Begin Patch"}"#
    );
    assert_eq!(converted["messages"][1]["tool_call_id"], "call_p");
    assert_eq!(converted["tool_choice"]["function"]["name"], "apply_patch");
    let converted = convert(Protocol::Messages,json!({"messages":[{"role":"assistant","content":[{"type":"tool_use","id":"t","name":"weather","input":{"city":"Shanghai"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"rain"},{"type":"text","text":"thanks"}]}],"tools":[{"name":"weather","input_schema":{"type":"object"}}]})).unwrap();
    assert_eq!(converted["messages"][1]["role"], "tool");
    assert_eq!(converted["messages"][2]["content"][0]["text"], "thanks");
}
#[test]
fn workbuddy_codec_round_trips_codex_namespace_tools() {
    use codec::{namespaced_tools, Output, Protocol};
    // Shape captured from Codex: grouped function tools plus an MCP server namespace.
    let body = json!({
        "input":[
            {"role":"user","content":"run it"},
            {"type":"function_call","call_id":"call_js","namespace":"mcp__node_repl","name":"js","arguments":"{}"},
            {"type":"function_call_output","call_id":"call_js","output":"2"}
        ],
        "tools":[
            {"type":"function","name":"exec_command","parameters":{"type":"object"}},
            {"type":"namespace","name":"multi_agent_v1","description":"Agents","tools":[
                {"type":"function","name":"spawn_agent","description":"Spawn","strict":false,"parameters":{"type":"object"}}
            ]},
            {"type":"namespace","name":"mcp__node_repl","description":"REPL","tools":[
                {"type":"function","name":"js","description":"Run JS","strict":false,"parameters":{"type":"object"}}
            ]},
            {"type":"web_search","external_web_access":false}
        ],
        "tool_choice":{"type":"function","namespace":"multi_agent_v1","name":"spawn_agent"}
    });
    let namespaced = namespaced_tools(&body);
    let converted = convert(Protocol::Responses, body).unwrap();
    let names: Vec<&str> = converted["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "exec_command",
            "multi_agent_v1__spawn_agent",
            "mcp__node_repl__js"
        ]
    );
    assert!(converted["tools"]
        .as_array()
        .unwrap()
        .iter()
        .all(|t| t["type"] == "function" && t["function"].get("type").is_none()));
    // Replayed history and forced choices use the same flat names as the tool list.
    assert_eq!(
        converted["messages"][1]["tool_calls"][0]["function"]["name"],
        "mcp__node_repl__js"
    );
    assert_eq!(
        converted["tool_choice"]["function"]["name"],
        "multi_agent_v1__spawn_agent"
    );
    for name in &names[1..] {
        assert!(namespaced.get(name).is_some(), "{name}");
    }

    // Upstream calls by flat name come back as the client's namespace + name.
    let mut output = Output::new(Protocol::Responses, "wb-test").with_namespaced(namespaced);
    let mut frames = output.start();
    for chunk in [json!({"choices":[{"delta":{"tool_calls":[
            {"index":0,"id":"call_a","type":"function","function":{"name":"mcp__node_repl__js","arguments":"{}"}},
            {"index":1,"id":"call_b","type":"function","function":{"name":"exec_command","arguments":"{}"}}
        ]},"finish_reason":"tool_calls"}]})]
    {
        frames.extend(output.push(chunk).unwrap());
    }
    let (value, end) = output.end().unwrap();
    frames.extend(end);
    let calls = value["output"].as_array().unwrap();
    assert_eq!(calls[0]["name"], "js");
    assert_eq!(calls[0]["namespace"], "mcp__node_repl");
    assert_eq!(calls[1]["name"], "exec_command");
    assert!(calls[1].get("namespace").is_none());
    let added: Vec<Value> = frames
        .concat()
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["type"] == "response.output_item.added")
        .collect();
    assert_eq!(added[0]["item"]["namespace"], "mcp__node_repl");
    assert_eq!(added[0]["item"]["name"], "js");

    // Only function and custom tools may appear inside a namespace.
    assert!(convert(
        Protocol::Responses,
        json!({"input":"hi","tools":[{"type":"namespace","name":"ns","tools":[{"type":"file_search"}]}]})
    )
    .is_err());
}
/// Role + tool call ids per converted message, for asserting the replayed history shape.
fn history_shape(converted: &Value) -> Vec<(String, Vec<String>)> {
    converted["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            let ids = match m["role"].as_str().unwrap() {
                "tool" => vec![m["tool_call_id"].as_str().unwrap().to_owned()],
                _ => m["tool_calls"]
                    .as_array()
                    .map(|calls| {
                        calls
                            .iter()
                            .map(|c| c["id"].as_str().unwrap().to_owned())
                            .collect()
                    })
                    .unwrap_or_default(),
            };
            (m["role"].as_str().unwrap().to_owned(), ids)
        })
        .collect()
}
fn shape(expected: &[(&str, &[&str])]) -> Vec<(String, Vec<String>)> {
    expected
        .iter()
        .map(|(role, ids)| {
            (
                role.to_string(),
                ids.iter().map(|id| id.to_string()).collect(),
            )
        })
        .collect()
}
fn grouping_tools() -> Value {
    json!([
        {"type":"function","name":"read","parameters":{"type":"object"}},
        {"type":"custom","name":"apply_patch"},
        {"type":"namespace","name":"mcp__repl","tools":[{"type":"function","name":"js","parameters":{"type":"object"}}]}
    ])
}
#[test]
fn workbuddy_codec_groups_parallel_responses_calls_per_turn() {
    use codec::Protocol;
    let fc = |id: &str| json!({"type":"function_call","call_id":id,"name":"read","arguments":format!("{{\"path\":\"{id}\"}}")});
    let out =
        |id: &str| json!({"type":"function_call_output","call_id":id,"output":format!("out {id}")});
    let convert_input = |input: Value| {
        convert(
            Protocol::Responses,
            json!({"input":input,"tools":grouping_tools()}),
        )
        .unwrap()
    };

    // Single call: unchanged one-call assistant message.
    let single = convert_input(json!([{"role":"user","content":"go"}, fc("a"), out("a")]));
    assert_eq!(
        history_shape(&single),
        shape(&[("user", &[]), ("assistant", &["a"]), ("tool", &["a"])])
    );
    assert!(single["messages"][1]["content"].is_null());

    // One turn with function, custom and namespaced calls: one assistant message,
    // order, names, arguments and call ids preserved; results stay one per call.
    let parallel = convert_input(json!([
        {"role":"user","content":"go"},
        fc("a"),
        {"type":"reasoning","summary":[]},
        {"type":"custom_tool_call","call_id":"p","name":"apply_patch","input":"*** Begin Patch"},
        {"type":"function_call","call_id":"j","namespace":"mcp__repl","name":"js","arguments":"{}"},
        out("a"),
        {"type":"custom_tool_call_output","call_id":"p","output":"ok"},
        out("j"),
        {"role":"assistant","content":"done"}
    ]));
    assert_eq!(
        history_shape(&parallel),
        shape(&[
            ("user", &[]),
            ("assistant", &["a", "p", "j"]),
            ("tool", &["a"]),
            ("tool", &["p"]),
            ("tool", &["j"]),
            ("assistant", &[]),
        ])
    );
    let calls = &parallel["messages"][1]["tool_calls"];
    assert_eq!(calls[0]["function"]["name"], "read");
    assert_eq!(calls[0]["function"]["arguments"], r#"{"path":"a"}"#);
    assert_eq!(calls[1]["function"]["name"], "apply_patch");
    assert_eq!(
        calls[1]["function"]["arguments"],
        r#"{"input":"*** Begin Patch"}"#
    );
    assert_eq!(calls[2]["function"]["name"], "mcp__repl__js");
    assert_eq!(parallel["messages"][4]["content"], "out j");

    // Serial turns: a tool result or a message closes the group, never merging across turns.
    let serial = convert_input(json!([
        {"role":"user","content":"go"},
        fc("a"),
        out("a"),
        fc("b"),
        fc("c"),
        out("b"),
        out("c"),
        {"role":"assistant","content":"next"},
        fc("d"),
        out("d")
    ]));
    assert_eq!(
        history_shape(&serial),
        shape(&[
            ("user", &[]),
            ("assistant", &["a"]),
            ("tool", &["a"]),
            ("assistant", &["b", "c"]),
            ("tool", &["b"]),
            ("tool", &["c"]),
            ("assistant", &[]),
            ("assistant", &["d"]),
            ("tool", &["d"]),
        ])
    );
}
#[test]
fn workbuddy_streamed_parallel_calls_replay_as_one_assistant_turn() {
    use codec::{namespaced_tools, Output, Protocol};
    let first = json!({"input":[{"role":"user","content":"go"}],"tools":grouping_tools()});
    let mut output =
        Output::new(Protocol::Responses, "wb-test").with_namespaced(namespaced_tools(&first));
    output.start();
    for chunk in [
        json!({"choices":[{"delta":{"tool_calls":[
            {"index":0,"id":"call_a","type":"function","function":{"name":"read","arguments":"{\"path\":"}},
            {"index":1,"id":"call_p","type":"function","function":{"name":"apply_patch","arguments":"{\"input\":\"x\"}"}},
            {"index":2,"id":"call_j","type":"function","function":{"name":"mcp__repl__js","arguments":"{}"}}
        ]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[
            {"index":0,"function":{"arguments":"\"a.rs\"}"}}
        ]},"finish_reason":"tool_calls"}]}),
    ] {
        output.push(chunk).unwrap();
    }
    let (response, _) = output.end().unwrap();

    // Codex replays the streamed output items, then one result per call.
    let items = response["output"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    let mut input = vec![json!({"role":"user","content":"go"})];
    input.extend(items.iter().cloned());
    for item in items {
        input.push(json!({"type":"function_call_output","call_id":item["call_id"],"output":"ok"}));
    }
    let converted = convert(
        Protocol::Responses,
        json!({"input":input,"tools":grouping_tools()}),
    )
    .unwrap();
    assert_eq!(
        history_shape(&converted),
        shape(&[
            ("user", &[]),
            ("assistant", &["call_a", "call_p", "call_j"]),
            ("tool", &["call_a"]),
            ("tool", &["call_p"]),
            ("tool", &["call_j"]),
        ])
    );
    let calls = &converted["messages"][1]["tool_calls"];
    assert_eq!(calls[0]["function"]["arguments"], r#"{"path":"a.rs"}"#);
    assert_eq!(calls[1]["function"]["name"], "apply_patch");
    assert_eq!(calls[2]["function"]["name"], "mcp__repl__js");
}
#[test]
fn workbuddy_codec_streaming_tools_reasoning_and_incomplete_errors() {
    for protocol in [
        codec::Protocol::Chat,
        codec::Protocol::Responses,
        codec::Protocol::Messages,
    ] {
        let mut output = codec::Output::new(protocol, "wb-test");
        let mut frames = output.start();
        for chunk in [
            json!({"choices":[{"delta":{"reasoning_content":"think","content":"result"}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"weather","arguments":"{\"city\":"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"weather","arguments":"\"Shanghai\"}"}}]},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":20,"prompt_cache_hit_tokens":60,"credit":888}}),
        ] {
            frames.extend(output.push(chunk).unwrap());
        }
        let (value, end) = output.end().unwrap();
        frames.extend(end);
        let wire = frames.concat();
        assert!(!wire.contains("credit"));
        assert!(wire.contains("Shanghai"));
        let usage = crate::proxy::pipeline::usage::CanonicalUsage::from_gemini(&value["usage"]);
        assert_eq!(usage.total_input_tokens, 100);
        assert_eq!(usage.output_tokens, 20);
        if protocol == codec::Protocol::Chat {
            assert_eq!(
                value["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
                "weather"
            );
        }
        if protocol == codec::Protocol::Responses {
            let events: Vec<Value> = wire
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            for (i, event) in events.iter().enumerate() {
                assert_eq!(event["sequence_number"], i);
            }
            assert_eq!(events.last().unwrap()["type"], "response.completed");
        }
    }
    let mut incomplete = codec::Output::new(codec::Protocol::Chat, "wb-test");
    incomplete
        .push(json!({"choices":[{"delta":{"content":"partial"}}]}))
        .unwrap();
    assert!(incomplete.end().is_err());
}

#[tokio::test]
async fn workbuddy_full_gateway_starts_without_google_and_settles_http_and_sse() {
    use crate::commands::proxy::{internal_start_proxy_service, ProxyServiceState};
    use crate::modules::{billing, user_token_db as db};
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    db::init_db().unwrap();
    let token = db::create_token(
        "workbuddy-gateway".into(),
        "never".into(),
        None,
        0,
        None,
        None,
        None,
        1,
        0,
        vec!["claude-sonnet-4-6".into(), "customer-sonnet".into()],
    )
    .unwrap();
    db::update_token_with_balance(
        &token.id,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(Some(1_000_000)),
    )
    .unwrap();
    billing::save_prices(vec![
        billing::ModelPrice {
            pattern: "claude-sonnet-4-6".into(),
            price: billing::Price::PerToken {
                input_price_micros: 2_000_000,
                output_price_micros: 8_000_000,
                cached_price_micros: Some(500_000),
            },
        },
        billing::ModelPrice {
            pattern: "customer-sonnet".into(),
            price: billing::Price::PerCall {
                call_price_micros: 5000,
            },
        },
    ])
    .unwrap();
    let _mock = mock().await;
    let seed_id = seed();
    workbuddy::register_models(&workbuddy::accounts::get(&seed_id).unwrap().models).unwrap();
    let port = {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        socket.local_addr().unwrap().port()
    };
    let config = crate::proxy::ProxyConfig {
        port,
        api_key: "test-gateway-admin".into(),
        only_raw_quota_models: false,
        custom_mapping: std::collections::HashMap::from([(
            "customer-sonnet".into(),
            "claude-sonnet-4-6".into(),
        )]),
        auth_mode: crate::proxy::config::ProxyAuthMode::Strict,
        ..Default::default()
    };
    let state = ProxyServiceState::new();
    let status = internal_start_proxy_service(
        config.clone(),
        &state,
        crate::modules::integration::SystemManager::Headless,
    )
    .await
    .unwrap();
    assert!(status.running);
    assert_eq!(status.active_accounts, 0);
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let base = status.base_url;
    // The same settings save used by the Web UI must update the running scheduler.
    let mut saved = crate::models::AppConfig::new();
    saved.proxy = config;
    saved.proxy.scheduling.mode = crate::proxy::sticky_config::SchedulingMode::PerformanceFirst;
    saved.proxy.scheduling.max_wait_seconds = 0;
    saved.circuit_breaker.enabled = false;
    let updated = client
        .post(format!("{base}/api/config"))
        .bearer_auth("test-gateway-admin")
        .json(&json!({"config":saved}))
        .send()
        .await
        .unwrap();
    assert_eq!(updated.status(), StatusCode::OK);
    {
        let instance = state.instance.read().await;
        let manager = &instance.as_ref().unwrap().token_manager;
        assert_eq!(
            manager.get_sticky_config().await.mode,
            crate::proxy::sticky_config::SchedulingMode::PerformanceFirst
        );
        assert_eq!(manager.get_sticky_config().await.max_wait_seconds, 0);
        assert!(!manager.get_circuit_breaker_config().await.enabled);
    }

    let denied = client
        .get(format!("{base}/api/workbuddy-settings"))
        .bearer_auth(&token.token)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    for method in [reqwest::Method::GET, reqwest::Method::POST] {
        let denied = client
            .request(method, format!("{base}/api/workbuddy-models/verify"))
            .bearer_auth(&token.token)
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    }
    let progress = client
        .get(format!("{base}/api/workbuddy-models/verify"))
        .bearer_auth("test-gateway-admin")
        .send()
        .await
        .unwrap();
    assert_eq!(progress.status(), StatusCode::OK);
    assert_eq!(progress.json::<Value>().await.unwrap()["running"], false);
    let view: Value = client
        .get(format!("{base}/api/workbuddy-settings"))
        .bearer_auth("test-gateway-admin")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(view["account_count"], 1);
    assert!(view.get("api_key").is_none());
    let catalog: Value = client
        .get(format!("{base}/v1/models"))
        .bearer_auth(&token.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<_> = catalog["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["claude-sonnet-4-6", "customer-sonnet"]);
    let gemini: Value = client
        .get(format!("{base}/v1beta/models"))
        .bearer_auth("test-gateway-admin")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!gemini["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| matches!(
            entry["name"].as_str(),
            Some("models/claude-sonnet-4-6" | "models/customer-sonnet")
        )));
    let unavailable = client
        .get(format!("{base}/v1beta/models/customer-sonnet"))
        .bearer_auth("test-gateway-admin")
        .send()
        .await
        .unwrap();
    assert_eq!(unavailable.status(), StatusCode::NOT_FOUND);
    let _ = unavailable.text().await.unwrap();
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        for streaming in [false, true] {
            let body = to_bytes(
                request(path, "claude-sonnet-4-6", streaming).into_body(),
                10000,
            )
            .await
            .unwrap();
            let response = client
                .post(format!("{base}{path}"))
                .bearer_auth(&token.token)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(response.text().await.unwrap().contains("claude-sonnet-4-6"));
        }
    }
    // SSE settlement runs in the monitor task; wait for its durable record.
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if db::usage_logs_for_token(&token.id, 1).unwrap().total == 6 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let logs = db::usage_logs_for_token(&token.id, 1).unwrap();
    assert!(logs.items.iter().all(|log| log.input_tokens == 1000
        && log.output_tokens == 20
        && log.cached_tokens == Some(600)
        && log.cost_micros == Some(1260)));
    assert_eq!(
        db::get_token_by_id(&token.id)
            .unwrap()
            .unwrap()
            .balance_micros,
        Some(992_440)
    );
    let body = to_bytes(
        request("/v1/chat/completions", "customer-sonnet", false).into_body(),
        10000,
    )
    .await
    .unwrap();
    let aliased = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&token.token)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(aliased.status(), StatusCode::OK);
    let aliased: Value = aliased.json().await.unwrap();
    assert_eq!(aliased["model"], "customer-sonnet");
    let logs = db::usage_logs_for_token(&token.id, 1).unwrap();
    assert_eq!(logs.total, 7);
    assert!(logs
        .items
        .iter()
        .any(|log| log.model == "customer-sonnet" && log.cost_micros == Some(5000)));
    let before = db::get_token_by_id(&token.id)
        .unwrap()
        .unwrap()
        .balance_micros;
    let rejected = client.post(format!("{base}/v1/chat/completions")).bearer_auth(&token.token)
        .json(&json!({"model":"customer-sonnet","stream":true,"messages":[{"role":"system","content":"caller"},{"role":"user","content":"reject-before-generation"}]}))
        .send().await.unwrap();
    assert_eq!(rejected.status(), StatusCode::BAD_GATEWAY);
    assert!(!rejected
        .text()
        .await
        .unwrap()
        .contains("credential diagnostic"));
    assert_eq!(
        db::get_token_by_id(&token.id)
            .unwrap()
            .unwrap()
            .balance_micros,
        before
    );
    let mut expected_logs = db::usage_logs_for_token(&token.id, 1).unwrap().total;
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        for mode in ["reject-after-generation", "incomplete-after-generation"] {
            let payload = if path == "/v1/responses" {
                json!({"model":"customer-sonnet", "stream":true, "instructions":"caller", "input":mode})
            } else if path == "/v1/messages" {
                json!({"model":"customer-sonnet", "stream":true, "max_tokens":1024,
                    "system":"caller","messages":[{"role":"user","content":mode}]})
            } else {
                json!({"model":"customer-sonnet", "stream":true, "max_tokens":1024,
                    "messages":[{"role":"system","content":"caller"},{"role":"user","content":mode}]})
            };
            let failed = client
                .post(format!("{base}{path}"))
                .bearer_auth(&token.token)
                .json(&payload)
                .send()
                .await
                .unwrap();
            assert_eq!(failed.status(), StatusCode::OK);
            assert!(failed.text().await.is_err());
            expected_logs += 1;
            tokio::time::timeout(Duration::from_secs(3), async {
                while db::usage_logs_for_token(&token.id, 1).unwrap().total < expected_logs {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
    }
    let logs = db::usage_logs_for_token(&token.id, 1).unwrap();
    let failed_calls: Vec<_> = logs
        .items
        .iter()
        .filter(|log| log.model == "customer-sonnet" && log.status == 502)
        .collect();
    assert_eq!(failed_calls.len(), 7); // Includes the rejection before generation.
    assert!(failed_calls.iter().all(|log| log.cost_micros == Some(0)));
    assert!(failed_calls.iter().any(|log| log.input_tokens == 1000
        && log.output_tokens == 20
        && log.cached_tokens == Some(600)));
    assert_eq!(
        db::get_token_by_id(&token.id)
            .unwrap()
            .unwrap()
            .balance_micros,
        before
    );
    for (path, method) in [
        ("/api/workbuddy-accounts", "GET"),
        ("/api/workbuddy-login/start", "POST"),
        ("/api/workbuddy-accounts", "POST"),
    ] {
        let denied = client
            .request(method.parse().unwrap(), format!("{base}{path}"))
            .bearer_auth(&token.token)
            .json(&json!({"realm":"cn"}))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    }
    assert_zero_balance_admin_policy(&client, &base).await;
    let disabled = client
        .post(format!("{base}/api/workbuddy-settings"))
        .bearer_auth("test-gateway-admin")
        .json(&json!({"enabled":false,"models":view["models"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(disabled.status(), StatusCode::OK);
    let blocked = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&token.token)
        .json(&json!({"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::SERVICE_UNAVAILABLE);
    let _ = blocked.text().await.unwrap();
    assert_eq!(
        db::get_token_by_id(&token.id)
            .unwrap()
            .unwrap()
            .balance_micros,
        Some(987_440)
    );
    state.instance.write().await.take();
    if let Some(server) = state.admin_server.write().await.take() {
        server.stop().await;
    };
}

async fn assert_zero_balance_admin_policy(client: &reqwest::Client, base: &str) {
    use crate::modules::user_token_db as db;

    let admin = "test-gateway-admin";
    let model = "claude-sonnet-4-6";
    // Exercise the same HTTP create/update endpoints used by the administrator UI.
    let created = client
        .post(format!("{base}/api/user-tokens"))
        .bearer_auth(admin)
        .json(&json!({"username":"zero-balance-policy","expires_type":"never","max_ips":0}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::OK);
    let key: db::UserToken = created.json().await.unwrap();
    assert_eq!(key.balance_micros, Some(0));
    assert!(key.free_models.is_empty());
    assert!(key.allowed_models.is_empty());
    assert!(key.enabled);
    let edit_url = format!("{base}/api/user-tokens/{}", key.id);

    let token_count = db::list_tokens().unwrap().len();
    let invalid = client
        .post(format!("{base}/api/user-tokens"))
        .bearer_auth(admin)
        .json(&json!({"username":"invalid-null-balance","expires_type":"never","max_ips":0,"balance_micros":null}))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let _ = invalid.text().await.unwrap();
    assert_eq!(db::list_tokens().unwrap().len(), token_count);
    let invalid = client
        .patch(&edit_url)
        .bearer_auth(admin)
        .json(&json!({"balance_micros":null,"free_models":[model]}))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let _ = invalid.text().await.unwrap();
    let unchanged = db::get_token_by_id(&key.id).unwrap().unwrap();
    assert_eq!(unchanged.balance_micros, Some(0));
    assert!(unchanged.free_models.is_empty());

    // Legacy access lists/quotas neither grant free use nor bypass balance checks.
    let legacy = client
        .patch(&edit_url)
        .bearer_auth(admin)
        .json(&json!({"allowed_models":[model,"unpriced-workbuddy-model"],"token_quota":999999}))
        .send()
        .await
        .unwrap();
    assert_eq!(legacy.status(), StatusCode::OK);
    let _ = legacy.text().await.unwrap();
    assert!(db::get_token_by_id(&key.id)
        .unwrap()
        .unwrap()
        .free_models
        .is_empty());
    for (requested_model, expected_status, expected_code) in [
        (model, StatusCode::PAYMENT_REQUIRED, "insufficient_balance"),
        (
            "unpriced-workbuddy-model",
            StatusCode::NOT_FOUND,
            "model_not_published",
        ),
    ] {
        let denied = client
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(&key.token)
            .json(&json!({"model":requested_model,"messages":[{"role":"user","content":"hello"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), expected_status);
        let body: Value = denied.json().await.unwrap();
        assert_eq!(body["error"]["code"], expected_code);
    }
    assert_eq!(db::usage_logs_for_token(&key.id, 1).unwrap().total, 0);

    let granted = client
        .patch(&edit_url)
        .bearer_auth(admin)
        .json(&json!({"free_models":[format!("models/{model}")]}))
        .send()
        .await
        .unwrap();
    assert_eq!(granted.status(), StatusCode::OK);
    let _ = granted.text().await.unwrap();
    let granted_key = db::get_token_by_id(&key.id).unwrap().unwrap();
    assert_eq!(granted_key.balance_micros, Some(0));
    assert_eq!(granted_key.free_models, vec![model]);

    // The explicit free grant overrides the existing positive model price in
    // every supported HTTP/SSE protocol; real usage must still be recorded.
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        for streaming in [false, true] {
            let body = to_bytes(request(path, model, streaming).into_body(), 10000)
                .await
                .unwrap();
            let response = client
                .post(format!("{base}{path}"))
                .bearer_auth(&key.token)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["x-upstream-provider"], "workbuddy");
            assert!(response.headers().get("x-account-email").is_some());
            assert!(response.text().await.unwrap().contains(model));
        }
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while db::usage_logs_for_token(&key.id, 1).unwrap().total < 6 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let logs = db::usage_logs_for_token(&key.id, 1).unwrap();
    assert_eq!(logs.total, 6);
    assert!(logs.items.iter().all(|log| log.status == 200
        && log.model == model
        && log.input_tokens == 1000
        && log.output_tokens == 20
        && log.cached_tokens == Some(600)
        && log.cost_micros == Some(0)
        && log.billing_mode.as_deref() == Some("free")));
    assert_eq!(
        db::get_token_by_id(&key.id)
            .unwrap()
            .unwrap()
            .balance_micros,
        Some(0)
    );

    let removed = client
        .patch(&edit_url)
        .bearer_auth(admin)
        .json(&json!({"free_models":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), StatusCode::OK);
    let _ = removed.text().await.unwrap();
    let denied = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&key.token)
        .json(&json!({"model":model,"messages":[{"role":"user","content":"hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::PAYMENT_REQUIRED);
    let body: Value = denied.json().await.unwrap();
    assert_eq!(body["error"]["code"], "insufficient_balance");
    assert_eq!(db::usage_logs_for_token(&key.id, 1).unwrap().total, 6);
}

/// Upstream that answers each hit with the next scripted outcome and records which
/// account (x-user-id) served it.
#[derive(Default)]
struct Script {
    outcomes: std::sync::Mutex<std::collections::VecDeque<&'static str>>,
    hits: std::sync::Mutex<Vec<String>>,
}
async fn scripted(
    State(script): State<std::sync::Arc<Script>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let uid = headers["x-user-id"].to_str().unwrap().to_owned();
    script.hits.lock().unwrap().push(uid);
    let outcome = script.outcomes.lock().unwrap().pop_front().unwrap_or("ok");
    let sse = |body: Body| {
        Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(body)
            .unwrap()
    };
    match outcome {
        "ok" => sse(Body::from(format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":{"content":"served"},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2}})
        ))),
        "empty" => sse(Body::from("data: [DONE]\n\n")),
        "channel" => (StatusCode::FORBIDDEN, Json(json!({"code":11128}))).into_response(),
        "limited" => (StatusCode::TOO_MANY_REQUESTS, Json(json!({"code":14003}))).into_response(),
        "limited-other" => {
            (StatusCode::TOO_MANY_REQUESTS, Json(json!({"code":14004}))).into_response()
        }
        "partial-error" => sse(Body::from_stream(async_stream::stream! {
            yield Ok::<_, std::io::Error>(bytes::Bytes::from(format!("data: {}\n\n",
                json!({"choices":[{"delta":{"content":"partial"}}]}))));
            // Let the gateway commit the response before the upstream fails.
            tokio::time::sleep(Duration::from_millis(50)).await;
            yield Ok(bytes::Bytes::from_static(b"data: {\"error\":{\"message\":\"failed\"}}\n\n"));
        })),
        status => (
            StatusCode::from_u16(status.parse().unwrap()).unwrap(),
            r#"{"error":{"message":"rejected by mock"}}"#,
        )
            .into_response(),
    }
}
async fn scripted_pool(
    accounts: usize,
    outcomes: &[&'static str],
) -> (NativeMock, std::sync::Arc<Script>) {
    for n in 0..accounts {
        let mut account = workbuddy::accounts::parse_import(json!({"uid":format!("uid-{n}"),"accessToken":format!("token-{n}"),"expiresAt":workbuddy::accounts::now()+3600})).unwrap();
        account.models.push(workbuddy::accounts::Model {
            id: "claude-sonnet-4-6".into(),
            name: "Sonnet".into(),
        });
        workbuddy::accounts::upsert(account).unwrap();
    }
    let script = std::sync::Arc::new(Script::default());
    script.outcomes.lock().unwrap().extend(outcomes);
    let mock = serve(
        Router::new()
            .route("/v2/chat/completions", post(scripted))
            .with_state(script.clone()),
    )
    .await;
    (mock, script)
}
async fn send(streaming: bool, policy: Policy) -> Response {
    let payload = json!({"messages":[{"role":"system","content":"caller"},{"role":"user","content":"hello"}],"stream":streaming});
    forward(
        5,
        payload,
        streaming,
        "wb-sonnet",
        &["claude-sonnet-4-6".to_owned()],
        codec::Protocol::Chat,
        &codec::Namespaced::default(),
        "scope",
        policy,
        None,
    )
    .await
}
fn hits(script: &Script) -> Vec<String> {
    std::mem::take(&mut *script.hits.lock().unwrap())
}

#[tokio::test]
async fn workbuddy_http_rejection_does_not_fail_over() {
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    let (_mock, script) = scripted_pool(2, &["429", "429"]).await;
    let mut policy = Policy::default();
    policy.breaker.enabled = false;
    for streaming in [true, false] {
        let response = send(streaming, policy.clone()).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        // The other account is idle and would have answered, but an HTTP 429
        // stays on the account that received it.
        assert_eq!(hits(&script).len(), 1);
    }
    let observed = workbuddy::accounts::list().unwrap();
    assert!(observed.iter().all(|a| a.in_flight == 0));
    assert_eq!(observed.iter().map(|a| a.health.failures).sum::<u64>(), 2);
}

#[tokio::test]
async fn workbuddy_failure_after_output_or_bad_request_is_not_retried() {
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    let (_mock, script) = scripted_pool(2, &["partial-error", "partial-error", "400"]).await;
    let response = send(true, Policy::default()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(to_bytes(response.into_body(), 100_000).await.is_err());
    assert_eq!(hits(&script).len(), 1);
    let response = send(false, Policy::default()).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(hits(&script).len(), 1);
    workbuddy::accounts::scheduling::clear_cooldowns(None);
    let response = send(false, Policy::default()).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(hits(&script).len(), 1);
}

#[tokio::test]
async fn workbuddy_bad_request_does_not_cool_the_account_down() {
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    let (_mock, script) = scripted_pool(1, &["400", "413", "422"]).await;
    let mut policy = Policy::default();
    policy.breaker.enabled = true;
    for _ in 0..3 {
        assert_eq!(
            send(false, policy.clone()).await.status(),
            StatusCode::BAD_GATEWAY
        );
    }
    let account = &workbuddy::accounts::list().unwrap()[0];
    assert_eq!(account.health.failures, 0);
    assert_eq!(account.cooldown_until, 0);
    // The only account keeps serving other requests right away.
    assert_eq!(send(false, policy).await.status(), StatusCode::OK);
    assert_eq!(hits(&script).len(), 4);
}

#[tokio::test]
async fn workbuddy_channel_rejection_explains_itself_and_does_not_cool_the_account() {
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    let (_mock, script) = scripted_pool(2, &["channel"]).await;
    let mut policy = Policy::default();
    policy.breaker.enabled = true;
    let response = send(false, policy.clone()).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body["error"]["code"], "workbuddy_channel_rejected");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("11128") && message.contains("system"));
    assert!(!message.contains("refresh account authorization"));
    // Not replayed on the other account, and no account is cooled for it.
    assert_eq!(hits(&script).len(), 1);
    let accounts = workbuddy::accounts::list().unwrap();
    assert!(accounts
        .iter()
        .all(|a| a.health.failures == 0 && a.cooldown_until == 0));
    assert_eq!(send(false, policy).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn workbuddy_http_rejection_does_not_walk_the_pool() {
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    let (_mock, script) = scripted_pool(4, &["503", "empty", "429"]).await;
    let response = send(true, Policy::default()).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body["error"]["code"], "workbuddy_upstream_rejected");
    assert_eq!(hits(&script).len(), 1);
    assert_eq!(
        script.outcomes.lock().unwrap().make_contiguous(),
        ["empty", "429"]
    );
    // A fixed account has no alternative, so its failure is returned as is.
    workbuddy::accounts::scheduling::clear_cooldowns(None);
    script.outcomes.lock().unwrap().extend(["503"]);
    let policy = Policy {
        preferred: Some(workbuddy::accounts::list().unwrap()[0].id.clone()),
        ..Default::default()
    };
    assert_eq!(send(false, policy).await.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(hits(&script).len(), 1);
}

async fn error_of(response: Response) -> (StatusCode, Option<String>, String, String) {
    let status = response.status();
    let retry_after = response
        .headers()
        .get(header::RETRY_AFTER)
        .map(|v| v.to_str().unwrap().to_owned());
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    (
        status,
        retry_after,
        body["error"]["code"].as_str().unwrap().to_owned(),
        body["error"]["message"].as_str().unwrap().to_owned(),
    )
}

#[tokio::test]
async fn workbuddy_model_rate_limit_stops_spending_accounts() {
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    // The production incident: every account answers 429 {"code":14003} for one model
    // and the client retries every few seconds.
    let (_mock, script) = scripted_pool(5, &["limited"; 7]).await;
    let policy = Policy::default();
    for _ in 0..2 {
        let (status, retry_after, code, message) =
            error_of(send(false, policy.clone()).await).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(code, "workbuddy_upstream_rate_limited");
        assert_eq!(retry_after.as_deref(), Some("60"));
        assert!(message.contains("14003") && message.contains("claude-sonnet-4-6"));
        assert!(!message.contains("refresh account authorization"));
    }
    // Two accounts agreeing is enough: the rest are held locally, no account is spent.
    for streaming in [true, false, true, false, true] {
        let (status, retry_after, code, message) =
            error_of(send(streaming, policy.clone()).await).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(code, "workbuddy_model_rate_limited");
        let wait: i64 = retry_after.unwrap().parse().unwrap();
        assert!((1..=60).contains(&wait));
        assert!(message.contains("2 account(s)") && message.contains("code 14003"));
    }
    let spent = hits(&script);
    assert_eq!(spent.len(), 2);
    assert_ne!(spent[0], spent[1]);
    let accounts = workbuddy::accounts::list().unwrap();
    // Only the limited model is cooled; no account as a whole is.
    assert!(accounts
        .iter()
        .all(|a| a.cooldown_until == 0 && a.in_flight == 0 && a.status == "ready"));
    assert_eq!(
        accounts
            .iter()
            .filter(|a| a.model_cooldowns.len() == 1)
            .count(),
        2
    );
    // After the hold one probe goes out, to an account that was not limited; its
    // success closes the circuit and traffic resumes.
    workbuddy::accounts::scheduling::expire_model_circuits();
    script.outcomes.lock().unwrap().clear();
    let response = send(true, policy.clone()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = to_bytes(response.into_body(), 100_000).await.unwrap();
    let probe = hits(&script);
    assert_eq!(probe.len(), 1);
    assert!(!spent.contains(&probe[0]));
    assert_eq!(send(false, policy).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn workbuddy_failed_probe_reopens_and_different_reasons_do_not_add_up() {
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    let (_mock, script) = scripted_pool(4, &["limited", "limited-other", "ok"]).await;
    let policy = Policy::default();
    // Two 429s with different upstream codes are not one model-wide limit.
    for _ in 0..2 {
        assert_eq!(
            error_of(send(false, policy.clone()).await).await.2,
            "workbuddy_upstream_rate_limited"
        );
    }
    assert_eq!(send(false, policy.clone()).await.status(), StatusCode::OK);
    assert_eq!(hits(&script).len(), 3);
    // The success closed nothing open, but matching codes now open the circuit.
    script
        .outcomes
        .lock()
        .unwrap()
        .extend(["limited", "limited", "limited"]);
    for _ in 0..2 {
        send(false, policy.clone()).await;
    }
    assert_eq!(
        error_of(send(false, policy.clone()).await).await.2,
        "workbuddy_model_rate_limited"
    );
    assert_eq!(hits(&script).len(), 2);
    // A failed probe reopens at the next backoff step.
    workbuddy::accounts::scheduling::expire_model_circuits();
    workbuddy::accounts::scheduling::clear_cooldowns(Some(
        &workbuddy::accounts::list().unwrap()[0].id,
    ));
    let (status, retry_after, code, _) = error_of(send(false, policy.clone()).await).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(code, "workbuddy_upstream_rate_limited");
    assert_eq!(retry_after.as_deref(), Some("300"));
    assert_eq!(hits(&script).len(), 1);
    assert_eq!(
        error_of(send(false, policy).await).await.2,
        "workbuddy_model_rate_limited"
    );
    assert!(hits(&script).is_empty());
}

#[tokio::test]
async fn workbuddy_probe_without_a_free_account_holds_the_model_instead_of_503() {
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    let (_mock, script) = scripted_pool(2, &["limited", "limited"]).await;
    let policy = Policy::default();
    for _ in 0..2 {
        send(false, policy.clone()).await;
    }
    assert_eq!(hits(&script).len(), 2);
    // The circuit's hold ends while both accounts are still cooling for the model.
    workbuddy::accounts::scheduling::expire_model_circuits();
    for _ in 0..2 {
        let (status, retry_after, code, _) = error_of(send(false, policy.clone()).await).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(code, "workbuddy_model_rate_limited");
        let wait: i64 = retry_after.unwrap().parse().unwrap();
        assert!((1..=60).contains(&wait));
    }
    assert!(hits(&script).is_empty());
    // An account that is merely busy is still a 503, not a rate limit.
    workbuddy::accounts::scheduling::clear_cooldowns(None);
    let leases: Vec<_> = (0..4)
        .map(|_| workbuddy::accounts::acquire("claude-sonnet-4-6").unwrap())
        .collect();
    let (status, _, code, _) = error_of(send(false, policy).await).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(code, "workbuddy_account_unavailable");
    drop(leases);
}

#[tokio::test]
async fn workbuddy_cache_first_probe_does_not_wait_for_its_cooling_session_account() {
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    let (_mock, script) = scripted_pool(3, &["limited", "limited"]).await;
    // Balance keeps a session binding and moves it when the bound account cools.
    let balance = Policy::default();
    for _ in 0..2 {
        send(false, balance.clone()).await;
    }
    let spent = hits(&script);
    assert_eq!(spent.len(), 2);
    workbuddy::accounts::scheduling::expire_model_circuits();
    // The session is bound to an account still cooling for the model. Cache-first would
    // wait for it while holding the only probe slot; the probe takes the free account.
    let mut cache_first = Policy::default();
    cache_first.sticky.mode = crate::proxy::sticky_config::SchedulingMode::CacheFirst;
    cache_first.sticky.max_wait_seconds = 5;
    let started = tokio::time::Instant::now();
    let response = send(false, cache_first).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(started.elapsed() < Duration::from_secs(2));
    let probe = hits(&script);
    assert_eq!(probe.len(), 1);
    assert!(!spent.contains(&probe[0]));
}

/// Records which native ID each account was sent, and holds the request open so two
/// concurrent requests cannot share one account.
async fn recording(
    State(seen): State<std::sync::Arc<std::sync::Mutex<Vec<(String, String, String)>>>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    seen.lock().unwrap().push((
        headers["x-user-id"].to_str().unwrap().to_owned(),
        body["model"].as_str().unwrap().to_owned(),
        body["messages"][1]["content"].as_str().unwrap().to_owned(),
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from(format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":{"content":"served"},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2}})
        )))
        .unwrap()
}

#[tokio::test]
async fn workbuddy_group_binding_sends_each_account_its_own_native_id() {
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    for (uid, native) in [
        ("uid-cn", "claude-sonnet-4-6"),
        ("uid-sg", "claude-sonnet-4-6-sg"),
    ] {
        let mut account = workbuddy::accounts::parse_import(json!({"uid":uid,"accessToken":format!("token-{uid}"),"expiresAt":workbuddy::accounts::now()+3600})).unwrap();
        account.models.push(workbuddy::accounts::Model {
            id: native.into(),
            name: native.into(),
        });
        workbuddy::accounts::upsert(account).unwrap();
    }
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let _mock = serve(
        Router::new()
            .route("/v2/chat/completions", post(recording))
            .with_state(seen.clone()),
    )
    .await;
    let binding = crate::modules::model_registry::PublishedModel {
        id: "group".into(),
        public_id: "wb-sonnet".into(),
        display_name: "Group".into(),
        source_id: crate::modules::model_registry::WORKBUDDY_SOURCE.into(),
        native_model: "claude-sonnet-4-6".into(),
        extra_native_models: vec!["claude-sonnet-4-6-sg".into()],
        extra_targets: Vec::new(),
        enabled: true,
        legacy: false,
    };
    let mut policy = Policy::default();
    policy.sticky.mode = crate::proxy::sticky_config::SchedulingMode::PerformanceFirst;
    let router = Router::new()
        .route("/v1/chat/completions", post(|| async { "google path" }))
        .layer(axum::middleware::from_fn(
            move |request: Request, next: Next| {
                let (binding, policy) = (binding.clone(), policy.clone());
                async move { dispatch(settings(), binding, 5, policy, request, next).await }
            },
        ));
    let call = |text: &'static str| {
        let router = router.clone();
        async move {
            let payload = json!({"model":"wb-sonnet","messages":[{"role":"system","content":"caller"},{"role":"user","content":text}]});
            let request = Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap();
            (text, router.oneshot(request).await.unwrap())
        }
    };
    let (first, second) = tokio::join!(call("one"), call("two"));
    for (text, response) in [first, second] {
        let status = response.status();
        let response = {
            let (parts, body) = response.into_parts();
            let bytes = to_bytes(body, 100_000).await.unwrap();
            assert_eq!(
                status,
                StatusCode::OK,
                "{}",
                String::from_utf8_lossy(&bytes)
            );
            Response::from_parts(parts, Body::from(bytes))
        };
        let mapped = response.headers()["x-mapped-model"]
            .to_str()
            .unwrap()
            .to_owned();
        let _ = to_bytes(response.into_body(), 100_000).await.unwrap();
        // The header names the ID that this request's own account was sent.
        let sent: Vec<_> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, _, sent_text)| sent_text == text)
            .map(|(_, model, _)| model.clone())
            .collect();
        assert_eq!(sent, vec![mapped]);
    }
    let mut seen: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(uid, model, _)| (uid.clone(), model.clone()))
        .collect();
    seen.sort();
    assert_eq!(
        seen,
        vec![
            ("uid-cn".to_owned(), "claude-sonnet-4-6".to_owned()),
            ("uid-sg".to_owned(), "claude-sonnet-4-6-sg".to_owned()),
        ]
    );
}

#[tokio::test]
async fn workbuddy_registry_binding_wins_over_colliding_or_missing_settings_alias() {
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    let _mock = mock().await;
    seed();
    let mut binding = crate::modules::model_registry::PublishedModel {
        id: "explicit".into(),
        public_id: "wb-sonnet".into(),
        display_name: "Explicit".into(),
        source_id: crate::modules::model_registry::ANTIGRAVITY_SOURCE.into(),
        native_model: "claude-sonnet-4-6".into(),
        extra_native_models: Vec::new(),
        extra_targets: Vec::new(),
        enabled: true,
        legacy: false,
    };
    let mut ag = request("/v1/chat/completions", "wb-sonnet", false);
    ag.extensions_mut().insert(binding.clone());
    let response = app(settings()).oneshot(ag).await.unwrap();
    assert_eq!(
        to_bytes(response.into_body(), 100).await.unwrap(),
        "google path"
    );

    binding.source_id = crate::modules::model_registry::WORKBUDDY_SOURCE.into();
    for models in [
        BTreeMap::new(),
        BTreeMap::from([("wb-sonnet".into(), "wrong-native".into())]),
    ] {
        let mut config = settings();
        config.models = models;
        let mut wb = request("/v1/chat/completions", "wb-sonnet", false);
        wb.extensions_mut().insert(binding.clone());
        let response = app(config).oneshot(wb).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-mapped-model"], "claude-sonnet-4-6");
        assert_eq!(
            response.headers()["x-account-email"],
            "mock-uid@workbuddy-cn"
        );
        let data = to_bytes(response.into_body(), 100_000).await.unwrap();
        assert!(String::from_utf8_lossy(&data).contains("wb-sonnet"));
    }
}

#[test]
fn workbuddy_account_stats_key_ignores_nickname_and_encodes_uid_separators() {
    let mut account = workbuddy::accounts::parse_import(json!({
        "uid":"u1","nickname":"Ada Lovelace","accessToken":"t","expiresAt":1
    }))
    .unwrap();
    assert_eq!(super::account_stats_key(&account), "u1@workbuddy-cn");
    account.nickname = "Grace_Hopper".into();
    assert_eq!(super::account_stats_key(&account), "u1@workbuddy-cn");
    account.nickname = "中文昵称".into();
    assert_eq!(super::account_stats_key(&account), "u1@workbuddy-cn");
    account.nickname.clear();
    assert_eq!(super::account_stats_key(&account), "u1@workbuddy-cn");
    account.realm = workbuddy::accounts::Realm::Global;
    account.nickname = "Ada".into();
    assert_eq!(super::account_stats_key(&account), "u1@workbuddy-global");

    // Old key `{nick}+{uid}` collided: nickname Ada + uid 42 == uid Ada+42.
    let nick_and_uid = workbuddy::accounts::parse_import(json!({
        "uid":"42","nickname":"Ada","accessToken":"t","expiresAt":1
    }))
    .unwrap();
    let mut plus_uid = workbuddy::accounts::parse_import(json!({
        "uid":"Ada+42","nickname":"","accessToken":"t","expiresAt":1
    }))
    .unwrap();
    assert_eq!(super::account_stats_key(&nick_and_uid), "42@workbuddy-cn");
    assert_eq!(super::account_stats_key(&plus_uid), "Ada%2B42@workbuddy-cn");
    assert_ne!(
        super::account_stats_key(&nick_and_uid),
        super::account_stats_key(&plus_uid)
    );
    plus_uid.nickname = "ignored".into();
    assert_eq!(super::account_stats_key(&plus_uid), "Ada%2B42@workbuddy-cn");

    // A literal percent-encoded uid must not decode to the same key, and `@`
    // stays in the local-part so it cannot be read as the realm separator.
    let literal_percent = workbuddy::accounts::parse_import(json!({
        "uid":"Ada%2B42","nickname":"Ada","accessToken":"t","expiresAt":1
    }))
    .unwrap();
    assert_eq!(
        super::account_stats_key(&literal_percent),
        "Ada%252B42@workbuddy-cn"
    );
    let at_uid = workbuddy::accounts::parse_import(json!({
        "uid":"Ada+42@workbuddy-global","nickname":"Ada","accessToken":"t","expiresAt":1
    }))
    .unwrap();
    assert_eq!(
        super::account_stats_key(&at_uid),
        "Ada%2B42%40workbuddy-global@workbuddy-cn"
    );
}

#[test]
fn workbuddy_reauthorization_nickname_change_keeps_the_same_stats_key() {
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    let account = workbuddy::accounts::parse_import(json!({
        "uid":"42","nickname":"Ada","accessToken":"t","expiresAt":1
    }))
    .unwrap();
    let before = super::account_stats_key(&account);
    let view = workbuddy::accounts::upsert(account).unwrap();
    let renamed = workbuddy::accounts::parse_import(json!({
        "uid":"42","nickname":"Grace Hopper","accessToken":"t2","refreshToken":"r","expiresAt":1
    }))
    .unwrap();
    let updated = workbuddy::accounts::upsert(renamed).unwrap();
    assert_eq!(updated.id, view.id);
    assert_eq!(updated.nickname, "Grace Hopper");
    let stored = workbuddy::accounts::get(&view.id).unwrap();
    assert_eq!(stored.nickname, "Grace Hopper");
    assert_eq!(super::account_stats_key(&stored), before);
    assert_eq!(before, "42@workbuddy-cn");
}

fn monitored_app(settings: Settings) -> Router {
    let monitor = std::sync::Arc::new(crate::proxy::monitor::ProxyMonitor::disabled_for_test());
    let state = crate::proxy::server::test_app_state(monitor);
    app(settings).layer(axum::middleware::from_fn_with_state(
        state,
        crate::proxy::middleware::monitor_middleware,
    ))
}

async fn persisted_account_stats() -> Vec<crate::modules::token_stats::AccountTokenStats> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let stats =
            tokio::task::spawn_blocking(|| crate::modules::token_stats::get_account_stats(24))
                .await
                .expect("token stats query")
                .expect("token stats db");
        let settled = stats.iter().any(|row| row.request_count >= 2);
        if settled || tokio::time::Instant::now() >= deadline {
            return stats;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn workbuddy_stream_and_nonstream_usage_aggregate_on_one_stats_key() {
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    crate::modules::token_stats::init_db().unwrap();
    let _mock = mock().await;
    seed();
    let key = "mock-uid@workbuddy-cn";
    for stream in [false, true] {
        let response = monitored_app(settings())
            .oneshot(request("/v1/chat/completions", "wb-sonnet", stream))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-account-email"], key);
        let body = to_bytes(response.into_body(), 100_000).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("你好"), "{body}");
    }
    let stats = persisted_account_stats().await;
    assert_eq!(stats.len(), 1, "{stats:?}");
    let row = &stats[0];
    assert_eq!(row.account_email, key);
    assert_eq!(row.request_count, 2);
    assert_eq!(row.total_input_tokens, 2000);
    assert_eq!(row.total_output_tokens, 40);
    assert_eq!(row.total_cached_tokens, 1200);
    assert_eq!(row.total_tokens, 2040);
}

const SONNET: &str = "claude-sonnet-4-6";
const SONNET_SG: &str = "claude-sonnet-4-6-sg";

/// Accounts as (uid, native ID); returns their account IDs in order.
fn seed_natives(accounts: &[(&str, &str)]) -> Vec<String> {
    accounts
        .iter()
        .map(|(uid, native)| {
            let mut account = workbuddy::accounts::parse_import(json!({"uid":uid,"accessToken":format!("token-{uid}"),"expiresAt":workbuddy::accounts::now()+3600})).unwrap();
            account.models.push(workbuddy::accounts::Model {
                id: (*native).into(),
                name: (*native).into(),
            });
            workbuddy::accounts::upsert(account).unwrap().id
        })
        .collect()
}

async fn send_group(text: &str, policy: Policy) -> Response {
    let payload = json!({"messages":[{"role":"system","content":"caller"},{"role":"user","content":text}],"stream":false});
    forward(
        5,
        payload,
        false,
        "wb-sonnet",
        &[SONNET.to_owned(), SONNET_SG.to_owned()],
        codec::Protocol::Chat,
        &codec::Namespaced::default(),
        "scope",
        policy,
        None,
    )
    .await
}

#[tokio::test]
async fn workbuddy_group_recovering_native_id_rejoins_while_a_sibling_is_healthy() {
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    let ids = seed_natives(&[
        ("uid-cn-0", SONNET),
        ("uid-cn-1", SONNET),
        ("uid-sg", SONNET_SG),
    ]);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let _mock = serve(
        Router::new()
            .route("/v2/chat/completions", post(recording))
            .with_state(seen.clone()),
    )
    .await;
    let mut policy = Policy::default();
    policy.sticky.mode = crate::proxy::sticky_config::SchedulingMode::PerformanceFirst;
    for id in &ids[..2] {
        workbuddy::accounts::scheduling::record_model_limit(SONNET, id, "code 14003", 60, &policy);
    }
    // The hold is over; the healthy sibling must not keep the domestic pool out forever.
    workbuddy::accounts::scheduling::expire_model_circuits();
    for text in ["one", "two", "three"] {
        let response = send_group(text, policy.clone()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let _ = to_bytes(response.into_body(), 100_000).await.unwrap();
    }
    assert!(seen
        .lock()
        .unwrap()
        .iter()
        .any(|(_, model, _)| model == SONNET));
    // The served probe closed the circuit: both native IDs are admitted without a probe.
    let admission =
        workbuddy::accounts::scheduling::admit_models(&[SONNET, SONNET_SG], &policy).unwrap();
    assert_eq!(admission.targets, [SONNET, SONNET_SG]);
    assert!(admission.probe.is_none());
}

#[tokio::test]
async fn workbuddy_group_open_circuit_with_cooling_sibling_answers_429_not_503() {
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    let ids = seed_natives(&[
        ("uid-cn-0", SONNET),
        ("uid-cn-1", SONNET),
        ("uid-sg", SONNET_SG),
    ]);
    let policy = Policy::default();
    // Two domestic accounts agree: the circuit opens, though neither account is cooling.
    for id in &ids[..2] {
        workbuddy::accounts::scheduling::record_model_limit(SONNET, id, "code 14003", 120, &policy);
    }
    let lease = workbuddy::accounts::acquire(SONNET_SG).unwrap();
    let cooled = lease.model_failure("code 14003", 60);
    drop(lease);
    let (status, retry_after, code, _) = error_of(send_group("one", policy).await).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(code, "workbuddy_model_rate_limited");
    let wait: i64 = retry_after.unwrap().parse().unwrap();
    assert!((1..=cooled.min(120)).contains(&wait), "{wait}");
}

#[tokio::test]
async fn workbuddy_monitor_capture_names_the_native_id_actually_sent() {
    let _dir = crate::proxy::monitor::prompt_log_tests::TestDataDir::new();
    let mut account = workbuddy::accounts::parse_import(json!({"uid":"uid-sg","accessToken":"token-sg","expiresAt":workbuddy::accounts::now()+3600})).unwrap();
    account.models.push(workbuddy::accounts::Model {
        id: "claude-sonnet-4-6-sg".into(),
        name: "claude-sonnet-4-6-sg".into(),
    });
    workbuddy::accounts::upsert(account).unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let _mock = serve(
        Router::new()
            .route("/v2/chat/completions", post(recording))
            .with_state(seen.clone()),
    )
    .await;
    let binding = crate::modules::model_registry::PublishedModel {
        id: "group".into(),
        public_id: "claude-sonnet-4-6".into(),
        display_name: "Group".into(),
        source_id: crate::modules::model_registry::WORKBUDDY_SOURCE.into(),
        native_model: "claude-sonnet-4-6".into(),
        extra_native_models: vec!["claude-sonnet-4-6-sg".into()],
        extra_targets: Vec::new(),
        enabled: true,
        legacy: false,
    };
    let router =
        Router::new()
            .route("/v1/chat/completions", post(|| async { "google path" }))
            .layer(axum::middleware::from_fn(
                move |request: Request, next: Next| {
                    let binding = binding.clone();
                    async move {
                        dispatch(settings(), binding, 5, Policy::default(), request, next).await
                    }
                },
            ));
    let capture = crate::proxy::monitor::UpstreamRequestBodyHolder::new();
    let mut request = request("/v1/chat/completions", "claude-sonnet-4-6", false);
    request.extensions_mut().insert(capture.clone());
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&capture.take().unwrap()).unwrap();
    assert_eq!(body["model"], "claude-sonnet-4-6-sg");
}
