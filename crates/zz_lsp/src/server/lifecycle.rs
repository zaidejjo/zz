use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;

use super::Backend;
use crate::project_check::{background_project_check, edit_rx};

pub(crate) async fn handle_initialize(
    backend: &Backend,
    params: InitializeParams,
) -> Result<InitializeResult> {
    log::info!("zz-lsp initializing");
    // File-creating edits need explicit client support: advertise
    // move-to-file only when it will apply.
    let create_supported = params
        .capabilities
        .workspace
        .as_ref()
        .and_then(|w| w.workspace_edit.as_ref())
        .is_some_and(|edit| {
            edit.document_changes == Some(true)
                && edit
                    .resource_operations
                    .as_ref()
                    .is_some_and(|ops| ops.contains(&ResourceOperationKind::Create))
        });
    backend
        .state
        .create_supported
        .store(create_supported, std::sync::atomic::Ordering::SeqCst);
    if let Some(folders) = &params.workspace_folders {
        if let Some(folder) = folders.first() {
            if let Ok(path) = folder.uri.to_file_path() {
                log::info!("workspace root: {}", path.display());
                backend.state.set_root(path);
            }
        }
    } else if let Some(uri) = &params.root_uri {
        if let Ok(path) = uri.to_file_path() {
            log::info!("workspace root: {}", path.display());
            backend.state.set_root(path);
        }
    }

    backend
        .client
        .log_message(MessageType::INFO, "zz-lsp initialized")
        .await;

    backend.state.scan_workspace_async();

    // Start the background / continuous project check: after the server
    // has been idle (no user edits) for BACKGROUND_IDLE_MS, it walks the
    // project root and checks every `.zz` file — including never-opened
    // ones — publishing diagnostics to the Problems panel as they
    // complete. Yields on edits; never mutates the global seed.
    let state = backend.state.clone();
    let client = backend.client.clone();
    let root = match backend.state.root.read() {
        Ok(r) => r.clone().unwrap_or_default(),
        Err(_) => std::path::PathBuf::new(),
    };
    let rx = edit_rx();
    if !root.as_os_str().is_empty() {
        tokio::spawn(background_project_check(state, client, root, rx));
    }

    Ok(InitializeResult {
        capabilities: ServerCapabilities {
            text_document_sync: Some(TextDocumentSyncCapability::Options(
                TextDocumentSyncOptions {
                    open_close: Some(true),
                    change: Some(TextDocumentSyncKind::FULL),
                    save: Some(TextDocumentSyncSaveOptions::Supported(true)),
                    ..Default::default()
                },
            )),
            hover_provider: Some(HoverProviderCapability::Simple(true)),
            definition_provider: Some(OneOf::Left(true)),
            code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
            document_symbol_provider: Some(OneOf::Left(true)),
            workspace_symbol_provider: Some(OneOf::Left(true)),
            rename_provider: Some(OneOf::Right(RenameOptions {
                prepare_provider: Some(true),
                work_done_progress_options: WorkDoneProgressOptions::default(),
            })),
            references_provider: Some(OneOf::Left(true)),
            document_highlight_provider: Some(OneOf::Left(true)),
            code_lens_provider: Some(CodeLensOptions {
                resolve_provider: Some(false),
            }),
            execute_command_provider: Some(ExecuteCommandOptions {
                commands: vec![
                    crate::test_lens::RUN_TEST_COMMAND.to_string(),
                    crate::project_check::CHECK_PROJECT_COMMAND.to_string(),
                ],
                work_done_progress_options: WorkDoneProgressOptions::default(),
            }),
            completion_provider: Some(CompletionOptions {
                resolve_provider: Some(true),
                // `.` covers members; `(` selective imports + calls;
                // `{` struct literals; `:` annotations. Editors that
                // auto-request on keystrokes get everything regardless;
                // these exist for clients (Neovim autotrigger) that only
                // fire on trigger characters.
                trigger_characters: Some(vec![
                    ".".to_string(),
                    "(".to_string(),
                    "{".to_string(),
                    ":".to_string(),
                ]),
                ..Default::default()
            }),
            signature_help_provider: Some(SignatureHelpOptions {
                trigger_characters: Some(vec!["(".to_string(), ",".to_string()]),
                retrigger_characters: None,
                work_done_progress_options: WorkDoneProgressOptions::default(),
            }),
            document_formatting_provider: Some(OneOf::Left(true)),
            inlay_hint_provider: Some(OneOf::Left(true)),
            folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
            semantic_tokens_provider: Some(
                SemanticTokensServerCapabilities::SemanticTokensOptions(SemanticTokensOptions {
                    legend: SemanticTokensLegend {
                        token_types: crate::semantic_tokens::token_type_legend(),
                        token_modifiers: vec![],
                    },
                    range: Some(true),
                    full: Some(SemanticTokensFullOptions::Bool(true)),
                    ..Default::default()
                }),
            ),
            ..Default::default()
        },
        server_info: Some(ServerInfo {
            name: "zz-lsp".to_string(),
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
        }),
    })
}

pub(crate) async fn handle_initialized(backend: &Backend, _: InitializedParams) {
    crate::watch::register_watches(&backend.client).await;
    backend
        .client
        .log_message(MessageType::INFO, "zz-lsp ready")
        .await;
}

pub(crate) async fn handle_did_change_workspace_folders(
    backend: &Backend,
    params: DidChangeWorkspaceFoldersParams,
) {
    let _ = params;
    backend
        .state
        .workspace_scanned
        .store(false, std::sync::atomic::Ordering::SeqCst);
    backend.state.scan_workspace_async();
    backend
        .client
        .log_message(
            MessageType::INFO,
            "workspace folders changed, rescan complete",
        )
        .await;
}
