use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use computer_use_mcp::{
    contract::TOOL_NAMES,
    errors::{RuntimeError, ToolOutcome},
    runtime::{DesktopRuntime, ToolOutput},
    server::ComputerUseMcpServer,
    validation::{TargetRef, ToolCall},
};
use image::{ColorType, GenericImageView, ImageEncoder, ImageFormat, codecs::png::PngEncoder};
use rmcp::{
    RoleClient, ServiceExt,
    model::{ClientJsonRpcMessage, ServerJsonRpcMessage},
    transport::{IntoTransport, Transport},
};
use serde_json::{Value, json};
use tokio::sync::watch;

const RUNTIME_ERROR_TEXT: &str = "fake runtime unavailable\nCode: fake_runtime_unavailable\nOutcome: not_started\nRetryable: true\nRecovery: Call observe for current state, then retry only if the requested action is still needed.";
const INVALID_ARGUMENTS_TEXT: &str = "missing required argument \"type\"\nCode: invalid_arguments\nOutcome: not_started\nRetryable: true\nRecovery: Correct the arguments using the tool input schema, then retry.";

#[derive(Clone)]
struct FakeRuntime {
    state: Arc<FakeRuntimeState>,
}

struct FakeRuntimeState {
    calls: Mutex<Vec<ToolCall>>,
    fail_next: AtomicBool,
    png_base64: String,
    starts: AtomicUsize,
    ready: watch::Sender<bool>,
    shutdowns: AtomicUsize,
}

impl FakeRuntime {
    fn new(png_base64: String) -> Self {
        let (ready, _) = watch::channel(true);
        Self {
            state: Arc::new(FakeRuntimeState {
                calls: Mutex::new(Vec::new()),
                fail_next: AtomicBool::new(false),
                png_base64,
                starts: AtomicUsize::new(0),
                ready,
                shutdowns: AtomicUsize::new(0),
            }),
        }
    }

    fn gated() -> Self {
        let runtime = Self::new(String::new());
        runtime.state.ready.send_replace(false);
        runtime
    }

    fn calls(&self) -> Vec<ToolCall> {
        self.state.calls.lock().expect("fake calls lock").clone()
    }

    fn fail_next(&self) {
        self.state.fail_next.store(true, Ordering::Release);
    }

    fn shutdowns(&self) -> usize {
        self.state.shutdowns.load(Ordering::Acquire)
    }
}

impl DesktopRuntime for FakeRuntime {
    fn start(&self) {
        self.state.starts.fetch_add(1, Ordering::AcqRel);
    }

    async fn wait_for_desktop_session(&self) {
        self.state
            .ready
            .subscribe()
            .wait_for(|ready| *ready)
            .await
            .expect("fake readiness sender is retained");
    }

    fn execute(
        &self,
        call: ToolCall,
        _progress: Option<Arc<computer_use_mcp::runtime::ActionProgress>>,
    ) -> impl std::future::Future<Output = Result<ToolOutput, RuntimeError>> + Send + '_ {
        self.state
            .calls
            .lock()
            .expect("fake calls lock")
            .push(call.clone());
        let fail = self.state.fail_next.swap(false, Ordering::AcqRel);
        let png_base64 =
            matches!(&call, ToolCall::Observe { .. }).then(|| self.state.png_base64.clone());
        async move {
            if fail {
                return Err(RuntimeError::new(
                    "fake_runtime_unavailable",
                    "fake runtime unavailable",
                    ToolOutcome::NotStarted,
                    true,
                    "Call observe for current state, then retry only if the requested action is still needed.",
                ));
            }
            let output = ToolOutput::text("fake runtime success")
                .with_structured_content(json!({"status": "fake"}));
            Ok(match png_base64 {
                Some(png_base64) => output.with_png_base64(png_base64),
                None => output,
            })
        }
    }

    async fn cleanup(
        &self,
        _progress: Option<Arc<computer_use_mcp::runtime::ActionProgress>>,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }

    fn shutdown(&self) -> impl std::future::Future<Output = Result<(), RuntimeError>> + Send + '_ {
        self.state.shutdowns.fetch_add(1, Ordering::AcqRel);
        async { Ok(()) }
    }
}

