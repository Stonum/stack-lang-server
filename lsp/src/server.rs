#![allow(deprecated)]
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use log::{error, info, trace};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::workspace::{DocumentDiagnostics, IndexRoot, Workspace, WorkspaceError};

use tower_lsp::jsonrpc::{Error, Result};
use tower_lsp::lsp_types::notification::Progress;
use tower_lsp::lsp_types::request::WorkDoneProgressCreate;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer};

type WatchedRoots = Arc<tokio::sync::Mutex<Vec<IndexRoot>>>;

pub struct Backend {
    client: Client,
    workspace: Arc<Workspace>,
    startup: Mutex<Startup>,
    watched_roots: WatchedRoots,
    sql_transform_namespace: Mutex<String>,
}

impl Backend {
    pub fn new(client: Client) -> Self {
        Backend {
            client,
            workspace: Arc::new(Workspace::new()),
            startup: Mutex::default(),
            watched_roots: WatchedRoots::default(),
            sql_transform_namespace: Mutex::new("stack".into()),
        }
    }
}

/// What `initialize` already told us, so the warm-up doesn't have to ask the client.
#[derive(Default)]
struct Startup {
    folders: Option<Vec<WorkspaceFolder>>,
    root_uri: Option<Url>,
    workspace_folders_supported: bool,
    ini_path: Option<String>,
    work_done_progress: bool,
    code_lens_refresh: bool,
    semantic_tokens_refresh: bool,
    watched_files: Option<DidChangeWatchedFilesClientCapabilities>,
}

