//! Image drop, paste and import pipeline.

use super::*;

impl Inkling {
    pub(super) fn handle_file_drop(
        &mut self,
        paths: ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.update_image_drop_marker(None, cx);
        if self.overlay_blocks_editor_focus(window, cx) {
            if !self.external_open_blocked_notified {
                self.external_open_blocked_notified = true;
                self.show_alert(
                    tr!("先完成当前面板", "Finish the current panel first"),
                    tr!(
                        "拖入内容已忽略：请先关闭或完成当前浮层/未提交输入。",
                        "The dropped content was ignored: close or finish the current overlay or unsubmitted input first."
                    ),
                    window,
                    cx,
                );
            }
            return;
        }
        self.external_open_blocked_notified = false;
        if self.busy || self.reject_uncommitted_deferred_overlay(window, cx) {
            return;
        }
        if self.finish_table_editor(window, cx) == TableFinish::Rejected {
            return;
        }
        let paths = paths.paths().to_vec();
        if paths.is_empty() {
            return;
        }
        if paths.len() == 1 && paths[0].is_dir() {
            self.open_folder(paths[0].clone(), window, cx);
            return;
        }
        if paths.iter().any(|path| path.is_dir()) {
            self.show_alert(
                tr!("无法拖入内容", "Could not accept the dropped content"),
                tr!(
                    "无法同时拖入文件夹和文件，请分开拖入。",
                    "Drop a folder or files separately; dropping both at once is not supported."
                ),
                window,
                cx,
            );
            return;
        }
        let (documents, images): (Vec<_>, Vec<_>) = paths
            .into_iter()
            .partition(|path| workspace::is_supported_document(path));
        if !documents.is_empty() && !images.is_empty() {
            self.show_alert(
                tr!("无法拖入内容", "Could not accept the dropped content"),
                tr!("请分开拖入笔记与图片，以免把图片插到错误文档。", "Drop notes and images separately so images are not inserted into the wrong document."),
                window,
                cx,
            );
            return;
        }
        if let Some(path) = documents.first().cloned() {
            self.session_restore_queue.extend(
                documents
                    .into_iter()
                    .skip(1)
                    .map(workspace::SessionTab::path_only),
            );
            self.open_path(path, None, window, cx);
            return;
        }
        let images = images
            .into_iter()
            .filter(|path| is_image_path(path))
            .collect::<Vec<_>>();
        if images.is_empty() {
            self.show_alert(
                tr!("无法拖入内容", "Could not accept the dropped content"),
                tr!(
                    "拖入内容中没有支持的笔记、纯文本或本地图片。",
                    "The dropped content contains no supported notes, plain text, or local images."
                ),
                window,
                cx,
            );
            return;
        }
        if self.active_tab().is_none() {
            self.show_alert(
                tr!("无法导入图片", "Could not import the image"),
                tr!(
                    "请先新建并保存一篇笔记，再拖入图片。",
                    "Create and save a note before dropping an image."
                ),
                window,
                cx,
            );
            return;
        }
        self.request_external_image_drop(images, window.mouse_position(), window, cx);
    }

    pub(super) fn update_image_drop_marker(
        &mut self,
        marker: Option<(u64, u64, Bounds<Pixels>)>,
        cx: &mut Context<Self>,
    ) {
        if self.image_drop_marker != marker {
            self.image_drop_marker = marker;
            cx.notify();
        }
    }

    pub(super) fn request_external_image_drop(
        &mut self,
        sources: Vec<PathBuf>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.active else { return };
        let tab = &self.tabs[index];
        let mode = tab.mode(cx);
        if mode == Mode::Reading {
            self.show_alert(
                tr!("阅读模式为只读", "Reading view is read-only"),
                tr!(
                    "请切换到源码或实时预览后，再拖入图片。",
                    "Switch to Source or Live Preview, then drop the images again."
                ),
                window,
                cx,
            );
            return;
        }
        if tab.is_plain_text() || self.unsupported_active() {
            self.report_external_drop_retry(window, cx);
            return;
        }

        let editor = tab.editor.clone();
        let Some(hit) = editor.update(cx, |editor, cx| editor.external_image_hit(position, cx))
        else {
            self.report_external_drop_retry(window, cx);
            return;
        };
        let Some(lease) = self.tabs[index].semantic_lease(cx) else {
            self.report_external_drop_retry(window, cx);
            return;
        };
        self.image_drop_generation = self.image_drop_generation.wrapping_add(1);
        let tab = &self.tabs[index];
        let pending = PendingExternalImageDrop {
            tab_id: tab.id,
            path: tab.path().map(Path::to_path_buf),
            mode,
            editor_revision: editor.read(cx).source_revision(),
            generation: self.image_drop_generation,
            hit,
            sources,
        };
        match editor.update(cx, |editor, cx| {
            editor.prepare_external_drop(lease.root(), cx)
        }) {
            RichPreparation::Ready => self.finish_external_image_drop(pending, &lease, window, cx),
            RichPreparation::Unavailable => self.report_external_drop_retry(window, cx),
            RichPreparation::Pending => {
                lease.start(cx.background_executor());
                cx.spawn_in(window, async move |this, cx| {
                    lease.wait_for_rich_index().await;
                    _ = cx.update(|window, cx| {
                        this.update(cx, |this, cx| {
                            this.finish_external_image_drop(pending, &lease, window, cx);
                        })
                        .ok();
                    });
                })
                .detach();
            }
        }
    }

