import { Terminal } from './xterm/xterm.mjs';
import { FitAddon } from './xterm/addon-fit.mjs';

// xterm uses one-based cell positions for links. Wrapped rows form one line,
// and wide or combined characters before a URL need not occupy one cell.
function linksAt(term, row, activate) {
  const buf = term.buffer.active;
  if (term.modes.mouseTrackingMode !== 'none') return [];
  let first = row;
  while (first > 0 && buf.getLine(first)?.isWrapped) first--;
  // Don't scan an entire scrollback of unbroken build output on every tap.
  if ((row - first) * term.cols > 16384) return [];
  let text = '';
  const cells = [];
  for (let y = first; y < buf.length; y++) {
    const line = buf.getLine(y);
    if (!line || (y > first && !line.isWrapped)) break;
    if (text.length > 16384) return [];
    for (let x = 0; x < term.cols; x++) {
      const cell = line.getCell(x);
      if (!cell?.getWidth()) continue;
      const chars = cell.getChars() || ' ';
      for (let i = 0; i < chars.length; i++) cells.push({ x: x + 1, y: y + 1 });
      text += chars;
    }
  }
  const links = [];
  for (const match of text.matchAll(/https?:\/\/[^\s<>"'`]+/gi)) {
    const url = match[0].replace(/[.,;:!?]+$/, '').replace(/\)$/, end => match[0].includes('(') ? end : '');
    if (!URL.canParse(url)) continue;
    const start = cells[match.index];
    const end = cells[match.index + url.length - 1];
    if (start.y <= row + 1 && end.y >= row + 1) {
      links.push({ text: url, range: { start, end }, activate });
    }
  }
  return links;
}

function openLink(url) {
  window.open(url, '_blank', 'noopener,noreferrer');
}

async function copyLink(url) {
  try {
    await navigator.clipboard.writeText(url);
  } catch {
    // The phone commonly reaches dev over HTTP without the Clipboard API.
    const input = document.createElement('textarea');
    input.readOnly = true;
    input.value = url;
    input.style.cssText = 'position:fixed;top:0;opacity:0;font-size:16px';
    document.body.appendChild(input);
    input.select();
    input.setSelectionRange(0, url.length);
    let copied = false;
    try { copied = document.execCommand('copy'); } catch (_) {}
    input.remove();
    if (!copied) return window.prompt('Copy this link', url);
  }
  const notice = document.getElementById('shell-copied');
  notice.hidden = false;
  clearTimeout(copyLink.timer);
  copyLink.timer = setTimeout(() => { notice.hidden = true; }, 1400);
}

// Keep the text stable while the live PTY scrolls. Join soft wraps, including
// spaces at the right margin, but retain real newlines.
function setupSelection(term) {
  const button = document.getElementById('btn-shell-select');
  const dialog = document.getElementById('shell-select');
  const snapshot = document.getElementById('shell-snapshot');
  const hint = document.getElementById('selection-hint');
  const copy = document.getElementById('copy-selection');
  const help = 'Press and hold or drag to select text.';
  button.disabled = false;
  button.onclick = () => {
    const buf = term.buffer.active;
    const rows = [];
    let top = buf.viewportY;
    while (top > 0 && buf.getLine(top)?.isWrapped) top--;
    for (let i = 0; i < buf.length; i++) {
      const wrapped = buf.getLine(i + 1)?.isWrapped;
      rows.push(buf.getLine(i).translateToString(!wrapped) + (wrapped ? '' : '\n'));
    }
    const visible = document.createElement('span');
    visible.textContent = rows.slice(top).join('').replace(/\n+$/, '');
    snapshot.replaceChildren(rows.slice(0, top).join(''), visible);
    hint.textContent = help;
    copy.disabled = true;
    dialog.showModal();
    snapshot.scrollTop = visible.offsetTop - snapshot.offsetTop;
  };
  document.getElementById('close-selection').onclick = () => dialog.close();
  dialog.onclose = () => snapshot.replaceChildren();
  document.addEventListener('selectionchange', () => {
    if (!dialog.open) return;
    const sel = document.getSelection();
    copy.disabled = !sel || sel.isCollapsed || !snapshot.contains(sel.anchorNode) || !snapshot.contains(sel.focusNode);
  });
  snapshot.onpointerdown = () => { hint.textContent = help; };
  copy.onpointerdown = e => e.preventDefault();
  async function copySelected() {
    const text = document.getSelection().toString();
    if (!text) return;
    try {
      if (navigator.clipboard?.writeText) await navigator.clipboard.writeText(text);
      else if (!document.execCommand('copy')) throw new Error();
      hint.textContent = 'Copied';
    } catch {
      hint.textContent = 'Use Copy in the selection menu.';
    }
  }
  copy.onclick = copySelected;
  document.getElementById('copy-output').onclick = () => {
    const range = document.createRange();
    range.selectNodeContents(snapshot);
    const sel = document.getSelection();
    sel.removeAllRanges();
    sel.addRange(range);
    copySelected();
  };
}

export function createTerminal(out, rpc, onSelection) {
  const term = new Terminal({
    cursorBlink: true,
    cursorStyle: 'block',
    fontSize: 13,
    fontFamily: 'ui-monospace, Menlo, Monaco, monospace',
    scrollback: 2000,
    disableStdin: true,
    theme: { background: '#151e30', foreground: '#f9f2e7', cursor: '#a6e6db' },
  });
  const fit = new FitAddon();
  term.loadAddon(fit);
  term.open(out);
  setupSelection(term);
  term.onSelectionChange(() => onSelection(term.getSelection()));
  new ResizeObserver(() => {
    if (out.clientWidth && out.clientHeight) fit.fit();
  }).observe(out);

  const toggle = document.getElementById('btn-shell-end');
  const paste = document.getElementById('btn-shell-paste');
  const dialog = document.getElementById('shell-paste');
  const field = document.getElementById('paste-text');
  const insert = dialog.querySelector('[value="insert"]');
  const needsReview = text => /[\x00-\x1f\x7f]/.test(text);
  let session;

  function resetPaste() {
    paste.disabled = true;
    dialog.close();
    field.value = '';
  }

  field.oninput = () => {
    insert.disabled = !field.value;
    dialog.querySelector('small').hidden = !needsReview(field.value);
  };
  dialog.onclose = () => { field.value = ''; };
  insert.onclick = e => {
    e.preventDefault();
    const text = field.value;
    dialog.close();
    term.paste(text);
    term.focus();
  };
  paste.onclick = async () => {
    const active = session;
    if (!active || term.options.disableStdin) return;
    setCtrl(false);
    let text = '';
    // On HTTP the clipboard is only accessible through the native Paste menu.
    try { text = await navigator.clipboard?.readText() || ''; } catch (_) {}
    if (active !== session || !out.clientWidth) return;
    if (text && !needsReview(text)) {
      term.paste(text);
      term.focus();
      return;
    }
    field.value = text;
    field.oninput();
    dialog.showModal();
    field.focus();
  };

  function stop(reason) {
    resetPaste();
    setCtrl(false);
    session = null;
    toggle.textContent = 'New shell';
    toggle.title = 'Open a shell on this host';
    toggle.disabled = false;
    term.options.disableStdin = true;
    term.writeln(`\r\n[${reason}]`);
  }

  async function open(target) {
    if (session && target.host === session.target.host && target.workspace === session.target.workspace) {
      term.focus();
      return;
    }
    setCtrl(false);
    resetPaste();
    const next = { target, pending: '', sending: false, output: '' };
    session = next;
    toggle.disabled = true;
    toggle.textContent = 'Opening…';
    term.options.disableStdin = true;
    term.clearSelection();
    term.reset();
    fit.fit();
    try {
      const res = await rpc('dev/shell/open', { ...target, cols: term.cols, rows: term.rows });
      if (session !== next) return;
      if (target.workspace && res.workspace !== target.workspace) {
        return stop('Update the host daemon to use workspace shells');
      }
      // Replaying the old screen must not send terminal query replies to a live shell.
      term.write(res.output || '', () => {
        if (session !== next) return;
        toggle.textContent = 'End shell';
        toggle.title = 'End the shell and what runs in it';
        toggle.disabled = false;
        term.options.disableStdin = false;
        paste.disabled = false;
        term.write(next.output);
        next.output = null;
        if (out.clientWidth) term.focus();
      });
    } catch (e) {
      if (session === next) stop(e.message);
    }
  }

  function write(data) {
    if (!session) return;
    if (session.output !== null) session.output += data;
    else term.write(data);
  }

  // RPCs can run concurrently. Keep keystrokes in order and batch while one is in flight.
  async function type(data) {
    const active = session;
    if (!active || term.options.disableStdin) return;
    active.pending += data;
    if (active.sending) return;
    active.sending = true;
    try {
      while (session === active && active.pending) {
        const chunk = active.pending;
        active.pending = '';
        await rpc('dev/shell/input', { ...active.target, data: chunk });
      }
    } catch (e) {
      if (session === active) stop(e.message);
    } finally {
      active.sending = false;
    }
  }
  const ctrl = document.querySelector('#shell-keys [data-key="ctrl"]');
  function setCtrl(pressed) {
    ctrl.setAttribute('aria-pressed', String(pressed));
  }

  function keyInput(data) {
    if (ctrl.getAttribute('aria-pressed') === 'true') {
      setCtrl(false);
      if (/^[a-z@-_ ]$/i.test(data)) data = String.fromCharCode(data.charCodeAt(0) & 31);
      else if (data === '?') data = '\x7f';
      else if (/^\x1b[O\[][ABCD]$/.test(data)) data = '\x1b[1;5' + data.at(-1);
    }
    type(data);
  }
  term.onData(keyInput);
  document.addEventListener('pointerdown', e => {
    if (!bar.contains(e.target)) setCtrl(false);
  });

  const arrow = key => (term.modes.applicationCursorKeysMode ? '\x1bO' : '\x1b[') + key;
  const keys = { esc: '\x1b', tab: '\t', interrupt: '\x03', search: '\x12', enter: '\r' };
  const bar = document.getElementById('shell-keys');
  bar.onpointerdown = e => e.preventDefault();
  bar.onclick = e => {
    const key = e.target.dataset.key;
    if (!key) return;
    term.focus();
    if (key === 'ctrl') setCtrl(ctrl.getAttribute('aria-pressed') !== 'true');
    else keyInput(keys[key] || arrow(key));
  };

  // Some phone keyboards emit only beforeinput for Backspace and Return.
  term.textarea.addEventListener('beforeinput', e => {
    if (e.isComposing || !['deleteContentBackward', 'insertLineBreak', 'insertParagraph'].includes(e.inputType)) return;
    e.preventDefault();
    keyInput(e.inputType === 'deleteContentBackward' ? '\x7f' : '\r');
  });

  const screen = out.querySelector('.xterm-screen');
  // WebKit can synthesize another mouse activation after a touch.
  let lastLinkTouch = -Infinity;
  function activate(event, url) {
    if (performance.now() - lastLinkTouch > 600) openLink(url);
  }
  term.registerLinkProvider({
    provideLinks(row, done) { done(linksAt(term, row - 1, activate)); },
  });
  function touchLink(e) {
    const rect = screen.getBoundingClientRect();
    const row = term.buffer.active.viewportY + Math.floor((e.clientY - rect.top) * term.rows / rect.height);
    const col = Math.floor((e.clientX - rect.left) * term.cols / rect.width) + 1;
    return linksAt(term, row).find(({ range: { start, end } }) =>
      (row + 1 > start.y || col >= start.x) && (row + 1 < end.y || col <= end.x))?.text;
  }
  out.addEventListener('contextmenu', e => {
    if (touch?.url) e.preventDefault();
  });
  let touch;
  out.addEventListener('pointerdown', e => {
    if (e.pointerType === 'touch') {
      touch = { x: e.clientX, y: e.clientY, scroll: 0, url: touchLink(e), time: e.timeStamp };
      if (touch.url) {
        lastLinkTouch = performance.now();
        e.preventDefault();
      }
    }
  });
  out.addEventListener('pointercancel', () => { touch = null; });
  out.addEventListener('pointermove', e => {
    if (!touch || e.pointerType !== 'touch') return;
    const lines = Math.trunc((touch.y - e.clientY) * term.rows / screen.clientHeight);
    if (lines !== touch.scroll) {
      term.scrollLines(lines - touch.scroll);
      touch.scroll = lines;
      touch.moved = true;
    }
  });
  out.addEventListener('pointerup', e => {
    if (!touch || e.pointerType !== 'touch') return;
    const start = touch;
    touch = null;
    if (start.moved || Math.hypot(start.x - e.clientX, start.y - e.clientY) > 10) return;
    if (start.url) {
      lastLinkTouch = performance.now();
      if (touchLink(e) !== start.url) return;
      if (e.timeStamp - start.time >= 500) copyLink(start.url);
      else openLink(start.url);
      return;
    }
    term.focus();
    const buf = term.buffer.active;
    if (buf.type !== 'normal' || term.modes.mouseTrackingMode !== 'none') return;
    const rect = screen.getBoundingClientRect();
    const row = buf.viewportY + Math.floor((start.y - rect.top) * term.rows / rect.height);
    const cursor = buf.baseY + buf.cursorY;
    // A tap on output should never walk history. Only move within the current wrapped line.
    for (let i = Math.max(row, cursor); i > Math.min(row, cursor); i--) {
      if (!buf.getLine(i)?.isWrapped) return;
    }
    const col = Math.round((start.x - rect.left) * term.cols / rect.width);
    const delta = (row - cursor) * term.cols + Math.max(0, Math.min(col, term.cols)) - buf.cursorX;
    // Wide characters occupy two cells but take one arrow. Ignore empty space after the line.
    let moves = 0;
    for (let i = Math.min(0, delta); i < Math.max(0, delta); i++) {
      const offset = buf.cursorX + i;
      const line = buf.getLine(cursor + Math.floor(offset / term.cols));
      const cell = line?.getCell((offset % term.cols + term.cols) % term.cols);
      if (cell?.getWidth() && cell.getChars()) moves++;
    }
    if (moves) type(arrow(delta < 0 ? 'D' : 'C').repeat(moves));
  });

  return { open, stop, write, get running() { return !!session; }, selected: () => term.hasSelection(), clearSelection: () => term.clearSelection() };
}
