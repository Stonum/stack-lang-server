use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, PoisonError,
        atomic::{AtomicI32, Ordering},
    },
};

use dashmap::DashMap;
use ini::Ini;
use line_index::{LineCol, LineIndex};
use log::info;
use serde_json::json;
use thiserror::Error;
use walkdir::WalkDir;

use lsp_definition::{
    CodeSymbolDefinition as _, DefinitionKind, LinkIndex, LocationDefinition as _, SemanticInfo,
    StringLowerCase, Symbol, Usage, get_completion, get_declaration, get_hover, get_lens,
    get_project_hover, get_reference, get_signatures, get_symbols, handler_resource,
};
use mlang_core::{AnyMCoreDefinition, load_core_api};
use mlang_parser::parse;
use mlang_semantic::{
    AnyMDefinition, SemanticModel, identifier_for_completion, identifier_for_offset,
    identifier_for_signature_help, semantics,
};
use mlang_syntax::MFileSource;
use xml_semantic::{
    RxDefinition, RxLink, RxLinkKind, RxSemanticModel, rx_expression_at, rx_identifier_for_offset,
    rx_semantics,
};
use xml_syntax::{TextSize, XmlFileSource, XmlSyntaxNode};

use tokio::runtime::Handle;
use tokio::sync::{Mutex, OwnedMutexGuard, RwLock, Semaphore};
use tokio::task::JoinError;

use tower_lsp::lsp_types::{
    CodeLens, Command, CompletionItem, CompletionResponse, Diagnostic, DocumentSymbolResponse,
    FormattingOptions, GotoDefinitionResponse, Hover, HoverContents, Location, MarkedString,
    Position, Range, SemanticTokens, SignatureHelp, SymbolInformation, TextDocumentItem, TextEdit,
    Url, WorkspaceFolder,
};

use crate::document::{CurrentDocument, DocumentKind, Semantics};
use crate::format::format;
use crate::tokens::semantic_tokens;

