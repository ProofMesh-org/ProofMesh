impl MultiMergeService {
    pub async fn settle_task(
        &self,
        task_id: &str,
        signed: SignedMultiMergeReceipt,
    ) -> Result<MultiMergeSettleResponse, DomainError> {
        let receipt = verify_multi_merge_receipt(
            &signed,
            &self.config.receipt_key,
            &self.config.fallback_receipt_keys,
        )?;
        if receipt.task_id != task_id {
            return Err(DomainError::BadRequest(format!(
                "multi-merge receipt task_id {:?} does not match path {:?}",
                receipt.task_id, task_id
            )));
        }

        let snap = self
            .repo
            .load_multi_merge_topology(task_id)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound(format!("task {task_id} not found")))?;

        if snap.merge_mode != MERGE_MODE_MULTI_FILE {
            return Err(DomainError::Conflict(format!(
                "task {task_id} is in merge_mode {:?}, not multi_file",
                snap.merge_mode
            )));
        }
        if !matches!(snap.status.as_str(), "ACTIVE" | "MERGED") {
            return Ok(MultiMergeSettleResponse {
                ok: true,
                applied: false,
                task_id: task_id.to_owned(),
                merge_version: snap.header.merge_version,
                status: snap.status,
                manifest_sha256: receipt.manifest_sha256,
            });
        }
        if snap.header.merge_version != receipt.merge_version {
            return Err(DomainError::Conflict(format!(
                "stale multi-merge receipt: task merge_version is {}, receipt has {}",
                snap.header.merge_version, receipt.merge_version
            )));
        }
        if snap.header.module_name != receipt.module_name {
            return Err(DomainError::Conflict(
                "multi-merge receipt module_name does not match task".into(),
            ));
        }

        let plan = MultiFileTaskPlan::from_header(&snap.header)?;
        if plan.frozen_statement_sha256 != receipt.frozen_statement_sha256 {
            return Err(DomainError::Conflict(
                "multi-merge receipt frozen_statement_sha256 does not match task".into(),
            ));
        }

        let validated = validate_and_order_topology(&snap.nodes, &snap.header.frozen_statement)?;
        let root_node_id = snap
            .nodes
            .iter()
            .find(|n| n.root)
            .map(|n| n.id.clone())
            .ok_or_else(|| DomainError::BadRequest("missing root node".into()))?;

        if receipt.outcome == "infra_fault" {
            tracing::warn!(
                task_id = %task_id,
                merge_version = receipt.merge_version,
                worker_id = %receipt.worker_id,
                failure_class = ?receipt.failure_class,
                "multi-file Lake merge reported infra_fault; task remains ACTIVE for retry"
            );
            return Ok(MultiMergeSettleResponse {
                ok: true,
                applied: false,
                task_id: task_id.to_owned(),
                merge_version: receipt.merge_version,
                status: snap.status,
                manifest_sha256: receipt.manifest_sha256,
            });
        }

        // Recompute canonical manifest_sha256 by streaming every node row-by-row
        // from PG in O(1) memory so tampered or stale receipts can never settle.
        let mut rx = self
            .repo
            .stream_multi_merge_export(task_id, Some(receipt.merge_version))
            .await
            .map_err(DataError::into_domain)?;

        let mut builder = MultiFileManifestBuilder::new(plan.clone());
        if let Some(shared) = render_shared_module(&plan)? {
            builder.push_auxiliary(&shared);
        }
        let contract_file = render_contract_module(&plan)?;
        builder.push_auxiliary(&contract_file);
        let root_file = render_root_module(&plan, validated.root_seq, &validated.root_statement)?;
        builder.push_auxiliary(&root_file);
        let audit_file = render_audit_module(&plan)?;
        builder.push_auxiliary(&audit_file);

        // The Host rebuilds modules at settlement. Keep only fixed-size counts
        // until the manifest matches and the database accepts the transition.
        let mut profiles = [0; ImportProfile::ALL.len()];
        let mut saw_header = false;
        let mut seen_seqs = BTreeSet::new();
        while let Some(frame_res) = rx.recv().await {
            match frame_res.map_err(DataError::into_domain)? {
                MultiMergeExportFrame::Header(stream_header) => {
                    if stream_header != snap.header {
                        return Err(DomainError::Conflict(
                            "task metadata changed during multi-merge manifest verification".into(),
                        ));
                    }
                    saw_header = true;
                }
                MultiMergeExportFrame::Node(node) => {
                    if !seen_seqs.insert(node.seq) {
                        return Err(DomainError::Conflict(format!(
                            "duplicate node seq {} during streaming verification",
                            node.seq
                        )));
                    }
                    let (rendered, profile) =
                        render_node_module_with_profile(&plan, &node, &validated.seq_by_id)?;
                    profiles[profile as usize] += 1;
                    builder.push_node(&node.id, node.seq, &rendered);
                }
            }
        }
        if !saw_header || seen_seqs.len() != snap.nodes.len() {
            return Err(DomainError::Conflict(
                "task node set changed during multi-merge manifest verification".into(),
            ));
        }

        let computed = builder.finish();
        if computed.manifest_sha256 != receipt.manifest_sha256
            || computed.node_count != receipt.node_count
            || computed.total_source_bytes != receipt.total_source_bytes
        {
            return Err(DomainError::Conflict(format!(
                "multi-merge receipt manifest mismatch (expected sha={} nodes={} bytes={}, got sha={} nodes={} bytes={})",
                computed.manifest_sha256,
                computed.node_count,
                computed.total_source_bytes,
                receipt.manifest_sha256,
                receipt.node_count,
                receipt.total_source_bytes
            )));
        }

        let (target_status, applied) = if receipt.outcome == "passed" {
            let stored = StoredMergedManifest {
                format_version: computed.format_version,
                merge_mode: MERGE_MODE_MULTI_FILE.to_owned(),
                task_id: task_id.to_owned(),
                merge_version: receipt.merge_version,
                module_name: receipt.module_name.clone(),
                frozen_statement_sha256: receipt.frozen_statement_sha256.clone(),
                manifest_sha256: computed.manifest_sha256.clone(),
                node_count: computed.node_count,
                total_source_bytes: computed.total_source_bytes,
                axioms: receipt.axioms.clone(),
                toolchain: receipt.toolchain.clone(),
                baseline_manifest_sha256: receipt.baseline_manifest_sha256.clone(),
                worker_id: receipt.worker_id.clone(),
                elapsed_ms: receipt.elapsed_ms,
                artifact_uri: receipt.artifact_uri.clone(),
                receipt: signed,
            };
            let stored_json = serde_json::to_string(&stored)
                .map_err(|e| DomainError::Internal(format!("serialize merged_manifest: {e}")))?;
            let applied = self
                .repo
                .finish_multi_file_merge(
                    task_id,
                    receipt.merge_version,
                    &root_node_id,
                    &snap.header.frozen_statement,
                    &snap.header.module_name,
                    Ok((
                        &stored_json,
                        &computed.manifest_sha256,
                        &receipt.worker_id,
                        receipt.elapsed_ms,
                    )),
                )
                .await
                .map_err(DataError::into_domain)?;
            ("PREFLIGHT_PASSED", applied)
        } else {
            let detail = receipt
                .detail
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(2000).collect::<String>());
            let err_msg = match detail {
                Some(d) => format!("trusted multi-file Lake merge rejected the proof: {d}"),
                None => "trusted multi-file Lake merge rejected the proof".to_owned(),
            };
            let applied = self
                .repo
                .finish_multi_file_merge(
                    task_id,
                    receipt.merge_version,
                    &root_node_id,
                    &snap.header.frozen_statement,
                    &snap.header.module_name,
                    Err(&err_msg),
                )
                .await
                .map_err(DataError::into_domain)?;
            ("MERGE_FAILED", applied)
        };

        if applied {
            self.import_metrics.record_multi_file(profiles);
        }

        tracing::info!(
            task_id = %task_id,
            merge_version = receipt.merge_version,
            worker_id = %receipt.worker_id,
            manifest_sha256 = %computed.manifest_sha256,
            applied,
            target_status,
            "multi-file Lake merge settled"
        );
        Ok(MultiMergeSettleResponse {
            ok: true,
            applied,
            task_id: task_id.to_owned(),
            merge_version: receipt.merge_version,
            status: if applied {
                target_status.to_owned()
            } else {
                snap.status
            },
            manifest_sha256: computed.manifest_sha256,
        })
    }
}