#[tower_lsp::async_trait]
impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        let mut settings = ServerSettings::default();

        // Get initial settings from initialization_options if available
        if let Some(opts) = params.initialization_options
            && let Ok(new_settings) = serde_json::from_value(opts)
        {
            settings = new_settings;
        }

        *self.sql_transform_namespace.lock().unwrap() = settings
            .sql_transform_namespace
            .clone()
            .unwrap_or_else(|| "stack".into());
        let workspace_capabilities = params.capabilities.workspace.as_ref();
        let startup = Startup {
            folders: params.workspace_folders,
            root_uri: params.root_uri,
            workspace_folders_supported: workspace_capabilities
                .and_then(|w| w.workspace_folders)
                .unwrap_or(false),
            ini_path: settings.ini_path.clone(),
            work_done_progress: params
                .capabilities
                .window
                .and_then(|window| window.work_done_progress)
                .unwrap_or(false),
            code_lens_refresh: settings.lens_enabled
                && workspace_capabilities
                    .and_then(|w| w.code_lens.as_ref()?.refresh_support)
                    .unwrap_or(false),
            semantic_tokens_refresh: workspace_capabilities
                .and_then(|w| w.semantic_tokens.as_ref()?.refresh_support)
                .unwrap_or(false),
            watched_files: workspace_capabilities.and_then(|w| w.did_change_watched_files),
        };
        if let Ok(mut current) = self.startup.lock() {
            *current = startup;
        }

        let mut capabilities = ServerCapabilities {
            text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
            execute_command_provider: Some(ExecuteCommandOptions {
                commands: vec!["stack.sqlTransform".to_string()],
                work_done_progress_options: Default::default(),
            }),
            workspace: Some(WorkspaceServerCapabilities {
                workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                    supported: Some(true),
                    change_notifications: None,
                }),
                file_operations: None,
            }),
            definition_provider: Some(OneOf::Left(true)),
            code_action_provider: Some(CodeActionProviderCapability::Options(CodeActionOptions {
                code_action_kinds: Some(vec![CodeActionKind::REFACTOR_REWRITE]),
                ..Default::default()
            })),
            document_symbol_provider: Some(OneOf::Left(true)),
            workspace_symbol_provider: Some(OneOf::Left(true)),
            references_provider: Some(OneOf::Left(true)),
            hover_provider: Some(HoverProviderCapability::Simple(true)),
            document_range_formatting_provider: Some(OneOf::Left(true)),
            completion_provider: Some(CompletionOptions {
                trigger_characters: Some(vec![".".to_string(), " ".to_string()]),
                ..Default::default()
            }),
            signature_help_provider: Some(SignatureHelpOptions {
                trigger_characters: Some(vec!["(".to_string(), ",".to_string(), " ".to_string()]),
                ..Default::default()
            }),
            ..ServerCapabilities::default()
        };

        if settings.lens_enabled {
            capabilities.code_lens_provider = Some(CodeLensOptions {
                resolve_provider: Some(false),
            })
        }

        capabilities.semantic_tokens_provider = Some(
            SemanticTokensServerCapabilities::SemanticTokensOptions(SemanticTokensOptions {
                legend: SemanticTokensLegend {
                    token_types: Vec::from(crate::tokens::SEMANTIC_TOKEN_MAP),
                    token_modifiers: Vec::from(crate::tokens::SEMANTIC_TOKEN_MODIFIERS),
                },
                range: Some(true),
                full: Some(SemanticTokensFullOptions::Delta { delta: Some(true) }),
                ..Default::default()
            }),
        );

        Ok(InitializeResult {
            server_info: None,
            offset_encoding: None,
            capabilities,
        })
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn initialized(&self, _: InitializedParams) {
        info!("Stack lang server initialized!");

        let client = self.client.clone();
        let workspace = Arc::clone(&self.workspace);
        let watched_roots = Arc::clone(&self.watched_roots);
        let startup = self
            .startup
            .lock()
            .map(|mut startup| std::mem::take(&mut *startup))
            .unwrap_or_default();
        tokio::spawn(
            async move { warm_up_workspace(client, workspace, watched_roots, startup).await },
        );
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let text_document = params.text_document;
        let file_uri = text_document.uri.clone();
        trace!("did_open {}", &file_uri);

        match self.workspace.open_document(text_document).await {
            Ok(diagnostics) => publish_document(&self.client, file_uri, diagnostics).await,
            Err(e) if e.is_unsupported_document() => trace!("Open workspace document: {e}"),
            Err(e) => error!("Open workspace document: {e}"),
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let file_uri = params.text_document.uri;
        trace!("did_close {}", &file_uri);

        self.workspace.close_document(&file_uri).await;
        self.publish_diagnostics(file_uri.clone(), vec![]).await;
        let roots = self.watched_roots.lock().await;
        if let Err(error) = self.workspace.refresh_closed_file(file_uri, &roots).await {
            error!("Reconcile closed document: {error}");
        }
    }

    async fn did_change(&self, mut params: DidChangeTextDocumentParams) {
        let text_document = TextDocumentItem {
            uri: params.text_document.uri,
            language_id: String::from(""),
            text: std::mem::take(&mut params.content_changes[0].text),
            version: params.text_document.version,
        };
        let file_uri = text_document.uri.clone();
        trace!("did_change {}", &file_uri);

        match self.workspace.change_document(text_document).await {
            Ok(diagnostics) => publish_document(&self.client, file_uri, diagnostics).await,
            Err(e) if e.is_unsupported_document() => trace!("Change workspace document: {e}"),
            Err(e) => error!("Change workspace document: {e}"),
        }
    }

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        let roots = self.watched_roots.lock().await;
        let mut seen = HashSet::new();
        for change in params.changes {
            trace!(
                "did_change_watched_files {} - {:?}",
                &change.uri, change.typ
            );

            if matches!(
                change.typ,
                FileChangeType::CREATED | FileChangeType::CHANGED | FileChangeType::DELETED
            ) && seen.insert(change.uri.clone())
                && let Err(error) = self.workspace.refresh_closed_file(change.uri, &roots).await
            {
                error!("Refresh watched file: {error}");
            }
        }
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let file_uri = params.text_document.uri;
        trace!("document_symbol {}", &file_uri);

        handle_document_result(self.workspace.document_symbol_response(&file_uri).await)
    }

    async fn symbol(
        &self,
        params: WorkspaceSymbolParams,
    ) -> Result<Option<Vec<SymbolInformation>>> {
        let query = params.query;
        trace!(
            "workspace_symbol {} {:?} {:?}",
            query, params.partial_result_params, params.work_done_progress_params
        );

        let document_symbol = self.workspace.symbol_information(&query).await;
        Ok(document_symbol)
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let file_uri = params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;
        trace!("goto_definition {} {:?}", &file_uri, &pos);

        handle_document_result(self.workspace.goto_definition(&file_uri, pos).await)
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        let file_uri = params.text_document_position.text_document.uri;
        let pos = params.text_document_position.position;
        trace!("references {} {:?}", &file_uri, &pos);

        handle_document_result(self.workspace.references(&file_uri, pos).await)
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let file_uri = params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;
        trace!("hover {} {:?}", &file_uri, &pos);

        handle_document_result(self.workspace.hover(&file_uri, pos).await)
    }

    async fn range_formatting(
        &self,
        params: DocumentRangeFormattingParams,
    ) -> Result<Option<Vec<TextEdit>>> {
        let file_uri = params.text_document.uri;
        let range = params.range;
        let options = params.options;
        trace!("range_formatting {} {:?}", &file_uri, &range);

        handle_document_result(self.workspace.format(&file_uri, range, options).await)
    }

    async fn execute_command(&self, params: ExecuteCommandParams) -> Result<Option<Value>> {
        trace!(
            "execute_command {} {:?}",
            &params.command, &params.arguments
        );

        if params.command != "stack.sqlTransform" {
            return Err(Error::invalid_params("Unknown command"));
        }
        let argument = params
            .arguments
            .into_iter()
            .next()
            .ok_or_else(|| Error::invalid_params("Expected SQL transform parameters"))?;
        let params = serde_json::from_value(argument)
            .map_err(|error| Error::invalid_params(error.to_string()))?;
        let edit = self.workspace.transform_sql(params).await?;
        Ok(Some(
            serde_json::to_value(edit).map_err(|_| Error::internal_error())?,
        ))
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        trace!(
            "code_action {} {:?} {:?}",
            &params.text_document.uri, &params.range, &params.context
        );

        let namespace = self.sql_transform_namespace.lock().unwrap().clone();
        Ok(Some(
            self.workspace.sql_code_actions(params, &namespace).await,
        ))
    }

    async fn code_lens(&self, params: CodeLensParams) -> Result<Option<Vec<CodeLens>>> {
        let file_uri = params.text_document.uri;
        trace!("code_lens {}", &file_uri);

        handle_document_result(self.workspace.code_lens(&file_uri).await)
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokensResult>> {
        let file_uri = params.text_document.uri;
        trace!("semantic_tokens_full {}", &file_uri);

        handle_document_result(
            self.workspace
                .semantic_tokens(&file_uri, None)
                .await
                .map(|tokens| tokens.map(SemanticTokensResult::Tokens)),
        )
    }

    async fn semantic_tokens_range(
        &self,
        params: SemanticTokensRangeParams,
    ) -> Result<Option<SemanticTokensRangeResult>> {
        let file_uri = params.text_document.uri;
        trace!("semantic_tokens_range {} {:?}", &file_uri, params.range);

        handle_document_result(
            self.workspace
                .semantic_tokens(&file_uri, Some(params.range))
                .await
                .map(|tokens| tokens.map(SemanticTokensRangeResult::Tokens)),
        )
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let file_uri = params.text_document_position.text_document.uri;
        let pos = params.text_document_position.position;
        let context = params.context;
        trace!("completion {} {:?} {:?}", &file_uri, &pos, &context);

        handle_document_result(self.workspace.completion(&file_uri, pos).await)
    }

    async fn signature_help(&self, params: SignatureHelpParams) -> Result<Option<SignatureHelp>> {
        let file_uri = params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;
        let context = params.context;
        trace!("signature_help {} {:?} {:?}", &file_uri, &pos, &context);

        handle_document_result(self.workspace.signature_help(&file_uri, pos).await)
    }
}