#[derive(Debug, Error)]
pub enum WorkspaceInitializationError {
    #[error("{0}")]
    Ini(#[from] ini::Error),
    #[error("Section {0} not found")]
    SectionNotFound(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("Folders not found")]
    FoldersNotFound,
    #[error("{0}")]
    Join(#[from] JoinError),
}

#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("Failed convert Url to file path {0}")]
    UrlConversion(Url),
    #[error("{0}")]
    FileSource(#[from] mlang_syntax::FileSourceError),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    JoinHandle(#[from] JoinError),
}

impl WorkspaceError {
    /// True when this error just means "this document's language can't be
    /// determined" (e.g. no/unknown file extension) rather than an actual
    /// server malfunction. Callers should handle these quietly -- e.g. a
    /// random file the user switched to the `stack` language in the editor
    /// -- instead of logging them as errors on every request.
    pub fn is_unsupported_document(&self) -> bool {
        matches!(self, WorkspaceError::FileSource(_))
    }
}

pub struct Workspace {
    opened_files: DashMap<Url, Arc<OpenedDocument>>,
    mlang_semantics: FileIndex<SemanticModel>,
    rx_semantics: FileIndex<RxSemanticModel>,
    /// Where paths are shown relative to: the editor's workspace folders and the
    /// common ancestor of the indexed folders, for files outside of them.
    workspace_folders: std::sync::RwLock<Vec<PathBuf>>,
    root: std::sync::RwLock<Option<PathBuf>>,
    // `Arc<[_]>` so it is shared with the lint index.
    core: Arc<[AnyMCoreDefinition]>,
    lint: Arc<LintIndex>,
}

/// A document open in the editor, or loaded for a request.
struct OpenedDocument {
    /// Requests wait here while a change is parsed, so they see the latest text.
    current: RwLock<Versioned>,
    /// The newest version the client has sent.
    latest: AtomicI32,
    /// The newest version whose diagnostics were handed out for publishing.
    published: Arc<Mutex<i32>>,
}

struct Versioned {
    document: Arc<CurrentDocument>,
    version: i32,
}

/// Diagnostics of one version of an opened document. Publish them before dropping this:
/// it keeps the publishes of the document in the order of its versions.
#[derive(Debug)]
pub struct DocumentDiagnostics {
    pub version: i32,
    pub diagnostics: Vec<Diagnostic>,
    _order: OwnedMutexGuard<i32>,
}

impl OpenedDocument {
    fn new(document: Arc<CurrentDocument>, version: i32) -> Self {
        OpenedDocument {
            current: RwLock::new(Versioned { document, version }),
            latest: AtomicI32::new(version),
            published: Arc::new(Mutex::new(i32::MIN)),
        }
    }

    async fn document(&self) -> Arc<CurrentDocument> {
        Arc::clone(&self.current.read().await.document)
    }

    fn is_latest(&self, version: i32) -> bool {
        self.latest.load(Ordering::Acquire) == version
    }

    /// `None` when a newer version was sent or published meanwhile.
    async fn publish(
        &self,
        version: i32,
        diagnostics: Vec<Diagnostic>,
    ) -> Option<DocumentDiagnostics> {
        let mut published = Arc::clone(&self.published).lock_owned().await;
        if !self.is_latest(version) || version < *published {
            return None;
        }
        *published = version;
        Some(DocumentDiagnostics {
            version,
            diagnostics,
            _order: published,
        })
    }

    /// Nothing is published for the document afterwards.
    async fn close(&self) {
        self.latest.store(i32::MAX, Ordering::Release);
        *self.published.lock().await = i32::MAX;
    }
}

/// What documents are linted against, kept up to date with the cross-file index.
struct LintIndex {
    core: mlang_lint::CoreIndex,
    project: std::sync::RwLock<mlang_lint::ProjectIndex<PathBuf>>,
}

impl LintIndex {
    fn project_mut(&self) -> std::sync::RwLockWriteGuard<'_, mlang_lint::ProjectIndex<PathBuf>> {
        self.project.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lints `document` against the core API and the project's definitions.
    fn lint(&self, path: &Path, document: &CurrentDocument) -> Vec<mlang_lint::Diagnostic> {
        let Some(root) = document.mlang_syntax() else {
            return Vec::new();
        };
        let project = self.project.read().unwrap_or_else(PoisonError::into_inner);
        let definitions = document.definitions().as_slice();
        mlang_lint::diagnostics(&root, &self.core, &project, path, definitions)
    }
}

/// A file of the cross-file index: its url, converted once, and its model once analysed.
struct Indexed<T> {
    uri: Arc<Url>,
    model: Option<Arc<T>>,
}

type FileIndex<T> = DashMap<PathBuf, Indexed<T>>;

/// Semantic model of a file for the cross-file index; `None` for files that don't take
/// part in cross-file navigation.
fn index_semantics(path: &Path, text: &str) -> Option<Semantics> {
    if is_resource(path) {
        let parsed = xml_parser::parse(text);
        let model = rx_semantics(&LineIndex::new(text), &parsed.syntax());
        return Some(Semantics::Resource(Arc::new(model)));
    }

    let file_source = MFileSource::try_from(path).ok()?;
    if !(file_source.is_module() || file_source.is_handler()) {
        return None;
    }
    let parsed = parse(text, file_source);
    let model = semantics(&LineIndex::new(text), parsed.syntax(), file_source);
    Some(Semantics::Mlang(Arc::new(model)))
}

fn is_indexed_source(path: &Path) -> bool {
    MFileSource::try_from(path).is_ok_and(|source| source.is_module() || source.is_handler())
        || is_resource(path)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct IndexRoot {
    pub path: PathBuf,
    pub recursive: bool,
}

impl IndexRoot {
    fn contains(&self, path: &Path) -> bool {
        if self.recursive {
            path.starts_with(&self.path)
        } else {
            path.parent() == Some(self.path.as_path())
        }
    }

    pub fn from_workspace(folders: Option<&[WorkspaceFolder]>) -> Vec<Self> {
        folders
            .unwrap_or_default()
            .iter()
            .filter_map(|folder| folder.uri.to_file_path().ok())
            .map(|path| Self {
                path,
                recursive: true,
            })
            .collect()
    }

    pub async fn from_settings(path: &str) -> Result<Vec<Self>, WorkspaceInitializationError> {
        let mut path = PathBuf::from(path);
        tokio::task::spawn_blocking(move || {
            if !path.is_file() {
                path.push("stack.ini");
            }
            info!("Get files from ini file {}!", path.display());
            let ini = Ini::load_from_file_noescape(path)?;
            let app_path = ini.section(Some("AppPath")).ok_or(
                WorkspaceInitializationError::SectionNotFound("AppPath".to_string()),
            )?;

            app_path
                .get_all("PRG")
                .chain(app_path.get_all("RS"))
                .map(|entry| {
                    let mut path = PathBuf::from(entry);
                    let recursive = path.ends_with("**");
                    if recursive {
                        path.pop();
                    }
                    Ok(Self {
                        path: std::path::absolute(path)?,
                        recursive,
                    })
                })
                .collect()
        })
        .await?
    }
}

impl Workspace {
    pub fn new() -> Workspace {
        let core: Arc<[AnyMCoreDefinition]> = load_core_api().into();
        let lint = LintIndex {
            core: mlang_lint::CoreIndex::new(Arc::clone(&core)),
            project: Default::default(),
        };
        Workspace {
            opened_files: DashMap::new(),
            mlang_semantics: DashMap::new(),
            rx_semantics: DashMap::new(),
            workspace_folders: Default::default(),
            root: Default::default(),
            core,
            lint: Arc::new(lint),
        }
    }

    fn register_files(&self, folders: &[PathBuf], files: Vec<PathBuf>) {
        if let Ok(mut root) = self.root.write() {
            *root = common_ancestor(folders);
        }

        self.mlang_semantics.clear();
        self.rx_semantics.clear();
        self.lint.project_mut().clear();
        for path in files {
            let Ok(uri) = Url::from_file_path(&path) else {
                continue;
            };
            let uri = Arc::new(uri);
            if is_resource(&path) {
                self.rx_semantics.insert(path, Indexed { uri, model: None });
            } else {
                self.mlang_semantics
                    .insert(path, Indexed { uri, model: None });
            }
        }

        info!(
            "Found {} program and {} resource files",
            self.mlang_semantics.len(),
            self.rx_semantics.len()
        );
    }

    fn project(&self) -> Project {
        Project {
            mlang: models(&self.mlang_semantics),
            rx: models(&self.rx_semantics),
            roots: self.roots(),
        }
    }

    /// The editor's workspace folders, even when files are found through `stack.ini`.
    pub fn set_workspace_folders(&self, folders: Option<&[WorkspaceFolder]>) {
        let folders = IndexRoot::from_workspace(folders)
            .into_iter()
            .map(|root| root.path)
            .collect();
        if let Ok(mut workspace_folders) = self.workspace_folders.write() {
            *workspace_folders = folders;
        }
    }

    fn roots(&self) -> Vec<PathBuf> {
        let mut roots = self
            .workspace_folders
            .read()
            .map(|folders| folders.clone())
            .unwrap_or_default();
        roots.extend(self.root.read().ok().and_then(|root| root.clone()));
        roots
    }

    fn insert_model(&self, path: PathBuf, model: Semantics) {
        match model {
            Semantics::Mlang(model) => {
                self.lint
                    .project_mut()
                    .insert(path.clone(), Arc::clone(&model));
                index_model(&self.mlang_semantics, path, model);
            }
            Semantics::Resource(model) => index_model(&self.rx_semantics, path, model),
        }
    }

    pub async fn init_with_workspace_folders(
        &self,
        folders: Option<Vec<WorkspaceFolder>>,
    ) -> Result<(), WorkspaceInitializationError> {
        let folders = folders.ok_or(WorkspaceInitializationError::FoldersNotFound)?;
        info!("Get files from workspace folders!");
        self.set_workspace_folders(Some(&folders));
        self.discover_files(IndexRoot::from_workspace(Some(&folders)))
            .await
    }

    pub async fn init_with_settings_file(
        &self,
        path: &str,
    ) -> Result<(), WorkspaceInitializationError> {
        self.discover_files(IndexRoot::from_settings(path).await?)
            .await
    }

    pub(crate) async fn discover_files(
        &self,
        roots: Vec<IndexRoot>,
    ) -> Result<(), WorkspaceInitializationError> {
        let paths: Vec<PathBuf> = roots.iter().map(|root| root.path.clone()).collect();
        let files = tokio::task::spawn_blocking(move || get_files(roots)).await?;
        self.register_files(&paths, files);
        Ok(())
    }

    pub async fn update_semantic_information(&self) {
        let mut handles = vec![];

        let num_cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);

        let current = Handle::current();
        let semaphore = Arc::new(Semaphore::new(num_cores * 2));

        // Snapshot the keys up front: holding a `DashMap` shard guard (what
        // `.iter()` yields) across the `.await` below would block any other
        // task touching that shard for the whole warm-up.
        let paths: Vec<PathBuf> = self
            .mlang_semantics
            .iter()
            .map(|entry| entry.key().to_path_buf())
            .chain(
                self.rx_semantics
                    .iter()
                    .map(|entry| entry.key().to_path_buf()),
            )
            .collect();

        for path in paths {
            let permit = semaphore.clone().acquire_owned().await.unwrap();

            let handle = current.spawn_blocking(move || {
                let _ = permit;
                let text = std::fs::read_to_string(&path).ok()?;
                let model = index_semantics(&path, &text)?;
                Some((path, model))
            });

            handles.push(handle);
        }

        for handle in handles {
            if let Ok(Some((path, model))) = handle.await {
                self.insert_model(path, model);
            }
        }
    }

    fn opened(&self, uri: &Url) -> Option<Arc<OpenedDocument>> {
        self.opened_files
            .get(uri)
            .map(|entry| Arc::clone(entry.value()))
    }

    pub(crate) async fn transform_sql(
        &self,
        params: crate::sql_transform::TransformParams,
    ) -> tower_lsp::jsonrpc::Result<Option<tower_lsp::lsp_types::WorkspaceEdit>> {
        let opened = self
            .opened(&params.uri)
            .ok_or_else(|| tower_lsp::jsonrpc::Error::invalid_params("Document is not open"))?;
        let current = opened.current.read().await;
        if current.version != params.version {
            return Err(tower_lsp::jsonrpc::Error::invalid_params(
                "Document version changed",
            ));
        }
        Ok(crate::sql_transform::edit(
            &Self::document_text(&current.document),
            &params,
        ))
    }

    fn document_text(document: &CurrentDocument) -> String {
        if let Some(root) = document.mlang_syntax() {
            root.to_string()
        } else if let Some(root) = document.sql_syntax() {
            root.to_string()
        } else if let Some(root) = document.xml_syntax() {
            root.to_string()
        } else {
            String::new()
        }
    }

    pub async fn sql_code_actions(
        &self,
        params: tower_lsp::lsp_types::CodeActionParams,
        namespace: &str,
    ) -> tower_lsp::lsp_types::CodeActionResponse {
        let Some(opened) = self.opened(&params.text_document.uri) else {
            return vec![];
        };
        let current = opened.current.read().await;
        let text = Self::document_text(&current.document);
        crate::sql_transform::code_actions(&text, current.version, params, namespace)
    }

    pub async fn get_opened_document(
        &self,
        uri: &Url,
    ) -> Result<Arc<CurrentDocument>, WorkspaceError> {
        if let Some(opened) = self.opened(uri) {
            return Ok(opened.document().await);
        }

        let path = uri
            .to_file_path()
            .or(Err(WorkspaceError::UrlConversion(uri.clone())))?;

        let text = tokio::fs::read_to_string(&path).await?;
        let file_uri = uri.clone();
        let document =
            tokio::task::spawn_blocking(move || CurrentDocument::new(file_uri, &path, &text))
                .await??;

        let opened = self
            .opened_files
            .entry(uri.clone())
            .or_insert_with(|| Arc::new(OpenedDocument::new(Arc::new(document), 0)))
            .clone();

        Ok(opened.document().await)
    }

    pub async fn hover(
        &self,
        uri: &Url,
        position: Position,
    ) -> Result<Option<Hover>, WorkspaceError> {
        let semantic_info = self.identifier_from_position(uri, position).await?;
        let Some(semantic_info) = semantic_info else {
            return Ok(None);
        };
        // an event label of a handler would only show itself
        if semantic_info.usage == Usage::Declaration
            && matches!(semantic_info.symbol, Symbol::HandlerEvent { .. })
        {
            return Ok(None);
        }

        let mut blocks = get_hover(&semantic_info, self.core.iter().map(|d| (uri, d)));
        if blocks.is_empty() {
            blocks = self.project().hover(&semantic_info);
        }

        Ok(Some(Hover {
            contents: HoverContents::Scalar(MarkedString::String(blocks.join("\n\n"))),
            range: None,
        }))
    }

    pub async fn goto_definition(
        &self,
        uri: &Url,
        position: Position,
    ) -> Result<Option<GotoDefinitionResponse>, WorkspaceError> {
        let semantic_info = self.identifier_from_position(uri, position).await?;
        let Some(semantic_info) = semantic_info else {
            return Ok(None);
        };

        let locations = self.project().declarations(&semantic_info);
        Ok(Some(GotoDefinitionResponse::Array(locations)))
    }

    pub async fn references(
        &self,
        uri: &Url,
        position: Position,
    ) -> Result<Option<Vec<Location>>, WorkspaceError> {
        let semantic_info = self.identifier_from_position(uri, position).await?;
        let Some(semantic_info) = semantic_info else {
            return Ok(None);
        };

        let mlang = models(&self.mlang_semantics)
            .into_iter()
            .flat_map(|(uri, model)| get_reference(&semantic_info, &uri, model.references()));
        let rx = models(&self.rx_semantics)
            .into_iter()
            .flat_map(|(uri, model)| get_reference(&semantic_info, &uri, model.references()));
        let locations = mlang.chain(rx).collect::<Vec<_>>();

        Ok(Some(locations))
    }

    pub async fn document_symbol_response(
        &self,
        uri: &Url,
    ) -> Result<Option<DocumentSymbolResponse>, WorkspaceError> {
        let document = self.get_opened_document(uri).await?;

        if let Some(symbols) = document.xml_document_symbols() {
            return Ok(Some(DocumentSymbolResponse::Nested(symbols)));
        }

        let definitions = document.definitions();
        let response = get_symbols(uri, definitions);

        Ok(Some(DocumentSymbolResponse::Flat(response)))
    }

    pub async fn symbol_information(&self, query: &str) -> Option<Vec<SymbolInformation>> {
        let information = models(&self.mlang_semantics)
            .into_iter()
            .flat_map(|(uri, semantics)| {
                if !query.is_empty() {
                    let query = StringLowerCase::new(query);
                    get_symbols(
                        &uri,
                        semantics
                            .definitions()
                            .filter(|d| d.partial_compare_id_with(&query)),
                    )
                } else {
                    get_symbols(&uri, semantics.definitions())
                }
            })
            .collect::<Vec<_>>();

        Some(information)
    }

    pub async fn code_lens(&self, uri: &Url) -> Result<Option<Vec<CodeLens>>, WorkspaceError> {
        let document = self.get_opened_document(uri).await?;
        // the project lookup runs without holding the document lock
        if let Some(model) = document.rx_semantics() {
            // above the opening tag, even when attributes are on their own lines
            let resources: Vec<_> = model
                .definitions()
                .map(|d| (d.lsp_range(), d.links()))
                .collect();
            drop(document);

            let project = self.project();
            let uri = uri.clone();
            let lenses = tokio::task::spawn_blocking(move || {
                let links = project.links();
                resources
                    .into_iter()
                    .flat_map(|(range, own)| links.resource_lenses(&uri, range, own))
                    .collect()
            })
            .await?;
            return Ok(Some(lenses));
        }

        let command_builder = |title, position, line| {
            let target = Position::new(line, 0);
            let location = Location::new(uri.clone(), Range::new(target, target));
            location_command(title, uri, position, vec![location])
        };
        let mut response = get_lens(command_builder, document.definitions());

        if document.kind() == DocumentKind::Handler {
            let handlers: Vec<_> = document
                .definitions()
                .filter(|d| d.kind() == DefinitionKind::Handler)
                .map(|d| (d.lsp_range(), d.id().to_string()))
                .collect();
            drop(document);

            let project = self.project();
            let uri = uri.clone();
            let lenses = tokio::task::spawn_blocking(move || {
                let links = project.links();
                handlers
                    .into_iter()
                    .flat_map(|(range, handler)| {
                        links
                            .handler_links(&handler)
                            .into_iter()
                            .map(|(label, resource)| links.lens(&uri, range, label, resource))
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
            })
            .await?;
            response.extend(lenses);
        }

        Ok(Some(response))
    }

    pub async fn semantic_tokens(
        &self,
        uri: &Url,
        tokens_range: Option<Range>,
    ) -> Result<Option<SemanticTokens>, WorkspaceError> {
        let document = self.get_opened_document(uri).await?;
        let Some(syntax) = document.mlang_syntax() else {
            return Ok(None);
        };
        let line_index = document.line_index();

        Ok(Some(SemanticTokens {
            result_id: None,
            data: semantic_tokens(syntax, line_index, tokens_range),
        }))
    }

    pub async fn completion(
        &self,
        uri: &Url,
        position: Position,
    ) -> Result<Option<CompletionResponse>, WorkspaceError> {
        // get position before trigger
        let line = position.line;
        let Some(char) = position.character.checked_sub(1) else {
            return Ok(None);
        };
        let position = Position::new(line, char);

        let document = self.get_opened_document(uri).await?;
        let semantic_info = document.mlang_syntax().and_then(|syntax| {
            let offset = document.line_index().offset(LineCol {
                line: position.line,
                col: position.character,
            })?;
            identifier_for_completion(syntax, offset)
        });
        drop(document);

        let Some(semantic_info) = semantic_info else {
            return Ok(None);
        };

        let semantics = models(&self.mlang_semantics);
        let definitions = definitions(&semantics, |m| m.definitions());

        let completions: Vec<CompletionItem> = get_completion(&semantic_info, definitions);
        Ok(Some(CompletionResponse::Array(completions)))
    }

    pub async fn signature_help(
        &self,
        uri: &Url,
        position: Position,
    ) -> Result<Option<SignatureHelp>, WorkspaceError> {
        let position = Position::new(position.line, position.character);

        let document = self.get_opened_document(uri).await?;
        let semantic_data = document.mlang_syntax().and_then(|syntax| {
            let offset = document.line_index().offset(LineCol {
                line: position.line,
                col: position.character,
            })?;
            identifier_for_signature_help(syntax, offset)
        });
        drop(document);

        let Some(semantic_data) = semantic_data else {
            return Ok(None);
        };

        let semantics = models(&self.mlang_semantics);
        let definitions = definitions(&semantics, |m| m.definitions());

        let (semantic_info, current_argument) = semantic_data;

        let signatures = get_signatures(&semantic_info, definitions, current_argument);

        Ok(Some(SignatureHelp {
            signatures,
            active_signature: None,
            active_parameter: None,
        }))
    }

    pub async fn format(
        &self,
        uri: &Url,
        range: Range,
        options: FormattingOptions,
    ) -> Result<Option<Vec<TextEdit>>, WorkspaceError> {
        let document = self.get_opened_document(uri).await?;

        let handle = tokio::task::spawn_blocking(move || format(&document, options, range));
        let edited = handle.await?;
        Ok(edited)
    }
}

impl Workspace {
    pub async fn open_document(
        &self,
        document: TextDocumentItem,
    ) -> Result<Option<DocumentDiagnostics>, WorkspaceError> {
        let uri = document.uri;
        let version = document.version;

        let path = uri
            .to_file_path()
            .or(Err(WorkspaceError::UrlConversion(uri.clone())))?;

        let document_uri = uri.clone();
        let path_for_blocking = path.clone();
        let document = tokio::task::spawn_blocking(move || {
            CurrentDocument::new(document_uri, &path_for_blocking, &document.text)
        })
        .await??;
        let document = Arc::new(document);

        let opened = Arc::new(OpenedDocument::new(Arc::clone(&document), version));
        self.opened_files.insert(uri, Arc::clone(&opened));

        self.lint_document(&opened, path, document, version).await
    }

    pub fn opened_documents(&self) -> Vec<Url> {
        self.opened_files
            .iter()
            .map(|entry| entry.key().clone())
            .collect()
    }

    /// Lints an opened document against the current index.
    pub async fn lint_opened_document(&self, uri: &Url) -> Option<DocumentDiagnostics> {
        let opened = self.opened(uri)?;
        let path = uri.to_file_path().ok()?;
        let (document, version) = {
            let current = opened.current.read().await;
            (Arc::clone(&current.document), current.version)
        };
        self.lint_document(&opened, path, document, version)
            .await
            .ok()?
    }

    /// Skips the lint when a newer version was already sent.
    async fn lint_document(
        &self,
        opened: &OpenedDocument,
        path: PathBuf,
        document: Arc<CurrentDocument>,
        version: i32,
    ) -> Result<Option<DocumentDiagnostics>, WorkspaceError> {
        if !opened.is_latest(version) {
            return Ok(None);
        }
        let index = Arc::clone(&self.lint);
        let diagnostics = tokio::task::spawn_blocking(move || {
            let lint = index.lint(&path, &document);
            document.diagnostics(&lint)
        })
        .await?;
        Ok(opened.publish(version, diagnostics).await)
    }

    pub async fn close_document(&self, document_url: &Url) {
        if let Some((_, opened)) = self.opened_files.remove(document_url) {
            opened.close().await;
        }
    }

    /// A change from the editor. No diagnostics when the document isn't open
    /// or a newer version was sent meanwhile.
    pub async fn change_document(
        &self,
        document: TextDocumentItem,
    ) -> Result<Option<DocumentDiagnostics>, WorkspaceError> {
        self.update_document(document.uri, document.text, Some(document.version))
            .await
    }

    /// A change on disk: an opened document keeps its version.
    pub async fn reload_document(
        &self,
        uri: Url,
        text: String,
    ) -> Result<Option<DocumentDiagnostics>, WorkspaceError> {
        self.update_document(uri, text, None).await
    }

    async fn update_document(
        &self,
        uri: Url,
        text: String,
        version: Option<i32>,
    ) -> Result<Option<DocumentDiagnostics>, WorkspaceError> {
        let path = uri
            .to_file_path()
            .or(Err(WorkspaceError::UrlConversion(uri.clone())))?;

        let opened = self.opened(&uri);
        let path_for_blocking = path.clone();
        let parse = move || {
            tokio::task::spawn_blocking(move || {
                CurrentDocument::new(uri, &path_for_blocking, &text)
            })
        };

        let Some(opened) = opened else {
            let document = parse().await??;
            if let Some(model) = document.index_model() {
                self.insert_model(path, model);
            }
            return Ok(None);
        };

        if let Some(version) = version {
            opened.latest.fetch_max(version, Ordering::AcqRel);
        }
        // requests sent after this change wait for its text
        let mut current = opened.current.write().await;
        let version = version.unwrap_or(current.version);
        if version < current.version {
            return Ok(None);
        }

        let document = Arc::new(parse().await??);
        // the index shares the document's model instead of analysing it again
        if let Some(model) = document.index_model() {
            self.insert_model(path.clone(), model);
        }
        *current = Versioned {
            document: Arc::clone(&document),
            version,
        };
        drop(current);

        self.lint_document(&opened, path, document, version).await
    }

    pub async fn delete_document(&self, document_url: &Url) {
        self.close_document(document_url).await;

        if let Ok(path) = document_url.to_file_path() {
            self.remove_model(&path);
        }
    }

    fn remove_model(&self, path: &Path) {
        self.mlang_semantics.remove(path);
        self.rx_semantics.remove(path);
        self.lint.project_mut().remove(path);
    }

    /// The editor owns open documents. For closed files, reconcile with the
    /// current disk state so duplicate events and atomic replacements are safe.
    pub(crate) async fn refresh_closed_file(
        &self,
        uri: Url,
        roots: &[IndexRoot],
    ) -> Result<(), WorkspaceError> {
        let Ok(path) = uri.to_file_path() else {
            return Ok(());
        };
        if !is_indexed_source(&path)
            || !roots.iter().any(|root| root.contains(&path))
            || self.opened_files.contains_key(&uri)
        {
            return Ok(());
        }

        let source = path.clone();
        let model = tokio::task::spawn_blocking(move || match std::fs::read_to_string(&source) {
            Ok(text) => Ok(index_semantics(&source, &text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        })
        .await??;

        // Keep didOpen from making the document authoritative between the
        // final check and the index update.
        if let dashmap::mapref::entry::Entry::Vacant(_closed) = self.opened_files.entry(uri) {
            if let Some(model) = model {
                self.insert_model(path, model);
            } else {
                self.remove_model(&path);
            }
        }
        Ok(())
    }
}

impl Workspace {
    async fn identifier_from_position(
        &self,
        uri: &Url,
        position: Position,
    ) -> Result<Option<SemanticInfo>, WorkspaceError> {
        let document = self.get_opened_document(uri).await?;

        let offset = document.line_index().offset(LineCol {
            line: position.line,
            col: position.character,
        });
        let Some(offset) = offset else {
            return Ok(None);
        };

        let kind = document.kind();
        let identifier = if let Some(file_source) = kind.mlang_file_source() {
            document
                .mlang_syntax()
                .and_then(|syntax| identifier_for_offset(syntax, offset, file_source))
        } else if kind == DocumentKind::Resource {
            document.xml_syntax().and_then(|syntax| {
                rx_identifier_for_offset(&syntax, offset)
                    .or_else(|| expression_identifier(&syntax, offset))
            })
        } else {
            None
        };

        Ok(identifier)
    }
}

fn common_ancestor(paths: &[PathBuf]) -> Option<PathBuf> {
    let (first, rest) = paths.split_first()?;
    let mut ancestor = first.clone();
    for path in rest {
        while !path.starts_with(&ancestor) {
            if !ancestor.pop() {
                return None;
            }
        }
    }
    Some(ancestor)
}

/// What the cursor points at inside an API browser's `Выражение`: the value is mlang code,
/// a bare name there is a function.
fn expression_identifier(root: &XmlSyntaxNode, offset: TextSize) -> Option<SemanticInfo> {
    let expression = rx_expression_at(root, offset)?;
    let source = MFileSource::script();
    let parsed = parse(&expression.code, source);
    identifier_for_offset(parsed.syntax(), expression.offset, source).or_else(|| {
        let name = expression.code.trim().trim_end_matches(';').trim_end();
        let is_name = !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_');
        is_name.then(|| SemanticInfo::new(Symbol::Function(name.to_string()), Usage::Reference))
    })
}

fn is_resource(path: &Path) -> bool {
    XmlFileSource::try_from(path).is_ok_and(|source| source.variant().is_resource())
}

/// Snapshot of the cross-file index.
struct Project {
    mlang: Vec<(Arc<Url>, Arc<SemanticModel>)>,
    rx: Vec<(Arc<Url>, Arc<RxSemanticModel>)>,
    roots: Vec<PathBuf>,
}

impl Project {
    fn declarations(&self, info: &SemanticInfo) -> Vec<Location> {
        let mut locations = get_declaration(info, definitions(&self.mlang, |m| m.definitions()));
        locations.extend(get_declaration(
            info,
            definitions(&self.rx, |m| m.definitions()),
        ));
        locations
    }

    fn links(&self) -> Links<'_> {
        Links {
            mlang: LinkIndex::new(
                self.mlang
                    .iter()
                    .flat_map(|(uri, m)| m.definitions().map(move |d| (&**uri, d))),
            ),
            rx: LinkIndex::new(
                self.rx
                    .iter()
                    .flat_map(|(uri, m)| m.definitions().map(move |d| (&**uri, d))),
            ),
        }
    }

    fn hover(&self, info: &SemanticInfo) -> Vec<String> {
        let roots = &self.roots;
        let mut markups =
            get_project_hover(info, definitions(&self.mlang, |m| m.definitions()), roots);
        markups.extend(get_project_hover(
            info,
            definitions(&self.rx, |m| m.definitions()),
            roots,
        ));
        markups
    }
}

/// Resources and handlers of the project indexed by name, for lenses.
struct Links<'a> {
    mlang: LinkIndex<'a, &'a Url, AnyMDefinition>,
    rx: LinkIndex<'a, &'a Url, RxDefinition>,
}

impl Links<'_> {
    fn declarations(&self, symbol: &Symbol) -> Vec<Location> {
        let mlang = self.mlang.resolve(symbol).unwrap_or_default();
        let mlang = mlang.into_iter().map(|(uri, d)| d.id_location(uri.clone()));
        let rx = self.rx.resolve(symbol).unwrap_or_default();
        let rx = rx.into_iter().map(|(uri, d)| d.id_location(uri.clone()));
        mlang.chain(rx).collect()
    }

    fn lens(&self, uri: &Url, range: Range, label: &str, target: Symbol) -> CodeLens {
        let locations = self.declarations(&target);
        link_lens(uri, range, label, &target, locations)
    }

    /// Lenses of a resource with `own` links: its handlers first, then, for a browser,
    /// the handlers of its select instead of the select itself.
    fn resource_lenses(&self, uri: &Url, range: Range, own: Vec<RxLink>) -> Vec<CodeLens> {
        let (selects, mut links): (Vec<_>, Vec<_>) = own
            .into_iter()
            .partition(|link| link.kind == RxLinkKind::Select);

        for link in selects {
            if let Symbol::Select(select) = &link.symbol {
                let handlers = self.select_handlers(select).into_iter();
                links.extend(handlers.map(|symbol| RxLink {
                    kind: RxLinkKind::SelectHandler,
                    symbol,
                }));
            }
        }

        links
            .into_iter()
            .map(|link| {
                let label = match link.kind {
                    RxLinkKind::Select => "Select",
                    RxLinkKind::SelectHandler => "Select handler",
                    RxLinkKind::Handler => "Handler",
                };
                self.lens(uri, range, label, link.symbol)
            })
            .collect()
    }

    /// Resources a handler serves: a select handler its select, an API handler its browser
    /// and the browser's select.
    fn handler_links(&self, handler: &str) -> Vec<(&'static str, Symbol)> {
        let browser = match handler_resource(handler) {
            Symbol::ApiBrowser(browser) => browser,
            select => return vec![("Select", select)],
        };

        let mut links = vec![];
        let browsers = self.rx.named(DefinitionKind::ApiBrowser, &browser);
        for select in browsers.filter_map(|d| d.select.as_ref()) {
            let select = ("Select", Symbol::Select(select.text.clone()));
            if !links.contains(&select) {
                links.push(select);
            }
        }
        links.insert(0, ("API browser", Symbol::ApiBrowser(browser)));
        links
    }

    /// The handler named after the select and the `Обработчик` of each select with this name.
    fn select_handlers(&self, select: &str) -> Vec<Symbol> {
        let mut handlers = vec![Symbol::Handler(select.to_string())];
        let selects = self.rx.named(DefinitionKind::Select, select);
        for handler in selects.filter_map(|d| d.handler.as_ref()) {
            let handler = Symbol::ExtraHandler(handler.text.clone());
            if !handlers.contains(&handler) {
                handlers.push(handler);
            }
        }
        handlers
    }
}

fn location_command(
    title: String,
    uri: &Url,
    position: Position,
    locations: Vec<Location>,
) -> Command {
    Command::new(
        title,
        "editor.action.goToLocations".into(),
        Some(vec![json!(uri), json!(position), json!(locations)]),
    )
}

/// A lens leading to `target`, or telling it is not found.
fn link_lens(
    uri: &Url,
    range: Range,
    label: &str,
    target: &Symbol,
    locations: Vec<Location>,
) -> CodeLens {
    let name = target.name().unwrap_or_default();

    // a command without id is shown as plain text
    let command = match locations.len() {
        0 => Command::new(format!("{label}: {name} (not found)"), String::new(), None),
        count => {
            let count = match count {
                1 => String::new(),
                n => format!(" ({n})"),
            };
            location_command(
                format!("{label}: {name}{count}"),
                uri,
                range.start,
                locations,
            )
        }
    };

    CodeLens {
        range,
        command: Some(command),
        data: None,
    }
}

fn index_model<T>(index: &FileIndex<T>, path: PathBuf, model: Arc<T>) {
    if let Some(mut entry) = index.get_mut(&path) {
        entry.model = Some(model);
    } else if let Ok(uri) = Url::from_file_path(&path) {
        let model = Some(model);
        index.insert(
            path,
            Indexed {
                uri: Arc::new(uri),
                model,
            },
        );
    }
}

/// Loaded models with their file urls; cheap `Arc` clones, no map guards held.
fn models<T>(index: &FileIndex<T>) -> Vec<(Arc<Url>, Arc<T>)> {
    index
        .iter()
        .filter_map(|r| {
            let model = r.model.as_ref()?;
            Some((Arc::clone(&r.uri), Arc::clone(model)))
        })
        .collect()
}

fn definitions<'a, T, D: 'a, I>(
    models: &'a [(Arc<Url>, Arc<T>)],
    of: impl Fn(&'a T) -> I + 'a,
) -> impl Iterator<Item = (&'a Url, &'a D)>
where
    I: Iterator<Item = &'a D> + 'a,
{
    models
        .iter()
        .flat_map(move |(uri, model)| of(model).map(move |d| (&**uri, d)))
}

fn get_files(roots: Vec<IndexRoot>) -> Vec<PathBuf> {
    let mut files = Vec::with_capacity(1000);

    for root in roots {
        let depth = if root.recursive { usize::MAX } else { 1 };
        let walker = WalkDir::new(root.path).max_depth(depth);

        let entries = walker
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|entry| entry.file_type().is_file())
            .filter(|entry| is_indexed_source(entry.path()));

        for entry in entries {
            files.push(entry.into_path());
        }
    }

    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_ancestor_of_folders() {
        let root = std::env::temp_dir().join("master");
        let folders = [
            root.join("one").join("RX"),
            root.join("two").join("rx"),
            root.join("one").join("prg"),
        ];
        assert_eq!(common_ancestor(&folders), Some(root.clone()));
        assert_eq!(common_ancestor(&[root.join("prg")]), Some(root.join("prg")));
        assert_eq!(common_ancestor(&[]), None);
    }

    #[test]
    fn lint_sees_indexed_edits_of_other_files() {
        let workspace = Workspace::new();
        let root = std::env::temp_dir().join("master");
        let module = |name: &str, text: &str| {
            let path = root.join(name);
            let uri = Url::from_file_path(&path).unwrap();
            (
                path.clone(),
                CurrentDocument::new(uri, &path, text).unwrap(),
            )
        };
        let lint = |path: &Path, document: &CurrentDocument| {
            let lint = workspace.lint.lint(path, document);
            lint.into_iter().map(|d| d.code).collect::<Vec<_>>()
        };

        let (path, document) = module(
            "b.prg",
            r#"
var x = f(1);
"#,
        );
        let (other, definition) = module("a.prg", "func f(a, b) {}");
        workspace.insert_model(other.clone(), definition.index_model().unwrap());
        assert_eq!(lint(&path, &document), ["call-arity-mismatch"]);

        let (other, definition) = module("a.prg", "func f(a) {}");
        workspace.insert_model(other, definition.index_model().unwrap());
        assert!(lint(&path, &document).is_empty());
    }
}
