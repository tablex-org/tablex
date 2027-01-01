use super::super::super::*;

/// What is done when the last of several writes ended: how many were stored, or how many before the one that failed, and
/// whether that one (an insert) may be stored too.
pub(in crate::app) type MongoSent = Box<dyn FnOnce(&mut AppRoot, Result<usize, (usize, DriverQueryError)>, bool, &mut Context<AppRoot>)>;

impl AppRoot {
    /// A Commit of the tab's staged changes is on its way to the server.
    pub(in crate::app) fn mongo_commit_running(&self, tab_id: u64) -> bool {
        self.workspace
            .runtime(tab_id)
            .is_some_and(|runtime| runtime.mongo.commit_status == crate::mongo_result::MongoCommitStatus::Running)
    }

    pub(in crate::app) fn rollback_mongo_mutations(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if self.mongo_commit_running(tab_id) || self.refuse_while_editing_mongo_document(tab_id, cx) {
            return;
        }
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.mongo.mutations.rollback();
            runtime.mongo.commit_status = crate::mongo_result::MongoCommitStatus::Idle;
            rebuild_mongo_pending_overlay(runtime);
        }
        self.notify_tab(tab_id, cx);
    }

    pub(in crate::app) fn undo_mongo_mutation(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if self.mongo_commit_running(tab_id) || self.refuse_while_editing_mongo_document(tab_id, cx) {
            return;
        }
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.mongo.mutations.undo();
            rebuild_mongo_pending_overlay(runtime);
        }
        self.notify_tab(tab_id, cx);
    }

    pub(in crate::app) fn redo_mongo_mutation(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if self.mongo_commit_running(tab_id) || self.refuse_while_editing_mongo_document(tab_id, cx) {
            return;
        }
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.mongo.mutations.redo();
            rebuild_mongo_pending_overlay(runtime);
        }
        self.notify_tab(tab_id, cx);
    }

    /// Refuses changes in place of a collection that takes none, and says so; adding and deleting go on.
    fn refuse_mongo_changes(&mut self, tab_id: u64, mutations: &[PendingMongoMutation], cx: &mut Context<Self>) -> bool {
        let in_place = mutations.iter().any(|mutation| matches!(mutation, PendingMongoMutation::Update { .. } | PendingMongoMutation::Unset { .. }));
        let Some(refusal) = self.mongo_collection_refusal(tab_id).filter(|_| in_place) else {
            return false;
        };
        self.view_mut(tab_id).detail_ui.error = Some(refusal.to_string());
        self.notify_tab(tab_id, cx);
        true
    }

    pub(in crate::app) fn stage_mongo_mutation(
        &mut self,
        tab_id: u64,
        mutation: PendingMongoMutation,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_read_only_edit(tab_id, cx) || self.refuse_mongo_changes(tab_id, std::slice::from_ref(&mutation), cx) {
            return;
        }
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.mongo.mutations.stage(mutation);
            runtime.mongo.commit_status = crate::mongo_result::MongoCommitStatus::Idle;
            rebuild_mongo_pending_overlay(runtime);
        }
        self.notify_tab(tab_id, cx);
    }

    /// [`Self::stage_mongo_mutation`] for several changes that are staged
    /// together: one undo step, one overlay rebuild for all.
    pub(in crate::app) fn stage_mongo_mutations(
        &mut self,
        tab_id: u64,
        mutations: Vec<PendingMongoMutation>,
        cx: &mut Context<Self>,
    ) {
        if mutations.is_empty() || self.refuse_read_only_edit(tab_id, cx) || self.refuse_mongo_changes(tab_id, &mutations, cx) {
            return;
        }
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.mongo.mutations.stage_group(mutations);
            runtime.mongo.commit_status = crate::mongo_result::MongoCommitStatus::Idle;
            rebuild_mongo_pending_overlay(runtime);
        }
        self.notify_tab(tab_id, cx);
    }

    pub(in crate::app) fn commit_mongo_mutations(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        // One Commit at a time: a second would send the same changes again.
        if self.mongo_commit_running(tab_id) || self.refuse_while_editing_mongo_document(tab_id, cx) {
            return;
        }
        let Some(tab) = self.workspace.tab(tab_id).cloned() else {
            return;
        };
        if self.scenario_ui.service.is_some() && tab.query_mode.is_mongo_find() {
            let Some(requests) = self.workspace.runtime(tab.id).map(|runtime| {
                runtime
                    .mongo
                    .mutations
                    .active()
                    .iter()
                    .map(|mutation| mutation.request().clone())
                    .collect::<Vec<_>>()
            }) else {
                return;
            };
            if requests.is_empty() {
                return;
            }
            let result = self.scenario_ui.service.as_mut().map(|service| {
                service.apply_mongo_mutations(
                    &tab.connection_id,
                    &tab.database,
                    &tab.collection,
                    &requests,
                )
            });
            if let Some(runtime) = self.workspace.runtime_mut(tab.id) {
                match result.unwrap_or_else(|| Err("Mongo fixture unavailable".into())) {
                    Ok(committed) if committed == requests.len() => {
                        runtime.mongo.mutations.remove_committed_prefix(committed);
                        runtime.mongo.commit_status = crate::mongo_result::MongoCommitStatus::Idle;
                    }
                    Ok(committed) => {
                        runtime.mongo.mutations.remove_committed_prefix(committed);
                        runtime.mongo.commit_status =
                            crate::mongo_result::MongoCommitStatus::Partial {
                                committed,
                                error: "Mongo fixture committed only part of the batch".into(),
                            };
                    }
                    Err(error) => {
                        runtime.mongo.commit_status =
                            crate::mongo_result::MongoCommitStatus::Partial {
                                committed: 0,
                                error,
                            };
                    }
                }
                rebuild_mongo_pending_overlay(runtime);
            }
            self.run_scenario_query_for_tab(tab.id);
            self.notify_tab(tab_id, cx);
            return;
        }
        if self.scenario_ui.service.is_some() {
            return;
        }
        let Some((mutations, whole)) = self.workspace.runtime(tab.id).map(|runtime| (runtime.mongo.mutations.active().to_vec(), !runtime.mongo.page_is_partial)) else {
            return;
        };
        let Some(session) = self.driver_runtime.sessions.get(&tab.connection_id).cloned().filter(|_| !mutations.is_empty()) else {
            return;
        };
        if let Some(runtime) = self.workspace.runtime_mut(tab.id) {
            runtime.mongo.commit_status = crate::mongo_result::MongoCommitStatus::Running;
        }
        let requests: Vec<_> = mutations.iter().map(|mutation| mutation.request().clone()).collect();
        let rows = self.mongo_rows_to_keep(tab_id, &mutations);
        let connection = tab.connection_id.clone();
        let done = move |documents: HashMap<usize, serde_json::Map<String, serde_json::Value>>| -> MongoSent {
            Box::new(move |this, result, unsure, cx| {
                let committed = match &result {
                    Ok(committed) | Err((committed, _)) => *committed,
                };
                this.keep_saved_documents(&tab, &mutations, committed, &documents, whole);
                this.finish_mongo_commit(tab_id, &tab.connection_id, result, cx);
                let status = this.workspace.runtime_mut(tab_id).map(|runtime| &mut runtime.mongo.commit_status);
                if let Some(crate::mongo_result::MongoCommitStatus::Partial { error, .. }) = status.filter(|_| unsure) {
                    *error = format!("{error} {}", t!("grid.insert_may_be_saved"));
                }
            })
        };
        if rows.is_empty() {
            self.send_next_mongo_mutation(tab_id, connection, requests.into_iter(), 0, done(HashMap::new()), cx);
        } else {
            // The documents as the page holds them, for an undo of this Commit: the first write drops the page.
            let work = cx.background_executor().spawn(smol::unblock(move || {
                rows.into_iter()
                    .filter_map(|(row, page, held)| Some((row, super::super::undo_saved::document_of_fields(session.inspect_row(page, held).ok()?.fields))))
                    .collect::<HashMap<_, _>>()
            }));
            cx.spawn(async move |this, cx| {
                let documents = work.await;
                let _ = this.update(cx, |this, cx| this.send_next_mongo_mutation(tab_id, connection, requests.into_iter(), 0, done(documents), cx));
            })
            .detach();
        }
        self.notify_tab(tab_id, cx);
    }

    /// Sends the next staged request, then the one after it from its
    /// completion. Lock-free: the batch never holds the session lock, so
    /// navigator calls and page adoption on the connection proceed while a slow
    /// mutation runs. Every request runs under its own host operation,
    /// registered for the tab, so Cancel reaches the request in flight (a driver
    /// ignores a cancel for an operation id older than the newest it has seen).
    /// A Cancel takes that registration: when it is gone after a request
    /// finished, the user cancelled, so no further request is sent and the
    /// unsent changes stay staged.
    pub(in crate::app) fn send_next_mongo_mutation(
        &mut self,
        tab_id: u64,
        connection: String,
        mut remaining: std::vec::IntoIter<engine_driver_api::MutationRequest>,
        committed: usize,
        done: MongoSent,
        cx: &mut Context<Self>,
    ) {
        let Some(request) = remaining.next() else {
            done(self, Ok(committed), false, cx);
            return;
        };
        let PreparedDriverQuery {
            session,
            runner,
            operation,
        } = match self.begin_driver_query(&connection) {
            Ok(prepared) => prepared,
            Err(error) => {
                done(self, Err((committed, error)), false, cx);
                return;
            }
        };
        let operation_id = operation.operation_id;
        let inserting = request.kind == "insert";
        self.driver_runtime.query_operations.insert(tab_id, operation);
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                session
                    .mutate(runner.operation(), request)
                    .map_err(DriverQueryError::from)
            })
            .await
        });
        let task = cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                // Only this request's own operation: a Cancel already took it.
                let cancelled = !this
                    .driver_runtime
                    .query_operations
                    .get(&tab_id)
                    .is_some_and(|operation| operation.operation_id == operation_id);
                if !cancelled {
                    this.driver_runtime.query_operations.remove(&tab_id);
                }
                match result {
                    Err(error) => {
                        // Cut off with no answer: the server may hold the insert, and a second Commit would add it again.
                        let unsure = inserting && (cancelled || error.is_cancelled() || error.is_connection_lost());
                        done(this, Err((committed, error)), unsure, cx);
                    }
                    Ok(answer) => {
                        // Other tabs of the connection may show pages this
                        // write dropped; this tab re-runs after the commit.
                        this.invalidate_driver_pages(
                            &connection,
                            &answer.invalidated_page_ids,
                            Some(tab_id),
                            cx,
                        );
                        let committed = committed + 1;
                        if cancelled && remaining.len() > 0 {
                            let stop = Err((committed, DriverQueryError::Cancelled));
                            done(this, stop, false, cx);
                        } else {
                            this.send_next_mongo_mutation(tab_id, connection, remaining, committed, done, cx);
                        }
                    }
                }
            });
        });
        task.detach();
    }

    /// Ends a commit: drops the `committed` leading changes from the staging
    /// and shows the outcome. The staged rest stays for another attempt.
    pub(in crate::app) fn finish_mongo_commit(
        &mut self,
        tab_id: u64,
        connection: &str,
        result: Result<usize, (usize, DriverQueryError)>,
        cx: &mut Context<Self>,
    ) {
        let mut refresh = false;
        let mut mutation_failure = None;
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            match &result {
                Ok(committed) => {
                    runtime.mongo.mutations.remove_committed_prefix(*committed);
                    runtime.mongo.commit_status = crate::mongo_result::MongoCommitStatus::Idle;
                    refresh = *committed > 0;
                }
                Err((committed, error)) => {
                    // The user's own cancel is not an Error Log entry.
                    let error_text = error.to_string();
                    if !error.is_cancelled() {
                        mutation_failure = Some(error_text.clone());
                    }
                    runtime.mongo.mutations.remove_committed_prefix(*committed);
                    runtime.mongo.commit_status = crate::mongo_result::MongoCommitStatus::Partial {
                        committed: *committed,
                        error: super::super::query_error::readable(&crate::sessions::redact_secrets(&error_text)),
                    };
                    refresh = *committed > 0;
                }
            }
            rebuild_mongo_pending_overlay(runtime);
        }
        if let Err((_, error)) = &result {
            self.note_driver_connection_lost(tab_id, error);
        }
        if let Some(error) = mutation_failure {
            self.report_error(Area::Mutation, Some(connection), error);
        }
        if refresh {
            self.run_tab_query(tab_id, cx);
        }
        self.notify_tab(tab_id, cx);
    }

    pub(in crate::app) fn open_mongo_insert_row_editor_from_menu(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.workspace.tab(tab_id).cloned() else {
            return;
        };
        self.open_mongo_insert_row_editor(tab, window, cx);
    }
}