#[derive(Default, Debug, Serialize, Deserialize)]
#[serde(default)]
struct ServerSettings {
    sql_transform_namespace: Option<String>,
    lens_enabled: bool,
    /// `None` from older clients that don't send it -- then it is requested.
    ini_path: Option<String>,
}

impl Backend {
    async fn publish_diagnostics(&self, uri: Url, diagnostics: Vec<Diagnostic>) {
        self.client
            .publish_diagnostics(uri, diagnostics, None)
            .await;
    }
}

/// Nothing to publish for a document that isn't open or already has newer text.
async fn publish_document(client: &Client, uri: Url, diagnostics: Option<DocumentDiagnostics>) {
    if let Some(published) = diagnostics {
        let DocumentDiagnostics {
            version,
            diagnostics,
            ..
        } = published;
        // the rest is held until published, keeping publishes in version order
        client
            .publish_diagnostics(uri, diagnostics, Some(version))
            .await;
    }
}

async fn create_workspace_progress(client: &Client, supported: bool) -> Option<ProgressToken> {
    if !supported {
        return None;
    }

    let token = ProgressToken::String("stack-workspace-initialization".into());
    let request = client.send_request::<WorkDoneProgressCreate>(WorkDoneProgressCreateParams {
        token: token.clone(),
    });
    match tokio::time::timeout(Duration::from_secs(5), request).await {
        Ok(Ok(())) => Some(token),
        result => {
            trace!("Could not create workspace initialization progress: {result:?}");
            None
        }
    }
}