    pub(super) fn finish_external_image_drop(
        &mut self,
        pending: PendingExternalImageDrop,
        lease: &SemanticLease,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = self.active.filter(|&index| {
            let tab = &self.tabs[index];
            tab.id == pending.tab_id
                && tab.path() == pending.path.as_deref()
                && tab.mode(cx) == pending.mode
                && tab.editor.read(cx).source_revision() == pending.editor_revision
                && !tab.is_composing(cx)
        });
        let Some(index) = index.filter(|_| {
            self.image_drop_generation == pending.generation
                && !self.unsupported_active()
                && self.table_view.is_none()
        }) else {
            self.report_external_drop_retry(window, cx);
            return;
        };
        let probe = self.tabs[index].semantic_probe(cx);
        if !self.tabs[index]
            .semantics
            .acknowledge_editor_revision(lease.key, probe)
        {
            self.report_external_drop_retry(window, cx);
            return;
        }

        let editor = self.tabs[index].editor.clone();
        let offset = editor.update(cx, |editor, cx| {
            if !matches!(
                editor.prepare_external_drop(lease.root(), cx),
                RichPreparation::Ready
            ) {
                return None;
            }
            editor.finish_external_drop(pending.hit, cx)
        });
        let Some(offset) = offset.filter(|&offset| lease.source.is_char_boundary(offset)) else {
            self.report_external_drop_retry(window, cx);
            return;
        };

        self.import_images_at(
            pending.sources,
            ImageInsertion {
                tab_id: pending.tab_id,
                range: offset..offset,
                revision: self.tabs[index].revision,
                fallback_to_current: false,
                drop_editor_revision: Some(pending.editor_revision),
            },
            window,
            cx,
        );
    }

    pub(super) fn report_external_drop_retry(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_alert(
            tr!("图片未插入", "Images were not inserted"),
            tr!(
                "无法确认原来的拖放位置，请重新拖入图片。",
                "The original drop location could not be confirmed. Drop the images again."
            ),
            window,
            cx,
        );
    }

    pub(super) fn import_images(
        &mut self,
        sources: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.markdown_features_available(cx) {
            return;
        }
        if self.finish_table_editor(window, cx) == TableFinish::Rejected {
            return;
        }
        let Some(insertion) = self.capture_image_insertion(window, cx) else {
            return;
        };
        self.import_images_at(sources, insertion, window, cx);
    }

    pub(super) fn import_images_at(
        &mut self,
        paths: Vec<PathBuf>,
        insertion: ImageInsertion,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.markdown_features_available(cx) {
            return;
        }
        let sources = paths.into_iter().map(PastedImageSource::File).collect();
        self.import_image_sources_at(sources, insertion, window, cx);
    }

    pub(super) fn import_pasted_images(
        &mut self,
        sources: Vec<PastedImageSource>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.markdown_features_available(cx)
            || self.finish_table_editor(window, cx) == TableFinish::Rejected
        {
            return;
        }
        let Some(insertion) = self.capture_image_insertion(window, cx) else {
            return;
        };
        self.import_image_sources_at(sources, insertion, window, cx);
    }

    pub(super) fn import_image_sources_at(
        &mut self,
        sources: Vec<PastedImageSource>,
        insertion: ImageInsertion,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if sources.is_empty() {
            return;
        }
        let Some(index) = self.tab_index(insertion.tab_id) else {
            return;
        };
        let tab = &self.tabs[index];
        if tab.document_kind().is_plain_text() {
            return;
        }
        let Some(document_path) = self
            .tabs
            .get(index)
            .and_then(|tab| tab.path())
            .map(Path::to_path_buf)
            .filter(|_| !self.tabs[index].force_save_as)
        else {
            self.pending_image_imports
                .insert(insertion.tab_id, PendingImageImport { insertion, sources });
            if !self.tabs[index].saving {
                self.start_save(self.tabs[index].id, false, None, window, cx);
            }
            return;
        };
        self.start_image_import(document_path, insertion, sources, window, cx);
    }

