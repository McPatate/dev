import { Terminal } from './xterm/xterm.mjs';
import { FitAddon } from './xterm/addon-fit.mjs';

export function createTerminal(out, rpc, onSelection) {
  const term = new Terminal({
    cursorBlink: true,
    cursorStyle: 'block',
    fontSize: 13,
    fontFamily: 'ui-monospace, Menlo, Monaco, monospace',
    scrollback: 2000,
    disableStdin: true,
    theme: { background: '#0d1117', foreground: '#e6edf3', cursor: '#58a6ff' },
  });
  const fit = new FitAddon();
  term.loadAddon(fit);
  term.open(out);
  term.onSelectionChange(() => onSelection(term.getSelection()));
  new ResizeObserver(() => {
    if (out.clientWidth && out.clientHeight) fit.fit();
  }).observe(out);

  // The software keyboard can shrink the visual viewport without changing 100dvh.
  if (window.visualViewport) {
    const viewport = window.visualViewport;
    const app = document.getElementById('app');
    const sync = () => {
      app.style.setProperty('--terminal-height', viewport.height + 'px');
      app.style.setProperty('--terminal-top', viewport.offsetTop + 'px');
    };
    viewport.addEventListener('resize', sync);
    viewport.addEventListener('scroll', sync);
    sync();
  }

  let session;
  function stop(reason) {
    setCtrl(false);
    session = null;
    toggle.textContent = 'New shell';
    toggle.title = 'Open a shell on this host';
    toggle.disabled = false;
    term.options.disableStdin = true;
    term.writeln(`\r\n[${reason}]`);
  }

  async function open(target) {
    if (session && target.host === session.target.host) {
      term.focus();
      return;
    }
    setCtrl(false);
    const next = { target, pending: '', sending: false, output: '' };
    session = next;
    toggle.disabled = true;
    toggle.textContent = 'Opening…';
    term.options.disableStdin = true;
    term.reset();
    fit.fit();
    try {
      const res = await rpc('dev/shell/open', { ...target, cols: term.cols, rows: term.rows });
      if (session !== next) return;
      // Replaying the old screen must not send terminal query replies to a live shell.
      term.write(res.output || '', () => {
        if (session !== next) return;
        toggle.textContent = 'End shell';
        toggle.title = 'End the shell and what runs in it';
        toggle.disabled = false;
        term.options.disableStdin = false;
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
  let touch;
  out.addEventListener('pointerdown', e => {
    if (e.pointerType === 'touch') touch = { x: e.clientX, y: e.clientY, scroll: 0 };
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
