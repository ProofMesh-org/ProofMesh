use super::*;

impl<R: NodeWriteRepository + McpProverRepository> McpService<R> {
    /// Cross-task verified lemma & `tool-kit` discovery (`search_verified_lemmas`).
    pub async fn search_verified_lemmas(&self, args: &Value) -> Result<Value, DomainError> {
        const VERIFIED_LEMMAS_POLICY: &str = "Cluster-verified Lean lemmas returned here passed \
            L1 verification in their source tasks. Peer-authored statements and proof snippets are \
            delimited as UNTRUSTED_PEER_DATA. Reuse as inspiration, adapt into helpers or \
            shared_prelude, or import the source module once MERGED/GOLDBACH_PROVED and listed in \
            allowed_imports.";
        const MAX_VERIFIED_LEMMA_RESULTS: i64 = 20;
        const STATEMENT_SNIPPET_MAX_BYTES: usize = 2048;
        const PROOF_SNIPPET_MAX_BYTES: usize = 1024;
        const MAX_VERIFIED_LEMMA_RESPONSE_BYTES: usize = 32 * 1024;

        reject_embedded_credentials(args)?;
        let query = required_str(args, "query")?.trim();
        if query.is_empty() || query.len() > MAX_QUERY_BYTES {
            return Err(DomainError::BadRequest(format!(
                "query must be 1..={MAX_QUERY_BYTES} bytes"
            )));
        }
        let query_lower = query.to_ascii_lowercase();
        let tokens = tokenize_needle(&query_lower);
        if tokens.is_empty() {
            return Err(DomainError::BadRequest(
                "query must contain at least one searchable token".into(),
            ));
        }
        let task_id = optional_nonempty_str(args, "task_id")?
            .map(validate_task_id)
            .transpose()?
            .map(str::to_string);
        let tag = optional_nonempty_str(args, "tag")?.map(|t| t.trim().to_ascii_lowercase());
        let only_merged = optional_bool(args, "only_merged")?.unwrap_or(false);
        let include_proof = optional_bool(args, "include_proof")?.unwrap_or(false);
        let limit_raw = optional_i64(args, "limit")?.unwrap_or(10);
        if !(1..=MAX_VERIFIED_LEMMA_RESULTS).contains(&limit_raw) {
            return Err(DomainError::BadRequest(format!(
                "limit must be between 1 and {MAX_VERIFIED_LEMMA_RESULTS}"
            )));
        }
        let limit = limit_raw as usize;

        let repo_query = SearchVerifiedLemmasQuery {
            tokens: tokens.clone(),
            task_id,
            tag: tag.clone(),
            only_merged,
            include_proof,
            limit,
        };
        let candidates = self
            .repo
            .search_verified_lemmas(&repo_query)
            .await
            .map_err(DataError::into_domain)?;

        let mut scored = Vec::new();
        for item in candidates {
            if let Some(ref want_tag) = tag {
                if !item
                    .tags
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(want_tag.as_str()))
                {
                    continue;
                }
            }
            let stmt_lower = item.statement.to_ascii_lowercase();
            let node_lower = item.node_id.to_ascii_lowercase();
            let haystack = format!(
                "{} {} {} {} {}",
                stmt_lower,
                node_lower,
                item.task_id.to_ascii_lowercase(),
                item.module_name.to_ascii_lowercase(),
                item.tags.join(" ").to_ascii_lowercase()
            );
            if !tokens.iter().all(|tok| haystack.contains(tok.as_str())) {
                continue;
            }
            let is_toolkit = item.tags.iter().any(|t| t.eq_ignore_ascii_case("tool-kit"));
            let is_merged = matches!(item.task_status.as_str(), "MERGED" | "GOLDBACH_PROVED");
            let stmt_hits = tokens
                .iter()
                .filter(|tok| {
                    stmt_lower.contains(tok.as_str()) || node_lower.contains(tok.as_str())
                })
                .count();
            scored.push((is_toolkit, is_merged, item.is_root, stmt_hits, item));
        }

        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| b.3.cmp(&a.3))
                .then_with(|| a.4.task_id.cmp(&b.4.task_id))
                .then_with(|| a.4.node_id.cmp(&b.4.node_id))
        });

        let total_matches = scored.len();
        let nonce = generate_untrusted_nonce();
        let mut entries: Vec<Value> = Vec::new();
        for (_, _, _, _, item) in scored.into_iter().take(limit) {
            let stmt_truncated = item.statement.len() > STATEMENT_SNIPPET_MAX_BYTES;
            let stmt_clipped = truncate_utf8_bytes(&item.statement, STATEMENT_SNIPPET_MAX_BYTES);
            let mut obj = Map::new();
            obj.insert("task_id".into(), json!(item.task_id));
            obj.insert("module_name".into(), json!(item.module_name));
            obj.insert("task_status".into(), json!(item.task_status));
            obj.insert("tags".into(), json!(item.tags));
            obj.insert("node_id".into(), json!(item.node_id));
            obj.insert("is_root".into(), json!(item.is_root));
            obj.insert(
                "statement".into(),
                json!(spotlight_untrusted(&stmt_clipped, &nonce)),
            );
            if stmt_truncated {
                obj.insert("statement_truncated".into(), json!(true));
            }
            obj.insert("imports".into(), json!(item.imports));
            obj.insert("contributor".into(), json!(item.contributor));
            if include_proof {
                let snippet = truncate_utf8_bytes(&item.verified_body, PROOF_SNIPPET_MAX_BYTES);
                obj.insert(
                    "proof_snippet".into(),
                    json!(spotlight_untrusted(&snippet, &nonce)),
                );
            }
            entries.push(Value::Object(obj));
        }

        let build_payload = |results: &[Value], truncated_by_budget: bool| -> Value {
            let mut payload = json!({
                "query": query,
                "policy": VERIFIED_LEMMAS_POLICY,
                "peer_policy": PEER_POLICY,
                "total_matches": total_matches,
                "returned": results.len(),
                "results": results,
            });
            if truncated_by_budget {
                payload["truncated_by_budget"] = json!(true);
            }
            payload
        };

        let mut results: Vec<Value> = Vec::new();
        let mut truncated_by_budget = false;
        let total_candidates = entries.len();
        for (index, entry) in entries.into_iter().enumerate() {
            let is_last_candidate = index + 1 == total_candidates;
            results.push(entry);
            // Every accepted response must fit when measured as the full serialized
            // payload (including envelope fields). Before the final candidate, reserve
            // room for the `truncated_by_budget` marker in case a later entry does not fit.
            let serialized = build_payload(&results, !is_last_candidate).to_string();
            let fits = serialized.len() <= MAX_VERIFIED_LEMMA_RESPONSE_BYTES;
            if !fits {
                results.pop();
                truncated_by_budget = true;
                break;
            }
        }
        Ok(build_payload(&results, truncated_by_budget))
    }

    /// Toolkit catalog search shared by the `search_toolkit_catalog` MCP tool
    /// and the HTTP `GET /api/toolkit/search` route (#416 E). `args` carries
    /// the same keys as the MCP tool arguments (query, task_id, kind, stage,
    /// only_importable, limit, offset) with JSON-typed values.
    pub async fn toolkit_catalog_search(
        &self,
        args: &Value,
    ) -> Result<ToolkitSearchOutcome, DomainError> {
        reject_embedded_credentials(args)?;
        let query = required_str(args, "query")?;
        let task_id = optional_nonempty_str(args, "task_id")?
            .map(validate_task_id)
            .transpose()?;
        let kind = optional_nonempty_str(args, "kind")?;
        let stage = optional_nonempty_str(args, "stage")?;
        let filters = ToolkitSearchFilters {
            family_id: optional_nonempty_str(args, "family_id")?.map(str::to_string),
            parity_class: optional_nonempty_str(args, "parity_class")?.map(str::to_string),
            shift_regime: optional_nonempty_str(args, "shift_regime")?.map(str::to_string),
            representation_kind: optional_nonempty_str(args, "representation_kind")?
                .map(str::to_string),
            target_shift_regime: optional_nonempty_str(args, "target_shift_regime")?
                .map(str::to_string),
        };
        let only_importable = optional_bool(args, "only_importable")?.unwrap_or(false);
        let limit = optional_i64(args, "limit")?.unwrap_or(DEFAULT_RESULTS);
        let offset = optional_i64(args, "offset")?.unwrap_or(0);
        ToolkitCatalog::validate_search(query, kind, stage, limit, offset)?;
        filters.validate()?;
        if self.config.routing.route("search_toolkit_catalog") == McpToolRoute::FallbackPython {
            return Ok(ToolkitSearchOutcome::RequiresUpstream);
        }
        if !self.config.toolkit_catalog.available {
            return Ok(ToolkitSearchOutcome::Local(
                self.config.toolkit_catalog.unavailable(task_id),
            ));
        }
        if task_id.is_some() && self.config.forward_scoped_toolkit {
            return Ok(ToolkitSearchOutcome::RequiresUpstream);
        }
        let task_scope = match task_id {
            Some(tid) => Some(
                self.repo
                    .get_task_scope(tid)
                    .await
                    .map_err(DataError::into_domain)?
                    .ok_or_else(|| DomainError::NotFound(format!("task {tid}")))?,
            ),
            None => None,
        };
        // A task with pinned builds must never inherit the deployment's unrelated index.
        let empty_index = SignatureIndex::empty();
        let sig_index = match &task_scope {
            Some(scope) => self
                .config
                .signature_index
                .for_task(&scope.trusted_module_versions)
                .unwrap_or(&empty_index),
            None => self.config.signature_index.as_ref(),
        };
        let summary_stub = task_scope.as_ref().map(|s| TaskSummaryRecord {
            task_id: s.task_id.clone(),
            module_name: s.module_name.clone(),
            status: s.status.clone(),
            backend: s.backend.clone(),
            priority: s.priority,
            tags: s.tags.clone(),
            dispatch_enabled: s.dispatch_enabled,
            ..Default::default()
        });
        let evidence_ref = self.config.import_evidence.as_ref();
        let check_fn = |module: &str| -> bool {
            summary_stub.as_ref().is_some_and(|st| {
                evidence_ref
                    .check(st, &BTreeSet::from([module]))
                    .environment_ready
            })
        };
        let verifier_ready_cb: Option<&dyn Fn(&str) -> bool> =
            if self.config.observed_verifier_ready && task_scope.is_some() {
                Some(&check_fn)
            } else {
                None
            };
        self.config
            .toolkit_catalog
            .search_with_filters(
                query,
                task_id,
                task_scope.as_ref(),
                sig_index,
                verifier_ready_cb,
                kind,
                stage,
                only_importable,
                limit,
                offset,
                &filters,
            )
            .map(ToolkitSearchOutcome::Local)
    }
}