    pub(super) fn start_image_import(
        &mut self,
        document_path: PathBuf,
        insertion: ImageInsertion,
        sources: Vec<PastedImageSource>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.image_imports_inflight = self.image_imports_inflight.saturating_add(1);
        self.image_import_tabs_inflight
            .entry(insertion.tab_id)
            .and_modify(|count| *count += 1)
            .or_insert(1);
        let import_tab = insertion.tab_id;
        let expected_document_path = document_path.clone();
        let drop_path = insertion
            .drop_editor_revision
            .map(|_| document_path.clone());
        let import = cx.background_spawn(async move {
            let asset_dir = document_path
                .parent()
                .map(|parent| parent.join(crate::assets::asset_directory_name(&document_path)));
            // Serialize snapshots per asset directory, not process-wide.
            let dir_lock = asset_dir.as_deref().map(image_import_dir_lock);
            let _snapshot_guard = dir_lock
                .as_ref()
                .map(|lock| lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
            let before = asset_dir
                .as_deref()
                .map(asset_directory_files)
                .unwrap_or_default();
            let mut links = Vec::with_capacity(sources.len());
            for source in sources {
                let imported = match source {
                    PastedImageSource::File(source) => {
                        crate::assets::import_file(&document_path, &source)?
                    }
                    PastedImageSource::Bytes { bytes, extension } => {
                        crate::assets::import_bytes(&document_path, &bytes, &extension)?
                    }
                };
                links.push(imported);
            }
            // Only files that did not exist before this import may be removed
            // if the owning tab closes before the links are inserted. Reused
            // identical assets predate `before` and stay.
            let after = asset_dir
                .as_deref()
                .map(asset_directory_files)
                .unwrap_or_default();
            let created = after.difference(&before).cloned().collect::<Vec<_>>();
            Ok::<_, io::Error>((links, created))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = import.await;
            _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| match result {
                    Ok((links, created)) => {
                        this.image_imports_inflight = this.image_imports_inflight.saturating_sub(1);
                        this.finish_image_import_tab(import_tab);
                        let discarded = this.take_discarded_image_import(import_tab);
                        if discarded {
                            // Serialize cleanup with imports/restores into the
                            // same asset directory; only unreferenced files are
                            // removed.
                            let asset_dir = expected_document_path.parent().map(|parent| {
                                parent.join(crate::assets::asset_directory_name(
                                    &expected_document_path,
                                ))
                            });
                            let dir_lock = asset_dir.as_deref().map(image_import_dir_lock);
                            let _cleanup_guard = dir_lock.as_ref().map(|lock| {
                                lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
                            });
                            let tab_texts = this
                                .tabs
                                .iter()
                                .map(|tab| {
                                    (
                                        tab.path().map(Path::to_path_buf),
                                        tab.persistable_text(cx),
                                    )
                                })
                                .collect::<Vec<_>>();
                            remove_discarded_import_assets(&created, |path| {
                                tab_texts.iter().any(|(note, text)| {
                                    note.as_deref().is_some_and(|note| {
                                        image_delete::has_reference(note, text, path)
                                    })
                                })
                            });
                            crate::diagnostics::log_info(&format!(
                                "discarded {} imported image link(s) and removed {} new asset(s) for a closed tab",
                                links.len(),
                                created.len()
                            ));
                            return;
                        }
                        let count = links.len();
                        // Implicit path changes are rare but possible through
                        // close/save flows. Never insert links computed for the
                        // old directory into a tab that now points elsewhere.
                        let still_same_document = image_import_target_matches(
                            this.tab_index(import_tab)
                                .and_then(|index| this.tabs[index].path()),
                            &expected_document_path,
                        );                        if !still_same_document {
                            this.show_alert(
                                tr!("图片链接未插入", "Image link not inserted"),
                                tr!(
                                    "文档在图片导入期间保存到了新位置，已导入的图片不会插入旧目录链接。请重新粘贴图片。",
                                    "The document was saved to a new location while the image was importing. The imported image was not linked from the old folder; paste it again."
                                ),
                                window,
                                cx,
                            );
                            return;
                        }
                        if let Err(error) =
                            this.insert_image_snippets(&insertion, drop_path.as_deref(), &links, window, cx)
                        {
                            this.show_alert(
                                tr!("图片链接未插入", "Image link not inserted"),
                                if count == 1 {
                                    trf!(
                                        "已导入 1 张图片，但未能插入图片链接：{error}",
                                        "Imported 1 image, but the image link could not be inserted: {error}",
                                        error = error,
                                    )
                                } else {
                                    trf!(
                                        "已导入 {count} 张图片，但未能插入图片链接：{error}",
                                        "Imported {count} images, but the image link could not be inserted: {error}",
                                        count = count,
                                        error = error,
                                    )
                                },
                                window,
                                cx,
                            );
                        }
                    }
                    Err(error) => {
                        this.image_imports_inflight = this.image_imports_inflight.saturating_sub(1);
                        this.finish_image_import_tab(import_tab);
                        if this.take_discarded_image_import(import_tab) {
                            return;
                        }
                        this.show_alert(tr!("无法导入图片", "Could not import the image"), format!("{error}"), window, cx);
                    }
                })
                .ok();
                let owner = this.clone();
                window.defer(cx, move |window, cx| {
                    let _ = owner.update(cx, |this, cx| {
                        // Imports can reuse a pending asset or settle the
                        // workspace switch; recheck before advancing.
                        this.retry_image_deletions(window, cx);
                        this.advance_workspace_switch(window, cx);
                        // A quit requested while the import was running waits
                        // for this completion instead of losing the link.
                        this.try_finish_quit(window, cx);
                    });
                });
            });
        })
        .detach();
    }

    /// Whether an import completion must drop its links because the owning tab
    /// was closed while the import was in flight.
    pub(super) fn take_discarded_image_import(&mut self, tab_id: u64) -> bool {
        self.discarded_image_import_tabs.remove(&tab_id) || self.tab_index(tab_id).is_none()
    }

    pub(super) fn finish_image_import_tab(&mut self, tab_id: u64) {
        let Some(count) = self.image_import_tabs_inflight.get_mut(&tab_id) else {
            return;
        };
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.image_import_tabs_inflight.remove(&tab_id);
        }
    }

    pub(super) fn resume_pending_image_import(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_image_imports.remove(&id) else {
            return;
        };
        let Some(index) = self.tab_index(id) else {
            return;
        };
        let Some(path) = self.tabs[index].path().map(Path::to_path_buf) else {
            return;
        };
        if self.tabs[index].document_kind().is_plain_text() {
            self.show_alert(
                tr!("无法导入图片", "Could not import the image"),
                tr!(
                    "图片只能插入 Markdown 笔记。",
                    "Images can only be inserted into Markdown notes."
                ),
                window,
                cx,
            );
            return;
        }
        self.start_image_import(path, pending.insertion, pending.sources, window, cx);
    }

    pub(super) fn insert_image_snippets(
        &mut self,
        insertion: &ImageInsertion,
        drop_path: Option<&Path>,
        links: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<SharedString, String> {
        let index = self
            .tab_index(insertion.tab_id)
            .ok_or_else(|| tr!("目标标签页已关闭，图片已导入，但无法插入链接", "The target tab was closed; the image was imported but its link could not be inserted").to_owned())?;
        let tab = &self.tabs[index];
        if drop_path.is_some_and(|path| tab.path() != Some(path)) {
            return Err(tr!(
                "笔记路径已变化，请重新拖入图片。",
                "The note path changed. Drop the images again."
            )
            .into());
        }
        let text = tab.text(cx);
        let editor = tab.editor.clone();
        let current = insertion
            .fallback_to_current
            .then(|| {
                (self.active == Some(index)).then(|| editor_source_selection(&editor, window, cx))
            })
            .flatten();
        let range = image_insertion_range(
            &text,
            &insertion.range,
            current,
            if let Some(revision) = insertion.drop_editor_revision {
                editor.read(cx).source_revision() == revision && !tab.is_composing(cx)
            } else {
                tab.revision == insertion.revision
            },
        )?;
        let snippet = image_insertion_replacement(&text, &range, links);
        editor.update(cx, |editor, cx| {
            editor.replace_bytes(range, &snippet, window, cx)
        });
        self.request_open_semantics(index, window, cx);
        cx.notify();
        Ok(self.tabs[index].title())
    }

    pub(super) fn capture_image_insertion(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<ImageInsertion> {
        let index = self.active?;
        let editor = self.tabs.get(index)?.editor.clone();
        let text = self.tabs[index].text(cx);
        let mut range = editor_source_selection(&editor, window, cx);
        range.start = floor_boundary(&text, range.start.min(text.len()));
        range.end = floor_boundary(&text, range.end.clamp(range.start, text.len()));
        Some(ImageInsertion {
            tab_id: self.tabs[index].id,
            range,
            revision: self.tabs[index].revision,
            fallback_to_current: true,
            drop_editor_revision: None,
        })
    }
}