async fn send_progress(client: &Client, token: Option<&ProgressToken>, value: WorkDoneProgress) {
    if let Some(token) = token {
        client
            .send_notification::<Progress>(ProgressParams {
                token: token.clone(),
                value: ProgressParamsValue::WorkDone(value),
            })
            .await;
    }
}

/// Discovers the workspace files and builds the semantic cache
async fn warm_up_workspace(
    client: Client,
    workspace: Arc<Workspace>,
    watched_roots: WatchedRoots,
    mut startup: Startup,
) {
    let start = Instant::now();
    info!("Start workspace initialization");
    let progress = create_workspace_progress(&client, startup.work_done_progress).await;
    send_progress(
        &client,
        progress.as_ref(),
        WorkDoneProgress::Begin(WorkDoneProgressBegin {
            title: "Workspace initialization".into(),
            message: Some("loading settings".into()),
            ..Default::default()
        }),
    )
    .await;

    let settings_path = match startup.ini_path.take() {
        Some(path) => Some(path),
        None => request_ini_path(&client).await,
    };

    let folders = match startup.folders.take() {
        Some(folders) => Some(folders),
        None => {
            let folders = if startup.workspace_folders_supported || startup.root_uri.is_none() {
                client.workspace_folders().await.unwrap_or_else(|e| {
                    error!("Error receiving workspace folders: {e}");
                    None
                })
            } else {
                None
            };
            folders.or_else(|| {
                let uri = startup.root_uri.take()?;
                let path = uri.to_file_path().ok()?;
                let name = path
                    .file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned();
                Some(vec![WorkspaceFolder { uri, name }])
            })
        }
    };
    workspace.set_workspace_folders(folders.as_deref());

    send_progress(
        &client,
        progress.as_ref(),
        WorkDoneProgress::Report(WorkDoneProgressReport {
            message: Some("getting files".into()),
            ..Default::default()
        }),
    )
    .await;

    let workspace_roots = IndexRoot::from_workspace(folders.as_deref());
    let roots = match settings_path.filter(|path| !path.is_empty()) {
        Some(path) => match IndexRoot::from_settings(&path).await {
            Ok(roots) => roots,
            Err(error) => {
                error!("Initialization error: {error}; falling back to workspace folders");
                workspace_roots
            }
        },
        None => workspace_roots,
    };
    {
        // Subscribe before the scan, and apply any queued events after
        // warm-up so its disk snapshot can't overwrite a newer event.
        let mut watched_roots = watched_roots.lock().await;
        if let Some(capabilities) = startup.watched_files {
            register_file_watchers(&client, capabilities, &roots).await;
        }
        if let Err(error) = workspace.discover_files(roots.clone()).await {
            error!("Initialization error: {error}");
        }
        *watched_roots = roots;

        send_progress(
            &client,
            progress.as_ref(),
            WorkDoneProgress::Report(WorkDoneProgressReport {
                message: Some("updating semantic information".into()),
                ..Default::default()
            }),
        )
        .await;
        workspace.update_semantic_information().await;
    }

    publish_opened_diagnostics(&client, &workspace).await;

    info!(
        "Workspace initialization completed for {:?}",
        start.elapsed()
    );

    send_progress(
        &client,
        progress.as_ref(),
        WorkDoneProgress::End(WorkDoneProgressEnd::default()),
    )
    .await;

    refresh_views(&client, &startup).await;
}

