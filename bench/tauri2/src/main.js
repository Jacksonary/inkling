import './style.css';

const invoke = window.__TAURI__.core.invoke;
const mount = document.getElementById('editor');
const modeLabel = document.getElementById('mode');
const round = value => Math.round(value * 10) / 10;
const since = start => round(performance.now() - start);

try {
  const beforeRead = performance.now();
  const { mode, text, read_ms, exercise } = await invoke('read_document');
  const ipcAndRead = since(beforeRead);
  modeLabel.textContent = { rich: 'Tauri 2 · Muya 原地编辑', source: 'Tauri 2 · CodeMirror 6 源码', live: 'Tauri 2 · CodeMirror 6 轻渲染', grid: 'Tauri 2 · 长表格对照' }[mode];
  document.body.dataset.mode = mode;
  const beforeImport = performance.now();
  const adapter = await (mode === 'grid' ? import('./grid.js') : mode === 'rich' ? import('./muya.js') : import('./source.js'));
  const importMs = since(beforeImport);
  void invoke('stage', { name: 'editor module loaded' });
  const beforeMount = performance.now();
  const editor = adapter.mount(mount, text, mode, invoke);
  const { editable } = editor;
  const mountMs = since(beforeMount);
  void invoke('stage', { name: `editor mounted (${document.visibilityState}, focused=${document.hasFocus()})` });
  // Reading geometry synchronously forces the new document's layout to be ready.
  // Background macOS windows may not schedule animation frames.
  const beforeLayout = performance.now();
  const bounds = editable.getBoundingClientRect();
  const layoutMs = since(beforeLayout);
  if ((!editable.isContentEditable && !editor.rowCount) || !mount.contains(editable)) {
    throw new Error('未找到可编辑内容');
  }
  if (mode === 'rich' && text.includes('| ---') && !mount.querySelector('table')) {
    throw new Error('富编辑器没有渲染样本里的表格');
  }
  if (mode === 'live' && text.startsWith('# ') && !mount.querySelector('.ink-heading')) {
    throw new Error('轻渲染没有生成可见标题');
  }
  if (bounds.width <= 0 || bounds.height <= 0) {
    throw new Error('编辑器没有有效的布局尺寸');
  }
  const stats = { mode, read_ms: round(read_ms), ipc_and_read_ms: ipcAndRead, import_ms: importMs, mount_ms: mountMs, layout_ms: layoutMs };
  if (exercise) {
    // Capture open before testing the additional actions.
    await invoke('report_open');
    if (editor.exercise) {
      Object.assign(stats, await editor.exercise());
    } else {
    const initial = editor.getText();
    stats.exact_roundtrip = initial === text;
    if (editor.insert) {
      const table = /\| [^\n]+ \| [^\n]+ \|/.exec(text);
      const start = table ? table.index + 2 : 0;
      const insert = '中文试写';
      stats.edit_ms = [];
      for (let n = 0; n < 16; n++) {
        const now = performance.now();
        editor.insert(start + n * insert.length, insert);
        editable.getBoundingClientRect();
        stats.edit_ms.push(since(now));
      }
      const expected = initial.slice(0, start) + insert.repeat(16) + initial.slice(start);
      stats.local_edit_exact = editor.getText() === expected;
      for (let n = 0; n < 16 && editor.getText() !== initial; n++) editor.undo();
      stats.undo_exact = editor.getText() === initial;
      stats.scroll_ms = [];
      const max = editor.scrollHeight();
      let furthest = 0;
      for (let n = 0; n < 12 && max > 0; n++) {
        const now = performance.now();
        furthest = Math.max(furthest, editor.scroll(max * (n + 1) / 12));
        editable.getBoundingClientRect();
        stats.scroll_ms.push(since(now));
      }
      stats.scroll_viewport_advanced = furthest > 0;
    }
    }
  }
  await invoke('finish', { stats });
} catch (error) {
  modeLabel.textContent = `运行失败：${String(error)}`;
  await invoke('finish', { stats: { error: String(error), stack: error?.stack } });
}
