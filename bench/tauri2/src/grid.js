import { mount as mountSource } from './source.js';

const ROW_H = 32;
const make = (tag, label, handler) => {
  const element = document.createElement(tag);
  if (label) element.textContent = label;
  if (handler) element.addEventListener('click', handler);
  return element;
};

function cells(line) {
  const result = [];
  let escaped = false;
  let previous = -1;
  for (let pos = 0; pos < line.length; pos++) {
    const char = line[pos];
    if (char === '|' && !escaped) {
      if (previous !== -1) {
        const raw = line.slice(previous + 1, pos);
        const trimmed = raw.trim();
        const start = pos - raw.trimStart().length;
        result.push([start, start + trimmed.length]);
      }
      previous = pos;
    }
    escaped = char === '\\' && !escaped;
  }
  return result;
}

function table(text) {
  const rows = [];
  let pending = null;
  for (let start = 0; start < text.length;) {
    const newline = text.indexOf('\n', start);
    const next = newline < 0 ? text.length : newline;
    const end = text[next - 1] === '\r' ? next - 1 : next;
    const isRow = text[start] === '|' && text.slice(start, end).trimEnd().endsWith('|');
    if (rows.length) {
      if (!isRow) break;
      rows.push([start, end]);
    } else if (isRow && /^\|\s*:?-{3,}:?\s*\|(?:\s*:?-{3,}:?\s*\|)*\s*$/.test(text.slice(start, end))) {
      if (pending) rows.push(pending);
      pending = null;
    } else {
      pending = isRow ? [start, end] : null;
    }
    start = next + 1;
  }
  if (rows.length < 2) throw Error('需要一个带表头和数据行的 Markdown 表格');
  return { text, rows, title: text.split('\n', 1)[0].replace(/^\uFEFF?#+\s*/, '').trim() };
}

export function mount(parent, text, _mode, invoke) {
  let model = table(text);
  let edits = new Map();
  let history = [];
  let active = null;
  let raw = null;
  let loadedSource = null;
  let lastVisible = 0;
  let firstVisible = 0;
  const shell = make('section');
  shell.className = 'grid-shell';
  const toolbar = make('div');
  toolbar.className = 'grid-toolbar';
  const status = make('span');
  const title = make('div', model.title);
  const scroll = make('div');
  scroll.className = 'table-scroll';
  scroll.setAttribute('role', 'grid');
  scroll.setAttribute('aria-rowcount', String(model.rows.length));
  const items = make('div');
  items.className = 'table-items';
  scroll.append(items);
  const rawHost = make('div');
  rawHost.className = 'table-raw';
  rawHost.hidden = true;
  const mode = make('button', '切源码', () => toggle());
  toolbar.append(mode, make('button', '提交单元格', () => commit()), make('button', '撤销', () => undo()),
    make('button', '保存副本', () => save().then(() => { status.textContent = '已写入副本'; }).catch(err => { status.textContent = String(err); })), status);
  shell.append(toolbar, title, scroll, rawHost);
  parent.append(shell);

  function line(row) { return edits.get(row) ?? model.text.slice(...model.rows[row]); }

  function source() {
    const output = [];
    let offset = 0;
    for (const [index, patch] of [...edits].sort(([a], [b]) => a - b)) {
      const [from, to] = model.rows[index];
      output.push(model.text.slice(offset, from), patch);
      offset = to;
    }
    output.push(model.text.slice(offset));
    return output.join('');
  }

  function render(keepEditor = true) {
    const previousRows = active?.input?.parentElement?.parentElement;
    const start = Math.floor(scroll.scrollTop / ROW_H);
    const end = Math.min(model.rows.length, start + 2 + Math.ceil(scroll.clientHeight / ROW_H));
    firstVisible = start;
    lastVisible = end;
    items.style.height = `${model.rows.length * ROW_H}px`;
    const next = document.createDocumentFragment();
    for (let row = start; row < end; row++) {
      if (keepEditor && active?.row === row && previousRows) {
        continue;
      }
      const content = line(row);
      const tr = make('div');
      tr.className = 'table-row';
      tr.dataset.row = row;
      tr.setAttribute('role', 'row');
      tr.style.top = `${row * ROW_H}px`;
      cells(content).forEach(([from, to], col) => {
        const td = make('div');
        td.className = 'table-cell';
        td.setAttribute('role', row ? 'gridcell' : 'columnheader');
        if (active?.row === row && active.col === col) {
          const value = active.input?.value ?? content.slice(from, to);
          const input = make('input');
          input.value = value;
          input.setAttribute('aria-label', `第 ${row + 1} 行第 ${col + 1} 列`);
          input.addEventListener('keydown', event => {
            if (!event.isComposing && event.key === 'Enter') commit();
          });
          active.input = input;
          td.append(input);
        } else {
          td.textContent = content.slice(from, to);
          td.addEventListener('click', () => select(row, col));
        }
        tr.append(td);
      });
      next.append(tr);
    }
    if (keepEditor && previousRows?.parentNode === items) {
      for (const child of [...items.children]) {
        if (child !== previousRows) child.remove();
      }
    } else {
      items.replaceChildren();
    }
    items.append(next);
  }

  function commit(refresh = true) {
    if (!active) return;
    const { row, col, input } = active;
    const old = line(row);
    const [from, to] = cells(old)[col];
    const text = input.value;
    if (text !== old.slice(from, to) && !/[\r\n]/.test(text) && !text.endsWith('\\') && cells(`|${text}|`).length === 1) {
      history.push([row, edits.get(row)]);
      edits.set(row, old.slice(0, from) + text + old.slice(to));
    }
    active = null;
    if (refresh) render(false);
  }

  function select(row, col) {
    commit(false);
    active = { row, col };
    render(false);
    active.input.focus({ preventScroll: true });
    active.input.setSelectionRange(active.input.value.length, active.input.value.length);
  }

  function undo(refresh = true) {
    active = null;
    if (history.length) {
      const [row, previous] = history.pop();
      if (previous === undefined) edits.delete(row);
      else edits.set(row, previous);
    }
    if (refresh) render(false);
  }

  function toggle() {
    commit(false);
    if (raw) {
      const changed = raw.getText();
      if (changed !== loadedSource) {
        try { model = table(changed); }
        catch (err) { status.textContent = String(err); return; }
        edits = new Map();
        history = [];
      }
      raw.destroy();
      raw = null;
      rawHost.hidden = true;
      scroll.hidden = false;
      title.hidden = false;
      mode.textContent = '切源码';
      render(false);
    } else {
      loadedSource = source();
      scroll.hidden = true;
      title.hidden = true;
      rawHost.hidden = false;
      mode.textContent = '返回表格';
      raw = mountSource(rawHost, loadedSource, 'source');
    }
  }

  async function save() {
    commit(false);
    return invoke('save_probe', { text: raw?.getText() ?? source() });
  }

  scroll.addEventListener('scroll', () => {
    if (firstVisible !== Math.floor(scroll.scrollTop / ROW_H)) render();
  });
  render(false);
  return {
    editable: shell,
    rowCount: model.rows.length,
    async exercise() {
      const edit_ms = [], scroll_ms = [];
      const firstData = model.rows[1];
      const field = cells(model.text.slice(...firstData))[1];
      const end = firstData[0] + field[1];
      select(1, 1);
      for (let i = 0; i < 16; i++) {
        const start = performance.now();
        active.input.value += i ? '字' : '中文试写';
        commit(false);
        select(1, 1);
        items.getBoundingClientRect();
        edit_ms.push(performance.now() - start);
      }
      const expected = model.text.slice(0, end) + '中文试写' + '字'.repeat(15) + model.text.slice(end);
      const switchStarted = performance.now();
      toggle();
      rawHost.getBoundingClientRect();
      const source_switch_ms = performance.now() - switchStarted;
      const source_exact = raw.getText() === expected;
      const source_selection = raw.selectAllText() === expected;
      const saved_exact = (await save()).matches;
      toggle();
      for (let i = 0; i < 16; i++) undo(false);
      render(false);
      const undo_exact = source() === model.text;
      const max = scroll.scrollHeight - scroll.clientHeight;
      for (let i = 1; i <= 12; i++) {
        const start = performance.now();
        scroll.scrollTop = max * i / 12;
        render();
        items.getBoundingClientRect();
        scroll_ms.push(performance.now() - start);
      }
      return { rows: model.rows.length, edit_ms, scroll_ms, source_switch_ms, source_exact, source_selection, saved_exact, undo_exact, moved: lastVisible >= model.rows.length - 1 };
    },
  };
}
