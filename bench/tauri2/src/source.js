import { defaultKeymap, history, historyKeymap, undo } from '@codemirror/commands';
import { syntaxTree } from '@codemirror/language';
import { markdown } from '@codemirror/lang-markdown';
import { Decoration, EditorView, ViewPlugin, keymap } from '@codemirror/view';

function decorations(view) {
  const { state } = view;
  const spans = [];
  const add = (from, to, spec) => spans.push(spec.range(from, to));
  // Limit the prototype to syntax nodes the parser has ready in the viewport.
  // Never walk the entire Markdown document to construct the presentation.
  const seen = new Set();
  for (const visible of view.visibleRanges) {
    syntaxTree(state).iterate({ ...visible, enter(node) {
      const { name, from, to } = node;
      const key = `${name}:${from}:${to}`;
      if (seen.has(key)) return;
      seen.add(key);
      const occupied = state.selection.ranges.some(range => range.from <= to && range.to >= from);
      if (name === 'HeaderMark' || name === 'EmphasisMark') {
        const parent = node.node.parent;
        if (!parent || state.selection.ranges.some(range => range.from <= parent.to && range.to >= parent.from)) return;
        const trailing = name === 'HeaderMark' && state.doc.sliceString(to, to + 1) === ' ';
        add(from, trailing ? to + 1 : to, Decoration.replace({}));
      } else if (/^ATXHeading[1-6]$/.test(name)) {
        add(state.doc.lineAt(from).from, state.doc.lineAt(from).from, Decoration.line({ class: `ink-heading ink-h${name.at(-1)}` }));
      } else if (name === 'StrongEmphasis' || name === 'Emphasis') {
        add(from, to, Decoration.mark({ class: name === 'StrongEmphasis' ? 'ink-strong' : 'ink-emphasis' }));
      } else if (name === 'InlineCode') {
        add(from, to, Decoration.mark({ class: 'ink-code' }));
      } else if (name === 'QuoteMark' && !occupied) {
        add(state.doc.lineAt(from).from, state.doc.lineAt(from).from, Decoration.line({ class: 'ink-quote' }));
      }
    } });
  }
  // The tables remain editable Markdown here. This inexpensive treatment is
  // deliberately distinct from a real grid with cell selection and resizing.
  const tableLines = new Set();
  for (const { from, to } of view.visibleRanges) {
    for (let n = state.doc.lineAt(from).number, end = state.doc.lineAt(to).number; n <= end; n++) {
      const line = state.doc.line(n);
      if (line.text.startsWith('|') && !tableLines.has(n)) {
        tableLines.add(n);
        add(line.from, line.from, Decoration.line({ class: 'ink-table-source' }));
      }
    }
  }
  return Decoration.set(spans, true);
}

const liveStyle = ViewPlugin.fromClass(class {
  constructor(view) { this.decorations = decorations(view); }
  update(update) {
    if (update.view.composing) return;
    if (update.docChanged || update.viewportChanged || update.selectionSet || syntaxTree(update.startState) !== syntaxTree(update.state)) {
      this.decorations = decorations(update.view);
    }
  }
}, { decorations: value => value.decorations });

export function mount(parent, doc, mode) {
  const view = new EditorView({
    parent,
    doc,
    extensions: [
      markdown(),
      ...(mode === 'live' ? [liveStyle] : []),
      history(),
      keymap.of([...defaultKeymap, ...historyKeymap]),
      EditorView.lineWrapping,
      EditorView.theme({
        '&': { height: '100%', fontSize: '17px' },
        '.cm-scroller': { overflow: 'auto', fontFamily: 'inherit' },
        '.cm-content': { width: '100%', maxWidth: '780px', margin: '0 auto', padding: '32px 0' },
      }),
    ],
  });
  view.focus();
  view.coordsAtPos(0);
  return {
    editable: view.contentDOM,
    insert(index, text) {
      view.dispatch({ changes: { from: index, insert: text }, selection: { anchor: index + text.length }, userEvent: 'input.type' });
      view.coordsAtPos(index + text.length);
    },
    getText() { return view.state.doc.toString(); },
    selectAllText() {
      view.dispatch({ selection: { anchor: 0, head: view.state.doc.length } });
      const { from, to } = view.state.selection.main;
      return view.state.sliceDoc(from, to);
    },
    destroy() { view.destroy(); },
    undo() { return undo(view); },
    scroll(index) {
      // Force the scheduled CodeMirror measurement and viewport update.
      view.scrollDOM.scrollTop = index;
      view.requestMeasure();
      view.elementAtHeight(index);
      return view.viewport.from;
    },
    scrollHeight() { return view.scrollDOM.scrollHeight - view.scrollDOM.clientHeight; },
  };
}
