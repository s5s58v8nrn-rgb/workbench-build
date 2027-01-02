//! Serialize disk reads and compare-before-replace saves. File stamps are
//! hints only: acknowledge a stamp only with the version actually read.
//!
//! An external version is merged into the editor, never into the file: what the
//! user has not saved stays unsaved until the user (or their autosave) does.
use super::*;
use monocode_core::files::docx::DocxDocument;
use std::sync::Weak;

/// How often one save follows a file that changes again while it runs.
pub(super) const SAVE_ATTEMPTS: u8 = 3;

const STILL_CHANGING: &str = "磁盘文件仍在更新，草稿尚未保存。同步完成后请检查保存状态。";

/// How long the confirmation of a saved draft copy stays up.
pub(super) const NOTICE_TIME: Duration = Duration::from_secs(5);

/// A passing confirmation. It owns its timer, so replacing or dismissing it
/// also cancels the timer, which can therefore never take down a newer one.
pub(super) struct Notice {
    pub text: SharedString,
    /// Found during a save retry; keep it up when that save completes, then
    /// let any later save dismiss it normally.
    preserve_through_save: bool,
    _expires: Task<()>,
}

#[derive(Default)]
pub(super) struct Sync {
    pub revision: u64,
    /// A save asked for while a read or another save was running.
    pub pending_save: bool,
    pub reloading_copy: bool,
    /// A draft copy asked for, if the running merge still finds a conflict.
    pending_copy: bool,
    /// A save that met a file being replaced goes on with the next read.
    resume_save: bool,
    pub failed_reads: u8,
    /// The latest copy written beside the file. It outlives its `notice`.
    pub draft_copy: Option<String>,
    /// The draft that copy has, until a version from disk is loaded.
    copied: Option<Copied>,
    pub notice: Option<Notice>,
}

struct Copied {
    path: PathBuf,
    stamp: DiskStamp,
    texts: Vec<String>,
    /// The draft that gives way to the version on disk as soon as it can be
    /// read. Any edit since makes it another draft, even one undone again.
    replace: Option<Draft>,
}

struct Draft {
    document: Weak<DocxDocument>,
    revision: u64,
}

impl Draft {
    fn is(&self, document: &Arc<DocxDocument>, revision: u64) -> bool {
        self.revision == revision && std::ptr::eq(self.document.as_ptr(), Arc::as_ptr(document))
    }
}

enum Change {
    Identical,
    Updated(docx::Alignment),
}

impl FileEditor {
    /// The save or copy asked for has to wait for another look at the disk.
    fn defer(&mut self, save: bool, copy: bool, cx: &mut Context<Self>) {
        // A hidden editor does not look again.
        self.docx_sync.resume_save |= save && self.visible;
        self.docx_sync.pending_copy |= copy && self.visible;
        if save {
            cx.emit(FileEvent::SaveFailed);
        }
    }

    /// Nothing asked for before the editor was hidden runs when it is shown.
    pub(super) fn forget_deferred(&mut self) {
        self.docx_sync.resume_save = false;
        if !self.loading {
            self.docx_sync.pending_copy = false;
        }
    }

    /// Save once the composition in the way has ended.
    pub(super) fn save_after_composition(&mut self, cx: &mut Context<Self>) {
        self.disk_stamp = None;
        self.defer(true, false, cx);
        self.schedule_docx_retry(cx);
    }

    /// The user decided anew what the version on disk may replace.
    pub(super) fn forget_draft_to_replace(&mut self) {
        if let Some(copied) = &mut self.docx_sync.copied {
            copied.replace = None;
        }
    }

