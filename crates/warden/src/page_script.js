// Runs in every frame of the vault page before its own scripts. It tells the host what the
// protocol cannot: text the page copies, the pointer shape, a native <select> that wants opening
// and the text caret's place. The host accepts a report only from the server's own top frame.
// It never changes what the page does: the originals still run.
(() => {
  if (window.__wardenHooked) return;
  const report = window.__wardenReport;
  if (typeof report !== 'function') return;
  try { delete window.__wardenReport; } catch (_) {}
  Object.defineProperty(window, '__wardenHooked', { value: true });
  const send = (message) => { try { report(JSON.stringify(message)); } catch (_) {} };

  // Copy: three ways to write the clipboard.
  const copied = (text) => send({ k: 'copy', text: String(text) });
  const C = window.Clipboard && Clipboard.prototype;
  if (C && C.writeText) {
    const original = C.writeText;
    C.writeText = function (text) { copied(text); return original.apply(this, arguments); };
  }
  if (C && C.write) {
    const original = C.write;
    C.write = async function (items) {
      try {
        for (const item of items) {
          if (item.types.includes('text/plain')) copied(await (await item.getType('text/plain')).text());
        }
      } catch (_) {}
      return original.apply(this, arguments);
    };
  }
  const selectedText = () => {
    const active = document.activeElement;
    let text = String(getSelection());
    if (!text && active && typeof active.value === 'string' && active.selectionStart != null) {
      text = active.value.slice(active.selectionStart, active.selectionEnd);
    }
    return text;
  };
  // execCommand('copy') also fires a copy event: report once.
  let inCommand = false;
  const execCommand = Document.prototype.execCommand;
  Document.prototype.execCommand = function (command) {
    if (command === 'copy' || command === 'cut') copied(selectedText());
    const before = inCommand;
    inCommand = true;
    try { return execCommand.apply(this, arguments); } finally { inCommand = before; }
  };
  for (const name of ['copy', 'cut']) {
    document.addEventListener(name, (event) => {
      if (inCommand) return;
      const data = event.clipboardData && event.clipboardData.getData('text/plain');
      copied(data || selectedText());
    }, true);
  }

  // Pointer shape.
  let cursor = '';
  const shapeOf = (target) => {
    if (!(target instanceof Element)) return 'default';
    const css = getComputedStyle(target).cursor;
    if (css !== 'auto') return css;
    if (target.closest('a[href]')) return 'pointer';
    if (target.closest('textarea, [contenteditable=""], [contenteditable="true"]')) return 'text';
    const input = target.closest('input');
    if (input && !/^(button|submit|reset|checkbox|radio|file|image|range|color)$/.test(input.type)) return 'text';
    return 'default';
  };
  document.addEventListener('mousemove', (event) => {
    const shape = shapeOf(event.target);
    if (shape !== cursor) { cursor = shape; send({ k: 'cursor', v: shape }); }
  }, { capture: true, passive: true });

  // A native <select> opens a popup the picture does not show: report it and let the host draw it.
  let open = null;
  const rectOf = (element) => { const r = element.getBoundingClientRect(); return [r.x, r.y, r.width, r.height]; };
  const listable = (element) => element instanceof HTMLSelectElement && !element.multiple && element.size <= 1 && !element.disabled;
  const openSelect = (element) => {
    open = element;
    send({
      k: 'select',
      options: Array.from(element.options, (option) => option.label || option.text),
      selected: element.selectedIndex,
      rect: rectOf(element),
    });
  };
  document.addEventListener('mousedown', (event) => {
    const element = event.target instanceof Element ? event.target.closest('select') : null;
    if (!event.isTrusted || event.button !== 0 || !element || !listable(element)) return;
    event.preventDefault();
    element.focus();
    openSelect(element);
  }, true);
  document.addEventListener('keydown', (event) => {
    const element = event.target;
    if (!event.isTrusted || !listable(element)) return;
    if (event.key === ' ' || event.key === 'F4' || (event.altKey && (event.key === 'ArrowDown' || event.key === 'ArrowUp'))) {
      event.preventDefault();
      openSelect(element);
    }
  }, true);
  Object.defineProperty(window, '__wardenPick', {
    value: (index) => {
      const element = open;
      open = null;
      if (!element || !Number.isInteger(index) || index < 0 || index >= element.options.length) return;
      if (element.options[index].disabled) return;
      element.selectedIndex = index;
      element.dispatchEvent(new Event('input', { bubbles: true }));
      element.dispatchEvent(new Event('change', { bubbles: true }));
    },
  });

  // Where the text caret is.
  let area = '';
  const caret = () => {
    const active = document.activeElement;
    let rect = null;
    if (active && (active instanceof HTMLTextAreaElement || (active instanceof HTMLInputElement && /^(text|search|email|url|tel|password|number|)$/.test(active.type)) || active.isContentEditable)) {
      rect = rectOf(active);
      if (active.isContentEditable) {
        const selection = getSelection();
        if (selection && selection.rangeCount) {
          const r = selection.getRangeAt(0).getBoundingClientRect();
          if (r.width || r.height) rect = [r.x, r.y, r.width, r.height];
        }
      }
    }
    const text = JSON.stringify(rect);
    if (text !== area) { area = text; send({ k: 'ime', rect }); }
  };
  for (const name of ['focusin', 'focusout', 'input', 'keyup', 'mouseup', 'scroll']) {
    document.addEventListener(name, () => queueMicrotask(caret), true);
  }
})();
