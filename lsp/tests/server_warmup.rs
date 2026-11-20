//! The warm-up as seen by the client: which requests the server sends and
//! what it republishes once the index is built.

mod common;

use std::pin::Pin;
use std::time::Duration;

use common::TempDir;
use futures::{Sink, SinkExt, StreamExt};
use serde_json::{Value, json};
use stack_lang_server::server::Backend;
use tokio::sync::mpsc;
use tower::{Service, ServiceExt};
use tower_lsp::jsonrpc::{Id, Request, Response};
use tower_lsp::lsp_types::Url;
use tower_lsp::lsp_types::notification::{Notification, PublishDiagnostics};
use tower_lsp::{ExitedError, LspService};

const HELPER: &str = "func Helper(a, b) {\n}\n";
const MAIN: &str = "func Main() {\n  Helper(1);\n}\n";

struct Client {
    service: LspService<Backend>,
    from_server: mpsc::UnboundedReceiver<Request>,
    responses: Pin<Box<dyn Sink<Response, Error = ExitedError> + Send>>,
    next_id: i64,
}

impl Client {
    fn new() -> Self {
        let (service, socket) = LspService::new(Backend::new);
        let (mut requests, responses) = socket.split();
        // the server's channel holds one message: drain it while handlers run
        let (tx, from_server) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(request) = requests.next().await {
                if tx.send(request).is_err() {
                    break;
                }
            }
        });
        Client {
            service,
            from_server,
            responses: Box::pin(responses),
            next_id: 0,
        }
    }

    async fn call(&mut self, request: Request) -> Option<Response> {
        self.service
            .ready()
            .await
            .unwrap()
            .call(request)
            .await
            .unwrap()
    }

    async fn request(&mut self, method: &'static str, params: Value) -> Response {
        self.next_id += 1;
        let request = Request::build(method)
            .params(params)
            .id(self.next_id)
            .finish();
        self.call(request).await.expect("a response")
    }

    async fn notify(&mut self, method: &'static str, params: Value) {
        self.call(Request::build(method).params(params).finish())
            .await;
    }

    async fn open(&mut self, uri: &Url, text: &str) {
        let params = json!({
            "textDocument": { "uri": uri, "languageId": "stack", "version": 1, "text": text }
        });
        self.notify("textDocument/didOpen", params).await;
    }

    async fn symbol_names(&mut self) -> Vec<String> {
        let response = self.request("workspace/symbol", json!({"query": ""})).await;
        let mut names: Vec<_> = response
            .result()
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|symbol| symbol["name"].as_str().unwrap().to_owned())
            .collect();
        names.sort();
        names
    }

    async fn next_from_server(&mut self) -> Request {
        tokio::time::timeout(Duration::from_secs(30), self.from_server.recv())
            .await
            .expect("server went silent")
            .expect("server closed")
    }

    async fn reply(&mut self, id: Id, result: Value) {
        self.responses
            .send(Response::from_ok(id, result))
            .await
            .unwrap();
    }
}

/// Everything the server sent until the warm-up cleared the status bar
/// and made the expected number of requests.
#[derive(Default)]
struct WarmUp {
    /// Methods of the requests, in order.
    requests: Vec<String>,
    /// Diagnostic messages per publish for the watched uri, in order,
    /// each tagged with how many requests came before it.
    published: Vec<(usize, Vec<String>)>,
}

impl WarmUp {
    async fn record(
        client: &mut Client,
        uri: &Url,
        expected_requests: usize,
        mut answer: impl FnMut(&str) -> Value,
    ) -> Self {
        let mut warm_up = WarmUp::default();
        let mut cleared = false;
        while !cleared || warm_up.requests.len() < expected_requests {
            let message = client.next_from_server().await;
            let params = message.params().cloned().unwrap_or_default();
            match (message.method(), message.id().cloned()) {
                (method, Some(id)) => {
                    warm_up.requests.push(method.to_owned());
                    let result = answer(method);
                    client.reply(id, result).await;
                }
                (PublishDiagnostics::METHOD, None) if params["uri"] == json!(uri) => {
                    let messages = params["diagnostics"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|d| d["message"].as_str().unwrap().to_owned())
                        .collect();
                    warm_up.published.push((warm_up.requests.len(), messages));
                }
                ("custom/statusBar", None) if params["text"] == "" => cleared = true,
                _ => {}
            }
        }
        warm_up
    }
}