    /// Merge the version on disk, then save the result if `saves` are left.
    pub(super) fn refresh_docx(&mut self, force: bool, saves: u8, cx: &mut Context<Self>) {
        let Some(view) = self.docx.clone() else {
            return;
        };
        if self.is_composing(cx) {
            self.disk_stamp = None;
            self.defer(saves > 0, false, cx);
            self.schedule_docx_retry(cx);
            return;
        }
        if force {
            self.docx_sync.resume_save = false;
        }
        self.loading = true;
        let revision = self.docx_sync.revision;
        let current = view.read(cx);
        let doc = current.document.clone();
        let base = current.original_texts.clone();
        let saved_from = current.saved_from.clone();
        let ours = current.current_texts(cx);
        let started_from = doc.clone();
        let path = PathBuf::from(&self.path);
        let waiting = self.docx_sync.copied.as_ref().filter(|copied| {
            copied
                .replace
                .as_ref()
                .is_some_and(|draft| draft.is(&doc, revision))
        });
        let waiting = waiting.map(|copied| (copied.path.clone(), copied.stamp));
        let replacing = waiting.is_some();
        self.docx_sync.reloading_copy = replacing;
        let work = cx.background_executor().spawn(async move {
            let has_copy = waiting.is_some_and(|(copy, stamp)| disk_stamp(&copy) == Some(stamp));
            let known = (!force && !replacing).then_some(doc.disk.as_slice());
            // Coalesce a rename racing the read or a long alignment. Never
            // publish the superseded plan or mark a moving target as corrupt.
            for _ in 0..2 {
                let before = disk_stamp(&path);
                let change =
                    document::read_docx_revision(&path, known).map(|incoming| match incoming {
                        None => Change::Identical,
                        Some(incoming) => Change::Updated(docx::Alignment::prepare(
                            &doc,
                            &base,
                            &saved_from,
                            ours.clone(),
                            incoming,
                        )),
                    });
                if before == disk_stamp(&path) {
                    return Some(change.map(|value| (before, value, has_copy)));
                }
            }
            None
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                this.docx_sync.reloading_copy = false;
                if replacing {
                    // GPUI delivers this after the update, including every
                    // early return. The pane can now recheck the live draft.
                    cx.emit(FileEvent::DraftCopyFinished);
                }
                let pending = std::mem::take(&mut this.docx_sync.pending_save);
                let resumed = std::mem::take(&mut this.docx_sync.resume_save);
                let saves = if pending || resumed {
                    SAVE_ATTEMPTS
                } else {
                    saves
                };
                let save = saves > 0;
                let copy = std::mem::take(&mut this.docx_sync.pending_copy);
                // A plan is only valid for the common version it started from.
                if this.is_composing(cx)
                    || this.docx.as_ref() != Some(&view)
                    || !Arc::ptr_eq(&view.read(cx).document, &started_from)
                {
                    this.disk_stamp = None;
                    this.defer(save, copy, cx);
                    this.schedule_docx_retry(cx);
                    return;
                }
                let Some(result) = result else {
                    this.disk_stamp = None;
                    if save {
                        this.docx_sync.failed_reads = 1;
                        this.error = Some(STILL_CHANGING.into());
                        this.defer(true, false, cx);
                        this.schedule_autosave(cx);
                        cx.notify();
                    }
                    if copy {
                        this.write_docx_copy(cx);
                    }
                    this.schedule_docx_retry(cx);
                    return;
                };
                let (stamp, change, has_copy) = match result {
                    Ok(value) => value,
                    Err(reason) => {
                        // Atomic rename gaps, partial ZIP writes and iCloud placeholders
                        // must never replace the mounted view. Retry with bounded backoff.
                        this.disk_stamp = None;
                        this.docx_sync.failed_reads = this.docx_sync.failed_reads.saturating_add(1);
                        if force || save || this.docx_sync.failed_reads >= 3 {
                            this.error = Some(format!(
                                "暂时无法同步 DOCX，已保留当前内容，将自动重试：{reason}"
                            ));
                            cx.notify();
                        }
                        this.defer(save, false, cx);
                        if copy {
                            this.write_docx_copy(cx);
                        }
                        this.schedule_docx_retry(cx);
                        return;
                    }
                };
                let recovered = std::mem::take(&mut this.docx_sync.failed_reads) != 0;
                this.disk_stamp = stamp;
                let was_conflict = this.disk_changed;
                let changed = matches!(&change, Change::Updated(..));
                let had_error = (recovered || changed) && this.error.take().is_some();
                // The draft is in its copy, which was made to load this version.
                let copied = was_conflict
                    && has_copy
                    && this.docx_sync.copied.as_ref().is_some_and(|copied| {
                        copied
                            .replace
                            .as_ref()
                            .is_some_and(|draft| draft.is(&started_from, this.docx_sync.revision))
                            && view.read(cx).current_texts(cx) == copied.texts
                    });
                // A confirmed discard applies only to the revision confirmed.
                let confirmed = force && !replacing && revision == this.docx_sync.revision;
                let discard = copied || confirmed;
                let (accepted, restorable) = view.update(cx, |v, cx| match change {
                    Change::Identical => {
                        v.settle_conflicts(cx);
                        (true, 0)
                    }
                    Change::Updated(plan) => (v.reconcile(plan, discard, cx), v.restorable),
                });
                this.disk_changed = !accepted;
                if !accepted {
                    this.autosave = None;
                    if save {
                        cx.emit(FileEvent::SaveFailed);
                    }
                    if !was_conflict || had_error {
                        cx.notify();
                    }
                    if copy {
                        this.write_docx_copy(cx);
                    }
                    return;
                }
                // The reload that follows a draft copy is part of its notice.
                if (changed || was_conflict) && !force {
                    this.dismiss_draft_notice(cx);
                }
                if changed {
                    this.docx_sync.copied = None;
                }
                if changed || was_conflict || had_error {
                    this.docx_edited(cx);
                }
                if restorable > 0 {
                    this.show_draft_notice(
                        format!(
                            "磁盘版缺少你之前保存的 {restorable} 处修改，可能是按旧版本写入的。需要保留时请撤销以恢复。"
                        ),
                        save && this.dirty,
                        cx,
                    );
                }
                if save {
                    if this.dirty {
                        this.save_docx(saves - 1, cx);
                    } else {
                        cx.emit(FileEvent::Saved);
                    }
                }
            });
        })
        .detach();
    }

    /// Write the editor's text, merging the file first if it has changed. That
    /// can happen `retries` more times before the save gives up.
    pub(super) fn save_docx(&mut self, retries: u8, cx: &mut Context<Self>) {
        if self.loading {
            self.docx_sync.pending_save = true;
            return;
        }
        if self.disk_changed {
            // Re-evaluate a conflict after local undo or a newer external write.
            self.refresh_docx(false, retries.max(1), cx);
            return;
        }
        let Some(view) = self.docx.clone() else {
            return;
        };
        let doc = view.read(cx).document.clone();
        let texts = view.read(cx).current_texts(cx);
        let path = PathBuf::from(&self.path);
        self.saving = true;
        // This is the save that was put off. Text typed after it is not in it.
        self.docx_sync.resume_save = false;
        self.error = None;
        cx.spawn(async move |this, cx| {
            let (result, submitted) = cx
                .background_executor()
                .spawn(async move {
                    let result = document::save_docx_document(&path, &doc, &texts);
                    (result, texts)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.saving = false;
                // Never stamp an unverified version written immediately after our rename.
                this.disk_stamp = None;
                let again = std::mem::take(&mut this.docx_sync.pending_save);
                match result {
                    Ok(saved) => {
                        view.update(cx, |v, cx| v.mark_saved(saved, submitted, cx));
                        if let Some(notice) = this.docx_sync.notice.as_mut()
                            && notice.preserve_through_save
                        {
                            notice.preserve_through_save = false;
                        } else {
                            this.dismiss_draft_notice(cx);
                        }
                        this.docx_edited(cx);
                        this.git.update(cx, |git, cx| git.changed(cx));
                        cx.emit(FileEvent::Saved);
                        // The user saved once more, with text typed meanwhile.
                        if again && this.dirty && !this.is_composing(cx) {
                            this.save_docx(SAVE_ATTEMPTS, cx);
                        }
                    }
                    Err(error) if error.contains("changed on disk") => {
                        // A save can beat the file event. Merge, then let the
                        // core compare the new exact bytes again on save.
                        let retries = if again { SAVE_ATTEMPTS } else { retries };
                        if retries > 0 {
                            this.refresh_docx(false, retries, cx);
                        } else {
                            // The retry merges and takes this notice away.
                            this.docx_sync.failed_reads = this.docx_sync.failed_reads.max(1);
                            this.error = Some(STILL_CHANGING.into());
                            this.defer(true, false, cx);
                            this.schedule_autosave(cx);
                            this.schedule_docx_retry(cx);
                        }
                    }
                    Err(error) => {
                        this.error = Some(error);
                        cx.emit(FileEvent::SaveFailed);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Save the draft beside the file and load the version on disk. The file or
    /// the draft may have changed since the conflict was shown, so merge once
    /// more: only a conflict that is still there needs a copy.
    pub(super) fn keep_docx_copy(&mut self, cx: &mut Context<Self>) {
        // While `saving`, the copy asked for before is being written.
        if self.docx.is_none() || self.saving || !self.disk_changed {
            return;
        }
        self.docx_sync.pending_copy = true;
        // A read that is running already answers this. A composition has to
        // end first, and `refresh_docx` waits for that.
        if !self.loading {
            self.refresh_docx(false, 0, cx);
        }
    }

    pub(super) fn write_docx_copy(&mut self, cx: &mut Context<Self>) {
        let Some(view) = &self.docx else { return };
        let doc = view.read(cx).document.clone();
        let texts = view.read(cx).current_texts(cx);
        let draft = Draft {
            document: Arc::downgrade(&doc),
            revision: self.docx_sync.revision,
        };
        let path = PathBuf::from(&self.path);
        // The same draft needs no second copy.
        let earlier = self
            .docx_sync
            .copied
            .take()
            .filter(|copied| copied.texts == texts);
        self.saving = true;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if let Some(copied) = earlier
                        && disk_stamp(&copied.path) == Some(copied.stamp)
                    {
                        return Ok((copied.path, Some(copied.stamp), texts));
                    }
                    document::save_docx_draft_copy(&path, &doc, &texts).map(|copy| {
                        let stamp = disk_stamp(&copy);
                        (copy, stamp, texts)
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.saving = false;
                let asked_to_save = std::mem::take(&mut this.docx_sync.pending_save);
                match result {
                    Ok((copy, stamp, submitted)) => {
                        let name = copy
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        let mut notice = format!("草稿已另存到同一目录：{name}");
                        this.docx_sync.draft_copy = Some(name);
                        this.error = None;
                        // A copy that is gone again secures nothing.
                        let load = stamp.is_some()
                            && !this.is_composing(cx)
                            && this.docx.as_ref().is_some_and(|view| {
                                let view = view.read(cx);
                                draft.is(&view.document, this.docx_sync.revision)
                                    && view.current_texts(cx) == submitted
                            });
                        this.docx_sync.copied = stamp.map(|stamp| Copied {
                            path: copy,
                            stamp,
                            texts: submitted,
                            replace: load.then_some(draft),
                        });
                        if load {
                            this.refresh_docx(true, 0, cx);
                        } else {
                            // Still a conflict, unless that input settled it:
                            // no file event would tell.
                            notice.push_str("。另存期间有新输入，已保留当前编辑内容。");
                            this.disk_stamp = None;
                            this.schedule_docx_retry(cx);
                        }
                        this.show_draft_notice(notice, false, cx);
                    }
                    Err(error) => this.error = Some(error),
                }
                if asked_to_save {
                    // The conflict it was asked in is still the user's to settle.
                    cx.emit(FileEvent::SaveFailed);
                } else if !this.docx_sync.reloading_copy {
                    cx.emit(FileEvent::DraftCopyFinished);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn show_draft_notice(
        &mut self,
        text: String,
        preserve_through_save: bool,
        cx: &mut Context<Self>,
    ) {
        let expires = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(NOTICE_TIME).await;
            let _ = this.update(cx, |this, cx| this.dismiss_draft_notice(cx));
        });
        self.docx_sync.notice = Some(Notice {
            text: text.into(),
            preserve_through_save,
            _expires: expires,
        });
        cx.notify();
    }

    /// Take down the confirmation only: the copy, its name, errors and an open
    /// conflict all stay.
    pub(super) fn dismiss_draft_notice(&mut self, cx: &mut Context<Self>) {
        if self.docx_sync.notice.take().is_some() {
            cx.notify();
        }
    }

    /// Where the draft went, for as long as the conflict it was saved in, or a
    /// later one, is open.
    pub(super) fn draft_copy_hint(&self) -> Option<String> {
        let name = self.docx_sync.draft_copy.as_ref()?;
        self.disk_changed
            .then(|| format!("此前另存的草稿副本：{name}（不含之后的修改）"))
    }

    pub(super) fn conflict_message(&self, cx: &App) -> Option<String> {
        self.docx
            .as_ref()
            .map(|view| view.read(cx))
            .filter(|view| self.disk_changed && !view.conflicts.is_empty())
            .map(|view| view.conflict_message())
    }
}
