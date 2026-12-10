//! Transfer positioned source facts between the editor and the document worker.
//!
//! The editor owns its mutable block index. Only source facts are shared, and
//! the last worker step drops them after building the compact projections.

use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::rendering::{
    SemanticDocument, SourceDisclosure, has_disclosure_markup, markdown_input::PositionedMarkdown,
};

use super::blocks::{BlockIndex, DocumentImage};

type Positioned = PositionedMarkdown<Arc<str>>;

pub(super) struct NativeStructure {
    pub blocks: BlockIndex,
    pub disclosures: Vec<SourceDisclosure>,
}

pub(super) enum RichIndex {
    Ready(Box<NativeStructure>),
    Pending,
    Released,
}

impl NativeStructure {
    fn from_positioned(input: &PositionedMarkdown<impl AsRef<str>>) -> Self {
        Self {
            blocks: BlockIndex::from_positioned_markdown(input),
            disclosures: input.source_disclosures().to_vec(),
        }
    }

    pub(super) fn local(source: &str, draft_line: Option<usize>) -> Self {
        if let Some(line) = draft_line {
            return Self {
                blocks: BlockIndex::new_with_draft_fence(source, line),
                // The draft alters block layout only. Disclosures are still
                // determined from the unmasked view source.
                disclosures: PositionedMarkdown::new(source)
                    .source_disclosures()
                    .to_vec(),
            };
        }
        if has_disclosure_markup(source) {
            return Self::from_positioned(&PositionedMarkdown::new(source));
        }
        Self {
            blocks: BlockIndex::new(source),
            disclosures: Vec::new(),
        }
    }
}

enum ParseState {
    Cold,
    EditorParsing,
    WorkerParsing,
    Positioned(Arc<Positioned>),
    Released,
}

struct Transfer {
    parser: ParseState,
    native: Option<NativeStructure>,
    needs_native: bool,
}

/// One exact committed source. The UI never waits for the worker's parser.
/// While events are in flight, a structural command can use its existing
/// local fallback; an ordinary text splice never enters this path.
pub(crate) struct CommittedMarkdown {
    pub(crate) source: Arc<str>,
    transfer: Mutex<Transfer>,
    editor_published: Condvar,
    semantic: OnceLock<Arc<SemanticDocument>>,
    gallery: OnceLock<Arc<[DocumentImage]>>,
    #[cfg(any(test, feature = "harness-observability"))]
    parser_runs: std::sync::atomic::AtomicUsize,
    #[cfg(any(test, feature = "harness-observability"))]
    overlapping_runs: std::sync::atomic::AtomicUsize,
}