async fn register_file_watchers(
    client: &Client,
    capabilities: DidChangeWatchedFilesClientCapabilities,
    roots: &[IndexRoot],
) {
    if capabilities.dynamic_registration != Some(true) || roots.is_empty() {
        return;
    }

    const FILES: &str = "*.{[pP][rR][gG],[hH][dD][lL],[rR][xX]*}";
    let mut watchers = Vec::new();
    if capabilities.relative_pattern_support == Some(true) {
        let mut seen = HashSet::new();
        for root in roots.iter().filter(|root| seen.insert(*root)) {
            if let Ok(uri) = Url::from_directory_path(&root.path) {
                let pattern = if root.recursive {
                    format!("**/{FILES}")
                } else {
                    FILES.to_owned()
                };
                watchers.push(FileSystemWatcher {
                    glob_pattern: GlobPattern::Relative(RelativePattern {
                        base_uri: OneOf::Right(uri),
                        pattern,
                    }),
                    kind: None,
                });
            }
        }
    } else {
        watchers.push(FileSystemWatcher {
            glob_pattern: GlobPattern::String(format!("**/{FILES}")),
            kind: None,
        });
    }
    if watchers.is_empty() {
        return;
    }

    let registration = Registration {
        id: "stack-index-files".to_owned(),
        method: "workspace/didChangeWatchedFiles".to_owned(),
        register_options: Some(serde_json::json!(
            DidChangeWatchedFilesRegistrationOptions { watchers }
        )),
    };
    match tokio::time::timeout(
        Duration::from_secs(5),
        client.register_capability(vec![registration]),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => error!("Register file watchers: {error}"),
        Err(error) => error!("Register file watchers: {error}"),
    }
}

/// Documents opened during the warm-up were served from an empty index.
async fn refresh_views(client: &Client, startup: &Startup) {
    let code_lens = async {
        if startup.code_lens_refresh
            && let Err(e) = client.code_lens_refresh().await
        {
            error!("Code lens refresh: {e}");
        }
    };
    let semantic_tokens = async {
        if startup.semantic_tokens_refresh
            && let Err(e) = client.semantic_tokens_refresh().await
        {
            error!("Semantic tokens refresh: {e}");
        }
    };
    tokio::join!(code_lens, semantic_tokens);
}

async fn request_ini_path(client: &Client) -> Option<String> {
    let params = vec![ConfigurationItem {
        scope_uri: None,
        section: Some("stack.iniPath".to_owned()),
    }];
    let cfg = client.configuration(params).await.ok()?;
    match cfg.first().map(|s| s.to_owned()) {
        Some(Value::String(s)) => Some(s),
        _ => None,
    }
}

async fn publish_opened_diagnostics(client: &Client, workspace: &Workspace) {
    for uri in workspace.opened_documents() {
        let diagnostics = workspace.lint_opened_document(&uri).await;
        publish_document(client, uri, diagnostics).await;
    }
}

fn log_internal_error(err: WorkspaceError) -> Error {
    error!("{err}");
    Error::internal_error()
}

/// Turns a `WorkspaceError` into an LSP-level result, treating "this
/// document's language can't be determined" as an empty/`None` response
/// instead of an error -- e.g. the editor assigned the `stack` language to
/// a random file that has no recognizable extension. Genuine failures are
/// still logged and surfaced as an internal error.
fn handle_document_result<T: Default>(result: std::result::Result<T, WorkspaceError>) -> Result<T> {
    result.or_else(|err| {
        if err.is_unsupported_document() {
            Ok(T::default())
        } else {
            Err(log_internal_error(err))
        }
    })
}