fn is_arity_error(message: &str) -> bool {
    message.contains("Helper") && message.contains("1 argument")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warm_up_takes_settings_from_initialize_without_asking_the_client() {
    let dir = TempDir::new("server_init_options");
    dir.write("lib.prg", HELPER);
    let folder = Url::from_file_path(&dir.0).unwrap();
    let main = Url::from_file_path(dir.0.join("main.prg")).unwrap();

    let mut client = Client::new();
    let initialize = json!({
        "capabilities": { "workspace": {
            "codeLens": { "refreshSupport": true },
            "semanticTokens": { "refreshSupport": true },
        } },
        "workspaceFolders": [{ "uri": folder, "name": "w" }],
        "initializationOptions": { "lens_enabled": true, "ini_path": "" },
    });
    client.request("initialize", initialize).await;
    // opened before the warm-up starts, so linted against an empty index
    client.open(&main, MAIN).await;
    client.notify("initialized", json!({})).await;

    let mut warm_up = WarmUp::record(&mut client, &main, 2, |method| match method {
        "workspace/codeLens/refresh" | "workspace/semanticTokens/refresh" => Value::Null,
        other => panic!("unexpected request to the client: {other}"),
    })
    .await;

    warm_up.requests.sort();
    assert_eq!(
        warm_up.requests,
        [
            "workspace/codeLens/refresh",
            "workspace/semanticTokens/refresh"
        ]
    );
    let [(_, cold), (before_refresh, warm)] = warm_up.published.as_slice() else {
        panic!("expected a publish on open and after warm-up");
    };
    assert!(!cold.iter().any(|m| is_arity_error(m)), "got {cold:?}");
    assert!(warm.iter().any(|m| is_arity_error(m)), "got {warm:?}");
    assert_eq!(
        *before_refresh, 0,
        "diagnostics go out before the refreshes"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warm_up_asks_the_client_when_initialize_has_no_settings() {
    // an older extension: no `ini_path`, no refresh support
    let dir = TempDir::new("server_fallback");
    dir.write("lib.prg", HELPER);
    let folder = Url::from_file_path(&dir.0).unwrap();
    let main = Url::from_file_path(dir.0.join("main.prg")).unwrap();

    let mut client = Client::new();
    let initialize = json!({
        "capabilities": {},
        "initializationOptions": { "lens_enabled": true },
    });
    client.request("initialize", initialize).await;
    client.open(&main, MAIN).await;
    client.notify("initialized", json!({})).await;

    let warm_up = WarmUp::record(&mut client, &main, 2, |method| match method {
        "workspace/configuration" => json!([""]),
        "workspace/workspaceFolders" => json!([{ "uri": folder, "name": "w" }]),
        other => panic!("unexpected request to the client: {other}"),
    })
    .await;

    assert_eq!(
        warm_up.requests,
        ["workspace/configuration", "workspace/workspaceFolders"]
    );
    let (_, warm) = warm_up.published.last().expect("a publish after warm-up");
    assert!(warm.iter().any(|m| is_arity_error(m)), "got {warm:?}");
}

#[tokio::test]
async fn initial_workspace_roots_respect_explicit_folders_and_legacy_root_uri() {
    let first = TempDir::new("initial_root_first");
    let second = TempDir::new("initial_root_second");
    let legacy = TempDir::new("initial_root_legacy");
    first.write("first.prg", "func FirstRoot() {}");
    second.write("second.hdl", "func SecondRoot() {}");
    legacy.write("legacy.prg", "func LegacyRoot() {}");
    let uri = |dir: &TempDir| Url::from_file_path(&dir.0).unwrap();
    let cases: [(Value, &[&str]); 3] = [
        (
            json!({
                "capabilities": {"workspace": {"workspaceFolders": true}},
                "workspaceFolders": [
                    {"uri": uri(&first), "name": "first"},
                    {"uri": uri(&second), "name": "second"}
                ],
                "rootUri": uri(&legacy),
                "initializationOptions": {"ini_path": first.0.join("missing.ini")}
            }),
            &["FirstRoot", "SecondRoot"],
        ),
        (
            json!({
                "capabilities": {"workspace": {"workspaceFolders": true}},
                "workspaceFolders": [],
                "rootUri": uri(&legacy),
                "initializationOptions": {"ini_path": ""}
            }),
            &[],
        ),
        (
            json!({
                "capabilities": {},
                "rootUri": uri(&legacy),
                "initializationOptions": {"ini_path": ""}
            }),
            &["LegacyRoot"],
        ),
    ];

    for (params, expected) in cases {
        let mut client = Client::new();
        let response = client.request("initialize", params).await;
        let capability =
            &response.result().unwrap()["capabilities"]["workspace"]["workspaceFolders"];
        assert_eq!(capability, &json!({"supported": true}));
        client.notify("initialized", json!({})).await;
        WarmUp::record(&mut client, &uri(&first), 0, |method| {
            panic!("unexpected request to the client: {method}")
        })
        .await;
        assert_eq!(client.symbol_names().await, expected);
    }
}

#[tokio::test]
async fn hover_sends_one_markdown_string_for_any_number_of_matches() {
    let dir = TempDir::new("hover_overloads");
    dir.write("first.prg", "func HoverExample() {}");
    dir.write("copy.prg", "func HoverExample() {}");
    dir.write("single.prg", "func HoverSingle() {}");
    dir.write(
        "overload.prg",
        r#"func HoverExample(value) "Documentation for the overload." {}"#,
    );
    let folder = Url::from_file_path(&dir.0).unwrap();
    let caller = Url::from_file_path(dir.0.join("caller.prg")).unwrap();

    let mut client = Client::new();
    client
        .request(
            "initialize",
            json!({
                "capabilities": {"textDocument": {"hover": {"contentFormat": ["markdown"]}}},
                "workspaceFolders": [{"uri": folder, "name": "test"}],
                "initializationOptions": {"ini_path": ""}
            }),
        )
        .await;
    client.notify("initialized", json!({})).await;
    WarmUp::record(&mut client, &caller, 0, |method| {
        panic!("unexpected request to the client: {method}")
    })
    .await;
    client
        .open(
            &caller,
            "var first = HoverExample();\nvar other = HoverSingle();\nvar third = HoverMissing();\n",
        )
        .await;

    for (line, expected) in [
        (
            0,
            "```stack\nfunc HoverExample()\n```\n\n```stack\nfunc HoverExample(value)\n```  \nDocumentation for the overload.",
        ),
        (1, "```stack\nfunc HoverSingle()\n```"),
        (2, ""),
    ] {
        let response = client
            .request(
                "textDocument/hover",
                json!({"textDocument": {"uri": caller}, "position": {"line": line, "character": 14}}),
            )
            .await;
        assert_eq!(response.result().unwrap()["contents"], expected);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registered_watchers_keep_closed_hdl_and_rx_current() {
    const HANDLER: &str = "Функция 'Handler'(Событие) { Вернуть 1; }";
    const RESOURCE: &str = r#"<Resources><Select Имя="Records" Обработчик="Handler"/></Resources>"#;
    let editor = TempDir::new("watch_workspace");
    let project = TempDir::new("watch_external");
    project.write("prg/probe.hdl", HANDLER);
    project.write("prg/old.hdl", "func Old() {}");
    project.write("prg/gone.hdl", "func Gone() {}");
    project.write("rx/old.rx", RESOURCE);
    project.write("rx/gone.rx_api", RESOURCE);
    editor.write(
        "stack.ini",
        &format!(
            "[AppPath]\nPRG={}/**\nRS={}\n",
            project.0.join("prg").display(),
            project.0.join("rx").display()
        ),
    );
    let uri = |path: &str| Url::from_file_path(project.0.join(path)).unwrap();
    let probe = uri("prg/probe.hdl");
    let mut client = Client::new();
    client
        .request(
            "initialize",
            json!({
                "capabilities": { "workspace": { "didChangeWatchedFiles": {
                    "dynamicRegistration": true, "relativePatternSupport": true
                }}},
                "workspaceFolders": [{
                    "uri": Url::from_file_path(&editor.0).unwrap(), "name": "editor"
                }],
                "initializationOptions": { "ini_path": editor.0.join("stack.ini") }
            }),
        )
        .await;
    client.notify("initialized", json!({})).await;
    loop {
        let request = client.next_from_server().await;
        if request.method() == "client/registerCapability" {
            let params = &request.params().unwrap()["registrations"][0];
            assert_eq!(params["method"], "workspace/didChangeWatchedFiles");
            let watchers = params["registerOptions"]["watchers"].as_array().unwrap();
            assert_eq!(watchers.len(), 2);
            for (watcher, (path, recursive)) in watchers.iter().zip([("prg", true), ("rx", false)])
            {
                let glob = &watcher["globPattern"];
                assert_eq!(
                    glob["baseUri"],
                    json!(Url::from_directory_path(project.0.join(path)).unwrap())
                );
                assert_eq!(
                    glob["pattern"].as_str().unwrap().starts_with("**/"),
                    recursive
                );
            }
            client
                .reply(request.id().unwrap().clone(), Value::Null)
                .await;
            break;
        }
        assert!(request.id().is_none(), "unexpected request: {request:?}");
    }
    WarmUp::record(&mut client, &probe, 0, |method| {
        panic!("unexpected request to the client: {method}")
    })
    .await;
    client.open(&probe, HANDLER).await;

    async fn references(client: &mut Client, probe: &Url) -> Vec<String> {
        let response = client
            .request(
                "textDocument/references",
                json!({"textDocument": {"uri": probe}, "position": {"line": 0, "character": 11},
                "context": {"includeDeclaration": false}}),
            )
            .await;
        let mut files: Vec<_> = response
            .result()
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|location| location["uri"].as_str().unwrap().to_owned())
            .collect();
        files.sort();
        files
    }

    assert_eq!(client.symbol_names().await, ["Gone", "Handler", "Old"]);
    assert_eq!(
        references(&mut client, &probe).await,
        [uri("rx/gone.rx_api").as_str(), uri("rx/old.rx").as_str()]
    );
    project.write("prg/old.hdl", "func Changed() {}");
    project.write("prg/nested/new.HDL", "func Added() {}");
    std::fs::remove_file(project.0.join("prg/gone.hdl")).unwrap();
    project.write("rx/old.rx", "<Resources/>");
    std::fs::rename(
        project.0.join("rx/gone.rx_api"),
        project.0.join("rx/new.RX_API"),
    )
    .unwrap();
    project.write("rx/nested/ignored.rx", RESOURCE);
    let changes = json!({"changes": [
        {"uri": uri("prg/old.hdl"), "type": 2},
        {"uri": uri("prg/old.hdl"), "type": 3},
        {"uri": uri("prg/nested/new.HDL"), "type": 1},
        {"uri": uri("prg/gone.hdl"), "type": 3},
        {"uri": uri("rx/old.rx"), "type": 2},
        {"uri": uri("rx/gone.rx_api"), "type": 3},
        {"uri": uri("rx/new.RX_API"), "type": 1},
        {"uri": uri("rx/nested/ignored.rx"), "type": 1}
    ]});
    for _ in 0..2 {
        client
            .notify("workspace/didChangeWatchedFiles", changes.clone())
            .await;
        assert_eq!(client.symbol_names().await, ["Added", "Changed", "Handler"]);
        assert_eq!(
            references(&mut client, &probe).await,
            [uri("rx/new.RX_API").as_str()]
        );
    }

    let open = uri("prg/old.hdl");
    client.open(&open, "func Changed() {}").await;
    client
        .notify(
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": open, "version": 2},
                "contentChanges": [{"text": "func Unsaved() {}"}]
            }),
        )
        .await;
    project.write("prg/old.hdl", "func Disk() {}");
    client
        .notify(
            "workspace/didChangeWatchedFiles",
            json!({"changes": [
                {"uri": open, "type": 2}
            ]}),
        )
        .await;
    assert_eq!(client.symbol_names().await, ["Added", "Handler", "Unsaved"]);
    client
        .notify(
            "textDocument/didClose",
            json!({"textDocument": {"uri": open}}),
        )
        .await;
    assert_eq!(client.symbol_names().await, ["Added", "Disk", "Handler"]);
}