impl CommittedMarkdown {
    /// A panicking worker must not poison the UI's view of the transfer. The
    /// parser state is still a valid snapshot; recover the guard instead of
    /// unwinding the frame thread.
    fn lock_transfer(&self) -> std::sync::MutexGuard<'_, Transfer> {
        self.transfer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn new(source: Arc<str>, needs_native: bool) -> Self {
        Self {
            source,
            transfer: Mutex::new(Transfer {
                parser: ParseState::Cold,
                native: None,
                needs_native,
            }),
            editor_published: Condvar::new(),
            semantic: OnceLock::new(),
            gallery: OnceLock::new(),
            #[cfg(any(test, feature = "harness-observability"))]
            parser_runs: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(any(test, feature = "harness-observability"))]
            overlapping_runs: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn parse(&self) -> Arc<Positioned> {
        #[cfg(any(test, feature = "harness-observability"))]
        self.parser_runs
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let input = Arc::new(PositionedMarkdown::new(self.source.clone()));
        input.raw_events();
        input
    }

    pub(super) fn native(&self) -> Option<NativeStructure> {
        let positioned = {
            let mut transfer = self.lock_transfer();
            transfer.needs_native = false;
            if let Some(index) = transfer.native.take() {
                return Some(index);
            }
            match &transfer.parser {
                ParseState::Cold => {
                    transfer.parser = ParseState::EditorParsing;
                    None
                }
                ParseState::Positioned(input) => Some(input.clone()),
                ParseState::Released => {
                    drop(transfer);
                    return None;
                }
                ParseState::WorkerParsing | ParseState::EditorParsing => {
                    #[cfg(any(test, feature = "harness-observability"))]
                    {
                        use std::sync::atomic::Ordering::Relaxed;
                        self.parser_runs.fetch_add(1, Relaxed);
                        if matches!(transfer.parser, ParseState::WorkerParsing) {
                            self.overlapping_runs.fetch_add(1, Relaxed);
                        }
                    }
                    drop(transfer);
                    return Some(NativeStructure::local(&self.source, None));
                }
            }
        };
        let input = positioned.unwrap_or_else(|| {
            let input = self.parse();
            self.lock_transfer().parser = ParseState::Positioned(input.clone());
            self.editor_published.notify_all();
            input
        });
        Some(NativeStructure::from_positioned(&input))
    }

    fn worker_input(&self, before_parse: impl FnOnce()) -> Arc<Positioned> {
        let mut transfer = self.lock_transfer();
        loop {
            match &transfer.parser {
                ParseState::Cold => {
                    transfer.parser = ParseState::WorkerParsing;
                    drop(transfer);
                    before_parse();
                    let input = self.parse();
                    self.lock_transfer().parser = ParseState::Positioned(input.clone());
                    return input;
                }
                ParseState::EditorParsing => {
                    transfer = self
                        .editor_published
                        .wait(transfer)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
                ParseState::Positioned(input) => return input.clone(),
                _ => unreachable!("only the semantic initializer acquires worker input"),
            }
        }
    }

    pub(crate) fn ready(&self) -> Option<Arc<SemanticDocument>> {
        self.semantic.get().cloned()
    }

    /// Compact image occurrences, published with the committed projection.
    pub(crate) fn gallery(&self) -> Option<Arc<[DocumentImage]>> {
        self.gallery.get().cloned()
    }

    pub(crate) fn build_semantics(&self) -> Arc<SemanticDocument> {
        self.build_with(|| {}, || {})
    }

    /// The mode switch can ask for Native without parsing or taking a lock
    /// held during parsing. Released is terminal, even without a handoff.
    pub(super) fn request_rich_index(&self) -> RichIndex {
        let mut transfer = self.lock_transfer();
        if let Some(index) = transfer.native.take() {
            return RichIndex::Ready(Box::new(index));
        }
        if matches!(transfer.parser, ParseState::Released) {
            return RichIndex::Released;
        }
        transfer.needs_native = true;
        RichIndex::Pending
    }

    /// Mark a future Native request without consuming an already-built index.
    /// The editor calls this before the worker releases so command paths can
    /// reuse a compact projection instead of parsing on the UI thread.
    pub(super) fn request_native_projection(&self) {
        let mut transfer = self.lock_transfer();
        if !matches!(transfer.parser, ParseState::Released) && transfer.native.is_none() {
            transfer.needs_native = true;
        }
    }

    pub(crate) fn rich_index_resolved(&self) -> bool {
        matches!(self.lock_transfer().parser, ParseState::Released)
    }

    fn build_with(
        &self,
        before_parse: impl FnOnce(),
        before_release: impl FnOnce(),
    ) -> Arc<SemanticDocument> {
        self.semantic
            .get_or_init(|| {
                let input = self.worker_input(before_parse);
                let result = Arc::new(SemanticDocument::from_positioned(&input));
                let needs_native = self.lock_transfer().needs_native;
                let mut native = needs_native.then(|| NativeStructure::from_positioned(&input));
                // Use the Native projection's existing image grammar even if
                // Native was already current. This runs off the UI thread and
                // leaves only the compact inventory when no index is requested.
                if native.is_none() && gallery_candidates(&input) {
                    native = Some(NativeStructure::from_positioned(&input));
                }
                let images = native
                    .as_ref()
                    .map_or_else(Vec::new, |index| index.blocks.document_images());
                let _ = self.gallery.set(images.into());
                before_release();
                // Late demand can arrive while we are doing the AST or
                // gallery work. Check it under the same lock as sealing the
                // input; a waiter never lands between the check and seal.
                let staged = loop {
                    let mut transfer = self.lock_transfer();
                    if transfer.needs_native && native.is_none() {
                        drop(transfer);
                        native = Some(NativeStructure::from_positioned(&input));
                        continue;
                    }
                    if transfer.needs_native {
                        transfer.native = native.take();
                    }
                    break std::mem::replace(&mut transfer.parser, ParseState::Released);
                };
                drop(staged);
                drop(native);
                result
            })
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn build_with_pause(
        &self,
        before_parse: bool,
        pause: impl FnOnce(),
    ) -> Arc<SemanticDocument> {
        // Use one hook only; the other stage has no test behavior.
        if before_parse {
            self.build_with(pause, || {})
        } else {
            self.build_with(|| {}, pause)
        }
    }

    #[cfg(any(test, feature = "harness-observability"))]
    pub(crate) fn parser_counts(&self) -> (usize, usize) {
        use std::sync::atomic::Ordering::Relaxed;
        (
            self.parser_runs.load(Relaxed),
            self.overlapping_runs.load(Relaxed),
        )
    }
}

fn gallery_candidates(input: &Positioned) -> bool {
    use pulldown_cmark::{Event, Tag};

    input.raw_events().iter().any(|item| match &item.event {
        Event::Start(Tag::Image { .. }) => true,
        Event::Start(Tag::Paragraph) => {
            crate::rendering::image_syntax::obsidian_embed(&input.source()[item.span.clone()])
                .is_some()
        }
        Event::Html(raw) | Event::InlineHtml(raw) if input.front_matter().render_html() => raw
            .as_bytes()
            .windows(4)
            .any(|bytes| bytes.eq_ignore_ascii_case(b"<img")),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::blocks::BlockKind;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn c2_editor_first_and_worker_first_share_one_parse_and_release_events() {
        for editor_first in [true, false] {
            let source: Arc<str> = "# Head\n\n<details>\n\nBody\n\n</details>\n".into();
            let root = Arc::new(CommittedMarkdown::new(source.clone(), true));
            let native = editor_first.then(|| root.native()).flatten();
            let semantic = {
                let root = root.clone();
                std::thread::spawn(move || root.build_semantics())
                    .join()
                    .unwrap()
            };
            let native = native.unwrap_or_else(|| root.native().expect("native projection"));
            assert_eq!(root.parser_counts(), (1, 0));
            assert!(Arc::ptr_eq(&semantic.source, &source));
            assert_eq!(semantic.headings[0].text, "Head");
            assert_eq!(
                native.blocks.root_at_line(0).unwrap().kind,
                BlockKind::Heading(1)
            );
            assert_eq!(native.disclosures.len(), 1);
            assert_eq!(&source[native.disclosures[0].opener.clone()], "<details>\n");
            assert_eq!(
                &source[native.disclosures[0].closer.clone()],
                "</details>\n"
            );
            assert!(matches!(
                root.transfer.lock().unwrap().parser,
                ParseState::Released
            ));
        }
    }

    #[test]
    fn released_without_native_does_not_count_or_parse_locally() {
        let root = CommittedMarkdown::new("# Head\n".into(), false);
        root.build_semantics();
        assert_eq!(root.parser_counts(), (1, 0));
        assert!(
            matches!(root.transfer.lock().unwrap().parser, ParseState::Released),
            "worker release owns the positioned input unless Native was requested"
        );
        let native = root.native();
        assert!(
            native.is_none(),
            "Released without a projection must return None"
        );
        assert_eq!(
            root.parser_counts(),
            (1, 0),
            "returning None must not be recorded as another parse"
        );
    }

    #[test]
    fn c2_native_does_not_wait_for_a_parked_worker_and_counts_the_extra_parse() {
        let root = Arc::new(CommittedMarkdown::new("# Head\n".into(), true));
        let (parked, worker_parked) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let worker = {
            let root = root.clone();
            std::thread::spawn(move || {
                root.build_with(
                    || {
                        parked.send(()).unwrap();
                        released.recv().unwrap();
                    },
                    || {},
                )
            })
        };
        worker_parked.recv_timeout(Duration::from_secs(5)).unwrap();
        let (send_index, recv_index) = mpsc::channel();
        let editor = {
            let root = root.clone();
            std::thread::spawn(move || {
                send_index
                    .send(root.native().expect("native projection"))
                    .unwrap()
            })
        };
        // Release the worker even on a timeout so a failed assertion never
        // strands a thread. No parse can be supplied by that worker before
        // the receiver checks whether the editor returned independently.
        let native = recv_index.recv_timeout(Duration::from_secs(3));
        release.send(()).unwrap();
        let ast = worker.join().unwrap();
        editor.join().unwrap();
        let native = native.expect("native index must be ready while the worker is parked");
        assert_eq!(
            native.blocks.root_at_line(0).unwrap().kind,
            BlockKind::Heading(1)
        );
        assert_eq!(ast.headings[0].text, "Head");
        assert_eq!(
            root.parser_counts(),
            (2, 1),
            "one committed parse plus the concurrent local fallback"
        );
    }

    #[test]
    fn poisoned_transfer_lock_stays_usable_for_the_editor() {
        let root = Arc::new(CommittedMarkdown::new("# Head\n".into(), false));
        let poison = root.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poison.transfer.lock().expect("initial lock");
            panic!("poison the transfer mutex");
        })
        .join();
        assert!(root.transfer.is_poisoned());
        root.request_native_projection();
        assert!(matches!(
            root.transfer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .parser,
            ParseState::Cold
        ));
    }
}
