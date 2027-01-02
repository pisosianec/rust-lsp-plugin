//! The MCP router derives its wire names from the handler identifiers.
//! Keep one reversible mapping for the request boundary and operation errors.

use super::ToolSemantics;

macro_rules! tools {
    ($($variant:ident => $handler:ident),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(super) enum ToolId { $($variant),+ }

        impl ToolId {
            #[cfg(test)]
            pub(super) const ALL: &[Self] = &[$(Self::$variant),+];

            pub(super) fn parse(name: &str) -> Option<Self> {
                match name {
                    $(stringify!($handler) => Some(Self::$variant),)+
                    _ => None,
                }
            }

            pub(super) const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => stringify!($handler),)+
                }
            }
        }
    };
}

tools! {
    WarmWorkspace => warm_workspace,
    AnalyzerMetrics => analyzer_metrics,
    Pressure => pressure,
    AnalyzerStatus => analyzer_status,
    OpenDocument => open_document,
    ChangeDocument => change_document,
    ReplaceDocument => replace_document,
    CloseDocument => close_document,
    RenameSymbol => rename_symbol,
    ReloadWorkspace => reload_workspace,
    RebuildProcMacros => rebuild_proc_macros,
    Hover => hover,
    Definitions => definitions,
    TypeDefinitions => type_definitions,
    Batch => batch,
    WorkspaceSymbols => workspace_symbols,
    ViewSyntaxTree => view_syntax_tree,
    Implementations => implementations,
    DocumentSymbols => document_symbols,
    ReadSymbol => read_symbol,
    CallHierarchy => call_hierarchy,
    ExpandMacro => expand_macro,
    RelatedTests => related_tests,
    ViewCrateGraph => view_crate_graph,
    ViewHir => view_hir,
    ViewMir => view_mir,
    References => references,
    Diagnostics => diagnostics,
    CodeActions => code_actions,
    ResolveCodeAction => resolve_code_action,
    Ssr => ssr,
}

impl ToolId {
    pub(super) fn semantics(self) -> ToolSemantics {
        match self {
            Self::OpenDocument | Self::ChangeDocument | Self::ReplaceDocument => {
                ToolSemantics::Mutating {
                    destructive: false,
                    idempotent: false,
                }
            }
            Self::ReloadWorkspace
            | Self::RebuildProcMacros
            | Self::CloseDocument
            | Self::Pressure => ToolSemantics::Mutating {
                destructive: false,
                idempotent: true,
            },
            _ => ToolSemantics::ReadOnly,
        }
    }

    pub(super) fn edits_document(self) -> bool {
        matches!(
            self,
            Self::OpenDocument | Self::ChangeDocument | Self::ReplaceDocument | Self::CloseDocument
        )
    }

    pub(super) fn response_budget(self) -> usize {
        match self {
            Self::Batch => 384 * 1024,
            _ => super::query::RESPONSE_BUDGET,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_ids_match_the_registered_handlers() {
        let routes = super::super::RustAnalyzerMcpServer::routes();
        assert_eq!(routes.map.len(), ToolId::ALL.len());
        for &id in ToolId::ALL {
            assert_eq!(ToolId::parse(id.name()), Some(id));
            assert!(routes.map.contains_key(id.name()), "{id:?}");
        }
        assert_eq!(ToolId::parse("batch_item"), None);
    }
}