#[tokio::test]
async fn handshake_and_independent_calls_bypass_desktop_session_waiters() {
    let runtime = FakeRuntime::gated();
    let (client_transport, server) = spawn_server(&runtime);
    let mut client = IntoTransport::<RoleClient, _, _>::into_transport(client_transport);

    let initialized = tokio::time::timeout(
        Duration::from_secs(1),
        initialize(&mut client, "2025-11-25", "background-startup-test"),
    )
    .await
    .expect("handshake must not wait for desktop session");
    assert_eq!(initialized["id"], 1);

    send_json(
        &mut client,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "observe", "arguments": {"target": target_value(), "view": "both"}},
        }),
    )
    .await;
    send_json(
        &mut client,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "observe", "arguments": {"target": target_value(), "view": "both"}},
        }),
    )
    .await;
    send_json(
        &mut client,
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": 4, "reason": "test readiness cancellation"},
        }),
    )
    .await;

    for request in [
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "list_desktop", "arguments": {"scope": "windows"}},
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {"name": "launch_application", "arguments": {"desktop_id": "org.example.Editor.desktop"}},
        }),
    ] {
        send_json(&mut client, request).await;
    }

    let mut independent = Vec::new();
    for _ in 0..2 {
        let response = tokio::time::timeout(Duration::from_secs(1), receive_json(&mut client))
            .await
            .expect("list and launch must bypass desktop initialization");
        independent.push(response["id"].as_u64().unwrap());
    }
    independent.sort_unstable();
    assert_eq!(independent, [3, 5]);
    assert_eq!(runtime.state.starts.load(Ordering::Acquire), 1);
    assert_eq!(runtime.state.calls.lock().unwrap().len(), 2);

    runtime.state.ready.send_replace(true);
    let observed = tokio::time::timeout(Duration::from_secs(1), receive_json(&mut client))
        .await
        .expect("observe should continue after desktop initialization");
    assert_eq!(observed["id"], 2);
    assert_eq!(runtime.state.calls.lock().unwrap().len(), 3);

    stop_server(client, server, &runtime).await;
}

#[tokio::test]
async fn screenshot_only_observe_waits_for_background_desktop_session() {
    let runtime = FakeRuntime::gated();
    let (client_transport, server) = spawn_server(&runtime);
    let mut client = IntoTransport::<RoleClient, _, _>::into_transport(client_transport);
    initialize(&mut client, "2025-11-25", "screenshot-readiness-test").await;

    send_json(
        &mut client,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "observe",
                "arguments": {"target": target_value(), "view": "screenshot"}
            },
        }),
    )
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), receive_json(&mut client))
            .await
            .is_err(),
        "screenshot-only observe must wait for desktop session readiness"
    );

    runtime.state.ready.send_replace(true);
    let response = tokio::time::timeout(Duration::from_secs(1), receive_json(&mut client))
        .await
        .expect("screenshot-only observe should continue after readiness");
    assert_eq!(response["id"], 2);
    assert_eq!(runtime.calls().len(), 1);

    stop_server(client, server, &runtime).await;
}

#[tokio::test]
async fn wire_contract_covers_capabilities_order_and_result_boundaries() {
    let png = test_png();
    let runtime = FakeRuntime::new(STANDARD.encode(&png));
    let (client_transport, server) = spawn_server(&runtime);
    let mut client = IntoTransport::<RoleClient, _, _>::into_transport(client_transport);

    let initialized = initialize(&mut client, "2025-06-18", "readiness-test").await;
    let initialize_bytes = serde_json::to_vec(&initialized).expect("serialize initialize response");
    assert!(
        initialize_bytes.len() <= 4_096,
        "complete initialize response is {} bytes",
        initialize_bytes.len()
    );
    assert_eq!(initialized["id"], 1);
    assert_eq!(
        initialized["result"]["serverInfo"]["name"],
        "computer-use-mcp"
    );
    assert!(
        initialized["result"]["capabilities"]
            .get("resources")
            .is_none()
    );
    assert!(
        initialized["result"]["capabilities"]
            .get("prompts")
            .is_none()
    );
    assert!(initialized["result"]["capabilities"].get("tools").is_some());
    send_json(
        &mut client,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
        }),
    )
    .await;
    let listed = receive_json(&mut client).await;
    let listed_names: Vec<_> = listed["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(listed_names, TOOL_NAMES);

    send_json(
        &mut client,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {"name": "observe", "arguments": {"target": target_value(), "view": "both"}},
        }),
    )
    .await;
    let success = receive_json(&mut client).await;
    assert_success(&success, "observe");
    assert_png_content(&success, &png);

    send_json(
        &mut client,
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "act",
                "arguments": {"target": target_value(), "source_observation": observation_value(), "operation": {}},
            },
        }),
    )
    .await;
    let invalid = receive_json(&mut client).await;
    assert_eq!(invalid["id"], 11);
    assert!(invalid.get("error").is_none());
    assert_eq!(invalid["result"]["isError"], true);
    assert_eq!(
        invalid["result"]["content"][0]["text"],
        INVALID_ARGUMENTS_TEXT
    );
    assert_eq!(
        invalid["result"]["structuredContent"],
        invalid_arguments_structured_content()
    );
    assert_eq!(runtime.calls().len(), 1);

    runtime.fail_next();
    send_json(
        &mut client,
        json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {"name": "list_desktop", "arguments": {"scope": "windows"}},
        }),
    )
    .await;
    let runtime_error = receive_json(&mut client).await;
    assert_eq!(runtime_error["id"], 12);
    assert_eq!(
        runtime_error["result"],
        json!({
            "content": [{"type": "text", "text": RUNTIME_ERROR_TEXT}],
            "isError": true,
            "structuredContent": runtime_error_structured_content(),
        })
    );
    assert!(runtime_error.get("error").is_none());

    stop_server(client, server, &runtime).await;
}

