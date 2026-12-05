//! Tab ownership for parsed, committed Markdown. The probe is an inexpensive
//! hint to recapture, while a lease only changes on different committed bytes
//! or document replacement.

use std::{
    future::poll_fn,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Poll, Waker},
};

use gpui::BackgroundExecutor;

use crate::{
    editor::{CommittedMarkdown, DocumentImage},
    rendering::SemanticDocument,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RevisionKey {
    pub tab_id: u64,
    revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Probe {
    pub tab_revision: u64,
    pub editor_revision: u64,
    pub composing: bool,
}

#[derive(Default)]
pub(super) struct TabSemantics {
    next_revision: u64,
    probe: Option<Probe>,
    current: Option<Arc<Lease>>,
    publisher: Option<RevisionKey>,
}

impl TabSemantics {
    pub fn capture(
        &mut self,
        tab_id: u64,
        probe: Probe,
        committed: impl FnOnce() -> Arc<CommittedMarkdown>,
    ) -> Arc<Lease> {
        if self.probe == Some(probe)
            && let Some(current) = &self.current
        {
            return current.clone();
        }
        let committed = committed();
        self.probe = Some(probe);
        if let Some(current) = &self.current
            && Arc::ptr_eq(&current.root, &committed)
        {
            return current.clone();
        }
        self.next_revision += 1;
        let key = RevisionKey {
            tab_id,
            revision: self.next_revision,
        };
        let lease = Arc::new(Lease::new(key, committed));
        self.current = Some(lease.clone());
        self.publisher = None;
        lease
    }

    pub fn invalidate(&mut self) {
        self.probe = None;
        self.current = None;
        self.publisher = None;
    }

    pub fn matches(&self, key: RevisionKey, probe: Probe) -> bool {
        self.probe == Some(probe) && self.current.as_ref().is_some_and(|lease| lease.key == key)
    }

    /// A queued Changed effect can advance the tab counter after its exact
    /// editor revision was captured. Acknowledge it without copying the note.
    pub fn acknowledge_editor_revision(&mut self, key: RevisionKey, probe: Probe) -> bool {
        if self.current.as_ref().is_some_and(|lease| lease.key == key)
            && self.probe.is_some_and(|old| {
                old.editor_revision == probe.editor_revision && old.composing == probe.composing
            })
        {
            self.probe = Some(probe);
            true
        } else {
            false
        }
    }

    pub fn arm_publisher(&mut self, key: RevisionKey) -> bool {
        self.publisher.replace(key) != Some(key)
    }

    pub fn finish_publisher(&mut self, key: RevisionKey) {
        if self.publisher == Some(key) {
            self.publisher = None;
        }
    }

    pub fn publishing_nonblank(&self, probe: Probe) -> bool {
        self.probe == Some(probe)
            && self
                .current
                .as_ref()
                .is_some_and(|lease| self.publisher == Some(lease.key) && lease.has_text)
    }
}

/// All requests for the same key have the same lease, including output jobs
/// which may finish after the tab closes. Only one background task builds it.
pub(super) struct Lease {
    pub key: RevisionKey,
    pub source: Arc<str>,
    has_text: bool,
    root: Arc<CommittedMarkdown>,
    scheduled: AtomicBool,
    waiters: Mutex<Vec<Waker>>,
}

impl Lease {
    fn new(key: RevisionKey, root: Arc<CommittedMarkdown>) -> Self {
        Self {
            key,
            has_text: !root.source.trim().is_empty(),
            source: root.source.clone(),
            root,
            scheduled: AtomicBool::new(false),
            waiters: Mutex::new(Vec::new()),
        }
    }

    pub fn ready(&self) -> Option<Arc<SemanticDocument>> {
        self.root.ready()
    }

    pub fn gallery(&self) -> Option<Arc<[DocumentImage]>> {
        self.root.gallery()
    }

    pub fn root(&self) -> &Arc<CommittedMarkdown> {
        &self.root
    }

    pub fn start(self: &Arc<Self>, executor: &BackgroundExecutor) {
        if self.scheduled.swap(true, Ordering::Relaxed) {
            return;
        }
        let lease = self.clone();
        executor
            .spawn(async move {
                lease.root.build_semantics();
                lease.wake_waiters();
            })
            .detach();
    }

    pub async fn wait(&self) -> Arc<SemanticDocument> {
        self.wait_until(|| self.ready()).await
    }

    pub async fn wait_for_rich_index(&self) {
        self.wait_until(|| self.root.rich_index_resolved().then_some(()))
            .await
    }

    async fn wait_until<T>(&self, ready: impl Fn() -> Option<T>) -> T {
        poll_fn(|cx| {
            if let Some(result) = ready() {
                return Poll::Ready(result);
            }
            let mut waiters = self.waiters.lock().unwrap();
            // Publication may race with the first read. Check again while
            // holding the same lock the worker uses to drain waiters.
            if let Some(result) = ready() {
                return Poll::Ready(result);
            }
            if !waiters.iter().any(|waiter| waiter.will_wake(cx.waker())) {
                waiters.push(cx.waker().clone());
            }
            Poll::Pending
        })
        .await
    }

    fn wake_waiters(&self) {
        let waiters = std::mem::take(&mut *self.waiters.lock().unwrap());
        for waiter in waiters {
            waiter.wake();
        }
    }

    #[cfg(test)]
    pub fn test_start_worker_paused(
        self: &Arc<Self>,
        before_parse: bool,
    ) -> (
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
        std::thread::JoinHandle<()>,
    ) {
        use std::sync::mpsc;

        assert!(!self.scheduled.swap(true, Ordering::Relaxed));
        let lease = self.clone();
        let (parked, wait_parked) = mpsc::channel();
        let (release, wait_release) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            lease.root.build_with_pause(before_parse, || {
                parked.send(()).unwrap();
                wait_release.recv().unwrap();
            });
            lease.wake_waiters();
        });
        (wait_parked, release, worker)
    }

    #[cfg(test)]
    pub fn build_count(&self) -> usize {
        usize::from(self.ready().is_some())
    }

    #[cfg(test)]
    pub fn parser_counts(&self) -> (usize, usize) {
        self.root.parser_counts()
    }
}
