import { Muya } from '@muyajs/core';
import '@muyajs/core/lib/core.css';

export function mount(parent, markdown) {
  const host = document.createElement('div');
  host.className = 'muya-host';
  parent.append(host);
  const editor = new Muya(host);
  editor.init({ focus: false });
  editor.setContent(markdown, true);
  return { editable: editor.domNode, getText: () => editor.getMarkdown() };
}
