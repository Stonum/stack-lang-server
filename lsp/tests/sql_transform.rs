mod common;

use futures::StreamExt;
use serde_json::{Value, json};
use stack_lang_server::server::Backend;
use tower::{Service, ServiceExt};
use tower_lsp::{LspService, jsonrpc::Request};

async fn request(service: &mut LspService<Backend>, method: &'static str, params: Value) -> Value {
    let response = service
        .ready()
        .await
        .unwrap()
        .call(Request::build(method).params(params).id(1).finish())
        .await
        .unwrap()
        .unwrap();
    assert!(response.error().is_none(), "{response:?}");
    response.result().unwrap().clone()
}

#[tokio::test]
async fn editor_actions_and_vscode_commands_share_versioned_edits() {
    let (mut service, mut socket) = LspService::new(Backend::new);
    let drain = tokio::spawn(async move { while socket.next().await.is_some() {} });
    let capabilities = request(
        &mut service,
        "initialize",
        json!({
            "capabilities": {}, "initializationOptions": {"sql_transform_namespace": "custom"}
        }),
    )
    .await;
    assert_eq!(
        capabilities["capabilities"]["codeActionProvider"]["codeActionKinds"],
        json!(["refactor.rewrite"])
    );
    assert_eq!(
        capabilities["capabilities"]["executeCommandProvider"]["commands"],
        json!(["stack.sqlTransform"])
    );

    let uri = common::temp_uri("sql_transform.sql");
    service
        .ready()
        .await
        .unwrap()
        .call(
            Request::build("textDocument/didOpen")
                .params(json!({
                    "textDocument": {"uri": uri, "languageId": "sql", "version": 4,
                        "text": "select [поле] from custom.\"Таблица\""}
                }))
                .finish(),
        )
        .await
        .unwrap();
    let range = json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}});
    let actions = request(
        &mut service,
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri}, "range": range, "context": {"diagnostics": []}
        }),
    )
    .await;
    let actions = actions.as_array().unwrap();
    assert_eq!(actions.len(), 3);
    for (index, operation) in ["postgreSql", "msSql", "fields"].into_iter().enumerate() {
        let edit = request(
            &mut service,
            "workspace/executeCommand",
            json!({
                "command": "stack.sqlTransform", "arguments": [{
                    "uri": uri, "version": 4, "ranges": [range], "namespace": "custom",
                    "operation": operation, "dollar": true
                }]
            }),
        )
        .await;
        assert_eq!(edit, actions[index]["edit"]);
        assert_eq!(edit["documentChanges"][0]["textDocument"]["version"], 4);
    }
    assert_eq!(
        actions[0]["edit"]["documentChanges"][0]["edits"][0]["newText"],
        "select ~[поле]~ from ~$Таблица~"
    );
    let filtered = request(
        &mut service,
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri}, "range": range,
            "context": {"diagnostics": [], "only": ["quickfix"]}
        }),
    )
    .await;
    assert_eq!(filtered, json!([]));
    let stale = service
        .ready()
        .await
        .unwrap()
        .call(
            Request::build("workspace/executeCommand")
                .params(json!({
                    "command": "stack.sqlTransform", "arguments": [{
                        "uri": uri, "version": 3, "ranges": [range], "operation": "fields"
                    }]
                }))
                .id(2)
                .finish(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(stale.error().is_some());
    drain.abort();
}