#[tokio::test]
async fn structured_content_is_gated_by_protocol_version_at_one_return_point() {
    for (requested, negotiated, expects_structured_content) in [
        ("2024-11-05", "2024-11-05", false),
        ("2025-03-26", "2025-03-26", false),
        ("2025-06-18", "2025-06-18", true),
        ("2025-11-25", "2025-11-25", true),
        ("2026-07-28", "2026-07-28", true),
        ("2099-01-01", "2025-11-25", true),
    ] {
        let (listed, success, response) = results_for_protocol(requested, negotiated).await;
        for tool in listed["result"]["tools"].as_array().expect("listed tools") {
            assert!(
                tool.get("outputSchema").is_none(),
                "output schema for protocol {negotiated}"
            );
        }
        if negotiated == "2026-07-28" {
            assert_eq!(listed["result"]["ttlMs"], 0);
            assert_eq!(listed["result"]["cacheScope"], "private");
        }
        assert_eq!(
            success["result"].get("structuredContent"),
            expects_structured_content.then_some(&json!({"status": "fake"})),
            "successful result for protocol {negotiated}"
        );
        let result = &response["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .expect("runtime error text");

        assert_eq!(text, RUNTIME_ERROR_TEXT, "protocol {negotiated}");
        assert_eq!(result["isError"], true, "protocol {negotiated}");
        assert_eq!(
            result.get("structuredContent"),
            expects_structured_content.then_some(&runtime_error_structured_content()),
            "protocol {negotiated}"
        );
        assert!(response.get("error").is_none(), "protocol {negotiated}");
    }
}

async fn results_for_protocol(requested: &str, negotiated: &str) -> (Value, Value, Value) {
    let runtime = FakeRuntime::new(STANDARD.encode(test_png()));
    let (client_transport, server) = spawn_server(&runtime);
    let mut client = IntoTransport::<RoleClient, _, _>::into_transport(client_transport);

    let meta = if requested == "2026-07-28" {
        let meta = json!({
            "io.modelcontextprotocol/protocolVersion": requested,
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        send_json(
            &mut client,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "server/discover",
                "params": {"_meta": meta},
            }),
        )
        .await;
        let discovered = receive_json(&mut client).await;
        assert!(
            discovered["result"]["supportedVersions"]
                .as_array()
                .expect("discovered protocol versions")
                .contains(&json!(negotiated))
        );
        json!({"_meta": meta})
    } else {
        let initialized = initialize(&mut client, requested, "readiness-protocol-test").await;
        assert_eq!(
            initialized["result"]["protocolVersion"], negotiated,
            "protocol negotiation"
        );
        json!({})
    };
    send_json(
        &mut client,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/list",
            "params": meta,
        }),
    )
    .await;
    let listed = receive_json(&mut client).await;
    let mut params = meta;
    params["name"] = json!("list_desktop");
    params["arguments"] = json!({"scope": "windows"});

    send_json(
        &mut client,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": params,
        }),
    )
    .await;
    let success = receive_json(&mut client).await;
    assert_eq!(success["id"], 2);

    runtime.fail_next();
    send_json(
        &mut client,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": params,
        }),
    )
    .await;
    let response = receive_json(&mut client).await;
    assert_eq!(response["id"], 3);

    stop_server(client, server, &runtime).await;
    (listed, success, response)
}

