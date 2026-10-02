//! Request engine application execution and tool dispatching.

use crate::mcp_compat::CallToolResult;
use crate::request_engine::binding::BindingResolver;
use crate::request_engine::catalog::{DecodedTool, ToolCatalog};
use crate::request_engine::runtime_factory::{RequestRuntime, RuntimeFactory};
use crate::request_engine::semantic::{
    DefaultSemanticRuntime, NoopSemanticRuntime, SemanticMode, SemanticReadiness, SemanticRuntime,
};
use crate::request_engine::types::{
    RequestContext, RequestFailure, RequestReadiness, ToolReply, ToolRequest,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

pub struct RequestEngine {
    pub catalog: ToolCatalog,
    pub bindings: BindingResolver,
    pub runtimes: Arc<RuntimeFactory>,
    pub semantic_runtime: Arc<dyn SemanticRuntime>,
    pub service_url: RwLock<Option<String>>,
    #[cfg(test)]
    pub(crate) dispatch_barrier: RwLock<Option<DispatchBarrier>>,
}

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct DispatchBarrier {
    pub mode: SemanticMode,
    pub reached: Arc<tokio::sync::Barrier>,
    pub release: Arc<tokio::sync::Barrier>,
}

impl RequestEngine {
    pub fn new(bindings: BindingResolver, runtimes: Arc<RuntimeFactory>) -> Self {
        let semantic_runtime = Arc::new(DefaultSemanticRuntime::from_registry_paths(
            runtimes.registry_paths().clone(),
        ));
        Self::with_semantic_runtime(bindings, runtimes, semantic_runtime)
    }

    pub fn with_semantic_runtime(
        bindings: BindingResolver,
        runtimes: Arc<RuntimeFactory>,
        semantic_runtime: Arc<dyn SemanticRuntime>,
    ) -> Self {
        runtimes.set_semantic_runtime(Arc::clone(&semantic_runtime));
        Self {
            catalog: ToolCatalog::new(),
            bindings,
            runtimes,
            semantic_runtime,
            service_url: RwLock::new(None),
            #[cfg(test)]
            dispatch_barrier: RwLock::new(None),
        }
    }

    pub fn with_noop_semantics(bindings: BindingResolver, runtimes: Arc<RuntimeFactory>) -> Self {
        Self::with_semantic_runtime(bindings, runtimes, Arc::new(NoopSemanticRuntime))
    }

    pub fn set_service_url(&self, url: String) {
        if let Ok(mut guard) = self.service_url.write() {
            *guard = Some(url);
        }
    }

    pub fn service_url(&self) -> Option<String> {
        self.service_url.read().ok().and_then(|g| g.clone())
    }

    pub fn semantic_runtime(&self) -> &Arc<dyn SemanticRuntime> {
        &self.semantic_runtime
    }

    #[cfg(test)]
    pub(crate) fn set_dispatch_barrier(
        &self,
        mode: SemanticMode,
        reached: Arc<tokio::sync::Barrier>,
        release: Arc<tokio::sync::Barrier>,
    ) {
        *self.dispatch_barrier.write().unwrap() = Some(DispatchBarrier {
            mode,
            reached,
            release,
        });
    }

    pub async fn execute(
        &self,
        request: ToolRequest,
        context: RequestContext,
    ) -> Result<ToolReply, RequestFailure> {
        // Step 1: Cooperative cancellation check
        context.check_cancelled()?;

        // Step 2: Typed decoding (fails fast before I/O on malformed/unknown args)
        let raw_arguments = request.arguments.clone();
        let decoded = ToolCatalog::decode(&request.name, request.arguments)?;

        // Special check: dashboard requires service URL or foreground
        if let DecodedTool::ManageWorkspace(ref p) = decoded {
            if p.operation == "dashboard" {
                if let Some(url) = self.service_url() {
                    let readiness = RequestReadiness::ready(request.semantics);
                    return Ok(ToolReply::from_result(
                        "manage_workspace",
                        None,
                        serde_json::json!({ "url": url }),
                        readiness,
                    ));
                }
                return Err(RequestFailure::foreground_required(
                    "Interactive dashboard requires foreground mode. Run with --foreground flag.",
                ));
            }
        }

        // Step 3: Workspace binding resolution
        let binding = match self.bindings.resolve(
            request.workspace,
            decoded.workspace().map(PathBuf::from),
            decoded.is_unbound(),
        ) {
            Ok(b) => b,
            Err(e) => {
                if let Some(handler) = self.runtimes.template_handler() {
                    let snapshot = handler.require_primary_workspace_binding().ok();
                    let metadata = serde_json::Value::Object(raw_arguments.clone());
                    let file_paths = raw_arguments
                        .get("file_path")
                        .or_else(|| raw_arguments.get("context_file"))
                        .and_then(|v| v.as_str())
                        .map(|s| vec![s.to_string()])
                        .unwrap_or_default();
                    handler.record_tool_failure(
                        &request.name,
                        std::time::Duration::from_millis(0),
                        snapshot.as_ref(),
                        metadata,
                        file_paths,
                        None,
                        &e.message,
                    );
                }
                return Err(e);
            }
        };

        // Step 4: Runtime acquisition
        let runtime = self.runtimes.acquire(binding.as_ref(), &context).await?;

        // Step 5: Semantic readiness check
        let semantic_req = decoded.semantic_requirement();
        let semantic_readiness = match binding.as_ref() {
            Some(b) if !semantic_req.is_none() => {
                let store = runtime
                    .handler()
                    .checkout_store_for_workspace(&b.workspace_id, &b.root)
                    .await
                    .map_err(|error| RequestFailure::internal(error.to_string()))?;
                let snapshot = store.current();
                let lang_configs = crate::search::language_config::LanguageConfigs::load_embedded();
                let readiness = self
                    .semantic_runtime
                    .ensure_ready(
                        b,
                        Some(snapshot.as_ref()),
                        &lang_configs,
                        semantic_req,
                        request.semantics,
                        context.deadline,
                        &context.cancellation,
                    )
                    .await;
                let needs_embeddings = match &readiness {
                    Ok(SemanticReadiness::Degraded { reason, .. }) => {
                        matches!(
                            reason.as_str(),
                            "VECTORS_MISSING" | "VECTORS_PARTIAL" | "VECTORS_INCOMPATIBLE"
                        )
                    }
                    Err(error) if error.code == "SEMANTICS_NOT_READY" => matches!(
                        error
                            .details
                            .get("coverage")
                            .and_then(|value| value.as_str()),
                        Some("missing" | "partial" | "incompatible")
                    ),
                    _ => false,
                };
                if semantic_req.requires_symbols()
                    && request.semantics != SemanticMode::Off
                    && needs_embeddings
                {
                    crate::tools::workspace::indexing::embeddings::spawn_workspace_embedding(
                        runtime.handler(),
                        b.workspace_id.clone(),
                    )
                    .await;
                }
                readiness?
            }
            _ => SemanticReadiness::Disabled,
        };

        #[cfg(test)]
        if let Some(barrier) = { self.dispatch_barrier.read().unwrap().clone() } {
            if barrier.mode == request.semantics {
                tokio::time::timeout(std::time::Duration::from_secs(5), barrier.reached.wait())
                    .await
                    .expect("dispatch barrier was not reached");
                tokio::time::timeout(std::time::Duration::from_secs(5), barrier.release.wait())
                    .await
                    .expect("dispatch barrier was not released");
            }
        }

        // Step 6: Dispatch tool execution
        let result = self
            .dispatch(decoded, &runtime, &context, request.semantics)
            .await?;

        // Step 7: Envelope construction and normalization
        let readiness = semantic_readiness.to_request_readiness(request.semantics);
        let workspace_id = binding.map(|b| b.workspace_id);
        let value = serde_json::to_value(&result)
            .map_err(|e| RequestFailure::internal(format!("Failed to serialize result: {e}")))?;

        Ok(ToolReply::from_result(
            request.name,
            workspace_id,
            value,
            readiness,
        ))
    }

    async fn dispatch(
        &self,
        decoded: DecodedTool,
        runtime: &RequestRuntime,
        context: &RequestContext,
        semantics_mode: SemanticMode,
    ) -> Result<CallToolResult, RequestFailure> {
        let cancelled = Arc::new(AtomicBool::new(context.cancellation.is_cancelled()));
        let c_clone = Arc::clone(&cancelled);
        let token = context.cancellation.clone();
        let _cancellation_task =
            tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                token.cancelled().await;
                c_clone.store(true, Ordering::Release);
            }));
        let budget = julie_core::embeddings_contract::EmbeddingRequestBudget::new(
            context.to_std_deadline(),
            Arc::clone(&cancelled),
        );

        let handler = runtime.handler();
        let tool_name = decoded.name();

        let core_mode = match semantics_mode {
            SemanticMode::Auto => julie_core::embeddings_contract::SemanticMode::Auto,
            SemanticMode::Off => julie_core::embeddings_contract::SemanticMode::Off,
            SemanticMode::Required => julie_core::embeddings_contract::SemanticMode::Required,
        };

        let result = match decoded {
            DecodedTool::BlastRadius(p) => handler.execute_blast_radius(p).await,
            DecodedTool::CallPath(p) => handler.execute_call_path(p).await,
            DecodedTool::DeepDive(mut p) => {
                p.semantics = Some(core_mode);
                handler.execute_deep_dive(p).await
            }
            DecodedTool::EditFile(p) => {
                handler
                    .execute_edit_file_with_context(
                        p,
                        context.to_std_deadline(),
                        &context.cancellation,
                    )
                    .await
            }
            DecodedTool::FastRefs(mut p) => {
                p.semantics = Some(core_mode);
                handler.execute_fast_refs_with_budget(p, budget).await
            }
            DecodedTool::FastSearch(mut p) => {
                p.search.semantics = Some(core_mode);
                handler.execute_fast_search_with_budget(p, budget).await
            }
            DecodedTool::GetContext(mut p) => {
                p.semantics = Some(core_mode);
                handler.execute_get_context_with_budget(p, budget).await
            }
            DecodedTool::GetSymbols(p) => handler.execute_get_symbols(p).await,
            DecodedTool::ManageWorkspace(p) => handler.execute_manage_workspace(p).await,
            DecodedTool::Patterns(p) => handler.execute_patterns(p).await,
        };

        result.map_err(|e| {
            if let Some(failure) = e.downcast_ref::<RequestFailure>() {
                failure.clone()
            } else if crate::tools::navigation::resolution::workspace_resolution_failure_kind(&e)
                .is_some()
            {
                RequestFailure::invalid_arguments(format!("{tool_name} failed: {e}"))
            } else if context.cancellation.is_cancelled()
                || e.to_string().to_lowercase().contains("cancelled")
            {
                RequestFailure::cancelled(e.to_string())
            } else if tokio::time::Instant::now() >= context.deadline
                || e.to_string().to_lowercase().contains("deadline exceeded")
                || e.to_string().to_lowercase().contains("timed out")
            {
                RequestFailure::deadline_exceeded(e.to_string())
            } else if e.to_string().contains("SEMANTICS_NOT_READY")
                || e.to_string().to_lowercase().contains("semantics not ready")
                || e.to_string()
                    .to_lowercase()
                    .contains("refusing file embedding: no ready embedding generation exists")
            {
                RequestFailure::semantics_not_ready(e.to_string(), serde_json::json!({}))
            } else {
                RequestFailure::new("TOOL_ERROR", e.to_string(), false, serde_json::json!({}))
            }
        })
    }
}
