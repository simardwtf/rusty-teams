// Gate-only copy capture: wraps the three ways a page can write the clipboard and reports through
// the Runtime binding. The page's own behaviour is unchanged (the originals still run).
(() => {
  if (window.__gateHooked) return; window.__gateHooked = true;
  const rep = (path, text) => { try { window.__gateCopy(JSON.stringify({ path, text, trusted: true, t: performance.now() })); } catch (_) {} };
  const C = window.Clipboard && Clipboard.prototype;
  if (C && C.writeText) { const o = C.writeText; C.writeText = function (t) { rep('navigator.clipboard.writeText', String(t)); return o.apply(this, arguments); }; }
  if (C && C.write) { const o = C.write; C.write = async function (items) { try { for (const it of items) if (it.types.includes('text/plain')) rep('navigator.clipboard.write', await (await it.getType('text/plain')).text()); } catch (_) {} return o.apply(this, arguments); }; }
  const ex = Document.prototype.execCommand;
  Document.prototype.execCommand = function (cmd) {
    if (cmd === 'copy' || cmd === 'cut') {
      const a = document.activeElement; let t = String(getSelection());
      if (!t && a && typeof a.value === 'string' && a.selectionStart != null) t = a.value.slice(a.selectionStart, a.selectionEnd);
      rep('document.execCommand:' + cmd, t);
    }
    return ex.apply(this, arguments);
  };
  document.addEventListener('copy', (e) => rep('copy-event', (e.clipboardData && e.clipboardData.getData('text/plain')) || String(getSelection())), true);
  document.addEventListener('DOMContentLoaded', () => { const s = document.createElement('style'); s.textContent = '*{caret-color:transparent !important}'; if (window.__gateNoCaret) document.head.append(s); });
})();