fn invalid_arguments_structured_content() -> Value {
    json!({
        "code": "invalid_arguments",
        "message": "missing required argument \"type\"",
        "outcome": "not_started",
        "retryable": true,
        "recovery": "Correct the arguments using the tool input schema, then retry.",
    })
}

fn runtime_error_structured_content() -> Value {
    json!({
        "code": "fake_runtime_unavailable",
        "message": "fake runtime unavailable",
        "outcome": "not_started",
        "retryable": true,
        "recovery": "Call observe for current state, then retry only if the requested action is still needed.",
    })
}

fn assert_success(response: &Value, name: &str) {
    assert!(response.get("error").is_none(), "{name}: {response}");
    assert_eq!(response["result"]["isError"], false, "{name}: {response}");
    assert_eq!(
        response["result"]["content"][0],
        json!({"type": "text", "text": "fake runtime success"}),
        "{name}: {response}"
    );
    assert_eq!(
        response["result"]["structuredContent"],
        json!({"status": "fake"}),
        "{name}: {response}"
    );
}

fn assert_png_content(response: &Value, expected_png: &[u8]) {
    let content = response["result"]["content"]
        .as_array()
        .expect("standard MCP content array");
    assert_eq!(content.len(), 2);
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["mimeType"], "image/png");
    let decoded = STANDARD
        .decode(content[1]["data"].as_str().expect("base64 image data"))
        .expect("decode image content");
    assert_eq!(decoded, expected_png);
    let image = image::load_from_memory_with_format(&decoded, ImageFormat::Png)
        .expect("decode generated PNG");
    assert_eq!(image.dimensions(), (3, 2));
}

fn test_png() -> Vec<u8> {
    let pixels = [
        255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0, 255, 0, 255, 0, 255, 255,
    ];
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(&pixels, 3, 2, ColorType::Rgb8.into())
        .expect("encode test PNG");
    png
}

fn target() -> TargetRef {
    TargetRef {
        app_instance_id: "app-0000000000000001".into(),
        window_instance_id: "win-0000000000000002".into(),
    }
}

fn target_value() -> Value {
    target().as_json()
}

fn observation_value() -> Value {
    json!({
        "observation_id": "obs-0000000000000003",
        "frame_id": "frame-0000000000000004"
    })
}

fn message(value: Value) -> ClientJsonRpcMessage {
    serde_json::from_value(value).expect("valid client message")
}

fn spawn_server(runtime: &FakeRuntime) -> (tokio::io::DuplexStream, tokio::task::JoinHandle<()>) {
    let runtime = runtime.clone();
    let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);
    let server = tokio::spawn(async move {
        let service = ComputerUseMcpServer::new(Arc::new(runtime.clone()))
            .serve(server_transport)
            .await
            .expect("initialize server");
        let waiting = service.waiting().await;
        let shutdown = runtime.shutdown().await;
        waiting.expect("wait for server");
        shutdown.expect("shut down fake runtime");
    });
    (client_transport, server)
}

async fn stop_server(
    client: impl Transport<RoleClient>,
    server: tokio::task::JoinHandle<()>,
    runtime: &FakeRuntime,
) {
    drop(client);
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("server should stop when transport closes")
        .expect("join server");
    assert_eq!(runtime.shutdowns(), 1);
}

async fn send_json(client: &mut impl Transport<RoleClient>, value: Value) {
    client.send(message(value)).await.expect("send request");
}

async fn initialize(
    client: &mut impl Transport<RoleClient>,
    protocol_version: &str,
    client_name: &str,
) -> Value {
    send_json(
        client,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": protocol_version,
                "capabilities": {},
                "clientInfo": {"name": client_name, "version": "0.0.0"},
            },
        }),
    )
    .await;
    let response = receive_json(client).await;
    send_json(
        client,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
    response
}

async fn receive_json(client: &mut impl Transport<RoleClient>) -> Value {
    response_value(client.receive().await.expect("receive response"))
}

fn response_value(message: ServerJsonRpcMessage) -> Value {
    serde_json::to_value(message).expect("serialize server message")
}
